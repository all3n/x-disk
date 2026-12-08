//! NFSv3 gateway over the namespace of a [`VfsService`] (`vfs-semantics.md`, section 16):
//! `nfsserve` speaks NFSv3 and MOUNT on one TCP port, and the file system it is handed is the
//! namespace of the VFS, with what the clients write kept in the staging table every gateway
//! of the process shares.
//!
//! NFSv3 has no authentication: whatever reaches the port belongs to the user this process
//! runs as. It is meant for a mount through the protocol on the loopback address (section 14),
//! and nothing serves it to a network.

use std::{
    io,
    net::SocketAddr,
    sync::{Arc, Mutex as StdMutex, PoisonError},
};

use tokio::task::JoinHandle;
use tracing::{error, info};
use x_disk_cache::Staging;
use x_disk_core::VfsService;
use x_disk_spec::VfsResult;

pub use crate::backend::NfsOverVfs;

mod backend;

#[cfg(test)]
#[path = "backend_tests.rs"]
mod tests;

/// What the gateway serves and how.
#[derive(Debug, Clone)]
pub struct NfsOptions {
    /// The name the clients mount, as `host:/<export>` (without the slash here).
    pub export: String,
    /// Let the clients read, and nothing else.
    pub read_only: bool,
}

impl Default for NfsOptions {
    fn default() -> Self {
        Self {
            export: "x-disk".to_owned(),
            read_only: false,
        }
    }
}

/// The namespace of a `VfsService` as NFSv3, served from one TCP port.
pub struct NfsGateway {
    address: SocketAddr,
    listener: nfsserve::tcp::NFSTcpListener<NfsOverVfs>,
}

impl NfsGateway {
    /// Serves `vfs` over NFSv3 at `address`, staging what the clients write in `staging`.
    ///
    /// # Errors
    ///
    /// Says what is wrong when the port cannot be listened on.
    pub async fn bind(
        vfs: Arc<VfsService>,
        staging: Arc<Staging>,
        address: SocketAddr,
        options: &NfsOptions,
    ) -> VfsResult<Self> {
        use nfsserve::tcp::NFSTcp;

        if !address.ip().is_loopback() {
            return Err(x_disk_spec::VfsError::PermissionDenied(
                "the NFS gateway binds to loopback addresses only".to_owned(),
            ));
        }
        let fs = NfsOverVfs::new(vfs, staging, options.read_only);
        let mut listener = nfsserve::tcp::NFSTcpListener::bind(&address.to_string(), fs)
            .await
            .map_err(bound)?;
        listener.with_export_name(&options.export);
        let bound = SocketAddr::new(listener.get_listen_ip(), listener.get_listen_port());
        Ok(Self {
            address: bound,
            listener,
        })
    }

    /// Where the clients reach the gateway: the address it ended up on, port included.
    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// Serves until [`NfsServing::stop`] is called.
    pub fn serve(self) -> NfsServing {
        let address = self.address;
        // `handle_forever` takes the listener and never comes back; the task is what stops.
        let task = tokio::spawn(async move {
            use nfsserve::tcp::NFSTcp;

            self.listener.handle_forever().await
        });
        NfsServing {
            address,
            task: StdMutex::new(Some(task)),
        }
    }
}

fn bound(err: io::Error) -> x_disk_spec::VfsError {
    x_disk_spec::VfsError::Internal(format!("cannot bind the NFS gateway: {err}"))
}

/// The gateway while it serves, stopped on request.
pub struct NfsServing {
    address: SocketAddr,
    /// The task of the port, taken by whoever waits for it to be over.
    task: StdMutex<Option<JoinHandle<io::Result<()>>>>,
}

fn task_of(
    task: &StdMutex<Option<JoinHandle<io::Result<()>>>>,
) -> std::sync::MutexGuard<'_, Option<JoinHandle<io::Result<()>>>> {
    task.lock().unwrap_or_else(PoisonError::into_inner)
}

impl NfsServing {
    /// Where the clients reach the gateway.
    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// Asks the gateway to stop: the port closes at once, and what the clients had in flight
    /// is gone with it. What they wrote is in the staging table, and whoever stops the
    /// gateway uploads it (`Staging::settle`).
    pub fn stop(&self) {
        if let Some(task) = task_of(&self.task).as_ref() {
            task.abort();
            info!(address = %self.address, "the NFS gateway was asked to stop");
        }
    }

    /// Ends when the gateway's port is closed.
    pub async fn finished(&self) {
        let task = task_of(&self.task).take();
        if let Some(task) = task {
            let _ = task.await;
        }
    }
}

impl Drop for NfsServing {
    fn drop(&mut self) {
        if let Some(task) = task_of(&self.task).take() {
            if !task.is_finished() {
                task.abort();
                error!("an NFS gateway was dropped while it still served; it was stopped");
            }
        }
    }
}
