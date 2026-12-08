//! What becomes of the credentials a drive is given (`vfs-semantics.md`, section 15): where a
//! driver hands what its drive rotated, and how the process keeps it.

use std::sync::Arc;

use tokio::sync::Mutex;
use tracing::{debug, error};
use x_disk_spec::{DriverConfig, DriverKind, SecretString, VfsError, VfsResult, SECRET_REF_PREFIX};

use crate::driver::{CredentialSink, StorageDriver};
use crate::store::{PersistedMount, SecretStore};

/// The sink of a persisted mount: what its drive rotates is kept where the old credential came
/// from, which is the secret store or the mount's stored configuration.
pub struct StoredCredentials {
    store: Arc<dyn SecretStore>,
    mount_path: String,
    write_lock: Arc<Mutex<()>>,
    driver_id: Option<String>,
    driver_kind: Option<DriverKind>,
}

impl StoredCredentials {
    /// The sink of the mount stored at `mount_path`.
    pub fn new(store: Arc<dyn SecretStore>, mount_path: &str) -> Self {
        Self {
            store,
            mount_path: mount_path.to_owned(),
            write_lock: Arc::new(Mutex::new(())),
            driver_id: None,
            driver_kind: None,
        }
    }

    /// Makes `driver` hand what its drive rotates to a sink for the mount stored at
    /// `mount_path`, when there is a store to keep it in. Called before the driver is mounted.
    pub fn attach(
        driver: &dyn StorageDriver,
        mount_path: &str,
        store: Option<&Arc<dyn SecretStore>>,
    ) {
        let Some(store) = store else {
            return;
        };
        driver.set_credential_sink(Arc::new(Self {
            store: Arc::clone(store),
            mount_path: mount_path.to_owned(),
            write_lock: Arc::new(Mutex::new(())),
            driver_id: Some(driver.driver_id().to_owned()),
            driver_kind: Some(driver.driver_kind()),
        }));
    }

    /// Keeps `value` in place of the credential in `field` of the mount's stored configuration.
    pub async fn keep(&self, field: &str, value: &SecretString) -> VfsResult<()> {
        let _guard = self.write_lock.lock().await;
        let mount = self.stored().await?;
        if self
            .driver_id
            .as_deref()
            .is_some_and(|expected| mount.driver_id != expected)
            || self
                .driver_kind
                .is_some_and(|expected| mount.driver_kind != expected)
        {
            debug!(
                mount = %self.mount_path,
                "mount configuration changed before credential rotation landed; skipping persistence"
            );
            return Ok(());
        }
        let mut config: serde_json::Value = serde_json::from_slice(&mount.config_json)
            .map_err(|err| VfsError::Internal(format!("invalid mount config JSON: {err}")))?;
        let current = config
            .get(field)
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned();

        if let Some(key) = current.strip_prefix(SECRET_REF_PREFIX).map(str::trim) {
            if !key.is_empty() {
                // The credential lives in the secret store, under the same name and description.
                let description = self
                    .store
                    .list_secrets()
                    .await?
                    .into_iter()
                    .find(|secret| secret.key == key)
                    .and_then(|secret| secret.description);
                self.store
                    .put_secret(
                        key,
                        value.expose_secret().as_bytes(),
                        description.as_deref(),
                    )
                    .await?;
                return Ok(());
            }
        }

        config[field] = serde_json::Value::String(value.expose_secret().to_owned());
        // What is stored is still a configuration the gateway can read.
        serde_json::from_value::<DriverConfig>(config.clone())
            .map_err(|err| VfsError::Internal(format!("mount config is not one: {err}")))?;
        let bytes = serde_json::to_vec(&config)
            .map_err(|err| VfsError::Internal(format!("failed to encode mount config: {err}")))?;
        self.store
            .save_mount(
                &mount.mount_path,
                &mount.driver_id,
                mount.driver_kind,
                &bytes,
                mount.proxy_id.as_deref(),
            )
            .await
    }

    /// The mount as the store holds it.
    async fn stored(&self) -> VfsResult<PersistedMount> {
        self.store
            .list_mounts()
            .await?
            .into_iter()
            .find(|mount| mount.mount_path == self.mount_path)
            .ok_or_else(|| VfsError::NotFound(self.mount_path.clone()))
    }
}

impl CredentialSink for StoredCredentials {
    fn rotated(&self, field: &str, value: SecretString) {
        // Handed over from wherever the driver was renewed: the store is asked off that path.
        let this = Self {
            store: Arc::clone(&self.store),
            mount_path: self.mount_path.clone(),
            write_lock: Arc::clone(&self.write_lock),
            driver_id: self.driver_id.clone(),
            driver_kind: self.driver_kind,
        };
        let field = field.to_owned();
        tokio::spawn(async move {
            if let Err(err) = this.keep(&field, &value).await {
                error!(
                    mount = %this.mount_path,
                    field,
                    error = %err,
                    "the credential the drive rotated could not be kept; it is in memory until the process stops"
                );
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use bytes::Bytes;
    use x_disk_spec::{
        BaiduDriverConfig, CredentialState, CredentialStatus, DriverCapabilities, DriverKind,
        EntryKind, EntryMeta, ReadRange,
    };

    use super::*;
    use crate::{derive_master_key, SqlSecretStore, VfsPath, VfsService};

    /// The configuration of a Baidu mount as the control plane stores it: every credential
    /// in plain, a `secret://` reference included.
    fn config_json(refresh_token: &str) -> Vec<u8> {
        serde_json::to_vec(
            &DriverConfig::Baidu(BaiduDriverConfig {
                app_key: "cid".to_string(),
                secret_key: SecretString::new("csecret"),
                refresh_token: SecretString::new(refresh_token),
                root_path: None,
                user_agent: None,
                chunk_size_bytes: None,
                concurrency: None,
            })
            .to_unredacted_json(),
        )
        .unwrap()
    }

    async fn store() -> Arc<dyn SecretStore> {
        Arc::new(
            SqlSecretStore::connect("sqlite::memory:", derive_master_key("credentials"))
                .await
                .expect("a store"),
        )
    }

    async fn stored_config(store: &dyn SecretStore, mount_path: &str) -> DriverConfig {
        let mounts = store.list_mounts().await.unwrap();
        let mount = mounts
            .into_iter()
            .find(|mount| mount.mount_path == mount_path)
            .expect("the mount is stored");
        serde_json::from_slice(&mount.config_json).expect("a configuration")
    }

    /// Waits until the stored configuration of `mount_path` says `refresh_token` is `expected`.
    async fn stored_token_becomes(store: &dyn SecretStore, mount_path: &str, expected: &str) {
        for _ in 0..200 {
            let DriverConfig::Baidu(cfg) = stored_config(store, mount_path).await else {
                panic!("still a Baidu mount");
            };
            if cfg.refresh_token.expose_secret() == expected {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("the rotated refresh token was not kept");
    }

    #[tokio::test]
    async fn a_rotated_refresh_token_is_kept_in_the_secret_it_came_from() {
        let store = store().await;
        store
            .put_secret("baidu-rt", b"rt-0", Some("the refresh token"))
            .await
            .unwrap();
        store
            .save_mount(
                "/baidu",
                "baidu",
                DriverKind::Baidu,
                &config_json("secret://baidu-rt"),
                None,
            )
            .await
            .unwrap();
        let sink = StoredCredentials::new(Arc::clone(&store), "/baidu");

        sink.rotated("refresh_token", SecretString::new("rt-1"));

        for _ in 0..200 {
            if store.get_secret("baidu-rt").await.unwrap().as_deref() == Some(b"rt-1") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let kept = store.get_secret("baidu-rt").await.unwrap();
        assert_eq!(kept.as_deref(), Some(b"rt-1".as_slice()));
        // The secret is still described as it was, and the mount still names it.
        let described = store.list_secrets().await.unwrap();
        assert_eq!(
            described
                .iter()
                .map(|secret| (secret.key.as_str(), secret.description.as_deref()))
                .collect::<Vec<_>>(),
            [("baidu-rt", Some("the refresh token"))]
        );
        let DriverConfig::Baidu(kept) = stored_config(store.as_ref(), "/baidu").await else {
            panic!("still a Baidu mount");
        };
        assert_eq!(kept.refresh_token.expose_secret(), "secret://baidu-rt");
    }

    #[tokio::test]
    async fn a_rotated_refresh_token_given_inline_is_kept_in_the_mount_s_configuration() {
        let store = store().await;
        store
            .save_mount(
                "/baidu",
                "baidu",
                DriverKind::Baidu,
                &config_json("rt-0"),
                Some("egress"),
            )
            .await
            .unwrap();
        let sink = StoredCredentials::new(Arc::clone(&store), "/baidu");

        sink.keep("refresh_token", &SecretString::new("rt-9"))
            .await
            .unwrap();

        let DriverConfig::Baidu(kept) = stored_config(store.as_ref(), "/baidu").await else {
            panic!("still a Baidu mount");
        };
        assert_eq!(kept.refresh_token.expose_secret(), "rt-9");
        assert_eq!(kept.secret_key.expose_secret(), "csecret");
        // Everything else about the mount is as it was stored.
        let mounts = store.list_mounts().await.unwrap();
        assert_eq!(
            (
                mounts[0].driver_id.as_str(),
                mounts[0].driver_kind,
                mounts[0].proxy_id.as_deref()
            ),
            ("baidu", DriverKind::Baidu, Some("egress"))
        );
    }

    #[tokio::test]
    async fn nothing_can_be_kept_for_a_mount_that_is_not_stored() {
        let store = store().await;
        let sink = StoredCredentials::new(Arc::clone(&store), "/nowhere");
        assert!(matches!(
            sink.keep("refresh_token", &SecretString::new("rt-1")).await,
            Err(VfsError::NotFound(_))
        ));
    }

    /// A driver that notes what is asked of it about its credentials.
    struct Noted {
        starts: AtomicUsize,
        sink: std::sync::Mutex<Option<Arc<dyn CredentialSink>>>,
        /// What the driver says of its credentials; `None` where it keeps none.
        said: Option<CredentialStatus>,
    }

    impl Noted {
        fn saying(said: Option<CredentialStatus>) -> Self {
            Self {
                starts: AtomicUsize::new(0),
                sink: std::sync::Mutex::new(None),
                said,
            }
        }
    }

    #[async_trait]
    impl StorageDriver for Noted {
        fn driver_id(&self) -> &str {
            "noted"
        }

        fn driver_kind(&self) -> DriverKind {
            DriverKind::Baidu
        }

        fn capabilities(&self) -> DriverCapabilities {
            DriverCapabilities::default()
        }

        async fn stat(&self, path: &VfsPath) -> VfsResult<EntryMeta> {
            Ok(EntryMeta {
                path: path.as_str().to_string(),
                name: "/".to_string(),
                kind: EntryKind::Directory,
                size: 0,
                etag: None,
                mime_type: None,
                modified_at_ms: None,
            })
        }

        async fn list(&self, _path: &VfsPath) -> VfsResult<Vec<EntryMeta>> {
            Ok(vec![])
        }

        async fn read_range(&self, _path: &VfsPath, _range: ReadRange) -> VfsResult<Bytes> {
            Ok(Bytes::new())
        }

        async fn write(&self, path: &VfsPath, _data: Bytes) -> VfsResult<EntryMeta> {
            Err(VfsError::PermissionDenied(path.to_string()))
        }

        async fn mkdir(&self, path: &VfsPath) -> VfsResult<EntryMeta> {
            Err(VfsError::PermissionDenied(path.to_string()))
        }

        async fn delete(&self, path: &VfsPath) -> VfsResult<()> {
            Err(VfsError::PermissionDenied(path.to_string()))
        }

        fn start(&self) {
            self.starts.fetch_add(1, Ordering::SeqCst);
        }

        fn set_credential_sink(&self, sink: Arc<dyn CredentialSink>) {
            *self.sink.lock().unwrap() = Some(sink);
        }

        fn credentials(&self) -> Option<CredentialStatus> {
            self.said.clone()
        }
    }

    #[test]
    fn a_driver_begins_what_it_does_in_the_background_when_it_is_mounted() {
        let first = Arc::new(Noted::saying(None));
        let second = Arc::new(Noted::saying(None));
        let vfs = VfsService::new();
        let at = VfsPath::parse("/drive").unwrap();

        // Built is not started.
        assert_eq!(first.starts.load(Ordering::SeqCst), 0);

        vfs.mount(at.clone(), Arc::clone(&first) as Arc<dyn StorageDriver>)
            .unwrap();
        assert_eq!(first.starts.load(Ordering::SeqCst), 1);

        // Mounted again with another driver: that one begins, the first is not begun twice.
        vfs.remount_with_proxy(
            at.clone(),
            Arc::clone(&second) as Arc<dyn StorageDriver>,
            None,
        )
        .unwrap();
        assert_eq!(
            (
                first.starts.load(Ordering::SeqCst),
                second.starts.load(Ordering::SeqCst)
            ),
            (1, 1)
        );

        // A mount that is refused begins nothing.
        let third = Arc::new(Noted::saying(None));
        assert!(vfs
            .mount_with_proxy(at, Arc::clone(&third) as Arc<dyn StorageDriver>, None)
            .is_err());
        assert_eq!(third.starts.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_stored_mount_s_driver_is_given_a_sink_of_its_own() {
        let store = store().await;
        store
            .save_mount(
                "/baidu",
                "noted",
                DriverKind::Baidu,
                &config_json("rt-0"),
                None,
            )
            .await
            .unwrap();
        let noted = Arc::new(Noted::saying(None));

        // With a store, what the drive hands the driver ends up kept for that mount.
        StoredCredentials::attach(noted.as_ref(), "/baidu", Some(&store));
        noted
            .sink
            .lock()
            .unwrap()
            .as_ref()
            .expect("a sink")
            .rotated("refresh_token", SecretString::new("rt-1"));
        stored_token_becomes(store.as_ref(), "/baidu", "rt-1").await;

        // Without a store there is nowhere to keep anything: the driver is left as it was.
        let before = noted.sink.lock().unwrap().as_ref().map(Arc::as_ptr);
        StoredCredentials::attach(noted.as_ref(), "/nowhere", None);
        assert_eq!(noted.sink.lock().unwrap().as_ref().map(Arc::as_ptr), before);
    }

    #[test]
    fn the_vfs_tells_of_each_mount_s_credentials_what_its_driver_says() {
        let vfs = VfsService::new();
        let refused = CredentialStatus {
            state: CredentialState::Expired,
            reason: Some("the drive would not renew the access token".to_string()),
            expires_at_ms: None,
        };
        vfs.mount(
            VfsPath::parse("/baidu").unwrap(),
            Arc::new(Noted::saying(Some(refused.clone()))) as Arc<dyn StorageDriver>,
        )
        .unwrap();
        vfs.mount(
            VfsPath::parse("/local").unwrap(),
            Arc::new(Noted::saying(None)) as Arc<dyn StorageDriver>,
        )
        .unwrap();

        let told: Vec<_> = vfs
            .mounts()
            .into_iter()
            .map(|mount| (mount.mount_path, mount.credential))
            .collect();
        assert_eq!(
            told,
            [
                ("/baidu".to_string(), Some(refused)),
                ("/local".to_string(), None)
            ]
        );
    }
}
