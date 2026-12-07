//! SMB gateway: serves a [`VfsService`] namespace as an SMB 2/3 share for the file sharing
//! clients that operating systems ship with (`vfs-semantics.md`, section 13).
//!
//! The gateway is a thin translation layer over the VFS. Reads go through it, as the proxy
//! stream route does; writes are staged by the [`Staging`] table of the process and uploaded as
//! a whole when the client flushes or closes the file, or when it leaves the file alone for a
//! while. The metadata macOS Finder writes next to every file is answered here and never
//! reaches a drive.
//!
//! The server is `smb-server`. It needs no kernel driver of its own: the clients mount the
//! share with what their system brings along.

mod backend;

#[cfg(test)]
mod tests;

use std::{fmt, net::SocketAddr, sync::Arc};

use smb_server::{Access, Share, ShutdownHandle, SmbServer};
use tokio::task::JoinHandle;
use x_disk_cache::Staging;
use x_disk_core::VfsService;

pub use backend::VfsShare;
pub use smb_server::SmbError;

/// How the share appears to the clients.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmbOptions {
    /// The name the clients see the namespace under, as in `smb://host/<share>/`.
    pub share: String,
    /// Let the clients read, and nothing else.
    pub read_only: bool,
    /// Announce the server on the local network, for the Finder and the file managers to find
    /// it. It needs the `discovery` feature and an address that is not a loopback one; without
    /// the feature it changes nothing.
    pub announce: bool,
    /// Let the clients cache what they read and keep files open past their close, which is what
    /// SMB leases are for. It makes reading a good deal faster, and it lets a client keep
    /// showing what it cached after the file changed through another gateway or on the drive
    /// itself, for as long as the client holds the file: nothing outside this server breaks a
    /// lease.
    pub leases: bool,
}

impl Default for SmbOptions {
    fn default() -> Self {
        Self {
            share: "x-disk".to_owned(),
            read_only: false,
            announce: false,
            leases: false,
        }
    }
}

/// The one account the clients log on with.
#[derive(Clone)]
pub struct SmbAccount {
    /// The name the clients give, as in `smb://user@host/share/`.
    pub user: String,
    /// What only the clients and the gateway know.
    pub password: String,
}

impl SmbAccount {
    /// The account the clients log on with.
    pub fn new(user: impl Into<String>, password: impl Into<String>) -> Self {
        Self {
            user: user.into(),
            password: password.into(),
        }
    }
}

// The password is never written anywhere, not by a debugger or a log that prints the account.
impl fmt::Debug for SmbAccount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SmbAccount")
            .field("user", &self.user)
            .field("password", &"***")
            .finish()
    }
}

/// An SMB gateway over a `VfsService`: bound, and not serving until [`SmbGateway::serve`].
pub struct SmbGateway {
    server: SmbServer,
    address: SocketAddr,
    shutdown: ShutdownHandle,
}

impl SmbGateway {
    /// Binds `bind` for the clients of `vfs`, who log on as `account` and write through
    /// `staging`.
    ///
    /// # Errors
    ///
    /// Returns what is wrong when the share cannot be set up or nothing can listen on `bind`.
    pub async fn bind(
        vfs: Arc<VfsService>,
        staging: Arc<Staging>,
        bind: SocketAddr,
        account: &SmbAccount,
        options: &SmbOptions,
    ) -> Result<Self, String> {
        let backend = VfsShare::new(vfs, staging, &options.share, options.read_only);
        let access = if options.read_only {
            Access::Read
        } else {
            Access::ReadWrite
        };
        let builder = SmbServer::builder()
            .listen(bind)
            .user(&account.user, &account.password)
            .share(
                Share::new(&options.share, backend)
                    .user(&account.user, access)
                    .named_streams(false)
                    .extended_attributes(false)
                    .leases(options.leases),
            );
        #[cfg(feature = "discovery")]
        let builder = if options.announce {
            builder.discovery(smb_server::Discovery::new().name(&options.share))
        } else {
            builder
        };
        let server = builder
            .build()
            .map_err(|err| format!("the SMB share cannot be set up: {err}"))?;
        let address = server
            .bind()
            .await
            .map_err(|err| format!("cannot listen for SMB clients on {bind}: {err}"))?;
        let shutdown = server.shutdown_handle();
        Ok(Self {
            server,
            address,
            shutdown,
        })
    }

    /// Where the clients reach the gateway.
    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// Serves until [`Serving::stop`] is called.
    pub fn serve(self) -> Serving {
        let Self {
            server,
            address,
            shutdown,
        } = self;
        let task = tokio::spawn(async move {
            server
                .serve()
                .await
                .map_err(|err| format!("the SMB gateway stopped: {err}"))
        });
        Serving {
            task: Some(task),
            shutdown,
            address,
        }
    }
}

/// An SMB gateway that is serving.
pub struct Serving {
    task: Option<JoinHandle<Result<(), String>>>,
    shutdown: ShutdownHandle,
    /// Where the clients reach the gateway.
    address: SocketAddr,
}

impl Serving {
    /// Where the clients reach the gateway.
    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// Asks the gateway to stop: the connections close once their current request is answered.
    pub fn stop(&self) {
        self.shutdown.shutdown();
    }

    /// Waits for the gateway to stop on its own, as when its listener fails.
    ///
    /// # Errors
    ///
    /// Returns why the gateway stopped when it did not stop because it was asked to.
    pub async fn wait(&mut self) -> Result<(), String> {
        match self.task.as_mut() {
            Some(task) => task
                .await
                .map_err(|err| format!("the SMB gateway's task was lost: {err}"))?,
            None => Ok(()),
        }
    }

    /// Waits for the gateway to finish stopping after [`stop`](Self::stop) was called.
    ///
    /// # Errors
    ///
    /// Returns why the gateway stopped when it did not stop because it was asked to.
    pub async fn finished(mut self) -> Result<(), String> {
        self.wait().await
    }
}
