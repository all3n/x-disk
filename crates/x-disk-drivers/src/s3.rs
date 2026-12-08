use std::sync::Arc;

use opendal::raw::HttpClient;
use opendal::services::S3;
use opendal::Operator;
use x_disk_core::StorageDriver;
use x_disk_spec::{
    DriverCapabilities, DriverKind, ProxyProfile, S3DriverConfig, VfsError, VfsResult,
};

#[cfg(test)]
mod conformance;

use crate::opendal_adapter::{map_opendal_err, OpenDalDriver};
use crate::proxy::build_http_client;

/// Builds a Cloudflare R2 / S3-compatible storage driver backed by Apache OpenDAL.
pub fn build_s3_driver(
    id: impl Into<String>,
    cfg: &S3DriverConfig,
) -> VfsResult<Arc<dyn StorageDriver>> {
    build_s3_driver_with_proxy(id, cfg, None)
}

/// Builds a Cloudflare R2 / S3-compatible storage driver with an optional outbound proxy.
pub fn build_s3_driver_with_proxy(
    id: impl Into<String>,
    cfg: &S3DriverConfig,
    proxy: Option<&ProxyProfile>,
) -> VfsResult<Arc<dyn StorageDriver>> {
    if cfg.endpoint.trim().is_empty() || cfg.bucket.trim().is_empty() {
        return Err(VfsError::InvalidPath(
            "S3 endpoint and bucket must not be empty".to_string(),
        ));
    }

    let mut builder = S3::default()
        .endpoint(&cfg.endpoint)
        .bucket(&cfg.bucket)
        .region(&cfg.region)
        .access_key_id(&cfg.access_key_id)
        .secret_access_key(cfg.secret_access_key.expose_secret());

    if let Some(prefix) = &cfg.prefix {
        let trimmed = prefix.trim();
        if !trimmed.is_empty() {
            builder = builder.root(trimmed);
        }
    }

    let op = Operator::new(builder).map_err(map_opendal_err)?.finish();
    if proxy.is_some() {
        let http = build_http_client(proxy)?;
        op.update_http_client(|_| HttpClient::with(http));
    }
    Ok(Arc::new(OpenDalDriver::new(
        id,
        DriverKind::S3,
        op,
        DriverCapabilities {
            supports_direct_link: cfg.enable_direct_link,
            supports_write: true,
            supports_range_read: true,
            case_insensitive: false,
            supports_set_mtime: false,
        },
    )))
}
