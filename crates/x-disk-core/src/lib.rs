//! Unified asynchronous Virtual File System (VFS) core for `x-disk`.

pub mod auth;
pub mod credential;
pub mod driver;
pub mod local_mount;
pub mod path;
pub mod router;
pub mod staging;
pub mod store;
pub mod vault;

#[cfg(any(test, feature = "conformance"))]
pub mod conformance;

pub use auth::{AuthMethod, AuthStatus, GatewayAuth, SESSION_COOKIE_NAME, SESSION_MAX_AGE_SECS};
pub use credential::StoredCredentials;
pub use driver::{BlockCacheObserver, ByteStream, CredentialSink, DriverFactory, StorageDriver};
pub use local_mount::LocalMountController;
pub use path::VfsPath;
pub use router::{CacheMode, VfsService, GATEWAY_CHUNK};
pub use staging::{Sealed, StagedView};
pub use store::{detect_database_kind, PersistedMount, SecretStore, SqlSecretStore};
pub use vault::{derive_master_key, CredentialVault};

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use async_trait::async_trait;
    use bytes::Bytes;
    use x_disk_spec::{
        DriverCapabilities, DriverKind, EntryKind, EntryMeta, ReadRange, ReadRoute, VfsError,
        VfsResult,
    };

    use super::*;

    struct CountingStubDriver {
        id: String,
        calls: Arc<AtomicUsize>,
        direct_url: Option<String>,
    }

    #[async_trait]
    impl StorageDriver for CountingStubDriver {
        fn driver_id(&self) -> &str {
            &self.id
        }

        fn driver_kind(&self) -> DriverKind {
            DriverKind::Memory
        }

        fn capabilities(&self) -> DriverCapabilities {
            DriverCapabilities {
                supports_direct_link: self.direct_url.is_some(),
                supports_write: false,
                supports_range_read: true,
                case_insensitive: false,
                supports_set_mtime: false,
            }
        }

        async fn stat(&self, path: &VfsPath) -> VfsResult<EntryMeta> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if path.is_root() {
                return Ok(EntryMeta {
                    path: "/".to_string(),
                    name: "/".to_string(),
                    kind: EntryKind::Directory,
                    size: 0,
                    etag: None,
                    mime_type: None,
                    modified_at_ms: None,
                });
            }
            if path.as_str() == "/video.mp4" {
                return Ok(EntryMeta {
                    path: "/video.mp4".to_string(),
                    name: "video.mp4".to_string(),
                    kind: EntryKind::File,
                    size: 4,
                    etag: None,
                    mime_type: Some("video/mp4".to_string()),
                    modified_at_ms: None,
                });
            }
            Err(VfsError::NotFound(path.to_string()))
        }

        async fn list(&self, _path: &VfsPath) -> VfsResult<Vec<EntryMeta>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(vec![])
        }

        async fn read_range(&self, _path: &VfsPath, _range: ReadRange) -> VfsResult<Bytes> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(Bytes::from_static(b"data"))
        }

        async fn direct_link(&self, _path: &VfsPath) -> VfsResult<Option<String>> {
            Ok(self.direct_url.clone())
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
    }

    #[test]
    fn path_normalization_and_traversal_rejection() {
        assert_eq!(VfsPath::parse("/").unwrap().as_str(), "/");
        assert_eq!(VfsPath::parse("//a///b/").unwrap().as_str(), "/a/b");
        assert_eq!(VfsPath::parse("/a/b").unwrap().file_name(), Some("b"));
        assert_eq!(
            VfsPath::parse("/a/b").unwrap().parent().unwrap().as_str(),
            "/a"
        );

        assert!(matches!(VfsPath::parse(""), Err(VfsError::InvalidPath(_))));
        assert!(matches!(
            VfsPath::parse("relative/path"),
            Err(VfsError::InvalidPath(_))
        ));
        assert!(matches!(
            VfsPath::parse("/a/../b"),
            Err(VfsError::InvalidPath(_))
        ));
        assert!(matches!(
            VfsPath::parse("/a/./b"),
            Err(VfsError::InvalidPath(_))
        ));
        assert!(matches!(
            VfsPath::parse("/a\\b"),
            Err(VfsError::InvalidPath(_))
        ));

        assert!(VfsPath::parse("/folder/.DS_Store")
            .unwrap()
            .is_os_metadata_noise());
        assert!(VfsPath::parse("/folder/._resource")
            .unwrap()
            .is_os_metadata_noise());
        assert!(!VfsPath::parse("/folder/real.txt")
            .unwrap()
            .is_os_metadata_noise());
    }

    #[tokio::test]
    async fn vfs_intercepts_os_noise_before_hitting_driver() {
        let calls = Arc::new(AtomicUsize::new(0));
        let driver = Arc::new(CountingStubDriver {
            id: "stub".to_string(),
            calls: Arc::clone(&calls),
            direct_url: Some("https://cdn.example.com/video.mp4".to_string()),
        });

        let vfs = VfsService::new();
        vfs.mount(VfsPath::parse("/cloud").unwrap(), driver)
            .expect("mount");

        let ds_store = VfsPath::parse("/cloud/.DS_Store").unwrap();
        let apple_double = VfsPath::parse("/cloud/._video.mp4").unwrap();
        assert!(matches!(
            vfs.stat(&ds_store).await,
            Err(VfsError::NotFound(_))
        ));
        assert!(matches!(
            vfs.stat(&apple_double).await,
            Err(VfsError::NotFound(_))
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        // Dual-path read routing
        let video = VfsPath::parse("/cloud/video.mp4").unwrap();
        assert!(matches!(
            vfs.resolve_read_route(&video, true).await.unwrap(),
            ReadRoute::DirectUrl { .. }
        ));
        assert_eq!(
            vfs.resolve_read_route(&video, false).await.unwrap(),
            ReadRoute::ProxyStream
        );
    }

    #[tokio::test]
    async fn longest_prefix_routing_and_virtual_root_listing() {
        let calls_a = Arc::new(AtomicUsize::new(0));
        let calls_b = Arc::new(AtomicUsize::new(0));
        let vfs = VfsService::new();

        vfs.mount(
            VfsPath::parse("/drive").unwrap(),
            Arc::new(CountingStubDriver {
                id: "parent".to_string(),
                calls: Arc::clone(&calls_a),
                direct_url: None,
            }),
        )
        .unwrap();
        vfs.mount(
            VfsPath::parse("/drive/sub").unwrap(),
            Arc::new(CountingStubDriver {
                id: "child".to_string(),
                calls: Arc::clone(&calls_b),
                direct_url: None,
            }),
        )
        .unwrap();

        let root_entries = vfs.list(&VfsPath::root()).await.unwrap();
        assert_eq!(root_entries.len(), 1);
        assert_eq!(root_entries[0].path, "/drive");

        let target = VfsPath::parse("/drive/sub/video.mp4").unwrap();
        let meta = vfs.stat(&target).await.unwrap();
        assert_eq!(meta.path, "/drive/sub/video.mp4");
        assert_eq!(calls_a.load(Ordering::SeqCst), 0);
        assert_eq!(calls_b.load(Ordering::SeqCst), 1);
    }
}
