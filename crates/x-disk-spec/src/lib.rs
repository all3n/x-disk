//! Spec-Driven Single Source of Truth (SSOT) types, error taxonomy, secret wrappers,
//! and JSON Schema / OpenAPI model definitions for `x-disk`.

pub mod api;
pub mod driver;
pub mod error;
pub mod vfs;

pub use api::{
    CreateMountRequest, DriverSchemasResponse, HealthResponse, ListEntriesQuery,
    ListEntriesResponse, MetricsSnapshot, MountInfo, PutSecretRequest, SecretListResponse,
    SecretSummary, UnmountQuery,
};
pub use driver::{
    builtin_driver_schema_descriptors, export_driver_schemas_json, DatabaseKind, DriverConfig,
    DriverKind, DriverSchemaDescriptor, GDriveDriverConfig, LocalDriverConfig, MemoryDriverConfig,
    S3DriverConfig, SecretString,
};
pub use error::{ApiError, VfsError, VfsResult};
pub use vfs::{DriverCapabilities, EntryKind, EntryMeta, ReadRange, ReadRoute};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_string_redacts_in_debug_and_serialize() {
        let secret = SecretString::new("super-secret-token");
        assert_eq!(format!("{secret:?}"), "[REDACTED]");
        let json = serde_json::to_string(&secret).expect("serialize secret");
        assert_eq!(json, "\"[REDACTED]\"");
        assert_eq!(secret.expose_secret(), "super-secret-token");
    }

    #[test]
    fn exported_driver_schemas_include_all_configs_and_password_formats() {
        let doc = export_driver_schemas_json();
        let drivers = doc["drivers"].as_array().expect("drivers array");
        assert_eq!(drivers.len(), 4);

        let s3 = drivers
            .iter()
            .find(|d| d["kind"] == "s3")
            .expect("s3 driver schema");
        let s3_serialized = serde_json::to_string(s3).expect("serialize s3 schema");
        assert!(s3_serialized.contains("\"format\":\"password\""));

        let gdrive = drivers
            .iter()
            .find(|d| d["kind"] == "g_drive")
            .expect("gdrive driver schema");
        let gdrive_serialized = serde_json::to_string(gdrive).expect("serialize gdrive schema");
        assert!(gdrive_serialized.contains("\"format\":\"password\""));
    }

    #[test]
    fn create_mount_request_redacts_s3_secret_on_debug_and_serialize() {
        let req = CreateMountRequest {
            mount_path: "/r2".to_string(),
            driver_id: Some("r2-main".to_string()),
            config: DriverConfig::S3(S3DriverConfig {
                endpoint: "https://example.r2.cloudflarestorage.com".to_string(),
                bucket: "media".to_string(),
                region: "auto".to_string(),
                access_key_id: "ak-public".to_string(),
                secret_access_key: SecretString::new("top-secret-s3-key"),
                prefix: None,
                enable_direct_link: true,
            }),
        };

        let dbg = format!("{req:?}");
        assert!(!dbg.contains("top-secret-s3-key"));
        assert!(dbg.contains("[REDACTED]"));

        let json = serde_json::to_string(&req).expect("serialize request");
        assert!(!json.contains("top-secret-s3-key"));
        assert!(json.contains("[REDACTED]"));
        assert_eq!(req.config.kind(), DriverKind::S3);

        // Explicit unredacted JSON round-trips back to DriverConfig while keeping normal serde redacted.
        let unredacted = req.config.to_unredacted_json();
        let round_trip: DriverConfig =
            serde_json::from_value(unredacted).expect("deserialize unredacted config");
        match round_trip {
            DriverConfig::S3(s3) => {
                assert_eq!(s3.secret_access_key.expose_secret(), "top-secret-s3-key")
            }
            _ => panic!("expected s3 config"),
        }
    }

    #[test]
    fn put_secret_request_redacts_value() {
        let req = PutSecretRequest {
            value: SecretString::new("my-api-secret"),
            description: Some("test".to_string()),
        };
        let dbg = format!("{req:?}");
        assert!(!dbg.contains("my-api-secret"));
        let json = serde_json::to_string(&req).expect("serialize PutSecretRequest");
        assert!(!json.contains("my-api-secret"));
        assert!(json.contains("[REDACTED]"));
    }
}
