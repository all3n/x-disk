use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use bytes::Bytes;
use tokio::sync::RwLock;
use x_disk_core::{StorageDriver, VfsPath};
use x_disk_spec::{
    DriverCapabilities, DriverKind, EntryKind, EntryMeta, ReadRange, VfsError, VfsResult,
};

#[derive(Debug, Clone)]
enum MemNode {
    Dir { modified_at_ms: i64 },
    File { data: Bytes, modified_at_ms: i64 },
}

/// Ephemeral in-memory storage driver used for quickstarts, demos, and conformance baselines.
pub struct MemoryDriver {
    id: String,
    readonly: bool,
    nodes: RwLock<BTreeMap<String, MemNode>>,
}

impl MemoryDriver {
    /// Creates a new `MemoryDriver` initialized with an empty root directory `/`.
    pub fn new(id: impl Into<String>, readonly: bool) -> Self {
        let mut nodes = BTreeMap::new();
        nodes.insert(
            "/".to_string(),
            MemNode::Dir {
                modified_at_ms: now_ms(),
            },
        );
        Self {
            id: id.into(),
            readonly,
            nodes: RwLock::new(nodes),
        }
    }
}

#[async_trait]
impl StorageDriver for MemoryDriver {
    fn driver_id(&self) -> &str {
        &self.id
    }

    fn driver_kind(&self) -> DriverKind {
        DriverKind::Memory
    }

    fn capabilities(&self) -> DriverCapabilities {
        DriverCapabilities {
            supports_direct_link: false,
            supports_write: !self.readonly,
            supports_range_read: true,
            case_insensitive: false,
            supports_set_mtime: false,
        }
    }

    async fn stat(&self, path: &VfsPath) -> VfsResult<EntryMeta> {
        let guard = self.nodes.read().await;
        let node = guard
            .get(path.as_str())
            .ok_or_else(|| VfsError::NotFound(path.to_string()))?;
        Ok(node_to_meta(path, node))
    }

    async fn list(&self, path: &VfsPath) -> VfsResult<Vec<EntryMeta>> {
        let guard = self.nodes.read().await;
        match guard.get(path.as_str()) {
            None => return Err(VfsError::NotFound(path.to_string())),
            Some(MemNode::File { .. }) => return Err(VfsError::NotADirectory(path.to_string())),
            Some(MemNode::Dir { .. }) => {}
        }

        let mut entries = Vec::new();
        for (node_path_str, node) in guard.iter() {
            if node_path_str == path.as_str() {
                continue;
            }
            let node_path = VfsPath::parse(node_path_str)?;
            if node_path.parent().as_ref() == Some(path) {
                entries.push(node_to_meta(&node_path, node));
            }
        }
        Ok(entries)
    }

    async fn read_range(&self, path: &VfsPath, range: ReadRange) -> VfsResult<Bytes> {
        let guard = self.nodes.read().await;
        let data = match guard.get(path.as_str()) {
            None => return Err(VfsError::NotFound(path.to_string())),
            Some(MemNode::Dir { .. }) => return Err(VfsError::IsADirectory(path.to_string())),
            Some(MemNode::File { data, .. }) => data,
        };

        let total = data.len() as u64;
        if range.offset > total || (total > 0 && range.offset == total && range.length.is_some()) {
            return Err(VfsError::InvalidRange {
                offset: range.offset,
                size: total,
            });
        }
        let start = range.offset as usize;
        let end = match range.length {
            Some(len) => start.saturating_add(len as usize).min(data.len()),
            None => data.len(),
        };
        Ok(data.slice(start..end))
    }

    async fn write(&self, path: &VfsPath, data: Bytes) -> VfsResult<EntryMeta> {
        if self.readonly {
            return Err(VfsError::PermissionDenied(path.to_string()));
        }
        if path.is_root() {
            return Err(VfsError::IsADirectory(path.to_string()));
        }

        let mut guard = self.nodes.write().await;
        let parent = path
            .parent()
            .ok_or_else(|| VfsError::InvalidPath(path.to_string()))?;
        match guard.get(parent.as_str()) {
            None => return Err(VfsError::NotFound(parent.to_string())),
            Some(MemNode::File { .. }) => return Err(VfsError::NotADirectory(parent.to_string())),
            Some(MemNode::Dir { .. }) => {}
        }
        if matches!(guard.get(path.as_str()), Some(MemNode::Dir { .. })) {
            return Err(VfsError::IsADirectory(path.to_string()));
        }

        let node = MemNode::File {
            data,
            modified_at_ms: now_ms(),
        };
        let meta = node_to_meta(path, &node);
        guard.insert(path.as_str().to_string(), node);
        Ok(meta)
    }

    async fn mkdir(&self, path: &VfsPath) -> VfsResult<EntryMeta> {
        if self.readonly {
            return Err(VfsError::PermissionDenied(path.to_string()));
        }
        if path.is_root() {
            return Err(VfsError::AlreadyExists(path.to_string()));
        }

        let mut guard = self.nodes.write().await;
        if guard.contains_key(path.as_str()) {
            return Err(VfsError::AlreadyExists(path.to_string()));
        }
        let parent = path
            .parent()
            .ok_or_else(|| VfsError::InvalidPath(path.to_string()))?;
        match guard.get(parent.as_str()) {
            None => return Err(VfsError::NotFound(parent.to_string())),
            Some(MemNode::File { .. }) => return Err(VfsError::NotADirectory(parent.to_string())),
            Some(MemNode::Dir { .. }) => {}
        }

        let node = MemNode::Dir {
            modified_at_ms: now_ms(),
        };
        let meta = node_to_meta(path, &node);
        guard.insert(path.as_str().to_string(), node);
        Ok(meta)
    }

    async fn delete(&self, path: &VfsPath) -> VfsResult<()> {
        if self.readonly {
            return Err(VfsError::PermissionDenied(path.to_string()));
        }
        if path.is_root() {
            return Err(VfsError::PermissionDenied(path.to_string()));
        }

        let mut guard = self.nodes.write().await;
        if !guard.contains_key(path.as_str()) {
            return Err(VfsError::NotFound(path.to_string()));
        }

        let child_prefix = format!("{}/", path.as_str());
        let to_remove: Vec<String> = guard
            .keys()
            .filter(|k| *k == path.as_str() || k.starts_with(&child_prefix))
            .cloned()
            .collect();
        for key in to_remove {
            guard.remove(&key);
        }
        Ok(())
    }

    async fn copy(&self, from: &VfsPath, to: &VfsPath) -> VfsResult<EntryMeta> {
        let mut guard = self.writable_guard(to).await?;
        let data = match guard.get(from.as_str()) {
            None => return Err(VfsError::NotFound(from.to_string())),
            // Directories are walked and copied file by file by the VFS.
            Some(MemNode::Dir { .. }) => {
                return Err(VfsError::Unsupported("copying a directory".to_string()));
            }
            Some(MemNode::File { data, .. }) => data.clone(),
        };
        let node = MemNode::File {
            data,
            modified_at_ms: now_ms(),
        };
        let meta = node_to_meta(to, &node);
        guard.insert(to.as_str().to_string(), node);
        Ok(meta)
    }

    async fn rename(&self, from: &VfsPath, to: &VfsPath) -> VfsResult<EntryMeta> {
        if from == to {
            return self.stat(from).await;
        }
        if from.is_root() {
            return Err(VfsError::PermissionDenied(from.to_string()));
        }
        let mut guard = self.writable_guard(to).await?;
        let moved = guard
            .get(from.as_str())
            .cloned()
            .ok_or_else(|| VfsError::NotFound(from.to_string()))?;
        if let MemNode::Dir { .. } = moved {
            if matches!(guard.get(to.as_str()), Some(MemNode::File { .. })) {
                return Err(VfsError::NotADirectory(to.to_string()));
            }
            // Moving a directory into its own subtree would delete it with the source.
            let prefix = format!("{}/", from.as_str());
            if to.as_str().starts_with(&prefix) {
                return Err(VfsError::InvalidPath(format!("{to} is inside {from}")));
            }
        }

        let prefix = format!("{}/", from.as_str());
        let subtree: Vec<(String, MemNode)> = guard
            .iter()
            .filter(|(key, _)| key.as_str() == from.as_str() || key.starts_with(&prefix))
            .map(|(key, node)| (key.clone(), node.clone()))
            .collect();
        for (key, _) in &subtree {
            guard.remove(key);
        }
        for (key, node) in subtree {
            let rest = key.strip_prefix(from.as_str()).unwrap_or_default();
            guard.insert(format!("{}{}", to.as_str(), rest), node);
        }
        Ok(node_to_meta(to, &moved))
    }
}

impl MemoryDriver {
    /// The tree locked for writing, once `path` may hold a new file.
    async fn writable_guard(
        &self,
        path: &VfsPath,
    ) -> VfsResult<tokio::sync::RwLockWriteGuard<'_, BTreeMap<String, MemNode>>> {
        if self.readonly {
            return Err(VfsError::PermissionDenied(path.to_string()));
        }
        if path.is_root() {
            return Err(VfsError::IsADirectory(path.to_string()));
        }
        let guard = self.nodes.write().await;
        let parent = path
            .parent()
            .ok_or_else(|| VfsError::InvalidPath(path.to_string()))?;
        match guard.get(parent.as_str()) {
            None => return Err(VfsError::NotFound(parent.to_string())),
            Some(MemNode::File { .. }) => {
                return Err(VfsError::NotADirectory(parent.to_string()));
            }
            Some(MemNode::Dir { .. }) => {}
        }
        if matches!(guard.get(path.as_str()), Some(MemNode::Dir { .. })) {
            return Err(VfsError::IsADirectory(path.to_string()));
        }
        Ok(guard)
    }
}

fn node_to_meta(path: &VfsPath, node: &MemNode) -> EntryMeta {
    let name = path.file_name().unwrap_or("/").to_string();
    match node {
        MemNode::Dir { modified_at_ms } => EntryMeta {
            path: path.as_str().to_string(),
            name,
            kind: EntryKind::Directory,
            size: 0,
            etag: None,
            mime_type: None,
            modified_at_ms: Some(*modified_at_ms),
        },
        MemNode::File {
            data,
            modified_at_ms,
        } => EntryMeta {
            path: path.as_str().to_string(),
            name,
            kind: EntryKind::File,
            size: data.len() as u64,
            etag: Some(format!("{:x}-{}", data.len(), modified_at_ms)),
            mime_type: None,
            modified_at_ms: Some(*modified_at_ms),
        },
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
