use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use chacha20poly1305::aead::{Aead, AeadCore, KeyInit, OsRng};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use sqlx::Row;
use x_disk_spec::{
    DatabaseKind, DriverKind, ProxyProfile, ProxySummary, SecretSummary, VfsError, VfsResult,
};

#[cfg(feature = "mysql")]
use sqlx::mysql::MySqlPoolOptions;
#[cfg(feature = "postgres")]
use sqlx::postgres::PgPoolOptions;
#[cfg(feature = "sqlite")]
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
#[cfg(feature = "mysql")]
use sqlx::MySqlPool;
#[cfg(feature = "postgres")]
use sqlx::PgPool;
#[cfg(feature = "sqlite")]
use sqlx::SqlitePool;

const NONCE_LEN: usize = 24;

/// Decrypted persisted mount record loaded from the server database on startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersistedMount {
    pub mount_path: String,
    pub driver_id: String,
    pub driver_kind: DriverKind,
    pub config_json: Vec<u8>,
    pub proxy_id: Option<String>,
    pub updated_at_ms: i64,
}

/// Abstract server-side encrypted store for named secrets and persisted mount definitions.
#[async_trait]
pub trait SecretStore: Send + Sync {
    /// Returns the underlying database dialect.
    fn database_kind(&self) -> DatabaseKind;

    /// Encrypts and upserts a named secret.
    async fn put_secret(
        &self,
        key: &str,
        plaintext: &[u8],
        description: Option<&str>,
    ) -> VfsResult<SecretSummary>;

    /// Fetches and decrypts a named secret, returning `None` if not present.
    async fn get_secret(&self, key: &str) -> VfsResult<Option<Vec<u8>>>;

    /// Deletes a named secret; returns `true` if a record existed.
    async fn delete_secret(&self, key: &str) -> VfsResult<bool>;

    /// Lists secret metadata summaries without exposing secret values.
    async fn list_secrets(&self) -> VfsResult<Vec<SecretSummary>>;

    /// Encrypts and upserts a mount configuration so it survives server restarts.
    async fn save_mount(
        &self,
        mount_path: &str,
        driver_id: &str,
        driver_kind: DriverKind,
        config_plaintext: &[u8],
        proxy_id: Option<&str>,
    ) -> VfsResult<()>;

    /// Removes a persisted mount configuration; returns `true` if a record existed.
    async fn delete_mount(&self, mount_path: &str) -> VfsResult<bool>;

    /// Lists and decrypts all persisted mount configurations.
    async fn list_mounts(&self) -> VfsResult<Vec<PersistedMount>>;

    /// Encrypts and upserts a named global outbound proxy profile.
    async fn put_proxy(&self, profile: &ProxyProfile) -> VfsResult<ProxySummary>;

    /// Fetches and decrypts a named proxy profile, returning `None` if not present.
    async fn get_proxy(&self, id: &str) -> VfsResult<Option<ProxyProfile>>;

    /// Removes a persisted proxy profile; returns `true` if a record existed.
    async fn delete_proxy(&self, id: &str) -> VfsResult<bool>;

    /// Lists decrypted proxy metadata summaries without exposing raw passwords.
    async fn list_proxies(&self) -> VfsResult<Vec<ProxySummary>>;
}

/// Detects the [`DatabaseKind`] from a `sqlx`-style connection URL.
pub fn detect_database_kind(url: &str) -> VfsResult<DatabaseKind> {
    let trimmed = url.trim();
    if trimmed.starts_with("sqlite:") {
        Ok(DatabaseKind::Sqlite)
    } else if trimmed.starts_with("postgres://") || trimmed.starts_with("postgresql://") {
        Ok(DatabaseKind::Postgres)
    } else if trimmed.starts_with("mysql://") || trimmed.starts_with("mariadb://") {
        Ok(DatabaseKind::MySql)
    } else {
        Err(VfsError::InvalidPath(format!(
            "unsupported database URL scheme (expected sqlite:, postgres://, or mysql://): {trimmed}"
        )))
    }
}

enum SqlPool {
    #[cfg(feature = "sqlite")]
    Sqlite(SqlitePool),
    #[cfg(feature = "postgres")]
    Postgres(PgPool),
    #[cfg(feature = "mysql")]
    MySql(MySqlPool),
}

/// Multi-database encrypted store backed by `sqlx` (SQLite, PostgreSQL, MySQL) and
/// `XChaCha20Poly1305` AEAD encryption at rest.
pub struct SqlSecretStore {
    kind: DatabaseKind,
    pool: SqlPool,
    cipher: XChaCha20Poly1305,
}

impl SqlSecretStore {
    /// Connects to SQLite, PostgreSQL, or MySQL according to `database_url`, runs idempotent
    /// schema creation, and configures `XChaCha20Poly1305` encryption with `master_key`.
    pub async fn connect(database_url: &str, master_key: [u8; 32]) -> VfsResult<Self> {
        let kind = detect_database_kind(database_url)?;
        let pool = match kind {
            DatabaseKind::Sqlite => {
                #[cfg(feature = "sqlite")]
                {
                    let opts = SqliteConnectOptions::from_str(database_url)
                        .map_err(|e| VfsError::InvalidPath(format!("invalid sqlite URL: {e}")))?
                        .create_if_missing(true);
                    let max_conns = if database_url.contains(":memory:") {
                        1
                    } else {
                        5
                    };
                    let pool = SqlitePoolOptions::new()
                        .max_connections(max_conns)
                        .connect_with(opts)
                        .await
                        .map_err(map_sqlx_err)?;
                    SqlPool::Sqlite(pool)
                }
                #[cfg(not(feature = "sqlite"))]
                {
                    return Err(VfsError::Unsupported(
                        "sqlite support is disabled at compile time".to_string(),
                    ));
                }
            }
            DatabaseKind::Postgres => {
                #[cfg(feature = "postgres")]
                {
                    let pool = PgPoolOptions::new()
                        .max_connections(10)
                        .connect(database_url)
                        .await
                        .map_err(map_sqlx_err)?;
                    SqlPool::Postgres(pool)
                }
                #[cfg(not(feature = "postgres"))]
                {
                    return Err(VfsError::Unsupported(
                        "postgres support is disabled at compile time".to_string(),
                    ));
                }
            }
            DatabaseKind::MySql => {
                #[cfg(feature = "mysql")]
                {
                    let pool = MySqlPoolOptions::new()
                        .max_connections(10)
                        .connect(database_url)
                        .await
                        .map_err(map_sqlx_err)?;
                    SqlPool::MySql(pool)
                }
                #[cfg(not(feature = "mysql"))]
                {
                    return Err(VfsError::Unsupported(
                        "mysql support is disabled at compile time".to_string(),
                    ));
                }
            }
        };

        let store = Self {
            kind,
            pool,
            cipher: XChaCha20Poly1305::new(&master_key.into()),
        };
        store.ensure_schema().await?;
        Ok(store)
    }

    async fn ensure_schema(&self) -> VfsResult<()> {
        match &self.pool {
            #[cfg(feature = "sqlite")]
            SqlPool::Sqlite(pool) => {
                sqlx::query(
                    "CREATE TABLE IF NOT EXISTS xdisk_secrets (
                        secret_key TEXT PRIMARY KEY,
                        encrypted_value BLOB NOT NULL,
                        description TEXT,
                        updated_at_ms INTEGER NOT NULL
                    )",
                )
                .execute(pool)
                .await
                .map_err(map_sqlx_err)?;

                sqlx::query(
                    "CREATE TABLE IF NOT EXISTS xdisk_mounts (
                        mount_path TEXT PRIMARY KEY,
                        driver_id TEXT NOT NULL,
                        driver_kind TEXT NOT NULL,
                        encrypted_config BLOB NOT NULL,
                        updated_at_ms INTEGER NOT NULL
                    )",
                )
                .execute(pool)
                .await
                .map_err(map_sqlx_err)?;

                sqlx::query(
                    "CREATE TABLE IF NOT EXISTS xdisk_proxies (
                        proxy_id TEXT PRIMARY KEY,
                        encrypted_profile BLOB NOT NULL,
                        updated_at_ms INTEGER NOT NULL
                    )",
                )
                .execute(pool)
                .await
                .map_err(map_sqlx_err)?;
            }
            #[cfg(feature = "postgres")]
            SqlPool::Postgres(pool) => {
                sqlx::query(
                    "CREATE TABLE IF NOT EXISTS xdisk_secrets (
                        secret_key TEXT PRIMARY KEY,
                        encrypted_value BYTEA NOT NULL,
                        description TEXT,
                        updated_at_ms BIGINT NOT NULL
                    )",
                )
                .execute(pool)
                .await
                .map_err(map_sqlx_err)?;

                sqlx::query(
                    "CREATE TABLE IF NOT EXISTS xdisk_mounts (
                        mount_path TEXT PRIMARY KEY,
                        driver_id TEXT NOT NULL,
                        driver_kind TEXT NOT NULL,
                        encrypted_config BYTEA NOT NULL,
                        updated_at_ms BIGINT NOT NULL
                    )",
                )
                .execute(pool)
                .await
                .map_err(map_sqlx_err)?;

                sqlx::query(
                    "CREATE TABLE IF NOT EXISTS xdisk_proxies (
                        proxy_id TEXT PRIMARY KEY,
                        encrypted_profile BYTEA NOT NULL,
                        updated_at_ms BIGINT NOT NULL
                    )",
                )
                .execute(pool)
                .await
                .map_err(map_sqlx_err)?;
            }
            #[cfg(feature = "mysql")]
            SqlPool::MySql(pool) => {
                sqlx::query(
                    "CREATE TABLE IF NOT EXISTS xdisk_secrets (
                        secret_key VARCHAR(255) PRIMARY KEY,
                        encrypted_value MEDIUMBLOB NOT NULL,
                        description TEXT,
                        updated_at_ms BIGINT NOT NULL
                    )",
                )
                .execute(pool)
                .await
                .map_err(map_sqlx_err)?;

                sqlx::query(
                    "CREATE TABLE IF NOT EXISTS xdisk_mounts (
                        mount_path VARCHAR(255) PRIMARY KEY,
                        driver_id VARCHAR(255) NOT NULL,
                        driver_kind VARCHAR(64) NOT NULL,
                        encrypted_config MEDIUMBLOB NOT NULL,
                        updated_at_ms BIGINT NOT NULL
                    )",
                )
                .execute(pool)
                .await
                .map_err(map_sqlx_err)?;

                sqlx::query(
                    "CREATE TABLE IF NOT EXISTS xdisk_proxies (
                        proxy_id VARCHAR(255) PRIMARY KEY,
                        encrypted_profile MEDIUMBLOB NOT NULL,
                        updated_at_ms BIGINT NOT NULL
                    )",
                )
                .execute(pool)
                .await
                .map_err(map_sqlx_err)?;
            }
        }
        Ok(())
    }

    fn encrypt(&self, plaintext: &[u8]) -> VfsResult<Vec<u8>> {
        let nonce = XChaCha20Poly1305::generate_nonce(&mut OsRng);
        let ciphertext = self
            .cipher
            .encrypt(&nonce, plaintext)
            .map_err(|_| VfsError::Internal("credential encryption failed".to_string()))?;
        let mut blob = Vec::with_capacity(NONCE_LEN + ciphertext.len());
        blob.extend_from_slice(&nonce);
        blob.extend_from_slice(&ciphertext);
        Ok(blob)
    }

    fn decrypt(&self, blob: &[u8]) -> VfsResult<Vec<u8>> {
        if blob.len() < NONCE_LEN {
            return Err(VfsError::PermissionDenied(
                "corrupted encrypted record".to_string(),
            ));
        }
        let (nonce_bytes, ciphertext) = blob.split_at(NONCE_LEN);
        self.cipher
            .decrypt(XNonce::from_slice(nonce_bytes), ciphertext)
            .map_err(|_| VfsError::PermissionDenied("credential decryption failed".to_string()))
    }
}

#[async_trait]
impl SecretStore for SqlSecretStore {
    fn database_kind(&self) -> DatabaseKind {
        self.kind
    }

    async fn put_secret(
        &self,
        key: &str,
        plaintext: &[u8],
        description: Option<&str>,
    ) -> VfsResult<SecretSummary> {
        let encrypted = self.encrypt(plaintext)?;
        let updated_at_ms = now_ms();

        match &self.pool {
            #[cfg(feature = "sqlite")]
            SqlPool::Sqlite(pool) => {
                sqlx::query(
                    "INSERT INTO xdisk_secrets (secret_key, encrypted_value, description, updated_at_ms)
                     VALUES (?, ?, ?, ?)
                     ON CONFLICT(secret_key) DO UPDATE SET
                        encrypted_value = excluded.encrypted_value,
                        description = excluded.description,
                        updated_at_ms = excluded.updated_at_ms",
                )
                .bind(key)
                .bind(&encrypted)
                .bind(description)
                .bind(updated_at_ms)
                .execute(pool)
                .await
                .map_err(map_sqlx_err)?;
            }
            #[cfg(feature = "postgres")]
            SqlPool::Postgres(pool) => {
                sqlx::query(
                    "INSERT INTO xdisk_secrets (secret_key, encrypted_value, description, updated_at_ms)
                     VALUES ($1, $2, $3, $4)
                     ON CONFLICT(secret_key) DO UPDATE SET
                        encrypted_value = EXCLUDED.encrypted_value,
                        description = EXCLUDED.description,
                        updated_at_ms = EXCLUDED.updated_at_ms",
                )
                .bind(key)
                .bind(&encrypted)
                .bind(description)
                .bind(updated_at_ms)
                .execute(pool)
                .await
                .map_err(map_sqlx_err)?;
            }
            #[cfg(feature = "mysql")]
            SqlPool::MySql(pool) => {
                sqlx::query(
                    "INSERT INTO xdisk_secrets (secret_key, encrypted_value, description, updated_at_ms)
                     VALUES (?, ?, ?, ?)
                     ON DUPLICATE KEY UPDATE
                        encrypted_value = VALUES(encrypted_value),
                        description = VALUES(description),
                        updated_at_ms = VALUES(updated_at_ms)",
                )
                .bind(key)
                .bind(&encrypted)
                .bind(description)
                .bind(updated_at_ms)
                .execute(pool)
                .await
                .map_err(map_sqlx_err)?;
            }
        }

        Ok(SecretSummary {
            key: key.to_string(),
            description: description.map(ToString::to_string),
            updated_at_ms,
        })
    }

    async fn get_secret(&self, key: &str) -> VfsResult<Option<Vec<u8>>> {
        let blob: Option<Vec<u8>> = match &self.pool {
            #[cfg(feature = "sqlite")]
            SqlPool::Sqlite(pool) => {
                let row =
                    sqlx::query("SELECT encrypted_value FROM xdisk_secrets WHERE secret_key = ?")
                        .bind(key)
                        .fetch_optional(pool)
                        .await
                        .map_err(map_sqlx_err)?;
                match row {
                    Some(r) => Some(r.try_get("encrypted_value").map_err(map_sqlx_err)?),
                    None => None,
                }
            }
            #[cfg(feature = "postgres")]
            SqlPool::Postgres(pool) => {
                let row =
                    sqlx::query("SELECT encrypted_value FROM xdisk_secrets WHERE secret_key = $1")
                        .bind(key)
                        .fetch_optional(pool)
                        .await
                        .map_err(map_sqlx_err)?;
                match row {
                    Some(r) => Some(r.try_get("encrypted_value").map_err(map_sqlx_err)?),
                    None => None,
                }
            }
            #[cfg(feature = "mysql")]
            SqlPool::MySql(pool) => {
                let row =
                    sqlx::query("SELECT encrypted_value FROM xdisk_secrets WHERE secret_key = ?")
                        .bind(key)
                        .fetch_optional(pool)
                        .await
                        .map_err(map_sqlx_err)?;
                match row {
                    Some(r) => Some(r.try_get("encrypted_value").map_err(map_sqlx_err)?),
                    None => None,
                }
            }
        };

        blob.map(|b| self.decrypt(&b)).transpose()
    }

    async fn delete_secret(&self, key: &str) -> VfsResult<bool> {
        let affected = match &self.pool {
            #[cfg(feature = "sqlite")]
            SqlPool::Sqlite(pool) => sqlx::query("DELETE FROM xdisk_secrets WHERE secret_key = ?")
                .bind(key)
                .execute(pool)
                .await
                .map_err(map_sqlx_err)?
                .rows_affected(),
            #[cfg(feature = "postgres")]
            SqlPool::Postgres(pool) => {
                sqlx::query("DELETE FROM xdisk_secrets WHERE secret_key = $1")
                    .bind(key)
                    .execute(pool)
                    .await
                    .map_err(map_sqlx_err)?
                    .rows_affected()
            }
            #[cfg(feature = "mysql")]
            SqlPool::MySql(pool) => sqlx::query("DELETE FROM xdisk_secrets WHERE secret_key = ?")
                .bind(key)
                .execute(pool)
                .await
                .map_err(map_sqlx_err)?
                .rows_affected(),
        };
        Ok(affected > 0)
    }

    async fn list_secrets(&self) -> VfsResult<Vec<SecretSummary>> {
        let sql = "SELECT secret_key, description, updated_at_ms FROM xdisk_secrets ORDER BY secret_key ASC";
        let mut out = Vec::new();
        match &self.pool {
            #[cfg(feature = "sqlite")]
            SqlPool::Sqlite(pool) => {
                let rows = sqlx::query(sql)
                    .fetch_all(pool)
                    .await
                    .map_err(map_sqlx_err)?;
                for row in rows {
                    out.push(SecretSummary {
                        key: row.try_get("secret_key").map_err(map_sqlx_err)?,
                        description: row.try_get("description").map_err(map_sqlx_err)?,
                        updated_at_ms: row.try_get("updated_at_ms").map_err(map_sqlx_err)?,
                    });
                }
            }
            #[cfg(feature = "postgres")]
            SqlPool::Postgres(pool) => {
                let rows = sqlx::query(sql)
                    .fetch_all(pool)
                    .await
                    .map_err(map_sqlx_err)?;
                for row in rows {
                    out.push(SecretSummary {
                        key: row.try_get("secret_key").map_err(map_sqlx_err)?,
                        description: row.try_get("description").map_err(map_sqlx_err)?,
                        updated_at_ms: row.try_get("updated_at_ms").map_err(map_sqlx_err)?,
                    });
                }
            }
            #[cfg(feature = "mysql")]
            SqlPool::MySql(pool) => {
                let rows = sqlx::query(sql)
                    .fetch_all(pool)
                    .await
                    .map_err(map_sqlx_err)?;
                for row in rows {
                    out.push(SecretSummary {
                        key: row.try_get("secret_key").map_err(map_sqlx_err)?,
                        description: row.try_get("description").map_err(map_sqlx_err)?,
                        updated_at_ms: row.try_get("updated_at_ms").map_err(map_sqlx_err)?,
                    });
                }
            }
        }
        Ok(out)
    }

    async fn save_mount(
        &self,
        mount_path: &str,
        driver_id: &str,
        driver_kind: DriverKind,
        config_plaintext: &[u8],
        proxy_id: Option<&str>,
    ) -> VfsResult<()> {
        let encoded_payload = match proxy_id {
            Some(pid) => {
                let config_val: serde_json::Value = serde_json::from_slice(config_plaintext)
                    .map_err(|e| VfsError::Internal(format!("invalid mount config JSON: {e}")))?;
                let env = serde_json::json!({
                    "x_disk_mount_envelope": 1,
                    "config": config_val,
                    "proxy_id": pid,
                });
                serde_json::to_vec(&env).map_err(|e| {
                    VfsError::Internal(format!("failed to encode mount envelope: {e}"))
                })?
            }
            None => config_plaintext.to_vec(),
        };
        let encrypted = self.encrypt(&encoded_payload)?;
        let kind_str = driver_kind_to_str(driver_kind)?;
        let updated_at_ms = now_ms();

        match &self.pool {
            #[cfg(feature = "sqlite")]
            SqlPool::Sqlite(pool) => {
                sqlx::query(
                    "INSERT INTO xdisk_mounts (mount_path, driver_id, driver_kind, encrypted_config, updated_at_ms)
                     VALUES (?, ?, ?, ?, ?)
                     ON CONFLICT(mount_path) DO UPDATE SET
                        driver_id = excluded.driver_id,
                        driver_kind = excluded.driver_kind,
                        encrypted_config = excluded.encrypted_config,
                        updated_at_ms = excluded.updated_at_ms",
                )
                .bind(mount_path)
                .bind(driver_id)
                .bind(&kind_str)
                .bind(&encrypted)
                .bind(updated_at_ms)
                .execute(pool)
                .await
                .map_err(map_sqlx_err)?;
            }
            #[cfg(feature = "postgres")]
            SqlPool::Postgres(pool) => {
                sqlx::query(
                    "INSERT INTO xdisk_mounts (mount_path, driver_id, driver_kind, encrypted_config, updated_at_ms)
                     VALUES ($1, $2, $3, $4, $5)
                     ON CONFLICT(mount_path) DO UPDATE SET
                        driver_id = EXCLUDED.driver_id,
                        driver_kind = EXCLUDED.driver_kind,
                        encrypted_config = EXCLUDED.encrypted_config,
                        updated_at_ms = EXCLUDED.updated_at_ms",
                )
                .bind(mount_path)
                .bind(driver_id)
                .bind(&kind_str)
                .bind(&encrypted)
                .bind(updated_at_ms)
                .execute(pool)
                .await
                .map_err(map_sqlx_err)?;
            }
            #[cfg(feature = "mysql")]
            SqlPool::MySql(pool) => {
                sqlx::query(
                    "INSERT INTO xdisk_mounts (mount_path, driver_id, driver_kind, encrypted_config, updated_at_ms)
                     VALUES (?, ?, ?, ?, ?)
                     ON DUPLICATE KEY UPDATE
                        driver_id = VALUES(driver_id),
                        driver_kind = VALUES(driver_kind),
                        encrypted_config = VALUES(encrypted_config),
                        updated_at_ms = VALUES(updated_at_ms)",
                )
                .bind(mount_path)
                .bind(driver_id)
                .bind(&kind_str)
                .bind(&encrypted)
                .bind(updated_at_ms)
                .execute(pool)
                .await
                .map_err(map_sqlx_err)?;
            }
        }
        Ok(())
    }

    async fn delete_mount(&self, mount_path: &str) -> VfsResult<bool> {
        let affected = match &self.pool {
            #[cfg(feature = "sqlite")]
            SqlPool::Sqlite(pool) => sqlx::query("DELETE FROM xdisk_mounts WHERE mount_path = ?")
                .bind(mount_path)
                .execute(pool)
                .await
                .map_err(map_sqlx_err)?
                .rows_affected(),
            #[cfg(feature = "postgres")]
            SqlPool::Postgres(pool) => {
                sqlx::query("DELETE FROM xdisk_mounts WHERE mount_path = $1")
                    .bind(mount_path)
                    .execute(pool)
                    .await
                    .map_err(map_sqlx_err)?
                    .rows_affected()
            }
            #[cfg(feature = "mysql")]
            SqlPool::MySql(pool) => sqlx::query("DELETE FROM xdisk_mounts WHERE mount_path = ?")
                .bind(mount_path)
                .execute(pool)
                .await
                .map_err(map_sqlx_err)?
                .rows_affected(),
        };
        Ok(affected > 0)
    }

    async fn list_mounts(&self) -> VfsResult<Vec<PersistedMount>> {
        let sql = "SELECT mount_path, driver_id, driver_kind, encrypted_config, updated_at_ms FROM xdisk_mounts ORDER BY mount_path ASC";
        let mut raw_rows: Vec<(String, String, String, Vec<u8>, i64)> = Vec::new();
        match &self.pool {
            #[cfg(feature = "sqlite")]
            SqlPool::Sqlite(pool) => {
                let rows = sqlx::query(sql)
                    .fetch_all(pool)
                    .await
                    .map_err(map_sqlx_err)?;
                for row in rows {
                    raw_rows.push((
                        row.try_get("mount_path").map_err(map_sqlx_err)?,
                        row.try_get("driver_id").map_err(map_sqlx_err)?,
                        row.try_get("driver_kind").map_err(map_sqlx_err)?,
                        row.try_get("encrypted_config").map_err(map_sqlx_err)?,
                        row.try_get("updated_at_ms").map_err(map_sqlx_err)?,
                    ));
                }
            }
            #[cfg(feature = "postgres")]
            SqlPool::Postgres(pool) => {
                let rows = sqlx::query(sql)
                    .fetch_all(pool)
                    .await
                    .map_err(map_sqlx_err)?;
                for row in rows {
                    raw_rows.push((
                        row.try_get("mount_path").map_err(map_sqlx_err)?,
                        row.try_get("driver_id").map_err(map_sqlx_err)?,
                        row.try_get("driver_kind").map_err(map_sqlx_err)?,
                        row.try_get("encrypted_config").map_err(map_sqlx_err)?,
                        row.try_get("updated_at_ms").map_err(map_sqlx_err)?,
                    ));
                }
            }
            #[cfg(feature = "mysql")]
            SqlPool::MySql(pool) => {
                let rows = sqlx::query(sql)
                    .fetch_all(pool)
                    .await
                    .map_err(map_sqlx_err)?;
                for row in rows {
                    raw_rows.push((
                        row.try_get("mount_path").map_err(map_sqlx_err)?,
                        row.try_get("driver_id").map_err(map_sqlx_err)?,
                        row.try_get("driver_kind").map_err(map_sqlx_err)?,
                        row.try_get("encrypted_config").map_err(map_sqlx_err)?,
                        row.try_get("updated_at_ms").map_err(map_sqlx_err)?,
                    ));
                }
            }
        }

        let mut out = Vec::with_capacity(raw_rows.len());
        for (mount_path, driver_id, kind_str, encrypted, updated_at_ms) in raw_rows {
            let decrypted = self.decrypt(&encrypted)?;
            let driver_kind = str_to_driver_kind(&kind_str)?;
            let (config_json, proxy_id) =
                match serde_json::from_slice::<serde_json::Value>(&decrypted) {
                    Ok(val)
                        if val.get("x_disk_mount_envelope").and_then(|v| v.as_u64()) == Some(1) =>
                    {
                        let inner_cfg = val
                            .get("config")
                            .cloned()
                            .unwrap_or(serde_json::Value::Null);
                        let bytes = serde_json::to_vec(&inner_cfg).map_err(|e| {
                            VfsError::Internal(format!("failed to decode mount envelope: {e}"))
                        })?;
                        let pid = val
                            .get("proxy_id")
                            .and_then(|v| v.as_str())
                            .map(str::to_string);
                        (bytes, pid)
                    }
                    _ => (decrypted, None),
                };
            out.push(PersistedMount {
                mount_path,
                driver_id,
                driver_kind,
                config_json,
                proxy_id,
                updated_at_ms,
            });
        }
        Ok(out)
    }

    async fn put_proxy(&self, profile: &ProxyProfile) -> VfsResult<ProxySummary> {
        profile.validate()?;
        let mut stored = profile.clone();
        stored.id = stored.id.trim().to_string();
        stored.name = stored.name.trim().to_string();
        stored.host = stored.host.trim().to_string();
        stored.updated_at_ms = now_ms();

        let plaintext = serde_json::to_vec(&stored.to_unredacted_json())
            .map_err(|e| VfsError::Internal(format!("failed to encode proxy profile: {e}")))?;
        let encrypted = self.encrypt(&plaintext)?;

        match &self.pool {
            #[cfg(feature = "sqlite")]
            SqlPool::Sqlite(pool) => {
                sqlx::query(
                    "INSERT INTO xdisk_proxies (proxy_id, encrypted_profile, updated_at_ms)
                     VALUES (?, ?, ?)
                     ON CONFLICT(proxy_id) DO UPDATE SET
                        encrypted_profile = excluded.encrypted_profile,
                        updated_at_ms = excluded.updated_at_ms",
                )
                .bind(&stored.id)
                .bind(&encrypted)
                .bind(stored.updated_at_ms)
                .execute(pool)
                .await
                .map_err(map_sqlx_err)?;
            }
            #[cfg(feature = "postgres")]
            SqlPool::Postgres(pool) => {
                sqlx::query(
                    "INSERT INTO xdisk_proxies (proxy_id, encrypted_profile, updated_at_ms)
                     VALUES ($1, $2, $3)
                     ON CONFLICT(proxy_id) DO UPDATE SET
                        encrypted_profile = EXCLUDED.encrypted_profile,
                        updated_at_ms = EXCLUDED.updated_at_ms",
                )
                .bind(&stored.id)
                .bind(&encrypted)
                .bind(stored.updated_at_ms)
                .execute(pool)
                .await
                .map_err(map_sqlx_err)?;
            }
            #[cfg(feature = "mysql")]
            SqlPool::MySql(pool) => {
                sqlx::query(
                    "INSERT INTO xdisk_proxies (proxy_id, encrypted_profile, updated_at_ms)
                     VALUES (?, ?, ?)
                     ON DUPLICATE KEY UPDATE
                        encrypted_profile = VALUES(encrypted_profile),
                        updated_at_ms = VALUES(updated_at_ms)",
                )
                .bind(&stored.id)
                .bind(&encrypted)
                .bind(stored.updated_at_ms)
                .execute(pool)
                .await
                .map_err(map_sqlx_err)?;
            }
        }

        Ok(stored.to_summary())
    }

    async fn get_proxy(&self, id: &str) -> VfsResult<Option<ProxyProfile>> {
        let blob: Option<(Vec<u8>, i64)> = match &self.pool {
            #[cfg(feature = "sqlite")]
            SqlPool::Sqlite(pool) => {
                let row = sqlx::query(
                    "SELECT encrypted_profile, updated_at_ms FROM xdisk_proxies WHERE proxy_id = ?",
                )
                .bind(id)
                .fetch_optional(pool)
                .await
                .map_err(map_sqlx_err)?;
                match row {
                    Some(r) => Some((
                        r.try_get("encrypted_profile").map_err(map_sqlx_err)?,
                        r.try_get("updated_at_ms").map_err(map_sqlx_err)?,
                    )),
                    None => None,
                }
            }
            #[cfg(feature = "postgres")]
            SqlPool::Postgres(pool) => {
                let row = sqlx::query(
                    "SELECT encrypted_profile, updated_at_ms FROM xdisk_proxies WHERE proxy_id = $1",
                )
                .bind(id)
                .fetch_optional(pool)
                .await
                .map_err(map_sqlx_err)?;
                match row {
                    Some(r) => Some((
                        r.try_get("encrypted_profile").map_err(map_sqlx_err)?,
                        r.try_get("updated_at_ms").map_err(map_sqlx_err)?,
                    )),
                    None => None,
                }
            }
            #[cfg(feature = "mysql")]
            SqlPool::MySql(pool) => {
                let row = sqlx::query(
                    "SELECT encrypted_profile, updated_at_ms FROM xdisk_proxies WHERE proxy_id = ?",
                )
                .bind(id)
                .fetch_optional(pool)
                .await
                .map_err(map_sqlx_err)?;
                match row {
                    Some(r) => Some((
                        r.try_get("encrypted_profile").map_err(map_sqlx_err)?,
                        r.try_get("updated_at_ms").map_err(map_sqlx_err)?,
                    )),
                    None => None,
                }
            }
        };

        let Some((encrypted, updated_at_ms)) = blob else {
            return Ok(None);
        };
        let plaintext = self.decrypt(&encrypted)?;
        let mut profile: ProxyProfile = serde_json::from_slice(&plaintext)
            .map_err(|e| VfsError::Internal(format!("failed to decode proxy profile: {e}")))?;
        profile.updated_at_ms = updated_at_ms;
        Ok(Some(profile))
    }

    async fn delete_proxy(&self, id: &str) -> VfsResult<bool> {
        let affected = match &self.pool {
            #[cfg(feature = "sqlite")]
            SqlPool::Sqlite(pool) => sqlx::query("DELETE FROM xdisk_proxies WHERE proxy_id = ?")
                .bind(id)
                .execute(pool)
                .await
                .map_err(map_sqlx_err)?
                .rows_affected(),
            #[cfg(feature = "postgres")]
            SqlPool::Postgres(pool) => sqlx::query("DELETE FROM xdisk_proxies WHERE proxy_id = $1")
                .bind(id)
                .execute(pool)
                .await
                .map_err(map_sqlx_err)?
                .rows_affected(),
            #[cfg(feature = "mysql")]
            SqlPool::MySql(pool) => sqlx::query("DELETE FROM xdisk_proxies WHERE proxy_id = ?")
                .bind(id)
                .execute(pool)
                .await
                .map_err(map_sqlx_err)?
                .rows_affected(),
        };
        Ok(affected > 0)
    }

    async fn list_proxies(&self) -> VfsResult<Vec<ProxySummary>> {
        let sql =
            "SELECT encrypted_profile, updated_at_ms FROM xdisk_proxies ORDER BY proxy_id ASC";
        let mut raw_rows: Vec<(Vec<u8>, i64)> = Vec::new();
        match &self.pool {
            #[cfg(feature = "sqlite")]
            SqlPool::Sqlite(pool) => {
                let rows = sqlx::query(sql)
                    .fetch_all(pool)
                    .await
                    .map_err(map_sqlx_err)?;
                for row in rows {
                    raw_rows.push((
                        row.try_get("encrypted_profile").map_err(map_sqlx_err)?,
                        row.try_get("updated_at_ms").map_err(map_sqlx_err)?,
                    ));
                }
            }
            #[cfg(feature = "postgres")]
            SqlPool::Postgres(pool) => {
                let rows = sqlx::query(sql)
                    .fetch_all(pool)
                    .await
                    .map_err(map_sqlx_err)?;
                for row in rows {
                    raw_rows.push((
                        row.try_get("encrypted_profile").map_err(map_sqlx_err)?,
                        row.try_get("updated_at_ms").map_err(map_sqlx_err)?,
                    ));
                }
            }
            #[cfg(feature = "mysql")]
            SqlPool::MySql(pool) => {
                let rows = sqlx::query(sql)
                    .fetch_all(pool)
                    .await
                    .map_err(map_sqlx_err)?;
                for row in rows {
                    raw_rows.push((
                        row.try_get("encrypted_profile").map_err(map_sqlx_err)?,
                        row.try_get("updated_at_ms").map_err(map_sqlx_err)?,
                    ));
                }
            }
        }

        let mut out = Vec::with_capacity(raw_rows.len());
        for (encrypted, updated_at_ms) in raw_rows {
            let plaintext = self.decrypt(&encrypted)?;
            let mut profile: ProxyProfile = serde_json::from_slice(&plaintext)
                .map_err(|e| VfsError::Internal(format!("failed to decode proxy profile: {e}")))?;
            profile.updated_at_ms = updated_at_ms;
            out.push(profile.to_summary());
        }
        Ok(out)
    }
}

fn driver_kind_to_str(kind: DriverKind) -> VfsResult<String> {
    serde_json::to_value(kind)
        .ok()
        .and_then(|v| v.as_str().map(ToString::to_string))
        .ok_or_else(|| VfsError::Internal("failed to serialize DriverKind".to_string()))
}

fn str_to_driver_kind(raw: &str) -> VfsResult<DriverKind> {
    serde_json::from_value(serde_json::Value::String(raw.to_string()))
        .map_err(|e| VfsError::Internal(format!("invalid stored driver_kind '{raw}': {e}")))
}

fn map_sqlx_err(err: sqlx::Error) -> VfsError {
    VfsError::Internal(format!("database error: {err}"))
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use crate::vault::derive_master_key;

    use super::*;

    #[test]
    fn detect_database_kind_parses_all_supported_schemes() {
        assert_eq!(
            detect_database_kind("sqlite://x-disk.db?mode=rwc").unwrap(),
            DatabaseKind::Sqlite
        );
        assert_eq!(
            detect_database_kind("sqlite::memory:").unwrap(),
            DatabaseKind::Sqlite
        );
        assert_eq!(
            detect_database_kind("postgres://user:pass@localhost:5432/xdisk").unwrap(),
            DatabaseKind::Postgres
        );
        assert_eq!(
            detect_database_kind("postgresql://localhost/xdisk").unwrap(),
            DatabaseKind::Postgres
        );
        assert_eq!(
            detect_database_kind("mysql://user:pass@localhost:3306/xdisk").unwrap(),
            DatabaseKind::MySql
        );
        assert_eq!(
            detect_database_kind("mariadb://localhost/xdisk").unwrap(),
            DatabaseKind::MySql
        );
        assert!(matches!(
            detect_database_kind("redis://localhost:6379"),
            Err(VfsError::InvalidPath(_))
        ));
    }

    #[tokio::test]
    async fn sqlite_file_store_encrypts_secrets_and_mounts_with_zero_plaintext_on_disk() {
        let dir = tempdir().expect("tempdir");
        let db_path = dir.path().join("x-disk-test.db");
        let db_url = format!("sqlite://{}?mode=rwc", db_path.display());

        let right_key = derive_master_key("correct-master-passphrase");
        let wrong_key = derive_master_key("wrong-master-passphrase");

        let secret_val = b"r2-secret-access-key-never-plaintext";
        let mount_cfg = br#"{"kind":"s3","secret_access_key":"inline-secret-value"}"#;

        let store = SqlSecretStore::connect(&db_url, right_key)
            .await
            .expect("connect sqlite store");
        assert_eq!(store.database_kind(), DatabaseKind::Sqlite);

        let summary = store
            .put_secret("r2-main", secret_val, Some("Cloudflare R2 secret"))
            .await
            .expect("put_secret");
        assert_eq!(summary.key, "r2-main");
        assert_eq!(
            store.get_secret("r2-main").await.unwrap(),
            Some(secret_val.to_vec())
        );

        store
            .save_mount("/r2", "s3-r2", DriverKind::S3, mount_cfg, None)
            .await
            .expect("save_mount");

        let mounts = store.list_mounts().await.expect("list_mounts");
        assert_eq!(mounts.len(), 1);
        assert_eq!(mounts[0].mount_path, "/r2");
        assert_eq!(mounts[0].config_json, mount_cfg);
        drop(store);

        // Scan raw sqlite database bytes to confirm no plaintext secrets landed on disk.
        let raw_bytes = std::fs::read(&db_path).expect("read sqlite file");
        assert!(!raw_bytes.windows(secret_val.len()).any(|w| w == secret_val));
        assert!(!raw_bytes
            .windows(b"inline-secret-value".len())
            .any(|w| w == b"inline-secret-value"));

        // Wrong master key must fail AEAD verification.
        let bad_store = SqlSecretStore::connect(&db_url, wrong_key)
            .await
            .expect("open db with wrong key");
        let err = bad_store
            .get_secret("r2-main")
            .await
            .expect_err("wrong key must fail decryption");
        assert!(matches!(err, VfsError::PermissionDenied(_)));
        let mount_err = bad_store
            .list_mounts()
            .await
            .expect_err("wrong key must fail mount decryption");
        assert!(matches!(mount_err, VfsError::PermissionDenied(_)));
        drop(bad_store);

        // Delete secret & mount with correct key.
        let reopened = SqlSecretStore::connect(&db_url, right_key)
            .await
            .expect("reopen");
        assert!(reopened.delete_mount("/r2").await.unwrap());
        assert!(reopened.list_mounts().await.unwrap().is_empty());
        assert!(reopened.delete_secret("r2-main").await.unwrap());
        assert!(reopened.list_secrets().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn sqlite_memory_store_round_trip() {
        let store = SqlSecretStore::connect("sqlite::memory:", derive_master_key("mem-key"))
            .await
            .expect("connect memory sqlite");
        store
            .put_secret("gdrive-refresh", b"tok-123", None)
            .await
            .unwrap();
        assert_eq!(
            store.get_secret("gdrive-refresh").await.unwrap(),
            Some(b"tok-123".to_vec())
        );
        assert_eq!(store.list_secrets().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn sqlite_file_store_encrypts_proxies_and_mount_proxy_binding() {
        let dir = tempdir().expect("tempdir");
        let db_path = dir.path().join("x-disk-proxy.db");
        let db_url = format!("sqlite://{}?mode=rwc", db_path.display());

        let right_key = derive_master_key("proxy-master-key");
        let wrong_key = derive_master_key("wrong-proxy-master-key");
        let proxy_password = b"super-secret-socks-password";

        let store = SqlSecretStore::connect(&db_url, right_key)
            .await
            .expect("connect sqlite store");

        let profile = ProxyProfile {
            id: "hk-socks".to_string(),
            name: "HK SOCKS5h".to_string(),
            protocol: x_disk_spec::ProxyProtocol::Socks5h,
            host: "127.0.0.1".to_string(),
            port: 1080,
            username: Some("proxy-user".to_string()),
            password: Some(x_disk_spec::SecretString::new(
                "super-secret-socks-password",
            )),
            no_proxy: Some("localhost".to_string()),
            description: Some("Google Drive tunnel".to_string()),
            updated_at_ms: 0,
        };
        let summary = store.put_proxy(&profile).await.expect("put_proxy");
        assert_eq!(summary.id, "hk-socks");
        assert!(summary.has_password);
        assert_eq!(summary.endpoint, "socks5h://127.0.0.1:1080");

        let fetched = store.get_proxy("hk-socks").await.unwrap().unwrap();
        assert_eq!(
            fetched.password.as_ref().unwrap().expose_secret(),
            "super-secret-socks-password"
        );
        assert_eq!(store.list_proxies().await.unwrap().len(), 1);

        let mount_cfg = br#"{"kind":"g_drive","client_id":"cid"}"#;
        store
            .save_mount(
                "/gdrive",
                "gd-1",
                DriverKind::GDrive,
                mount_cfg,
                Some("hk-socks"),
            )
            .await
            .expect("save_mount with proxy");
        let mounts = store.list_mounts().await.unwrap();
        assert_eq!(mounts.len(), 1);
        assert_eq!(mounts[0].proxy_id.as_deref(), Some("hk-socks"));
        let decoded_cfg: serde_json::Value =
            serde_json::from_slice(&mounts[0].config_json).unwrap();
        assert_eq!(decoded_cfg["kind"], "g_drive");
        assert_eq!(decoded_cfg["client_id"], "cid");
        drop(store);

        let raw_bytes = std::fs::read(&db_path).expect("read sqlite file");
        assert!(!raw_bytes
            .windows(proxy_password.len())
            .any(|w| w == proxy_password));

        let bad_store = SqlSecretStore::connect(&db_url, wrong_key).await.unwrap();
        assert!(matches!(
            bad_store.get_proxy("hk-socks").await,
            Err(VfsError::PermissionDenied(_))
        ));
        drop(bad_store);

        let reopened = SqlSecretStore::connect(&db_url, right_key).await.unwrap();
        assert!(reopened.delete_proxy("hk-socks").await.unwrap());
        assert!(reopened.list_proxies().await.unwrap().is_empty());
    }

    #[tokio::test]
    #[ignore = "requires live PostgreSQL instance via X_DISK_TEST_POSTGRES_URL"]
    async fn postgres_store_live_round_trip() {
        let url = std::env::var("X_DISK_TEST_POSTGRES_URL")
            .expect("X_DISK_TEST_POSTGRES_URL must be set");
        let store = SqlSecretStore::connect(&url, derive_master_key("pg-test-key"))
            .await
            .expect("connect postgres");
        assert_eq!(store.database_kind(), DatabaseKind::Postgres);
        store
            .put_secret("live-pg-test", b"pg-secret", Some("live test"))
            .await
            .unwrap();
        assert_eq!(
            store.get_secret("live-pg-test").await.unwrap(),
            Some(b"pg-secret".to_vec())
        );
        assert!(store.delete_secret("live-pg-test").await.unwrap());
    }

    #[tokio::test]
    #[ignore = "requires live MySQL instance via X_DISK_TEST_MYSQL_URL"]
    async fn mysql_store_live_round_trip() {
        let url =
            std::env::var("X_DISK_TEST_MYSQL_URL").expect("X_DISK_TEST_MYSQL_URL must be set");
        let store = SqlSecretStore::connect(&url, derive_master_key("mysql-test-key"))
            .await
            .expect("connect mysql");
        assert_eq!(store.database_kind(), DatabaseKind::MySql);
        store
            .put_secret("live-mysql-test", b"mysql-secret", Some("live test"))
            .await
            .unwrap();
        assert_eq!(
            store.get_secret("live-mysql-test").await.unwrap(),
            Some(b"mysql-secret".to_vec())
        );
        assert!(store.delete_secret("live-mysql-test").await.unwrap());
    }
}
