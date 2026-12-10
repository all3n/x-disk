//! Spec-Driven Single Source of Truth (SSOT) types, error taxonomy, secret wrappers,
//! and JSON Schema / OpenAPI model definitions for `x-disk`.

pub mod api;
pub mod driver;
pub mod error;
pub mod proxy;
pub mod vfs;

pub use api::{
    AuthLoginRequest, AuthStatusResponse, BlockCacheStats, BuildInfo, CreateMountRequest,
    CredentialEvent, CredentialState, CredentialStatus, DriverSchemasResponse,
    ExchangeBaiduOAuthCodeRequest, ExchangeBaiduOAuthCodeResponse, ExchangeGoogleOAuthCodeRequest,
    ExchangeGoogleOAuthCodeResponse, HealthResponse, HostInfo, ListEntriesQuery,
    ListEntriesResponse, LocalMountState, LocalMountStatus, LocalMountVia, MetricsSnapshot,
    MountConfigSnapshot, MountInfo, ParseCredentialFileRequest, ParseCredentialFileResponse,
    ProcessInfo, PutSecretRequest, PutSecretResponse, ResourceUsage, SecretListResponse,
    SecretMountUpdate, SecretSummary, ServerStatus, StartLocalMountRequest, UnmountQuery,
};
pub use driver::{
    build_baidu_oauth_authorize_url, builtin_driver_schema_descriptors, export_driver_schemas_json,
    parse_google_oauth_json, BaiduDriverConfig, DatabaseKind, DriverConfig, DriverCredentialImport,
    DriverKind, DriverOAuthFlow, DriverSchemaDescriptor, DriverSetupGuide, GDriveDriverConfig,
    LocalDriverConfig, MemoryDriverConfig, ParsedGoogleOAuth, QuarkDriverConfig, S3DriverConfig,
    SecretString, SECRET_REF_PREFIX,
};
pub use error::{ApiError, VfsError, VfsResult};
pub use proxy::{ProxyListResponse, ProxyProfile, ProxyProtocol, ProxySummary, PutProxyRequest};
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
    fn a_configuration_and_a_proxy_say_whether_they_take_a_credential_from_a_secret() {
        let quark = |cookie: &str| {
            DriverConfig::Quark(QuarkDriverConfig {
                cookie: SecretString::from(cookie),
                root_fid: None,
                referer: None,
                user_agent: None,
                heartbeat_interval_secs: None,
            })
        };
        assert!(quark("secret://quark-cookie").uses_secret("quark-cookie"));
        // Another secret, and a value typed in, are not it.
        assert!(!quark("secret://quark-cookie").uses_secret("quark-cookie-2"));
        assert!(!quark("typed-in").uses_secret("typed-in"));

        let baidu = DriverConfig::Baidu(BaiduDriverConfig {
            app_key: "cid".to_string(),
            secret_key: SecretString::from("secret://baidu-app"),
            refresh_token: SecretString::from("typed-in"),
            root_path: None,
            user_agent: None,
            chunk_size_bytes: None,
            concurrency: None,
        });
        assert!(baidu.uses_secret("baidu-app"));
        assert!(!baidu.uses_secret("typed-in"));

        let proxy = |password: Option<&str>| ProxyProfile {
            id: "egress".to_string(),
            name: "Egress".to_string(),
            protocol: ProxyProtocol::Socks5,
            host: "127.0.0.1".to_string(),
            port: 1080,
            username: None,
            password: password.map(SecretString::from),
            no_proxy: None,
            description: None,
            updated_at_ms: 0,
        };
        assert!(proxy(Some("secret://egress-pw")).uses_secret("egress-pw"));
        assert!(!proxy(Some("typed-in")).uses_secret("typed-in"));
        assert!(!proxy(None).uses_secret("egress-pw"));
    }

    #[test]
    fn the_schema_document_does_not_depend_on_the_host_it_is_exported_on() {
        let doc = export_driver_schemas_json();
        assert_eq!(doc["platform"], "linux");
        let drivers = doc["drivers"].as_array().expect("drivers array");
        let local = drivers
            .iter()
            .find(|entry| entry["kind"] == "local")
            .expect("the local driver");
        assert_eq!(
            local["capabilities"]["case_insensitive"], false,
            "the contract says what Linux does, not what this machine does"
        );

        // What the server itself reports is another matter: it speaks for its own host.
        let listed = builtin_driver_schema_descriptors()
            .into_iter()
            .find(|descriptor| descriptor.kind == DriverKind::Local)
            .expect("the local driver as listed");
        assert_eq!(
            listed.capabilities.case_insensitive,
            cfg!(target_os = "windows") || cfg!(target_os = "macos")
        );
    }

    #[test]
    fn exported_driver_schemas_include_all_configs_and_password_formats() {
        let doc = export_driver_schemas_json();
        let drivers = doc["drivers"].as_array().expect("drivers array");
        assert_eq!(drivers.len(), 6);

        for kind in ["memory", "local", "s3", "g_drive", "baidu", "quark"] {
            let entry = drivers
                .iter()
                .find(|d| d["kind"] == kind)
                .unwrap_or_else(|| panic!("missing driver schema for {kind}"));
            let steps = entry["setup_guide"]["steps"]
                .as_array()
                .unwrap_or_else(|| panic!("missing setup_guide.steps for {kind}"));
            assert!(!steps.is_empty());
        }

        for kind in ["s3", "g_drive", "baidu", "quark"] {
            let entry = drivers.iter().find(|d| d["kind"] == kind).unwrap();
            let serialized = serde_json::to_string(entry).expect("serialize schema");
            assert!(
                serialized.contains("\"format\":\"password\""),
                "expected password format in {kind}"
            );
        }
    }

    #[test]
    fn create_mount_request_redacts_s3_secret_on_debug_and_serialize() {
        let req = CreateMountRequest {
            mount_path: "/r2".to_string(),
            driver_id: Some("r2-main".to_string()),
            proxy_id: None,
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

    #[test]
    fn baidu_and_quark_configs_redact_secrets_and_round_trip() {
        let baidu = DriverConfig::Baidu(BaiduDriverConfig {
            app_key: "app-key-1".to_string(),
            secret_key: SecretString::new("baidu-secret-raw"),
            refresh_token: SecretString::new("baidu-refresh-raw"),
            root_path: Some("/apps/x-disk".to_string()),
            user_agent: None,
            chunk_size_bytes: Some(4 * 1024 * 1024),
            concurrency: Some(4),
        });
        let b_json = serde_json::to_string(&baidu).unwrap();
        assert!(!b_json.contains("baidu-secret-raw"));
        assert!(!b_json.contains("baidu-refresh-raw"));
        let b_round: DriverConfig = serde_json::from_value(baidu.to_unredacted_json()).unwrap();
        match b_round {
            DriverConfig::Baidu(cfg) => {
                assert_eq!(cfg.secret_key.expose_secret(), "baidu-secret-raw");
                assert_eq!(cfg.refresh_token.expose_secret(), "baidu-refresh-raw");
            }
            _ => panic!("expected baidu"),
        }

        let quark = DriverConfig::Quark(QuarkDriverConfig {
            cookie: SecretString::new("quark-cookie-raw"),
            root_fid: Some("0".to_string()),
            referer: None,
            user_agent: None,
            heartbeat_interval_secs: Some(1800),
        });
        let q_json = serde_json::to_string(&quark).unwrap();
        assert!(!q_json.contains("quark-cookie-raw"));
        let q_round: DriverConfig = serde_json::from_value(quark.to_unredacted_json()).unwrap();
        match q_round {
            DriverConfig::Quark(cfg) => {
                assert_eq!(cfg.cookie.expose_secret(), "quark-cookie-raw");
            }
            _ => panic!("expected quark"),
        }
    }

    #[test]
    fn parse_google_oauth_json_supports_all_formats_and_rejects_service_account() {
        // 1. installed client JSON (no refresh_token -> generates auth_url)
        let installed = r#"{
            "installed": {
                "client_id": "123.apps.googleusercontent.com",
                "project_id": "demo-proj",
                "auth_uri": "https://accounts.google.com/o/oauth2/auth",
                "token_uri": "https://oauth2.googleapis.com/token",
                "client_secret": "GOCSPX-installed",
                "redirect_uris": ["http://localhost"]
            }
        }"#;
        let parsed = parse_google_oauth_json(installed).expect("installed json");
        assert_eq!(parsed.detected_format, "google_installed_client");
        assert_eq!(parsed.client_id, "123.apps.googleusercontent.com");
        assert_eq!(parsed.client_secret.expose_secret(), "GOCSPX-installed");
        assert!(parsed.refresh_token.is_none());
        assert_eq!(parsed.missing_fields, vec!["refresh_token".to_string()]);
        let auth_url = parsed.auth_url.as_deref().expect("auth_url generated");
        assert!(auth_url.contains("client_id=123"));
        assert!(auth_url.contains("access_type=offline"));
        assert!(auth_url.contains("prompt=consent"));

        // 2. web client JSON (without redirect_uris -> warns & falls back to http://localhost)
        let web = r#"{
            "web": {
                "client_id": "web-123.apps.googleusercontent.com",
                "client_secret": "GOCSPX-web"
            }
        }"#;
        let parsed_web = parse_google_oauth_json(web).expect("web json");
        assert_eq!(parsed_web.detected_format, "google_web_client");
        assert_eq!(parsed_web.redirect_uri.as_deref(), Some("http://localhost"));
        assert!(!parsed_web.warnings.is_empty());

        // 3. authorized_user ADC JSON (contains refresh_token -> no missing_fields or auth_url)
        let adc = r#"{
            "type": "authorized_user",
            "client_id": "adc-client",
            "client_secret": "adc-secret",
            "refresh_token": "1//adc-refresh-token",
            "quota_project_id": "quota-proj"
        }"#;
        let parsed_adc = parse_google_oauth_json(adc).expect("adc json");
        assert_eq!(parsed_adc.detected_format, "google_authorized_user");
        assert_eq!(
            parsed_adc.refresh_token.as_ref().map(|s| s.expose_secret()),
            Some("1//adc-refresh-token")
        );
        assert!(parsed_adc.missing_fields.is_empty());
        assert!(parsed_adc.auth_url.is_none());
        assert_eq!(parsed_adc.project_id.as_deref(), Some("quota-proj"));

        // 4. flat top-level JSON
        let flat = r#"{
            "client_id": "flat-id",
            "client_secret": "flat-secret",
            "refresh_token": "flat-refresh"
        }"#;
        let parsed_flat = parse_google_oauth_json(flat).expect("flat json");
        assert_eq!(parsed_flat.detected_format, "google_oauth_flat");
        assert_eq!(
            parsed_flat
                .form_fields()
                .get("refresh_token")
                .map(String::as_str),
            Some("flat-refresh")
        );

        // 5. service_account rejection
        let sa = r#"{
            "type": "service_account",
            "project_id": "sa-proj",
            "client_email": "bot@sa-proj.iam.gserviceaccount.com"
        }"#;
        let err = parse_google_oauth_json(sa).expect_err("service_account should be rejected");
        assert!(err.to_string().contains("Service Account"));
    }

    #[test]
    fn parse_and_exchange_dtos_redact_secrets_in_debug() {
        let req = ParseCredentialFileRequest {
            raw_json: SecretString::new("{\"client_secret\":\"secret-xyz\"}"),
        };
        assert!(!format!("{req:?}").contains("secret-xyz"));

        let parsed = parse_google_oauth_json(
            r#"{"client_id":"cid","client_secret":"sec-val","refresh_token":"rt-val"}"#,
        )
        .unwrap();
        let resp = ParseCredentialFileResponse::from(parsed);
        let dbg = format!("{resp:?}");
        assert!(!dbg.contains("sec-val"));
        assert!(!dbg.contains("rt-val"));

        let ex_resp = ExchangeGoogleOAuthCodeResponse {
            refresh_token: "rt-secret-val".to_string(),
            fields: [("refresh_token".to_string(), "rt-secret-val".to_string())]
                .into_iter()
                .collect(),
            token_type: Some("Bearer".to_string()),
            scope: None,
            expires_in: Some(3600),
        };
        assert!(!format!("{ex_resp:?}").contains("rt-secret-val"));
    }

    #[test]
    fn baidu_oauth_flow_schema_url_builder_and_dtos_work() {
        let doc = export_driver_schemas_json();
        let drivers = doc["drivers"].as_array().expect("drivers array");
        let baidu = drivers
            .iter()
            .find(|d| d["kind"] == "baidu")
            .expect("baidu driver descriptor");
        let oauth_flow = &baidu["oauth_flow"];
        assert_eq!(
            oauth_flow["exchange_endpoint"],
            "/api/v1/drivers/baidu/exchange-code"
        );
        assert_eq!(oauth_flow["client_id_field"], "app_key");
        assert_eq!(oauth_flow["client_secret_field"], "secret_key");
        assert_eq!(oauth_flow["target_field"], "refresh_token");
        assert_eq!(oauth_flow["default_redirect_uri"], "oob");

        let auth_url = build_baidu_oauth_authorize_url("ak+123", "http://127.0.0.1:8080/cb");
        assert!(auth_url.starts_with("https://openapi.baidu.com/oauth/2.0/authorize?"));
        assert!(auth_url.contains("client_id=ak%2B123"));
        assert!(auth_url.contains("redirect_uri=http%3A%2F%2F127%2E0%2E0%2E1%3A8080%2Fcb"));
        assert!(auth_url.contains("scope=basic,netdisk"));

        let req_alias: ExchangeBaiduOAuthCodeRequest = serde_json::from_value(serde_json::json!({
            "app_key": "baidu-ak",
            "secret_key": "baidu-sk-secret",
            "code": "baidu-auth-code"
        }))
        .expect("deserialize alias fields");
        assert_eq!(req_alias.client_id, "baidu-ak");
        assert_eq!(req_alias.client_secret.expose_secret(), "baidu-sk-secret");
        assert_eq!(req_alias.code.expose_secret(), "baidu-auth-code");
        let req_dbg = format!("{req_alias:?}");
        assert!(!req_dbg.contains("baidu-sk-secret"));
        assert!(!req_dbg.contains("baidu-auth-code"));

        let ex_resp = ExchangeBaiduOAuthCodeResponse {
            refresh_token: "baidu-rt-secret".to_string(),
            fields: [("refresh_token".to_string(), "baidu-rt-secret".to_string())]
                .into_iter()
                .collect(),
            token_type: Some("Bearer".to_string()),
            scope: Some("basic netdisk".to_string()),
            expires_in: Some(2_592_000),
        };
        assert!(!format!("{ex_resp:?}").contains("baidu-rt-secret"));
    }

    #[test]
    fn proxy_profile_redacts_password_validates_and_formats_endpoints() {
        let profile = ProxyProfile {
            id: "home-socks".to_string(),
            name: "Home SOCKS5".to_string(),
            protocol: ProxyProtocol::Socks5h,
            host: "127.0.0.1".to_string(),
            port: 1080,
            username: Some("alice".to_string()),
            password: Some(SecretString::new("super-proxy-pass")),
            no_proxy: Some("localhost,127.0.0.1".to_string()),
            description: Some("Local tunnel".to_string()),
            updated_at_ms: 1_700_000_000,
        };
        profile.validate().expect("valid socks5h profile");
        assert_eq!(profile.endpoint(), "socks5h://127.0.0.1:1080");
        assert!(!format!("{profile:?}").contains("super-proxy-pass"));

        let summary = profile.to_summary();
        assert!(summary.has_password);
        let json = serde_json::to_string(&summary).unwrap();
        assert!(!json.contains("super-proxy-pass"));

        let ipv6_profile = ProxyProfile {
            id: "v6".to_string(),
            name: "IPv6 HTTP".to_string(),
            protocol: ProxyProtocol::Http,
            host: "::1".to_string(),
            port: 8081,
            username: None,
            password: None,
            no_proxy: None,
            description: None,
            updated_at_ms: 0,
        };
        assert_eq!(ipv6_profile.endpoint(), "http://[::1]:8081");

        let bad_host = ProxyProfile {
            host: "http://127.0.0.1".to_string(),
            ..ipv6_profile.clone()
        };
        assert!(bad_host.validate().is_err());

        let bad_port = ProxyProfile {
            port: 0,
            ..ipv6_profile
        };
        assert!(bad_port.validate().is_err());
    }

    #[test]
    fn auth_login_request_redacts_token_in_debug_and_serialize() {
        let req = AuthLoginRequest {
            token: SecretString::new("super-secret-bearer-token"),
        };
        assert!(!format!("{req:?}").contains("super-secret-bearer-token"));
        let json = serde_json::to_string(&req).unwrap();
        assert!(!json.contains("super-secret-bearer-token"));
        assert!(json.contains("[REDACTED]"));
    }

    #[test]
    fn driver_config_sanitizes_inline_secrets_and_merges_preserved_secrets() {
        let existing = DriverConfig::GDrive(GDriveDriverConfig {
            client_id: "demo-client.apps.googleusercontent.com".to_string(),
            client_secret: SecretString::new("inline-client-secret"),
            refresh_token: SecretString::new("secret://gdrive-rt"),
            root_folder_id: Some("folder-123".to_string()),
        });

        let (sanitized, redacted) = existing.to_sanitized_json();
        assert_eq!(sanitized["kind"], "g_drive");
        assert_eq!(
            sanitized["client_id"],
            "demo-client.apps.googleusercontent.com"
        );
        assert_eq!(sanitized["root_folder_id"], "folder-123");
        assert_eq!(sanitized["client_secret"], "");
        assert_eq!(sanitized["refresh_token"], "secret://gdrive-rt");
        assert_eq!(redacted, vec!["client_secret".to_string()]);
        let raw_text = serde_json::to_string(&sanitized).unwrap();
        assert!(!raw_text.contains("inline-client-secret"));

        let incoming = DriverConfig::GDrive(GDriveDriverConfig {
            client_id: "demo-client.apps.googleusercontent.com".to_string(),
            client_secret: SecretString::new(""),
            refresh_token: SecretString::new("1//new-refresh-token"),
            root_folder_id: Some("folder-456".to_string()),
        });
        let merged = incoming.merge_empty_secrets_from(&existing);
        match merged {
            DriverConfig::GDrive(cfg) => {
                assert_eq!(cfg.client_secret.expose_secret(), "inline-client-secret");
                assert_eq!(cfg.refresh_token.expose_secret(), "1//new-refresh-token");
                assert_eq!(cfg.root_folder_id.as_deref(), Some("folder-456"));
            }
            _ => panic!("expected g_drive"),
        }
    }
}
