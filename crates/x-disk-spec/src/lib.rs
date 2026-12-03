//! Spec-Driven Single Source of Truth (SSOT) types, error taxonomy, secret wrappers,
//! and JSON Schema / OpenAPI model definitions for `x-disk`.

pub mod api;
pub mod driver;
pub mod error;
pub mod vfs;

pub use api::{
    DriverSchemasResponse, HealthResponse, ListEntriesQuery, ListEntriesResponse, MetricsSnapshot,
    MountInfo,
};
pub use driver::{
    builtin_driver_schema_descriptors, export_driver_schemas_json, DriverKind,
    DriverSchemaDescriptor, GDriveDriverConfig, LocalDriverConfig, MemoryDriverConfig,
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
}
