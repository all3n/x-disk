use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use axum::Router;
use clap::{Args, Parser, Subcommand};
use reqwest::{Client, Method, RequestBuilder, StatusCode};
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;
use x_disk_api::{api_router, export_openapi_yaml, resolve_config_secrets, ApiState};
use x_disk_core::{
    derive_master_key, DriverFactory, SecretStore, SqlSecretStore, VfsPath, VfsService,
};
use x_disk_drivers::{
    builtin_driver_schema_descriptors, create_local_driver, create_memory_driver,
    BuiltinDriverFactory,
};
use x_disk_proto_webdav::{webdav_router, WebDavConfig};
use x_disk_spec::{
    export_driver_schemas_json, ApiError, DriverConfig, GDriveDriverConfig, HealthResponse,
    LocalDriverConfig, MemoryDriverConfig, MountInfo, S3DriverConfig, SecretListResponse,
    SecretString, SecretSummary,
};

#[derive(Parser)]
#[command(
    name = "x-disk",
    version,
    about = "Cross-platform multi-cloud unified storage gateway (server & HTTP client CLI)"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Start the x-disk server (control-plane API, WebDAV gateway, and encrypted DB store).
    Serve(ServeArgs),
    /// Check health and database backend of a running x-disk server.
    Health(ClientOpts),
    /// Manage server-encrypted secrets (SQLite / PostgreSQL / MySQL) over HTTP.
    Secret {
        #[command(flatten)]
        client: ClientOpts,
        #[command(subcommand)]
        action: SecretAction,
    },
    /// Manage active and persisted VFS mounts on a running x-disk server over HTTP.
    Mounts {
        #[command(flatten)]
        client: ClientOpts,
        #[command(subcommand)]
        action: MountsAction,
    },
    /// Manage and inspect Spec-Driven SSOT contracts.
    Spec {
        #[command(subcommand)]
        action: SpecAction,
    },
    /// Inspect built-in storage drivers and capabilities.
    Driver {
        #[command(subcommand)]
        action: DriverAction,
    },
    /// Mount virtual namespace locally via FUSE (Phase 2).
    Mount(MountArgs),
}

#[derive(Args)]
struct ServeArgs {
    /// Socket address to bind the HTTP server.
    #[arg(long, default_value = "127.0.0.1:8080")]
    bind: String,

    /// Database connection URL (sqlite:, postgres://, or mysql://). Defaults to local SQLite.
    #[arg(
        long,
        env = "X_DISK_DATABASE_URL",
        default_value = "sqlite://x-disk.db?mode=rwc"
    )]
    database_url: String,

    /// Disable database persistence and secret management (ephemeral keyless mode).
    #[arg(long, default_value_t = false)]
    no_db: bool,

    /// Master passphrase used to derive the AEAD encryption key for secrets and persisted mounts.
    #[arg(long, env = "X_DISK_MASTER_KEY")]
    master_key: Option<String>,

    /// Optional Bearer API token required for control-plane secret and mount mutations.
    #[arg(long, env = "X_DISK_API_TOKEN")]
    api_token: Option<String>,

    /// Mount local directories using VFS_PATH=LOCAL_DIR (repeatable).
    /// Defaults to an in-memory demo drive at /demo when no mounts are configured or persisted.
    #[arg(long = "mount", value_name = "VFS_PATH=LOCAL_DIR")]
    mounts: Vec<String>,

    /// Enable HTTP 302 direct links for WebDAV GET/HEAD when supported by the driver.
    #[arg(long, default_value_t = false)]
    enable_direct_link: bool,
}

#[derive(Args, Clone)]
struct ClientOpts {
    /// Base URL of the running x-disk server.
    #[arg(long, env = "X_DISK_SERVER", default_value = "http://127.0.0.1:8080")]
    server: String,

    /// Bearer token if the server enforces API authentication.
    #[arg(long, env = "X_DISK_API_TOKEN")]
    token: Option<String>,
}

#[derive(Subcommand)]
enum SecretAction {
    /// List stored secret keys (values are never returned by the server).
    List,
    /// Encrypt and store (or update) a named secret on the server.
    Set {
        key: String,
        #[arg(long)]
        value: String,
        #[arg(long)]
        description: Option<String>,
    },
    /// Delete a stored secret from the server.
    Delete { key: String },
}

#[derive(Subcommand)]
enum MountsAction {
    /// List active mounts on the server.
    List,
    /// Unmount and remove a persisted mount path from the server.
    Rm { path: String },
    /// Mount an in-memory driver on the server.
    AddMemory {
        #[arg(long)]
        path: String,
        #[arg(long)]
        driver_id: Option<String>,
        #[arg(long, default_value_t = false)]
        readonly: bool,
    },
    /// Mount a local directory on the server.
    AddLocal {
        #[arg(long)]
        path: String,
        #[arg(long)]
        root_dir: String,
        #[arg(long)]
        driver_id: Option<String>,
        #[arg(long, default_value_t = false)]
        readonly: bool,
    },
    /// Mount an S3 / Cloudflare R2 backend on the server (supports secret://<key>).
    AddS3 {
        #[arg(long)]
        path: String,
        #[arg(long)]
        endpoint: String,
        #[arg(long)]
        bucket: String,
        #[arg(long, default_value = "auto")]
        region: String,
        #[arg(long)]
        access_key_id: String,
        #[arg(long)]
        secret_access_key: String,
        #[arg(long)]
        prefix: Option<String>,
        #[arg(long, default_value_t = false)]
        enable_direct_link: bool,
        #[arg(long)]
        driver_id: Option<String>,
    },
    /// Mount a Google Drive backend on the server (supports secret://<key>).
    AddGdrive {
        #[arg(long)]
        path: String,
        #[arg(long)]
        client_id: String,
        #[arg(long)]
        client_secret: String,
        #[arg(long)]
        refresh_token: String,
        #[arg(long)]
        root_folder_id: Option<String>,
        #[arg(long)]
        driver_id: Option<String>,
    },
}

#[derive(Subcommand)]
enum SpecAction {
    /// Export OpenAPI 3.1 YAML and driver JSON Schemas from Rust SSOT types.
    Export {
        #[arg(long, default_value = "specs")]
        out_dir: PathBuf,
    },
}

#[derive(Subcommand)]
enum DriverAction {
    /// List registered storage driver types and capabilities.
    List,
}

#[derive(Args)]
struct MountArgs {
    /// Target local mount point (e.g. /mnt/x-disk or X:).
    target: String,
}

#[tokio::main]
async fn main() -> ExitCode {
    init_tracing();
    let cli = Cli::parse();

    let res = match cli.command {
        Commands::Serve(args) => run_serve(args).await,
        Commands::Health(client) => run_client_health(&client).await,
        Commands::Secret { client, action } => run_client_secret(&client, action).await,
        Commands::Mounts { client, action } => run_client_mounts(&client, action).await,
        Commands::Spec { action } => match action {
            SpecAction::Export { out_dir } => run_spec_export(&out_dir),
        },
        Commands::Driver { action } => match action {
            DriverAction::List => run_driver_list(),
        },
        Commands::Mount(args) => run_mount(&args.target),
    };

    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            error!("{err}");
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .try_init();
}

async fn run_serve(args: ServeArgs) -> Result<(), String> {
    let vfs = Arc::new(VfsService::new());
    let factory = BuiltinDriverFactory;

    let secret_store: Option<Arc<dyn SecretStore>> = if args.no_db {
        warn!("running with --no-db; server secret store and mount persistence are disabled");
        None
    } else {
        let passphrase = args.master_key.as_deref().unwrap_or("").trim();
        if passphrase.is_empty() {
            return Err(
                "X_DISK_MASTER_KEY (or --master-key) must be set unless --no-db is passed"
                    .to_string(),
            );
        }
        let store = SqlSecretStore::connect(&args.database_url, derive_master_key(passphrase))
            .await
            .map_err(|e| e.to_string())?;
        info!(db_kind = ?store.database_kind(), "connected encrypted server database");
        let store_arc: Arc<dyn SecretStore> = Arc::new(store);

        let persisted = store_arc.list_mounts().await.map_err(|e| e.to_string())?;
        for pm in persisted {
            let raw_cfg: DriverConfig = serde_json::from_slice(&pm.config_json).map_err(|e| {
                format!("failed to decode persisted mount '{}': {e}", pm.mount_path)
            })?;
            let resolved_cfg = resolve_config_secrets(&raw_cfg, Some(store_arc.as_ref()))
                .await
                .map_err(|e| {
                    format!(
                        "failed to resolve secrets for persisted mount '{}': {e}",
                        pm.mount_path
                    )
                })?;
            let mount_path = VfsPath::parse(&pm.mount_path).map_err(|e| e.to_string())?;
            let driver = factory
                .build(&pm.driver_id, &resolved_cfg)
                .map_err(|e| e.to_string())?;
            vfs.mount(mount_path.clone(), driver)
                .map_err(|e| e.to_string())?;
            info!(mount = %mount_path, driver_id = %pm.driver_id, "restored persisted mount");
        }

        Some(store_arc)
    };

    for (idx, spec) in args.mounts.iter().enumerate() {
        let (raw_vfs, raw_local) = spec
            .split_once('=')
            .ok_or_else(|| format!("invalid --mount '{spec}', expected VFS_PATH=LOCAL_DIR"))?;
        let mount_path = VfsPath::parse(raw_vfs).map_err(|e| e.to_string())?;
        let driver = create_local_driver(format!("local-{idx}"), raw_local, false)
            .map_err(|e| e.to_string())?;
        vfs.mount(mount_path.clone(), driver)
            .map_err(|e| e.to_string())?;
        info!(mount = %mount_path, local_dir = raw_local, "mounted local directory");
    }

    if args.mounts.is_empty() && vfs.mounts().is_empty() {
        let mount_path = VfsPath::parse("/demo").map_err(|e| e.to_string())?;
        let driver = create_memory_driver("demo-memory", false);
        vfs.mount(mount_path, driver).map_err(|e| e.to_string())?;
        info!("mounted default in-memory driver at /demo");
    }

    let api_token = args
        .api_token
        .filter(|t| !t.trim().is_empty())
        .map(SecretString::new);

    let api_state = ApiState {
        vfs: Arc::clone(&vfs),
        driver_schemas: builtin_driver_schema_descriptors(),
        driver_factory: Some(Arc::new(factory)),
        secret_store,
        api_token,
    };
    let webdav_cfg = WebDavConfig {
        mount_prefix: "/dav".to_string(),
        allow_direct_link: args.enable_direct_link,
    };

    let app = Router::new()
        .merge(api_router(api_state))
        .nest_service("/dav", webdav_router(vfs, webdav_cfg));

    let listener = tokio::net::TcpListener::bind(&args.bind)
        .await
        .map_err(|e| format!("failed to bind {}: {e}", args.bind))?;
    info!(
        bind = %args.bind,
        webdav = format!("http://{}/dav", args.bind),
        openapi = format!("http://{}/api/v1/openapi.json", args.bind),
        "x-disk gateway listening"
    );

    axum::serve(listener, app)
        .await
        .map_err(|e| format!("server exited with error: {e}"))
}

fn build_request(
    http: &Client,
    client: &ClientOpts,
    method: Method,
    path_and_query: &str,
) -> RequestBuilder {
    let base = client.server.trim_end_matches('/');
    let url = format!("{base}{path_and_query}");
    let req = http.request(method, url);
    if let Some(tok) = client.token.as_deref().filter(|t| !t.trim().is_empty()) {
        req.bearer_auth(tok)
    } else {
        req
    }
}

async fn send_json<T: serde::de::DeserializeOwned>(
    req: RequestBuilder,
    expected: &[StatusCode],
) -> Result<T, String> {
    let resp = req
        .send()
        .await
        .map_err(|e| format!("failed to connect to x-disk server: {e}"))?;
    let status = resp.status();
    let body = resp
        .text()
        .await
        .map_err(|e| format!("failed to read server response: {e}"))?;
    if !expected.contains(&status) {
        return Err(format_server_error(status, &body));
    }
    serde_json::from_str(&body).map_err(|e| format!("invalid JSON from server: {e}"))
}

async fn send_empty(req: RequestBuilder, expected: &[StatusCode]) -> Result<(), String> {
    let resp = req
        .send()
        .await
        .map_err(|e| format!("failed to connect to x-disk server: {e}"))?;
    let status = resp.status();
    let body = resp
        .text()
        .await
        .map_err(|e| format!("failed to read server response: {e}"))?;
    if !expected.contains(&status) {
        return Err(format_server_error(status, &body));
    }
    Ok(())
}

fn format_server_error(status: StatusCode, body: &str) -> String {
    if let Ok(err) = serde_json::from_str::<ApiError>(body) {
        format!(
            "server returned HTTP {status} [{}]: {}",
            err.code, err.message
        )
    } else if body.trim().is_empty() {
        format!("server returned HTTP {status}")
    } else {
        format!("server returned HTTP {status}: {}", body.trim())
    }
}

async fn run_client_health(client: &ClientOpts) -> Result<(), String> {
    let http = Client::new();
    let req = build_request(&http, client, Method::GET, "/api/v1/health");
    let health: HealthResponse = send_json(req, &[StatusCode::OK]).await?;
    let db = health
        .database_kind
        .map(|d| format!("{d:?}").to_lowercase())
        .unwrap_or_else(|| "disabled".to_string());
    println!(
        "status={} version={} mounts={} database={}",
        health.status, health.version, health.mount_count, db
    );
    Ok(())
}

async fn run_client_secret(client: &ClientOpts, action: SecretAction) -> Result<(), String> {
    let http = Client::new();
    match action {
        SecretAction::List => {
            let req = build_request(&http, client, Method::GET, "/api/v1/secrets");
            let list: SecretListResponse = send_json(req, &[StatusCode::OK]).await?;
            println!("Database: {:?}", list.database_kind);
            println!("{:<28} {:<16} DESCRIPTION", "KEY", "UPDATED_AT_MS");
            println!("{}", "-".repeat(68));
            for item in list.secrets {
                println!(
                    "{:<28} {:<16} {}",
                    item.key,
                    item.updated_at_ms,
                    item.description.as_deref().unwrap_or("-")
                );
            }
        }
        SecretAction::Set {
            key,
            value,
            description,
        } => {
            let req = build_request(
                &http,
                client,
                Method::PUT,
                &format!("/api/v1/secrets/{key}"),
            )
            .json(&serde_json::json!({
                "value": value,
                "description": description,
            }));
            let summary: SecretSummary = send_json(req, &[StatusCode::OK]).await?;
            println!(
                "Saved secret '{}' (updated_at_ms={})",
                summary.key, summary.updated_at_ms
            );
        }
        SecretAction::Delete { key } => {
            let req = build_request(
                &http,
                client,
                Method::DELETE,
                &format!("/api/v1/secrets/{key}"),
            );
            send_empty(req, &[StatusCode::NO_CONTENT]).await?;
            println!("Deleted secret '{key}'");
        }
    }
    Ok(())
}

async fn run_client_mounts(client: &ClientOpts, action: MountsAction) -> Result<(), String> {
    let http = Client::new();
    match action {
        MountsAction::List => {
            let req = build_request(&http, client, Method::GET, "/api/v1/mounts");
            let mounts: Vec<MountInfo> = send_json(req, &[StatusCode::OK]).await?;
            println!(
                "{:<20} {:<10} {:<20} DIRECT_LINK",
                "PATH", "KIND", "DRIVER_ID"
            );
            println!("{}", "-".repeat(66));
            for m in mounts {
                println!(
                    "{:<20} {:<10} {:<20} {}",
                    m.mount_path,
                    format!("{:?}", m.driver_kind).to_lowercase(),
                    m.driver_id,
                    m.capabilities.supports_direct_link
                );
            }
        }
        MountsAction::Rm { path } => {
            let req = build_request(&http, client, Method::DELETE, "/api/v1/mounts")
                .query(&[("path", path.as_str())]);
            send_empty(req, &[StatusCode::NO_CONTENT]).await?;
            println!("Unmounted '{path}'");
        }
        MountsAction::AddMemory {
            path,
            driver_id,
            readonly,
        } => {
            let cfg = DriverConfig::Memory(MemoryDriverConfig { readonly });
            send_create_mount(&http, client, &path, driver_id, &cfg).await?;
        }
        MountsAction::AddLocal {
            path,
            root_dir,
            driver_id,
            readonly,
        } => {
            let cfg = DriverConfig::Local(LocalDriverConfig { root_dir, readonly });
            send_create_mount(&http, client, &path, driver_id, &cfg).await?;
        }
        MountsAction::AddS3 {
            path,
            endpoint,
            bucket,
            region,
            access_key_id,
            secret_access_key,
            prefix,
            enable_direct_link,
            driver_id,
        } => {
            let cfg = DriverConfig::S3(S3DriverConfig {
                endpoint,
                bucket,
                region,
                access_key_id,
                secret_access_key: SecretString::new(secret_access_key),
                prefix,
                enable_direct_link,
            });
            send_create_mount(&http, client, &path, driver_id, &cfg).await?;
        }
        MountsAction::AddGdrive {
            path,
            client_id,
            client_secret,
            refresh_token,
            root_folder_id,
            driver_id,
        } => {
            let cfg = DriverConfig::GDrive(GDriveDriverConfig {
                client_id,
                client_secret: SecretString::new(client_secret),
                refresh_token: SecretString::new(refresh_token),
                root_folder_id,
            });
            send_create_mount(&http, client, &path, driver_id, &cfg).await?;
        }
    }
    Ok(())
}

async fn send_create_mount(
    http: &Client,
    client: &ClientOpts,
    mount_path: &str,
    driver_id: Option<String>,
    config: &DriverConfig,
) -> Result<(), String> {
    let payload = serde_json::json!({
        "mount_path": mount_path,
        "driver_id": driver_id,
        "config": config.to_unredacted_json(),
    });
    let req = build_request(http, client, Method::POST, "/api/v1/mounts").json(&payload);
    let info: MountInfo = send_json(req, &[StatusCode::CREATED]).await?;
    println!(
        "Mounted '{}' -> driver_id='{}' kind={:?}",
        info.mount_path, info.driver_id, info.driver_kind
    );
    Ok(())
}

fn run_spec_export(out_dir: &Path) -> Result<(), String> {
    let openapi_dir = out_dir.join("openapi");
    let schemas_dir = out_dir.join("schemas");
    fs::create_dir_all(&openapi_dir).map_err(|e| e.to_string())?;
    fs::create_dir_all(&schemas_dir).map_err(|e| e.to_string())?;

    let openapi_yaml = export_openapi_yaml()?;
    let openapi_path = openapi_dir.join("control-plane.yaml");
    fs::write(&openapi_path, openapi_yaml).map_err(|e| e.to_string())?;

    let schemas_json = serde_json::to_string_pretty(&export_driver_schemas_json())
        .map_err(|e| format!("failed to format schemas JSON: {e}"))?;
    let schemas_path = schemas_dir.join("driver-config.json");
    fs::write(&schemas_path, format!("{schemas_json}\n")).map_err(|e| e.to_string())?;

    println!("Exported OpenAPI spec -> {}", openapi_path.display());
    println!("Exported Driver schemas -> {}", schemas_path.display());
    Ok(())
}

fn run_driver_list() -> Result<(), String> {
    let descriptors = builtin_driver_schema_descriptors();
    println!(
        "{:<10} {:<20} {:<8} {:<10} {:<12}",
        "KIND", "NAME", "WRITE", "RANGE", "DIRECT_LINK"
    );
    println!("{}", "-".repeat(66));
    for d in descriptors {
        let kind_str = serde_json::to_value(d.kind)
            .ok()
            .and_then(|v| v.as_str().map(ToString::to_string))
            .unwrap_or_else(|| format!("{:?}", d.kind));
        println!(
            "{:<10} {:<20} {:<8} {:<10} {:<12}",
            kind_str,
            d.display_name,
            d.capabilities.supports_write,
            d.capabilities.supports_range_read,
            d.capabilities.supports_direct_link
        );
    }
    Ok(())
}

fn run_mount(target: &str) -> Result<(), String> {
    println!(
        "FUSE local mount to '{target}' is planned for Phase 2 (x-disk-proto-fuse via unifuse: rfuse3 / winfsp)."
    );
    println!(
        "You can run the zero-dependency WebDAV and Control-Plane gateway today via: x-disk serve"
    );
    Ok(())
}
