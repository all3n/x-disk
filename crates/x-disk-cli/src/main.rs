use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use axum::Router;
use clap::{Args, Parser, Subcommand};
use tracing::{error, info};
use tracing_subscriber::EnvFilter;
use x_disk_api::{api_router, export_openapi_yaml, ApiState};
use x_disk_core::{derive_master_key, CredentialVault, VfsPath, VfsService};
use x_disk_drivers::{
    builtin_driver_schema_descriptors, create_local_driver, create_memory_driver,
    BuiltinDriverFactory,
};
use x_disk_proto_webdav::{webdav_router, WebDavConfig};
use x_disk_spec::export_driver_schemas_json;

#[derive(Parser)]
#[command(
    name = "x-disk",
    version,
    about = "Cross-platform multi-cloud unified storage gateway"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Start the HTTP control-plane API and WebDAV gateway daemon.
    Serve(ServeArgs),
    /// Manage and inspect Spec-Driven SSOT contracts.
    Spec {
        #[command(subcommand)]
        action: SpecAction,
    },
    /// Inspect available storage drivers and capabilities.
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

    /// Mount local directories using VFS_PATH=LOCAL_DIR (repeatable).
    /// Defaults to an in-memory demo drive at /demo when omitted.
    #[arg(long = "mount", value_name = "VFS_PATH=LOCAL_DIR")]
    mounts: Vec<String>,

    /// Enable HTTP 302 direct links for WebDAV GET/HEAD when supported by the driver.
    #[arg(long, default_value_t = false)]
    enable_direct_link: bool,

    /// Optional path to an encrypted redb credential vault (requires X_DISK_MASTER_KEY env var).
    #[arg(long, value_name = "PATH")]
    vault: Option<PathBuf>,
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
    if let Some(vault_path) = &args.vault {
        let passphrase = std::env::var("X_DISK_MASTER_KEY").map_err(|_| {
            "X_DISK_MASTER_KEY environment variable must be set when --vault is specified"
                .to_string()
        })?;
        if passphrase.is_empty() {
            return Err("X_DISK_MASTER_KEY must not be empty".to_string());
        }
        let _vault = CredentialVault::open(vault_path, derive_master_key(&passphrase))
            .map_err(|e| e.to_string())?;
        info!(vault = %vault_path.display(), "opened encrypted credential vault");
    }

    let vfs = Arc::new(VfsService::new());

    if args.mounts.is_empty() {
        let mount_path = VfsPath::parse("/demo").map_err(|e| e.to_string())?;
        let driver = create_memory_driver("demo-memory", false);
        vfs.mount(mount_path, driver).map_err(|e| e.to_string())?;
        info!("mounted default in-memory driver at /demo");
    } else {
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
    }

    let api_state = ApiState {
        vfs: Arc::clone(&vfs),
        driver_schemas: builtin_driver_schema_descriptors(),
        driver_factory: Some(Arc::new(BuiltinDriverFactory)),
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
