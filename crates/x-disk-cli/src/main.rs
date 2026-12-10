use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::http::{header, Extensions, HeaderMap, StatusCode as AxumStatusCode, Uri, Version};
use axum::response::{IntoResponse, Response};
use axum::Router;
use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand};
use reqwest::{Client, Method, RequestBuilder, StatusCode};
use tower_http::compression::predicate::{Predicate, SizeAbove};
use tower_http::compression::CompressionLayer;
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;
use x_disk_api::{
    api_router, export_openapi_yaml, resolve_config_secrets, resolve_proxy_profile, ApiState,
    SystemMonitor,
};
use x_disk_cache::{
    BlockCache, CacheConfig, CachedDriverFactory, Staging, StagingConfig, DEFAULT_READ_AHEAD,
};
use x_disk_core::{
    derive_master_key, BlockCacheObserver, DriverFactory, GatewayAuth, LocalMountController,
    SecretStore, SqlSecretStore, StoredCredentials, VfsPath, VfsService,
};
use x_disk_drivers::{
    builtin_driver_schema_descriptors, create_local_driver, create_memory_driver,
    BuiltinDriverFactory,
};
use x_disk_proto_fuse::{self as fuse, FuseOptions, MountOptions};
use x_disk_proto_smb::{Serving, SmbAccount, SmbGateway, SmbOptions};
use x_disk_proto_webdav::{webdav_router, WebDavConfig};
use x_disk_spec::{
    build_baidu_oauth_authorize_url, export_driver_schemas_json, parse_google_oauth_json, ApiError,
    BaiduDriverConfig, BuildInfo, DriverConfig, ExchangeBaiduOAuthCodeResponse, GDriveDriverConfig,
    HealthResponse, LocalDriverConfig, MemoryDriverConfig, MountInfo, ParsedGoogleOAuth,
    ProxyListResponse, ProxyProtocol, ProxySummary, PutSecretResponse, QuarkDriverConfig,
    S3DriverConfig, SecretListResponse, SecretString,
};

mod local_mount;
mod proto_mount;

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
    /// Manage global HTTP/SOCKS outbound proxy profiles on a running x-disk server.
    Proxies {
        #[command(flatten)]
        client: ClientOpts,
        #[command(subcommand)]
        action: ProxiesAction,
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
    /// Mount the drives at a local directory: through FUSE (macFUSE, FUSE 3 or WinFsp), or,
    /// where there is no driver, through a protocol the system can mount by itself.
    Mount(MountArgs),
}

#[derive(Args)]
struct ServeArgs {
    /// Socket address to bind the HTTP server.
    #[arg(long, default_value = "127.0.0.1:8080")]
    bind: String,

    #[command(flatten)]
    source: SourceArgs,

    /// Optional API token protecting every API route and the WebDAV gateway. Callers send it as
    /// a Bearer token, as the Basic password (WebDAV clients) or hold it as a session cookie.
    #[arg(long, env = "X_DISK_API_TOKEN")]
    api_token: Option<String>,

    /// Enable HTTP 302 direct links for WebDAV GET/HEAD when supported by the driver.
    #[arg(long, default_value_t = false)]
    enable_direct_link: bool,

    /// Optional directory containing built React web UI assets (defaults to ./web/dist if present).
    #[arg(long, env = "X_DISK_WEB_DIR", value_name = "DIR")]
    web_dir: Option<PathBuf>,

    /// Default host directory used when triggering a local mount from the Web console (defaults to ~/x-disk).
    #[arg(long, env = "X_DISK_LOCAL_MOUNT_DIR", value_name = "DIR")]
    local_mount_dir: Option<PathBuf>,

    /// Serve the drives over SMB too, for the file sharing the systems ship with (the Finder,
    /// Explorer, `mount_smbfs`, `mount.cifs`): HOST:PORT, or PORT alone for 127.0.0.1. Off
    /// unless given; given without a value, it is 127.0.0.1:1445. Port 445 needs the
    /// administrator.
    #[arg(
        long,
        env = "X_DISK_SMB_BIND",
        value_name = "ADDR",
        num_args = 0..=1,
        default_missing_value = "127.0.0.1:1445"
    )]
    smb_bind: Option<String>,

    /// Let the SMB clients read, and nothing else.
    #[arg(long, env = "X_DISK_SMB_READ_ONLY", default_value_t = false)]
    smb_read_only: bool,

    /// The name the SMB clients see the drives under, as in smb://HOST/NAME/.
    #[arg(
        long,
        env = "X_DISK_SMB_SHARE",
        default_value = "x-disk",
        value_name = "NAME"
    )]
    smb_share: String,

    /// The name of the account the SMB clients log on with. Its password is
    /// X_DISK_SMB_PASSWORD, or the API token when that is not set.
    #[arg(
        long,
        env = "X_DISK_SMB_USER",
        default_value = "x-disk",
        value_name = "NAME"
    )]
    smb_user: String,

    /// Let the SMB clients cache what they read and keep files open past their close, which
    /// makes reading a good deal faster. A client then keeps showing what it cached after the
    /// file changed through another gateway or on the drive itself.
    #[arg(long, env = "X_DISK_SMB_LEASES", default_value_t = false)]
    smb_leases: bool,

    /// Announce the SMB share on the local network, for the Finder and the file managers to
    /// find it. It needs an address that is not a loopback one.
    #[cfg(feature = "smb-discovery")]
    #[arg(long, default_value_t = false)]
    smb_discovery: bool,
}

/// Where the drives of a process come from. `serve` and `mount` bring them up the same way.
#[derive(Args)]
struct SourceArgs {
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

    /// Mount local directories using VFS_PATH=LOCAL_DIR (repeatable).
    /// Defaults to an in-memory demo drive at /demo when no mounts are configured or persisted.
    #[arg(long = "mount", value_name = "VFS_PATH=LOCAL_DIR")]
    mounts: Vec<String>,

    /// Directory for the block read-ahead cache in front of the cloud drivers; passing it turns
    /// the cache on. Local directories and the in-memory demo drive never go through it.
    #[arg(long, env = "X_DISK_CACHE_DIR", value_name = "DIR")]
    cache_dir: Option<PathBuf>,

    /// The most the block cache may hold on disk (a number of bytes, or one with KB, MB, GB, TB
    /// or KiB, MiB, GiB, TiB behind it).
    #[arg(long, default_value = "1GiB", value_name = "SIZE")]
    cache_size: String,

    /// Bytes per cached block, in the same form as --cache-size.
    #[arg(long, default_value = "4MiB", value_name = "SIZE")]
    cache_block_size: String,

    /// Blocks a sequential read pulls in beyond the one asked for.
    #[arg(long, default_value_t = DEFAULT_READ_AHEAD, value_name = "N")]
    cache_read_ahead: u32,

    /// How long what the cache knows about a file may be used before the driver is asked about
    /// it again (a number of seconds, or one with s, m, h or d behind it).
    #[arg(long, default_value = "30s", value_name = "DURATION")]
    cache_ttl: String,
}

/// How a mount reaches the drives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum Via {
    /// FUSE when the machine can, else a protocol, saying why it changed over.
    Auto,
    /// Through the kernel driver (macFUSE, WinFsp, FUSE 3) only.
    Fuse,
    /// The WebDAV gateway in this process, mounted by the system's own client. Needs no driver.
    Webdav,
    /// The SMB gateway in this process, mounted by the system's own client. Needs no driver.
    Smb,
    /// The NFSv3 gateway in this process, mounted by the system's own client. Needs no driver.
    Nfs,
}

#[derive(Args)]
struct MountArgs {
    /// Existing directory to mount the drives on (e.g. /mnt/x-disk).
    target: PathBuf,

    /// How the drives reach the directory. `fuse` needs the kernel driver; `webdav`, `smb`
    /// and `nfs` run the gateway in this process and let the system's own client mount it,
    /// which needs no driver; `auto` uses FUSE when the machine can and a protocol otherwise,
    /// saying why.
    #[arg(long, value_enum, default_value_t = Via::Auto)]
    via: Via,

    #[command(flatten)]
    source: SourceArgs,

    /// Mount read-only: nothing done through the mount changes a drive.
    #[arg(long, default_value_t = false)]
    read_only: bool,

    /// Let other users reach the mount too. They then have the same access as the mounting user.
    #[arg(long, default_value_t = false)]
    allow_other: bool,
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
enum ProxiesAction {
    /// List configured global proxy profiles (passwords are never returned).
    List,
    /// Create or update a global HTTP/HTTPS/SOCKS5/SOCKS5h proxy profile.
    Set {
        id: String,
        #[arg(long)]
        name: String,
        #[arg(long, value_parser = ["http", "https", "socks5", "socks5h"])]
        protocol: String,
        #[arg(long)]
        host: String,
        #[arg(long)]
        port: u16,
        #[arg(long)]
        username: Option<String>,
        #[arg(long)]
        password: Option<String>,
        #[arg(long, default_value_t = false)]
        keep_existing_password: bool,
        #[arg(long)]
        no_proxy: Option<String>,
        #[arg(long)]
        description: Option<String>,
    },
    /// Delete a global proxy profile (fails with 409 if bound to an active mount).
    Delete { id: String },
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
        /// Optional global proxy profile ID to route outbound driver traffic through.
        #[arg(long)]
        proxy_id: Option<String>,
    },
    /// Mount a Google Drive backend on the server (supports --oauth-json auto-detection and secret://<key>).
    AddGdrive {
        #[arg(long)]
        path: String,
        /// Optional Google Cloud Console / ADC OAuth JSON file path to auto-extract credentials.
        #[arg(long)]
        oauth_json: Option<PathBuf>,
        #[arg(long)]
        client_id: Option<String>,
        #[arg(long)]
        client_secret: Option<String>,
        #[arg(long)]
        refresh_token: Option<String>,
        #[arg(long)]
        root_folder_id: Option<String>,
        #[arg(long)]
        driver_id: Option<String>,
        /// Optional global proxy profile ID to route outbound driver traffic through.
        #[arg(long)]
        proxy_id: Option<String>,
    },
    /// Mount a Baidu Netdisk backend on the server (supports --auth-code exchange and secret://<key>).
    AddBaidu {
        #[arg(long)]
        path: String,
        #[arg(long)]
        app_key: String,
        #[arg(long)]
        secret_key: String,
        #[arg(long)]
        refresh_token: Option<String>,
        /// Optional Baidu OAuth authorization code to automatically exchange for refresh_token.
        #[arg(long)]
        auth_code: Option<String>,
        /// OAuth redirect_uri matching Baidu console settings (defaults to oob).
        #[arg(long)]
        redirect_uri: Option<String>,
        #[arg(long)]
        root_path: Option<String>,
        #[arg(long)]
        user_agent: Option<String>,
        #[arg(long)]
        chunk_size_bytes: Option<u64>,
        #[arg(long)]
        concurrency: Option<usize>,
        #[arg(long)]
        driver_id: Option<String>,
        /// Optional global proxy profile ID to route outbound driver traffic through.
        #[arg(long)]
        proxy_id: Option<String>,
    },
    /// Mount a Quark Netdisk backend on the server (supports secret://<key>).
    AddQuark {
        #[arg(long)]
        path: String,
        #[arg(long)]
        cookie: String,
        #[arg(long)]
        root_fid: Option<String>,
        #[arg(long)]
        referer: Option<String>,
        #[arg(long)]
        user_agent: Option<String>,
        #[arg(long)]
        heartbeat_interval_secs: Option<u64>,
        #[arg(long)]
        driver_id: Option<String>,
        /// Optional global proxy profile ID to route outbound driver traffic through.
        #[arg(long)]
        proxy_id: Option<String>,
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
    /// Print step-by-step setup guide for a storage driver (memory/local/s3/g_drive/baidu/quark).
    Guide { kind: String },
}

#[tokio::main]
async fn main() -> ExitCode {
    init_tracing();
    // `--version` says in full what the binary is, the way the console shows it. Clap only
    // takes a version that lives as long as the process, and so this one does.
    let shown: &'static str = Box::leak(build_info().display.into_boxed_str());
    let cli = Cli::from_arg_matches(&Cli::command().version(shown).get_matches())
        .unwrap_or_else(|err| err.exit());

    let res = match cli.command {
        Commands::Serve(args) => run_serve(args).await,
        Commands::Health(client) => run_client_health(&client).await,
        Commands::Secret { client, action } => run_client_secret(&client, action).await,
        Commands::Proxies { client, action } => run_client_proxies(&client, action).await,
        Commands::Mounts { client, action } => run_client_mounts(&client, action).await,
        Commands::Spec { action } => match action {
            SpecAction::Export { out_dir } => run_spec_export(&out_dir),
        },
        Commands::Driver { action } => match action {
            DriverAction::List => run_driver_list(),
            DriverAction::Guide { kind } => run_driver_guide(&kind),
        },
        Commands::Mount(args) => run_mount(args).await,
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

/// What the binary is, as its build wrote down (`build.rs`).
fn build_info() -> BuildInfo {
    let version = env!("CARGO_PKG_VERSION");
    let described = described(
        version,
        option_env!("X_DISK_BUILD_DESCRIBE").unwrap_or_default(),
    );
    BuildInfo {
        version: version.to_owned(),
        display: described.display,
        commit: described.commit,
        tag: described.tag,
        commits_since_tag: described.commits_since_tag,
        dirty: described.dirty,
        built_at: built_at(option_env!("X_DISK_BUILD_EPOCH").and_then(|epoch| epoch.parse().ok())),
        rustc: option_env!("X_DISK_BUILD_RUSTC")
            .unwrap_or_default()
            .to_owned(),
        target: option_env!("X_DISK_BUILD_TARGET")
            .unwrap_or_default()
            .to_owned(),
    }
}

/// What stands for the build.
#[derive(Debug, PartialEq, Eq)]
struct Description {
    display: String,
    commit: Option<String>,
    tag: Option<String>,
    commits_since_tag: Option<u64>,
    dirty: bool,
}

/// Makes what stands for the build from what `git describe --tags --long --always --dirty`
/// said: the tag when the commit is one; else the tag with the number of commits since it and
/// the commit; else, with no tag to go by, the version and the commit. A tree with changes
/// that are not committed ends it in `-dirty`.
fn described(version: &str, described: &str) -> Description {
    let dirty = described.ends_with("-dirty");
    let told = described.strip_suffix("-dirty").unwrap_or(described);
    // `v0.1.0-5-gabc1234` is the commit `abc1234`, `5` commits past the tag `v0.1.0`.
    let past_tag = told.rsplit_once('-').and_then(|(rest, last)| {
        let commit = last.strip_prefix('g').filter(|hash| is_commit(hash))?;
        let (tag, count) = rest.rsplit_once('-')?;
        Some((
            tag.to_owned(),
            count.parse::<u64>().ok()?,
            commit.to_owned(),
        ))
    });
    let mut description = match past_tag {
        Some((tag, count, commit)) => Description {
            display: if count == 0 {
                tag.clone()
            } else {
                format!("{tag}-{count}-g{commit}")
            },
            commit: Some(commit),
            tag: Some(tag),
            commits_since_tag: Some(count),
            dirty,
        },
        // No tag to go by: the commit alone, behind the version.
        None => {
            let commit = told
                .rsplit('-')
                .next()
                .filter(|hash| is_commit(hash))
                .map(str::to_owned);
            Description {
                display: commit.as_deref().map_or_else(
                    || version.to_owned(),
                    |commit| format!("{version}+{commit}"),
                ),
                commit,
                tag: None,
                commits_since_tag: None,
                dirty,
            }
        }
    };
    if dirty {
        description.display.push_str("-dirty");
    }
    description
}

/// Whether `text` could be an abbreviated commit.
fn is_commit(text: &str) -> bool {
    text.len() >= 7
        && text
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

/// When the build was, `seconds` since the epoch, as an RFC 3339 timestamp in UTC.
fn built_at(seconds: Option<u64>) -> String {
    let (days, of_day) = (seconds.unwrap_or(0) / 86_400, seconds.unwrap_or(0) % 86_400);
    let (year, month, day) = civil_from_days(i64::try_from(days).unwrap_or(i64::MAX));
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        of_day / 3600,
        (of_day % 3600) / 60,
        of_day % 60
    )
}

/// The date of a day count since 1970-01-01, after Howard Hinnant's `civil_from_days`.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let of_era = shifted.rem_euclid(146_097);
    let year_of_era = (of_era - of_era / 1460 + of_era / 36_524 - of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_pattern = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * month_pattern + 2) / 5 + 1) as u32;
    let month = if month_pattern < 10 {
        month_pattern + 3
    } else {
        month_pattern - 9
    } as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

/// A process and its drives, ready to be served over HTTP or mounted.
struct Assembled {
    vfs: Arc<VfsService>,
    /// Builds the drivers of the mounts added while the process runs, with the block cache in
    /// front of the cloud drives when one is configured.
    driver_factory: Arc<dyn DriverFactory>,
    secret_store: Option<Arc<dyn SecretStore>>,
}

/// Brings up the drives the same way for `serve` and `mount`: the mounts persisted in the
/// database, the ones given on the command line, the block cache, and, without any of them, a
/// demo drive.
async fn assemble(source: &SourceArgs) -> Result<Assembled, String> {
    let vfs = Arc::new(VfsService::new());
    let factory: Arc<dyn DriverFactory> = Arc::new(BuiltinDriverFactory);
    // With a cache directory, every cloud driver this process builds gets the cache in front
    // of it: the mounts restored from the database, and the ones added over the API later.
    let driver_factory: Arc<dyn DriverFactory> = match source.cache_dir.as_deref() {
        Some(dir) => {
            let config = cache_config(source, dir)?;
            let cache = BlockCache::open(config).await;
            vfs.set_block_cache(Arc::clone(&cache) as Arc<dyn BlockCacheObserver>);
            info!(
                dir = %dir.display(),
                enabled = cache.stats().enabled,
                "block read-ahead cache configured for the cloud drives"
            );
            Arc::new(CachedDriverFactory::new(factory, cache))
        }
        None => factory,
    };

    let secret_store: Option<Arc<dyn SecretStore>> = if source.no_db {
        warn!("running with --no-db; server secret store and mount persistence are disabled");
        None
    } else {
        let passphrase = source.master_key.as_deref().unwrap_or("").trim();
        if passphrase.is_empty() {
            return Err(
                "X_DISK_MASTER_KEY (or --master-key) must be set unless --no-db is passed"
                    .to_string(),
            );
        }
        let store = SqlSecretStore::connect(&source.database_url, derive_master_key(passphrase))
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
            let resolved_proxy =
                resolve_proxy_profile(pm.proxy_id.as_deref(), Some(store_arc.as_ref()))
                    .await
                    .map_err(|e| {
                        format!(
                            "failed to resolve proxy for persisted mount '{}': {e}",
                            pm.mount_path
                        )
                    })?;
            let mount_path = VfsPath::parse(&pm.mount_path).map_err(|e| e.to_string())?;
            let driver = driver_factory
                .build_with_proxy(&pm.driver_id, &resolved_cfg, resolved_proxy.as_ref())
                .map_err(|e| e.to_string())?;
            // What its drive rotates is kept in the store the mount came from.
            StoredCredentials::attach(driver.as_ref(), &pm.mount_path, Some(&store_arc));
            vfs.mount_with_proxy(mount_path.clone(), driver, pm.proxy_id.clone())
                .map_err(|e| e.to_string())?;
            info!(
                mount = %mount_path,
                driver_id = %pm.driver_id,
                proxy_id = ?pm.proxy_id,
                "restored persisted mount"
            );
        }

        Some(store_arc)
    };

    for (idx, spec) in source.mounts.iter().enumerate() {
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

    if source.mounts.is_empty() && vfs.mounts().is_empty() {
        let mount_path = VfsPath::parse("/demo").map_err(|e| e.to_string())?;
        let driver = create_memory_driver("demo-memory", false);
        vfs.mount(mount_path, driver).map_err(|e| e.to_string())?;
        info!("mounted default in-memory driver at /demo");
    }

    Ok(Assembled {
        vfs,
        driver_factory,
        secret_store,
    })
}

async fn run_serve(args: ServeArgs) -> Result<(), String> {
    let Assembled {
        vfs,
        driver_factory,
        secret_store,
    } = assemble(&args.source).await?;

    let api_token = args
        .api_token
        .clone()
        .filter(|t| !t.trim().is_empty())
        .map(SecretString::new);
    // One credential guards the control plane and the WebDAV gateway alike.
    let gateway_auth = GatewayAuth::new(api_token.clone());
    // SMB is off unless an address is given for it; a gateway asked for serves from here on.
    let mut smb = smb_gateway(&args, &vfs, api_token.as_ref())
        .await?
        .map(|(gateway, staging)| (gateway.serve(), staging));
    let local_mount = Arc::new(local_mount::LocalMountManager::new(
        Arc::clone(&vfs),
        args.local_mount_dir.clone(),
    ));

    let api_state = ApiState {
        vfs: Arc::clone(&vfs),
        driver_schemas: builtin_driver_schema_descriptors(),
        driver_factory: Some(Arc::clone(&driver_factory)),
        secret_store,
        api_token,
        local_mount: Some(Arc::clone(&local_mount) as Arc<dyn LocalMountController>),
        system: SystemMonitor::start(build_info()),
    };
    let webdav_cfg = WebDavConfig {
        mount_prefix: "/dav".to_string(),
        allow_direct_link: args.enable_direct_link,
        auth: gateway_auth.clone(),
        ..WebDavConfig::default()
    };

    let resolved_web_dir = resolve_web_dir(args.web_dir.as_deref())?;
    let mut console = Router::new().merge(api_router(api_state));
    if let Some(web_root) = &resolved_web_dir {
        let web_state = Arc::new(web_root.clone());
        console =
            console.fallback(move |uri: Uri| serve_web_static(State(Arc::clone(&web_state)), uri));
    }

    // Control-plane JSON and console assets are gzipped, while WebDAV only gzips its protocol
    // metadata so file payloads keep flowing byte-exact.
    let app = Router::new()
        .merge(console.layer(compression_layer()))
        .nest_service(
            "/dav",
            webdav_router(vfs, webdav_cfg).layer(webdav_compression_layer()),
        );

    let listener = tokio::net::TcpListener::bind(&args.bind)
        .await
        .map_err(|e| format!("failed to bind {}: {e}", args.bind))?;
    if !gateway_auth.is_required() {
        warn!(
            bind = %args.bind,
            "no --api-token configured: every API route and the WebDAV gateway accept unauthenticated requests"
        );
    }
    info!(
        bind = %args.bind,
        web_ui = resolved_web_dir
            .as_ref()
            .map(|_| format!("http://{}/", args.bind))
            .unwrap_or_else(|| "disabled (run ./manager web-build)".to_string()),
        webdav = format!("http://{}/dav", args.bind),
        openapi = format!("http://{}/api/v1/openapi.json", args.bind),
        smb = smb
            .as_ref()
            .map(|(gateway, _)| {
                format!(
                    "smb://{}@{}/{}",
                    args.smb_user.trim(),
                    gateway.address(),
                    args.smb_share
                )
            })
            .unwrap_or_else(|| "disabled (--smb-bind)".to_owned()),
        "x-disk gateway listening"
    );

    let http = axum::serve(listener, app);
    let serving = async {
        match smb.as_mut() {
            // Whichever stops first, for a listener that fails, ends the process.
            Some((serving, _)) => tokio::select! {
                result = http => result.map_err(|e| format!("server exited with error: {e}")),
                result = serving.wait() => result,
            },
            None => http
                .await
                .map_err(|e| format!("server exited with error: {e}")),
        }
    };
    // On a stop signal the HTTP server goes at once, as it always did; the SMB clients and any
    // Web-triggered host local mount are cleaned up before exit.
    match until_signalled(serving).await? {
        Some(result) => {
            local_mount.shutdown().await;
            result
        }
        None => stopped_on_signal(smb, local_mount).await,
    }
}

/// Returns a per-user private staging directory (`0700` on Unix) under the system temp dir.
pub(crate) fn staging_dir() -> Result<std::path::PathBuf, String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let uid = unsafe { libc::geteuid() };
        let dir = std::env::temp_dir().join(format!("x-disk-staging-{uid}"));
        if let Ok(meta) = std::fs::symlink_metadata(&dir) {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(format!(
                    "staging path {} exists and is not a private directory",
                    dir.display()
                ));
            }
            if meta.uid() != uid {
                return Err(format!(
                    "staging directory {} is owned by uid {}, expected {uid}",
                    dir.display(),
                    meta.uid()
                ));
            }
        } else {
            std::fs::create_dir_all(&dir).map_err(|err| {
                format!("cannot create staging directory {}: {err}", dir.display())
            })?;
        }
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).map_err(|err| {
            format!(
                "cannot restrict permissions on staging directory {}: {err}",
                dir.display()
            )
        })?;
        Ok(dir)
    }
    #[cfg(not(unix))]
    {
        let dir = std::env::temp_dir().join("x-disk-staging");
        std::fs::create_dir_all(&dir)
            .map_err(|err| format!("cannot create staging directory {}: {err}", dir.display()))?;
        Ok(dir)
    }
}

/// How long a stop signal waits for the SMB clients, and then for what they staged.
const STOP_GRACE: Duration = Duration::from_secs(2);

/// What a stop signal leaves to do before the process goes: the requests the SMB clients have
/// in flight are answered and their connections close, then what they staged is uploaded.
async fn stopped_on_signal(
    smb: Option<(Serving, Arc<Staging>)>,
    local_mount: Arc<local_mount::LocalMountManager>,
) -> Result<(), String> {
    local_mount.shutdown().await;
    if let Some((serving, staging)) = smb {
        serving.stop();
        if tokio::time::timeout(STOP_GRACE, serving.finished())
            .await
            .is_err()
        {
            warn!(
                "the SMB gateway did not stop in time; its clients find it again once the server is back"
            );
        }
        if tokio::time::timeout(STOP_GRACE, staging.settle(&VfsPath::root()))
            .await
            .is_err()
        {
            warn!("what the SMB clients staged could not all be uploaded before the stop");
        }
    }
    Ok(())
}

/// The SMB gateway and the staging table its clients write through, when `serve` was asked for
/// one. The account's password is X_DISK_SMB_PASSWORD, or the API token when that is not set.
///
/// # Errors
///
/// Returns what is wrong when the address, the account or the staging table is no good, or when
/// nothing can listen for the clients.
async fn smb_gateway(
    args: &ServeArgs,
    vfs: &Arc<VfsService>,
    api_token: Option<&SecretString>,
) -> Result<Option<(SmbGateway, Arc<Staging>)>, String> {
    let Some(spec) = args
        .smb_bind
        .as_deref()
        .map(str::trim)
        .filter(|spec| !spec.is_empty())
    else {
        return Ok(None);
    };
    let password = std::env::var("X_DISK_SMB_PASSWORD")
        .ok()
        .filter(|password| !password.is_empty())
        .or_else(|| api_token.map(|token| token.expose_secret().to_owned()))
        .ok_or_else(|| {
            "SMB is switched on but has no password: set X_DISK_SMB_PASSWORD, or let the password \
             be the API token with X_DISK_API_TOKEN"
                .to_owned()
        })?;
    let staging_path = staging_dir()?;
    let staging = Staging::open(Arc::clone(vfs), staging_path, StagingConfig::default())
        .await
        .map_err(|err| format!("cannot open the staging of the SMB clients: {err}"))?;
    let account = SmbAccount::new(args.smb_user.trim(), password);
    let gateway = SmbGateway::bind(
        Arc::clone(vfs),
        Arc::clone(&staging),
        smb_address(spec)?,
        &account,
        &smb_share_options(args),
    )
    .await?;
    Ok(Some((gateway, staging)))
}

/// How the share appears to the SMB clients, as `serve` was asked for it.
fn smb_share_options(args: &ServeArgs) -> SmbOptions {
    let options = SmbOptions {
        share: args.smb_share.clone(),
        read_only: args.smb_read_only,
        announce: false,
        leases: args.smb_leases,
    };
    #[cfg(feature = "smb-discovery")]
    let options = if args.smb_discovery {
        SmbOptions {
            announce: true,
            ..options
        }
    } else {
        options
    };
    options
}

/// Where the SMB gateway listens, as the command line or the environment says: `HOST:PORT`, or
/// a port alone, which is 127.0.0.1's.
fn smb_address(spec: &str) -> Result<SocketAddr, String> {
    let spec = spec.trim();
    if let Ok(port) = spec.parse::<u16>() {
        return Ok(SocketAddr::from(([127, 0, 0, 1], port)));
    }
    spec.parse()
        .map_err(|_| format!("--smb-bind takes HOST:PORT or PORT, not {spec:?}"))
}

/// The smallest block worth having: below it, a stream costs one index entry per handful of bytes.
const MIN_BLOCK_SIZE: u64 = 64 * 1024;

/// The block cache's settings as the command line gave them.
fn cache_config(source: &SourceArgs, dir: &Path) -> Result<CacheConfig, String> {
    let mut config = CacheConfig::new(dir);
    config.capacity_bytes = parse_size(&source.cache_size)?;
    config.block_size = parse_size(&source.cache_block_size)?;
    config.read_ahead = source.cache_read_ahead;
    config.identity_ttl = parse_duration(&source.cache_ttl)?;
    if config.block_size < MIN_BLOCK_SIZE {
        return Err(format!(
            "--cache-block-size must be at least {}",
            format_size(MIN_BLOCK_SIZE)
        ));
    }
    if config.block_size > config.capacity_bytes {
        return Err(format!(
            "--cache-size must hold at least one block ({}); it is {}",
            format_size(config.block_size),
            format_size(config.capacity_bytes)
        ));
    }
    Ok(config)
}

/// A size as given on the command line: a number of bytes, or one with a unit behind it. Units
/// count by thousands (`KB`, `MB`, `GB`, `TB`) or by 1024s (`KiB`, `MiB`, `GiB`, `TiB`).
fn parse_size(text: &str) -> Result<u64, String> {
    let text = text.trim();
    let digits = text.chars().take_while(char::is_ascii_digit).count();
    let (number, unit) = text.split_at(digits);
    let amount = number.parse::<u64>().map_err(|_| {
        format!("'{text}' is not a size: expected a number of bytes, optionally with a unit")
    })?;
    let unit = unit.trim().to_ascii_lowercase();
    let (base, power) = match unit.as_str() {
        "" | "b" => (1u64, 0u32),
        "kb" => (1000, 1),
        "mb" => (1000, 2),
        "gb" => (1000, 3),
        "tb" => (1000, 4),
        "kib" => (1024, 1),
        "mib" => (1024, 2),
        "gib" => (1024, 3),
        "tib" => (1024, 4),
        _ => return Err(format!("'{text}' is not a size: unknown unit '{unit}'")),
    };
    let scale = base
        .checked_pow(power)
        .ok_or_else(|| format!("'{text}' is too large"))?;
    amount
        .checked_mul(scale)
        .ok_or_else(|| format!("'{text}' is too large"))
}

/// A duration as given on the command line: a number of seconds, or one with `s`, `m`, `h` or
/// `d` behind it.
fn parse_duration(text: &str) -> Result<Duration, String> {
    let text = text.trim();
    let digits = text.chars().take_while(char::is_ascii_digit).count();
    let (number, unit) = text.split_at(digits);
    let amount = number
        .parse::<u64>()
        .map_err(|_| format!("'{text}' is not a duration: expected a number of seconds"))?;
    let unit = unit.trim().to_ascii_lowercase();
    let seconds = match unit.as_str() {
        "" | "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86_400,
        _ => return Err(format!("'{text}' is not a duration: unknown unit '{unit}'")),
    };
    amount
        .checked_mul(seconds)
        .map(Duration::from_secs)
        .ok_or_else(|| format!("'{text}' is too long"))
}

/// A number of bytes as a round binary unit when it is one (`4MiB`), or in bytes otherwise.
fn format_size(bytes: u64) -> String {
    const BINARY: [(&str, u64); 4] = [
        ("TiB", 1 << 40),
        ("GiB", 1 << 30),
        ("MiB", 1 << 20),
        ("KiB", 1 << 10),
    ];
    for (unit, scale) in BINARY {
        if bytes >= scale && bytes.is_multiple_of(scale) {
            return format!("{}{unit}", bytes / scale);
        }
    }
    format!("{bytes}B")
}

/// Gzip framing costs roughly 26 bytes, so smaller bodies rarely shrink and often grow; they are
/// sent as-is, which also spares the CPU on chatty small calls such as `fs/stat`.
const MIN_COMPRESSIBLE_BYTES: u16 = 1024;

/// Gzip for textual payloads (API JSON, console assets) when the client advertises support.
/// Binary media, byte-range responses and the SSE metrics stream are left untouched.
fn compression_layer() -> CompressionLayer<impl Predicate> {
    CompressionLayer::new().compress_when(console_predicate())
}

fn console_predicate() -> impl Predicate {
    is_compressible.and(SizeAbove::new(MIN_COMPRESSIBLE_BYTES))
}

/// WebDAV gzips protocol metadata only. File payloads can share the console's content types (a
/// `.json` or `.html` file answers `application/json` / `text/html` alike), so the discriminator
/// is the status: `207 Multi-Status` bodies are directory listings, never file content. Leaving
/// files raw keeps downloads from being throttled to gzip throughput on fast links.
fn webdav_compression_layer() -> CompressionLayer<impl Predicate> {
    CompressionLayer::new().compress_when(webdav_predicate())
}

fn webdav_predicate() -> impl Predicate {
    is_webdav_metadata.and(SizeAbove::new(MIN_COMPRESSIBLE_BYTES))
}

fn is_webdav_metadata(
    status: AxumStatusCode,
    _version: Version,
    _headers: &HeaderMap,
    _extensions: &Extensions,
) -> bool {
    status == AxumStatusCode::MULTI_STATUS
}

fn is_compressible(
    status: AxumStatusCode,
    _version: Version,
    headers: &HeaderMap,
    _extensions: &Extensions,
) -> bool {
    // Bodies that carry none, or implement byte-range semantics, must stay byte-exact.
    if matches!(
        status,
        AxumStatusCode::PARTIAL_CONTENT | AxumStatusCode::NO_CONTENT | AxumStatusCode::NOT_MODIFIED
    ) || headers.contains_key(header::CONTENT_RANGE)
    {
        return false;
    }

    let Some(content_type) = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let essence = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    // Compressing an event stream buffers frames until the buffer fills, stalling live metrics.
    if essence == "text/event-stream" {
        return false;
    }
    essence.starts_with("text/")
        || essence.starts_with("font/")
        || essence.ends_with("+json")
        || essence.ends_with("+xml")
        || matches!(
            essence.as_str(),
            "application/json"
                | "application/javascript"
                | "application/xml"
                | "application/wasm"
                | "application/x-yaml"
                | "application/yaml"
                | "application/manifest+json"
                | "image/svg+xml"
        )
}

fn resolve_web_dir(explicit: Option<&Path>) -> Result<Option<PathBuf>, String> {
    if let Some(dir) = explicit {
        let canon = fs::canonicalize(dir)
            .map_err(|e| format!("invalid --web-dir '{}': {e}", dir.display()))?;
        if !canon.join("index.html").is_file() {
            return Err(format!(
                "web directory '{}' does not contain index.html",
                canon.display()
            ));
        }
        return Ok(Some(canon));
    }

    let default_dir = Path::new("web/dist");
    if default_dir.join("index.html").is_file() {
        let canon = fs::canonicalize(default_dir)
            .map_err(|e| format!("failed to canonicalize web/dist: {e}"))?;
        return Ok(Some(canon));
    }
    Ok(None)
}

async fn serve_web_static(State(root): State<Arc<PathBuf>>, uri: Uri) -> Response {
    let raw_rel = uri.path().trim_start_matches('/');
    if raw_rel.contains("..") || raw_rel.contains('\\') || raw_rel.contains('\0') {
        return AxumStatusCode::BAD_REQUEST.into_response();
    }
    if raw_rel == "api"
        || raw_rel.starts_with("api/")
        || raw_rel == "dav"
        || raw_rel.starts_with("dav/")
    {
        return AxumStatusCode::NOT_FOUND.into_response();
    }

    let mut target = if raw_rel.is_empty() {
        root.join("index.html")
    } else {
        let candidate = root.join(raw_rel);
        match tokio::fs::canonicalize(&candidate).await {
            Ok(canon) if canon.starts_with(root.as_ref()) && canon.is_file() => canon,
            _ if raw_rel.starts_with("assets/") => {
                return AxumStatusCode::NOT_FOUND.into_response();
            }
            _ => root.join("index.html"),
        }
    };

    if target.is_dir() {
        target = root.join("index.html");
    }

    let Ok(bytes) = tokio::fs::read(&target).await else {
        return AxumStatusCode::NOT_FOUND.into_response();
    };
    let mime = mime_guess::from_path(&target)
        .first_or_octet_stream()
        .essence_str()
        .to_string();
    let cache_control = if raw_rel.starts_with("assets/") {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };

    Response::builder()
        .status(AxumStatusCode::OK)
        .header(header::CONTENT_TYPE, mime)
        .header(header::CACHE_CONTROL, cache_control)
        // The console holds the API token: nothing may put it in a frame, and its files are
        // what their type says they are.
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(header::CONTENT_SECURITY_POLICY, "frame-ancestors 'none'")
        .header(header::REFERRER_POLICY, "no-referrer")
        .body(Body::from(bytes))
        .unwrap_or_else(|_| AxumStatusCode::INTERNAL_SERVER_ERROR.into_response())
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

/// The HTTP library's account of a failed request and of each error behind it, without the
/// address of the request, which names the server the way the user wrote it.
fn request_failure(err: reqwest::Error) -> String {
    let err = err.without_url();
    let mut text = String::new();
    let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(&err);
    while let Some(current) = cause {
        if !text.is_empty() {
            text.push_str(": ");
        }
        text.push_str(&current.to_string());
        cause = current.source();
    }
    text
}

async fn send_json<T: serde::de::DeserializeOwned>(
    req: RequestBuilder,
    expected: &[StatusCode],
) -> Result<T, String> {
    let resp = req
        .send()
        .await
        .map_err(|e| format!("failed to connect to x-disk server: {}", request_failure(e)))?;
    let status = resp.status();
    let body = resp
        .text()
        .await
        .map_err(|e| format!("failed to read server response: {}", request_failure(e)))?;
    if !expected.contains(&status) {
        return Err(format_server_error(status, &body));
    }
    serde_json::from_str(&body).map_err(|e| format!("invalid JSON from server: {e}"))
}

async fn send_empty(req: RequestBuilder, expected: &[StatusCode]) -> Result<(), String> {
    let resp = req
        .send()
        .await
        .map_err(|e| format!("failed to connect to x-disk server: {}", request_failure(e)))?;
    let status = resp.status();
    let body = resp
        .text()
        .await
        .map_err(|e| format!("failed to read server response: {}", request_failure(e)))?;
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
            let saved: PutSecretResponse = send_json(req, &[StatusCode::OK]).await?;
            println!(
                "Saved secret '{}' (updated_at_ms={})",
                saved.secret.key, saved.secret.updated_at_ms
            );
            // What became of each mount that takes a credential from the secret.
            for mount in saved.mounts {
                match (mount.rebuilt, mount.reason) {
                    (true, None) => {
                        println!("  mount {} runs on the new value now", mount.mount_path)
                    }
                    (true, Some(why)) => println!(
                        "  mount {} runs on the new value now, unchecked: {why}",
                        mount.mount_path
                    ),
                    (false, why) => println!(
                        "  mount {} runs on as it was: {}",
                        mount.mount_path,
                        why.unwrap_or_default()
                    ),
                }
            }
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

async fn run_client_proxies(client: &ClientOpts, action: ProxiesAction) -> Result<(), String> {
    let http = Client::new();
    match action {
        ProxiesAction::List => {
            let req = build_request(&http, client, Method::GET, "/api/v1/proxies");
            let list: ProxyListResponse = send_json(req, &[StatusCode::OK]).await?;
            println!("Database: {:?}", list.database_kind);
            println!(
                "{:<18} {:<18} {:<28} {:<10} AUTH",
                "ID", "NAME", "ENDPOINT", "PROTOCOL"
            );
            println!("{}", "-".repeat(82));
            for p in list.proxies {
                let auth = match (&p.username, p.has_password) {
                    (Some(u), true) => format!("{u} (pw)"),
                    (Some(u), false) => u.clone(),
                    (None, true) => "pw".to_string(),
                    (None, false) => "-".to_string(),
                };
                println!(
                    "{:<18} {:<18} {:<28} {:<10} {}",
                    p.id,
                    p.name,
                    p.endpoint,
                    format!("{:?}", p.protocol).to_lowercase(),
                    auth
                );
            }
        }
        ProxiesAction::Set {
            id,
            name,
            protocol,
            host,
            port,
            username,
            password,
            keep_existing_password,
            no_proxy,
            description,
        } => {
            let parsed_proto: ProxyProtocol =
                serde_json::from_value(serde_json::Value::String(protocol.clone()))
                    .map_err(|e| format!("invalid proxy protocol '{protocol}': {e}"))?;
            let req = build_request(&http, client, Method::PUT, &format!("/api/v1/proxies/{id}"))
                .json(&serde_json::json!({
                    "name": name,
                    "protocol": parsed_proto,
                    "host": host,
                    "port": port,
                    "username": username,
                    "password": password,
                    "keep_existing_password": keep_existing_password,
                    "no_proxy": no_proxy,
                    "description": description,
                }));
            let summary: ProxySummary = send_json(req, &[StatusCode::OK]).await?;
            println!(
                "Saved proxy '{}' -> {} ({})",
                summary.id, summary.endpoint, summary.name
            );
        }
        ProxiesAction::Delete { id } => {
            let req = build_request(
                &http,
                client,
                Method::DELETE,
                &format!("/api/v1/proxies/{id}"),
            );
            send_empty(req, &[StatusCode::NO_CONTENT]).await?;
            println!("Deleted proxy '{id}'");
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
                "{:<20} {:<10} {:<20} {:<16} DIRECT_LINK",
                "PATH", "KIND", "DRIVER_ID", "PROXY"
            );
            println!("{}", "-".repeat(82));
            for m in mounts {
                println!(
                    "{:<20} {:<10} {:<20} {:<16} {}",
                    m.mount_path,
                    format!("{:?}", m.driver_kind).to_lowercase(),
                    m.driver_id,
                    m.proxy_id.as_deref().unwrap_or("-"),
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
            send_create_mount(&http, client, &path, driver_id, None, &cfg).await?;
        }
        MountsAction::AddLocal {
            path,
            root_dir,
            driver_id,
            readonly,
        } => {
            let cfg = DriverConfig::Local(LocalDriverConfig { root_dir, readonly });
            send_create_mount(&http, client, &path, driver_id, None, &cfg).await?;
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
            proxy_id,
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
            send_create_mount(&http, client, &path, driver_id, proxy_id, &cfg).await?;
        }
        MountsAction::AddGdrive {
            path,
            oauth_json,
            client_id,
            client_secret,
            refresh_token,
            root_folder_id,
            driver_id,
            proxy_id,
        } => {
            let parsed: Option<ParsedGoogleOAuth> = match oauth_json {
                Some(file_path) => {
                    let raw = fs::read_to_string(&file_path).map_err(|e| {
                        format!("failed to read OAuth JSON '{}': {e}", file_path.display())
                    })?;
                    let res = parse_google_oauth_json(&raw).map_err(|e| e.to_string())?;
                    println!(
                        "Detected Google OAuth JSON format '{}' (client_id={})",
                        res.detected_format, res.client_id
                    );
                    for w in &res.warnings {
                        warn!("{w}");
                    }
                    Some(res)
                }
                None => None,
            };

            let resolved_client_id = client_id
                .or_else(|| parsed.as_ref().map(|p| p.client_id.clone()))
                .ok_or_else(|| {
                    "missing --client-id (provide --client-id or --oauth-json)".to_string()
                })?;
            let resolved_client_secret = client_secret
                .or_else(|| {
                    parsed
                        .as_ref()
                        .map(|p| p.client_secret.expose_secret().to_string())
                })
                .ok_or_else(|| {
                    "missing --client-secret (provide --client-secret or --oauth-json)".to_string()
                })?;
            let resolved_refresh_token = match refresh_token.or_else(|| {
                parsed
                    .as_ref()
                    .and_then(|p| p.refresh_token.as_ref())
                    .map(|s| s.expose_secret().to_string())
            }) {
                Some(rt) => rt,
                None => {
                    if let Some(auth_url) = parsed.as_ref().and_then(|p| p.auth_url.as_ref()) {
                        return Err(format!(
                            "OAuth JSON does not contain refresh_token; open the authorization URL below, obtain a refresh_token (or use Web UI code exchange), then pass --refresh-token:\n{auth_url}"
                        ));
                    }
                    return Err(
                        "missing --refresh-token (provide --refresh-token or authorized_user --oauth-json)"
                            .to_string(),
                    );
                }
            };

            let cfg = DriverConfig::GDrive(GDriveDriverConfig {
                client_id: resolved_client_id,
                client_secret: SecretString::new(resolved_client_secret),
                refresh_token: SecretString::new(resolved_refresh_token),
                root_folder_id,
            });
            send_create_mount(&http, client, &path, driver_id, proxy_id, &cfg).await?;
        }
        MountsAction::AddBaidu {
            path,
            app_key,
            secret_key,
            refresh_token,
            auth_code,
            redirect_uri,
            root_path,
            user_agent,
            chunk_size_bytes,
            concurrency,
            driver_id,
            proxy_id,
        } => {
            let redirect_uri_str = redirect_uri
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("oob");
            let resolved_refresh_token = match refresh_token
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(rt) => rt.to_string(),
                None => match auth_code
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(code) => {
                        let req = build_request(
                            &http,
                            client,
                            Method::POST,
                            "/api/v1/drivers/baidu/exchange-code",
                        )
                        .json(&serde_json::json!({
                            "client_id": app_key,
                            "client_secret": secret_key,
                            "code": code,
                            "redirect_uri": redirect_uri_str,
                            "proxy_id": proxy_id,
                        }));
                        let exchanged: ExchangeBaiduOAuthCodeResponse =
                            send_json(req, &[StatusCode::OK]).await?;
                        println!("Exchanged Baidu OAuth code for refresh_token");
                        exchanged.refresh_token
                    }
                    None => {
                        let auth_url = build_baidu_oauth_authorize_url(&app_key, redirect_uri_str);
                        return Err(format!(
                            "missing --refresh-token or --auth-code; open the Baidu OAuth URL below, copy the code, and re-run with --auth-code <CODE>:\n{auth_url}"
                        ));
                    }
                },
            };

            let cfg = DriverConfig::Baidu(BaiduDriverConfig {
                app_key,
                secret_key: SecretString::new(secret_key),
                refresh_token: SecretString::new(resolved_refresh_token),
                root_path,
                user_agent,
                chunk_size_bytes,
                concurrency,
            });
            send_create_mount(&http, client, &path, driver_id, proxy_id, &cfg).await?;
        }
        MountsAction::AddQuark {
            path,
            cookie,
            root_fid,
            referer,
            user_agent,
            heartbeat_interval_secs,
            driver_id,
            proxy_id,
        } => {
            let cfg = DriverConfig::Quark(QuarkDriverConfig {
                cookie: SecretString::new(cookie),
                root_fid,
                referer,
                user_agent,
                heartbeat_interval_secs,
            });
            send_create_mount(&http, client, &path, driver_id, proxy_id, &cfg).await?;
        }
    }
    Ok(())
}

async fn send_create_mount(
    http: &Client,
    client: &ClientOpts,
    mount_path: &str,
    driver_id: Option<String>,
    proxy_id: Option<String>,
    config: &DriverConfig,
) -> Result<(), String> {
    let payload = serde_json::json!({
        "mount_path": mount_path,
        "driver_id": driver_id,
        "proxy_id": proxy_id,
        "config": config.to_unredacted_json(),
    });
    let req = build_request(http, client, Method::POST, "/api/v1/mounts").json(&payload);
    let info: MountInfo = send_json(req, &[StatusCode::CREATED]).await?;
    println!(
        "Mounted '{}' -> driver_id='{}' kind={:?} proxy={}",
        info.mount_path,
        info.driver_id,
        info.driver_kind,
        info.proxy_id.as_deref().unwrap_or("-")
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

fn run_driver_guide(kind: &str) -> Result<(), String> {
    let target = kind.trim().to_lowercase();
    let descriptors = builtin_driver_schema_descriptors();
    let matched = descriptors.into_iter().find(|d| {
        serde_json::to_value(d.kind)
            .ok()
            .and_then(|v| v.as_str().map(str::to_lowercase))
            .as_deref()
            == Some(target.as_str())
    });

    let Some(desc) = matched else {
        return Err(format!(
            "unknown driver kind '{kind}', expected one of: memory, local, s3, g_drive, baidu, quark"
        ));
    };

    println!("== {} ({kind}) ==", desc.display_name);
    println!("{}", desc.description);
    if let Some(guide) = desc.setup_guide {
        println!("\n简介: {}", guide.summary);
        println!("\n配置步骤:");
        for (idx, step) in guide.steps.iter().enumerate() {
            println!("  {}. {}", idx + 1, step);
        }
        if let Some(url) = guide.doc_url {
            println!("\n参考文档: {url}");
        }
        if let Some(warn) = guide.warning {
            println!("\n注意事项: {warn}");
        }
    }
    Ok(())
}

/// Puts the drives `serve` offers behind a directory of this machine, until it is unmounted.
async fn run_mount(args: MountArgs) -> Result<(), String> {
    fuse::check_mount_point(&args.target)?;
    // `auto` looks at the host first: it mounts through FUSE where the host can, and through a
    // protocol where it cannot, saying what is missing.
    let (via, looked) = match args.via {
        Via::Auto => {
            let environment = fuse::check_environment(args.allow_other).await;
            let via = if environment.ready {
                Via::Fuse
            } else if let Some(via) = proto_mount::fallback() {
                info!(
                    missing = %environment.describe(),
                    via = %via,
                    "this machine cannot mount through FUSE; mounting through a protocol instead"
                );
                via
            } else {
                // Nowhere else to go: the FUSE route says what is missing.
                Via::Fuse
            };
            (via, Some(environment))
        }
        via => (via, None),
    };
    if via == Via::Fuse {
        return run_mount_fuse(args, looked).await;
    }
    proto_mount::mount(&args, via).await
}

/// Mounts the drives at `args.target` through FUSE. The host was looked at already when
/// `looked` holds what was found.
async fn run_mount_fuse(args: MountArgs, looked: Option<fuse::Environment>) -> Result<(), String> {
    let environment = match looked {
        Some(environment) => environment,
        None => fuse::check_environment(args.allow_other).await,
    };
    if !environment.ready {
        return Err(environment.describe());
    }
    info!(found = %environment.summary, "the host can mount");
    let assembled = assemble(&args.source).await?;

    // Whoever owns the mount point, the user running x-disk, owns everything in it.
    #[cfg(unix)]
    let options = FuseOptions {
        read_only: args.read_only,
        ..FuseOptions::owner_of(&args.target)
    };
    #[cfg(not(unix))]
    let options = FuseOptions {
        read_only: args.read_only,
        ..FuseOptions::default()
    };
    info!(
        target = %args.target.display(),
        drives = assembled.vfs.mounts().len(),
        read_only = args.read_only,
        "mounting the drives; stop with Ctrl-C or by unmounting the directory"
    );
    let mounts = MountOptions {
        allow_other: args.allow_other,
    };
    let mounting = fuse::mount(Arc::clone(&assembled.vfs), &args.target, &options, &mounts);
    // On a stop signal the session is already dropped here, and the platform driver unmounts.
    match until_signalled(mounting).await? {
        Some(result) => result,
        None => unmounted_by_signal().await,
    }
}

/// Runs `work` until it finishes, or until Ctrl-C or a termination signal asks the process to
/// stop. `None` then; `work` is dropped by the time this returns.
///
/// # Errors
///
/// Returns an error when the signals cannot be listened for.
#[cfg(unix)]
async fn until_signalled<T>(
    work: impl std::future::Future<Output = T>,
) -> Result<Option<T>, String> {
    use tokio::signal::unix::{signal, SignalKind};

    let mut interrupt =
        signal(SignalKind::interrupt()).map_err(|e| format!("cannot listen for Ctrl-C: {e}"))?;
    let mut terminate =
        signal(SignalKind::terminate()).map_err(|e| format!("cannot listen for SIGTERM: {e}"))?;
    tokio::select! {
        output = work => Ok(Some(output)),
        _ = interrupt.recv() => Ok(None),
        _ = terminate.recv() => Ok(None),
    }
}

#[cfg(not(unix))]
async fn until_signalled<T>(
    work: impl std::future::Future<Output = T>,
) -> Result<Option<T>, String> {
    tokio::select! {
        output = work => Ok(Some(output)),
        res = tokio::signal::ctrl_c() => {
            res.map_err(|e| format!("cannot listen for Ctrl-C: {e}"))?;
            Ok(None)
        }
    }
}

/// Gives the FUSE session a short moment to flush its background unmount after drop.
async fn unmounted_by_signal() -> Result<(), String> {
    info!("stopping the mount; the platform is given a moment to unmount");
    tokio::time::sleep(Duration::from_millis(1500)).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Bytes;
    use x_disk_core::conformance::{
        run_conformance_suite, run_copy_move_conformance, run_streaming_conformance,
    };
    use x_disk_proto_fuse::{FileType, FsError, OpenFlags, UniFuseFilesystem, VfsFuse};

    const LARGE: &[u8] = &[b' '; 4096];

    #[test]
    fn what_stands_for_the_build_follows_the_tag_the_commit_and_the_tree() {
        // On a tag, the tag is the version.
        let on_tag = described("0.1.0", "v0.2.0-0-gabc1234");
        assert_eq!(on_tag.display, "v0.2.0");
        assert_eq!(on_tag.tag.as_deref(), Some("v0.2.0"));
        assert_eq!(on_tag.commits_since_tag, Some(0));
        assert_eq!(on_tag.commit.as_deref(), Some("abc1234"));
        assert!(!on_tag.dirty);

        // Past a tag: the tag, how far past, and the commit.
        let past = described("0.1.0", "v0.2.0-5-gabc1234");
        assert_eq!(past.display, "v0.2.0-5-gabc1234");
        assert_eq!(past.commits_since_tag, Some(5));
        // A tag may have dashes of its own.
        let named = described("0.1.0", "release-2026-12-g1a2b3c4");
        assert_eq!(named.display, "release-2026-12-g1a2b3c4");
        assert_eq!(named.tag.as_deref(), Some("release-2026"));

        // A tree with changes that are not committed says so.
        let edited = described("0.1.0", "v0.2.0-0-gabc1234-dirty");
        assert_eq!(edited.display, "v0.2.0-dirty");
        assert!(edited.dirty);
        assert_eq!(edited.commits_since_tag, Some(0));
    }

    #[test]
    fn with_no_tag_to_go_by_the_version_carries_the_commit() {
        let untagged = described("0.1.0", "3f6b0f0");
        assert_eq!(untagged.display, "0.1.0+3f6b0f0");
        assert_eq!(untagged.commit.as_deref(), Some("3f6b0f0"));
        assert_eq!(
            (untagged.tag.clone(), untagged.commits_since_tag),
            (None, None)
        );
        assert!(!untagged.dirty);

        let edited = described("0.1.0", "3f6b0f0-dirty");
        assert_eq!(edited.display, "0.1.0+3f6b0f0-dirty");
        assert!(edited.dirty);

        // Built outside a checkout: the version alone.
        let outside = described("0.1.0", "");
        assert_eq!(outside.display, "0.1.0");
        assert_eq!(outside.commit, None);
        assert!(!outside.dirty);
    }

    #[test]
    fn when_the_build_was_is_written_as_utc() {
        assert_eq!(built_at(None), "1970-01-01T00:00:00Z");
        assert_eq!(built_at(Some(946_684_800)), "2000-01-01T00:00:00Z");
        // 2000 had 366 days.
        assert_eq!(
            built_at(Some(946_684_800 + 366 * 86_400 + 13 * 3600 + 61)),
            "2001-01-01T13:01:01Z"
        );
    }

    #[test]
    fn the_binary_knows_what_it_is() {
        let build = build_info();
        assert_eq!(build.version, env!("CARGO_PKG_VERSION"));
        assert!(!build.display.is_empty() && !build.built_at.is_empty());
    }

    fn response(status: AxumStatusCode, headers: &[(&'static str, &str)], body: Bytes) -> Response {
        let mut response = Response::builder()
            .status(status)
            .body(Body::from(body))
            .expect("valid response");
        for (name, value) in headers {
            response
                .headers_mut()
                .insert(*name, value.parse().expect("valid header value"));
        }
        response
    }

    fn compressible_with(status: AxumStatusCode, content_type: Option<&str>) -> bool {
        let headers: Vec<_> = content_type
            .map(|content_type| ("content-type", content_type))
            .into_iter()
            .collect();
        console_predicate().should_compress(&response(status, &headers, Bytes::from_static(LARGE)))
    }

    #[tokio::test]
    async fn console_answers_cannot_be_framed_or_mistyped() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("index.html"),
            "<!doctype html><title>x-disk</title>",
        )
        .unwrap();
        std::fs::create_dir(dir.path().join("assets")).unwrap();
        std::fs::write(dir.path().join("assets/app.js"), "console.log(1)").unwrap();
        // The handler only serves what it finds under the root it was given.
        let root = Arc::new(std::fs::canonicalize(dir.path()).unwrap());

        for (asked, mime) in [("/", "text/html"), ("/assets/app.js", "text/javascript")] {
            let response = serve_web_static(State(Arc::clone(&root)), asked.parse().unwrap()).await;
            assert_eq!(response.status(), AxumStatusCode::OK, "{asked}");
            let headers = response.headers();
            assert_eq!(headers[header::CONTENT_TYPE], mime, "{asked}");
            assert_eq!(
                headers[header::X_CONTENT_TYPE_OPTIONS],
                "nosniff",
                "{asked}"
            );
            assert_eq!(
                headers[header::CONTENT_SECURITY_POLICY],
                "frame-ancestors 'none'",
                "{asked}"
            );
            assert_eq!(headers[header::REFERRER_POLICY], "no-referrer", "{asked}");
        }
    }

    #[tokio::test]
    async fn a_failed_server_request_is_reported_without_its_address() {
        // A port nothing listens on.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);

        let client = ClientOpts {
            server: format!("http://user:SENTINEL@{addr}"),
            token: Some("SENTINEL".to_string()),
        };
        let request = build_request(
            &Client::new(),
            &client,
            Method::GET,
            "/api/v1/health?key=SENTINEL",
        );
        let error = send_empty(request, &[StatusCode::OK]).await.unwrap_err();
        assert!(
            error.starts_with("failed to connect to x-disk server: "),
            "{error}"
        );
        assert!(!error.contains("SENTINEL"), "{error}");
        assert!(!error.contains(&addr.to_string()), "{error}");
    }

    #[test]
    fn textual_payloads_are_compressed() {
        for content_type in [
            "application/json",
            "application/xml; charset=utf-8",
            "text/javascript",
            "text/css",
            "text/html; charset=utf-8",
            "application/wasm",
            "image/svg+xml",
            "application/problem+json",
        ] {
            assert!(
                compressible_with(AxumStatusCode::OK, Some(content_type)),
                "{content_type} must be compressed"
            );
        }
    }

    #[test]
    fn binary_media_event_streams_and_byte_ranges_are_untouched() {
        for content_type in [
            "text/event-stream",
            "video/mp4",
            "image/jpeg",
            "application/octet-stream",
            "application/pdf",
        ] {
            assert!(
                !compressible_with(AxumStatusCode::OK, Some(content_type)),
                "{content_type} must not be compressed"
            );
        }
        assert!(!compressible_with(AxumStatusCode::OK, None));

        let ranged = response(
            AxumStatusCode::PARTIAL_CONTENT,
            &[
                ("content-type", "text/plain"),
                ("content-range", "bytes 0-4/10"),
            ],
            Bytes::from_static(LARGE),
        );
        assert!(!console_predicate().should_compress(&ranged));
    }

    #[test]
    fn small_bodies_are_sent_as_is() {
        let mut body = vec![b'x'; MIN_COMPRESSIBLE_BYTES as usize - 1];
        let below = response(
            AxumStatusCode::OK,
            &[("content-type", "application/json")],
            Bytes::from(body.clone()),
        );
        assert!(!console_predicate().should_compress(&below));

        body.push(b'x');
        let at_threshold = response(
            AxumStatusCode::OK,
            &[("content-type", "application/json")],
            Bytes::from(body),
        );
        assert!(console_predicate().should_compress(&at_threshold));
    }

    #[test]
    fn webdav_compresses_listings_but_never_file_payloads() {
        let xml = [("content-type", "application/xml; charset=utf-8")];
        let listing = response(
            AxumStatusCode::MULTI_STATUS,
            &xml,
            Bytes::from_static(LARGE),
        );
        assert!(webdav_predicate().should_compress(&listing));

        // Files share the console's content types, so only the status tells them apart.
        for content_type in ["application/json", "text/html", "text/plain"] {
            let file = response(
                AxumStatusCode::OK,
                &[("content-type", content_type)],
                Bytes::from_static(LARGE),
            );
            assert!(
                !webdav_predicate().should_compress(&file),
                "a {content_type} file payload must stay byte-exact"
            );
        }

        let tiny_listing = response(
            AxumStatusCode::MULTI_STATUS,
            &xml,
            Bytes::from_static(b"<D:multistatus/>"),
        );
        assert!(!webdav_predicate().should_compress(&tiny_listing));
    }

    fn serve_with(extra: &[&str]) -> ServeArgs {
        let mut words = vec!["x-disk", "serve"];
        words.extend_from_slice(extra);
        match Cli::try_parse_from(words)
            .expect("the command line parses")
            .command
        {
            Commands::Serve(args) => args,
            _ => panic!("serve was asked for"),
        }
    }

    #[test]
    fn cache_settings_default_to_what_the_contract_says() {
        let args = serve_with(&[]);
        assert!(
            args.source.cache_dir.is_none(),
            "the cache stays off until a directory is given"
        );
        let config = cache_config(&args.source, Path::new("/tmp/x-disk-cache")).unwrap();
        assert_eq!(config.capacity_bytes, 1024 * 1024 * 1024);
        assert_eq!(config.block_size, 4 * 1024 * 1024);
        assert_eq!(config.read_ahead, 3);
        assert_eq!(config.identity_ttl, Duration::from_secs(30));
    }

    #[test]
    fn cache_settings_take_units() {
        let args = serve_with(&[
            "--cache-dir",
            "/var/cache/x-disk",
            "--cache-size",
            "512MB",
            "--cache-block-size",
            "1 MiB",
            "--cache-read-ahead",
            "7",
            "--cache-ttl",
            "5m",
        ]);
        assert_eq!(
            args.source.cache_dir,
            Some(PathBuf::from("/var/cache/x-disk"))
        );
        let config = cache_config(&args.source, args.source.cache_dir.as_deref().unwrap()).unwrap();
        assert_eq!(config.capacity_bytes, 512_000_000);
        assert_eq!(config.block_size, 1024 * 1024);
        assert_eq!(config.read_ahead, 7);
        assert_eq!(config.identity_ttl, Duration::from_secs(5 * 60));
    }

    #[test]
    fn sizes_and_durations_that_make_no_sense_are_refused() {
        assert_eq!(parse_size("4096").unwrap(), 4096);
        assert_eq!(parse_size("2 GiB").unwrap(), 2 << 30);
        assert_eq!(parse_size("1kb").unwrap(), 1000);
        for nonsense in ["", "abc", "-5", "1.5GiB", "1XB", "18446744073709551616TiB"] {
            assert!(parse_size(nonsense).is_err(), "{nonsense:?} is not a size");
        }
        assert_eq!(parse_duration("45").unwrap(), Duration::from_secs(45));
        assert_eq!(parse_duration("1h").unwrap(), Duration::from_secs(3600));
        for nonsense in ["", "s", "5x", "1h30m", "18446744073709551616d"] {
            assert!(
                parse_duration(nonsense).is_err(),
                "{nonsense:?} is not a duration"
            );
        }
    }

    #[test]
    fn cache_settings_that_cannot_work_stop_the_server_with_the_reason() {
        let args = serve_with(&["--cache-block-size", "1024"]);
        let err = cache_config(&args.source, Path::new("/tmp/x")).unwrap_err();
        assert!(
            err.contains("--cache-block-size") && err.contains("64KiB"),
            "{err}"
        );

        let args = serve_with(&["--cache-size", "1MiB"]);
        let err = cache_config(&args.source, Path::new("/tmp/x")).unwrap_err();
        assert!(
            err.contains("--cache-size") && err.contains("4MiB"),
            "{err}"
        );

        let args = serve_with(&["--cache-ttl", "soon"]);
        let err = cache_config(&args.source, Path::new("/tmp/x")).unwrap_err();
        assert!(err.contains("'soon'"), "{err}");
    }

    #[tokio::test]
    async fn a_drive_in_front_of_the_cache_passes_the_conformance_suites() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        fs::create_dir(&data).unwrap();
        let mut config = CacheConfig::new(root.path().join("cache"));
        config.block_size = 64 * 1024;
        let cache = BlockCache::open(config).await;
        // A local drive by hand: the daemon leaves local drives uncached, but any driver may
        // be put in front of the cache, and the real driver must still keep to the contract.
        let driver = cache.wrap(create_local_driver("under-cache", &data, false).unwrap());
        run_conformance_suite(driver.as_ref()).await;
        run_streaming_conformance(driver.as_ref()).await;
        run_copy_move_conformance(driver.as_ref()).await;
        let stats = cache.stats();
        assert_eq!(stats.errors, 0);
        assert!(stats.hits > 0);
    }

    fn mount_with(words: &[&str]) -> MountArgs {
        let mut all = vec!["x-disk", "mount", "/mnt/x-disk"];
        all.extend_from_slice(words);
        match Cli::try_parse_from(all)
            .expect("the command line parses")
            .command
        {
            Commands::Mount(args) => args,
            _ => panic!("mount was asked for"),
        }
    }

    fn source_with(words: &[String]) -> SourceArgs {
        let all: Vec<&str> = std::iter::once("x-disk")
            .chain(["mount", "/mnt/x-disk"])
            .chain(words.iter().map(String::as_str))
            .collect();
        match Cli::try_parse_from(all)
            .expect("the command line parses")
            .command
        {
            Commands::Mount(MountArgs { source, .. }) => source,
            _ => panic!("mount was asked for"),
        }
    }

    /// The filesystem of a mount over the drives `source` brings up, its staging files under
    /// `dir`.
    async fn filesystem_over(source: &SourceArgs, dir: &Path, read_only: bool) -> VfsFuse {
        let vfs = assemble(source).await.expect("the drives come up").vfs;
        VfsFuse::new(
            vfs,
            FuseOptions {
                read_only,
                spool_dir: dir.to_path_buf(),
                ..FuseOptions::default()
            },
        )
    }

    #[test]
    fn mount_takes_the_drives_from_the_same_settings_as_serve() {
        let plain = mount_with(&[]);
        assert_eq!(plain.target, PathBuf::from("/mnt/x-disk"));
        assert!(!plain.read_only && !plain.allow_other);
        assert!(
            !plain.source.no_db,
            "the database is used unless told otherwise"
        );

        let args = mount_with(&["--read-only", "--allow-other", "--cache-size", "2GiB"]);
        assert!(args.read_only && args.allow_other);
        // How the drives reach the directory is said in one word, and FUSE is asked for by default.
        assert_eq!(mount_with(&[]).via, Via::Auto);
        assert_eq!(mount_with(&["--via", "webdav"]).via, Via::Webdav);
        assert_eq!(mount_with(&["--via", "smb"]).via, Via::Smb);
        assert_eq!(mount_with(&["--via", "fuse"]).via, Via::Fuse);
        let config = cache_config(&args.source, Path::new("/tmp/x-disk-cache")).unwrap();
        assert_eq!(config.capacity_bytes, 2 * 1024 * 1024 * 1024);
    }

    #[tokio::test]
    async fn a_mount_point_that_is_not_a_directory_is_refused_at_once() {
        let dir = tempfile::TempDir::new().unwrap();
        let words = ["--no-db".to_owned()];
        let missing = MountArgs {
            target: dir.path().join("missing"),
            source: source_with(&words),
            via: Via::Auto,
            read_only: false,
            allow_other: false,
        };
        let err = run_mount(missing).await.unwrap_err();
        assert_eq!(
            err,
            format!(
                "mount point {} is not a directory; create an empty one first",
                dir.path().join("missing").display()
            )
        );

        let file = dir.path().join("file.txt");
        std::fs::write(&file, b"not a directory").unwrap();
        let misplaced = MountArgs {
            target: file.clone(),
            source: source_with(&words),
            via: Via::Auto,
            read_only: false,
            allow_other: false,
        };
        assert!(run_mount(misplaced)
            .await
            .unwrap_err()
            .starts_with("mount point "));

        // FUSE refuses to mount over a directory that holds something.
        let err = run_mount(MountArgs {
            target: dir.path().to_path_buf(),
            source: source_with(&words),
            via: Via::Auto,
            read_only: false,
            allow_other: false,
        })
        .await
        .unwrap_err();
        assert_eq!(
            err,
            format!(
                "mount point {} is not empty; FUSE only mounts on an empty directory",
                dir.path().display()
            )
        );
    }

    #[tokio::test]
    async fn the_drives_reach_a_mount_the_way_they_reach_http() {
        let dir = tempfile::TempDir::new().unwrap();
        let data = dir.path().join("data");
        std::fs::create_dir(&data).unwrap();
        std::fs::write(data.join("hello.txt"), b"Hello from the disk").unwrap();
        let words = [
            "--no-db".to_owned(),
            "--mount".to_owned(),
            format!("/data={}", data.display()),
        ];
        let filesystem =
            filesystem_over(&source_with(&words), &dir.path().join("staging"), false).await;

        let root = filesystem.getattr(Path::new("")).await.unwrap();
        assert_eq!(root.kind, FileType::Directory);
        let listed: Vec<String> = filesystem
            .readdir(Path::new(""))
            .await
            .unwrap()
            .into_iter()
            .map(|entry| entry.name)
            .collect();
        assert_eq!(
            listed,
            ["data"],
            "a drive given on the command line replaces the demo drive"
        );

        let hello = filesystem
            .open(Path::new("data/hello.txt"), OpenFlags::read_only())
            .await
            .unwrap();
        let read = filesystem
            .read(Path::new("data/hello.txt"), hello, 6, 1024)
            .await
            .unwrap();
        assert_eq!(read, b"from the disk");
        filesystem
            .release(Path::new("data/hello.txt"), hello)
            .await
            .unwrap();

        // What is written through the mount lands in the directory behind the drive.
        let creating = OpenFlags {
            write: true,
            create: true,
            truncate: true,
            ..OpenFlags::read_only()
        };
        let (note, _) = filesystem
            .create(Path::new("data/note.txt"), creating, 0o644)
            .await
            .unwrap();
        filesystem
            .write(
                Path::new("data/note.txt"),
                note,
                0,
                b"written through the mount",
            )
            .await
            .unwrap();
        filesystem
            .release(Path::new("data/note.txt"), note)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read(data.join("note.txt")).unwrap(),
            b"written through the mount"
        );
        filesystem
            .mkdir(Path::new("data/folder"), 0o755)
            .await
            .unwrap();
        assert!(data.join("folder").is_dir());
        assert!(
            std::fs::read_dir(dir.path().join("staging"))
                .unwrap()
                .next()
                .is_none(),
            "staging files leave with their handles"
        );
    }

    #[tokio::test]
    async fn a_read_only_mount_leaves_the_drive_alone() {
        let dir = tempfile::TempDir::new().unwrap();
        let data = dir.path().join("data");
        std::fs::create_dir(&data).unwrap();
        std::fs::write(data.join("hello.txt"), b"Hello").unwrap();
        let words = [
            "--no-db".to_owned(),
            "--mount".to_owned(),
            format!("/data={}", data.display()),
        ];
        let filesystem =
            filesystem_over(&source_with(&words), &dir.path().join("staging"), true).await;

        let attr = filesystem
            .getattr(Path::new("data/hello.txt"))
            .await
            .unwrap();
        assert_eq!((attr.size, attr.perm), (5, 0o444));
        assert!(matches!(
            filesystem
                .create(Path::new("data/new.txt"), OpenFlags::write_only(), 0o644)
                .await,
            Err(FsError::ReadOnly)
        ));
        assert!(matches!(
            filesystem.mkdir(Path::new("data/folder"), 0o755).await,
            Err(FsError::ReadOnly)
        ));
        assert_eq!(std::fs::read_dir(&data).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn without_any_drive_a_mount_offers_the_demo_drive() {
        let dir = tempfile::TempDir::new().unwrap();
        let words = ["--no-db".to_owned()];
        let filesystem = filesystem_over(&source_with(&words), dir.path(), false).await;
        let listed: Vec<String> = filesystem
            .readdir(Path::new(""))
            .await
            .unwrap()
            .into_iter()
            .map(|entry| entry.name)
            .collect();
        assert_eq!(listed, ["demo"]);
    }
    /// Records when the work it sits in is dropped.
    struct Session(Arc<std::sync::atomic::AtomicBool>);

    impl Drop for Session {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_stop_signal_ends_the_mount_and_the_session_is_gone_by_then() {
        use std::sync::atomic::AtomicBool;

        let dropped = Arc::new(AtomicBool::new(false));
        let session = Session(Arc::clone(&dropped));
        // A session that never ends on its own, like a mounted filesystem.
        let waiting = tokio::spawn(async move {
            let work = async {
                let _session = session;
                std::future::pending::<()>().await;
            };
            until_signalled(work).await
        });
        // The signals have to be listened for before this one is sent.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let sent = std::process::Command::new("kill")
            .args(["-TERM", &std::process::id().to_string()])
            .status();
        assert!(sent.expect("the kill command").success());
        let outcome = tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .expect("the signal ends the wait")
            .expect("the task joins")
            .expect("the signals were listened for");
        assert!(outcome.is_none());
        assert!(
            dropped.load(std::sync::atomic::Ordering::SeqCst),
            "the session was dropped before the wait returned, which is what unmounts"
        );
    }

    #[test]
    fn an_smb_address_is_a_host_and_a_port_or_a_port_alone() {
        let local: SocketAddr = "127.0.0.1:1445".parse().expect("an address");
        assert_eq!(smb_address("1445"), Ok(local));
        assert_eq!(smb_address(" 1445 "), Ok(local));
        let every: SocketAddr = "0.0.0.0:445".parse().expect("an address");
        assert_eq!(smb_address("0.0.0.0:445"), Ok(every));
        let six: SocketAddr = "[::1]:1445".parse().expect("an address");
        assert_eq!(smb_address("[::1]:1445"), Ok(six));
        for not_an_address in ["localhost:1445", "70000", "", "445:"] {
            assert!(
                smb_address(not_an_address).is_err(),
                "{not_an_address:?} is no address"
            );
        }
    }

    /// The arguments of `serve` as the command line gives them after `serve`.
    fn served(words: &[&str]) -> ServeArgs {
        let line: Vec<&str> = ["x-disk", "serve"]
            .iter()
            .copied()
            .chain(words.iter().copied())
            .collect();
        match Cli::parse_from(line) {
            Cli {
                command: Commands::Serve(args),
            } => args,
            _ => unreachable!("serve was asked for"),
        }
    }

    #[tokio::test]
    async fn smb_stays_off_until_an_address_is_given_for_it() {
        let vfs = Arc::new(VfsService::new());
        let off = served(&["--no-db"]);
        assert!(smb_gateway(&off, &vfs, None)
            .await
            .expect("nothing to set up")
            .is_none());
        // Given without a value, the gateway takes its default address.
        let asked = served(&["--no-db", "--smb-bind"]);
        assert_eq!(asked.smb_bind.as_deref(), Some("127.0.0.1:1445"));
        let asked = served(&[
            "--no-db",
            "--smb-bind",
            "0.0.0.0:445",
            "--smb-read-only",
            "--smb-share",
            "drives",
        ]);
        assert_eq!(
            (
                asked.smb_bind.as_deref(),
                asked.smb_read_only,
                asked.smb_share.as_str()
            ),
            (Some("0.0.0.0:445"), true, "drives")
        );
        assert_eq!(
            smb_share_options(&asked),
            SmbOptions {
                share: "drives".to_owned(),
                read_only: true,
                announce: false,
                leases: false
            }
        );
        // The clients get leases only when asked for them: they trade what a client sees for speed.
        let asked = served(&["--no-db", "--smb-bind", "--smb-leases"]);
        assert!(smb_share_options(&asked).leases);
    }
}
