use std::path::Path;

use chacha20poly1305::aead::{Aead, AeadCore, KeyInit, OsRng};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use redb::{Database, ReadableTable, TableDefinition};
use sha2::{Digest, Sha256};
use x_disk_spec::{VfsError, VfsResult};

const SECRETS_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("secrets");
const NONCE_LEN: usize = 24;

/// Derives a 256-bit master key from an operator passphrase via SHA-256.
pub fn derive_master_key(passphrase: &str) -> [u8; 32] {
    let digest = Sha256::digest(passphrase.as_bytes());
    let mut key = [0u8; 32];
    key.copy_from_slice(&digest);
    key
}

/// Encrypted credential store backed by embedded `redb` and `XChaCha20Poly1305` AEAD.
/// Plaintext secrets are never persisted to disk.
pub struct CredentialVault {
    db: Database,
    cipher: XChaCha20Poly1305,
}

impl CredentialVault {
    /// Opens or creates a `redb` credential database at `db_path` and initializes the secrets table.
    pub fn open(db_path: impl AsRef<Path>, master_key: [u8; 32]) -> VfsResult<Self> {
        let db = Database::create(db_path.as_ref())
            .map_err(|e| VfsError::Internal(format!("failed to open credential vault: {e}")))?;
        let write_txn = db
            .begin_write()
            .map_err(|e| VfsError::Internal(format!("failed to begin vault init txn: {e}")))?;
        {
            let _ = write_txn
                .open_table(SECRETS_TABLE)
                .map_err(|e| VfsError::Internal(format!("failed to create secrets table: {e}")))?;
        }
        write_txn
            .commit()
            .map_err(|e| VfsError::Internal(format!("failed to commit vault init txn: {e}")))?;

        let cipher = XChaCha20Poly1305::new(&master_key.into());
        Ok(Self { db, cipher })
    }

    /// Encrypts `plaintext` with a fresh random 24-byte nonce and stores `nonce || ciphertext`.
    pub fn put_secret(&self, key: &str, plaintext: &[u8]) -> VfsResult<()> {
        let nonce = XChaCha20Poly1305::generate_nonce(&mut OsRng);
        let ciphertext = self
            .cipher
            .encrypt(&nonce, plaintext)
            .map_err(|_| VfsError::Internal("credential encryption failed".to_string()))?;

        let mut blob = Vec::with_capacity(NONCE_LEN + ciphertext.len());
        blob.extend_from_slice(&nonce);
        blob.extend_from_slice(&ciphertext);

        let write_txn = self
            .db
            .begin_write()
            .map_err(|e| VfsError::Internal(format!("vault write txn error: {e}")))?;
        {
            let mut table = write_txn
                .open_table(SECRETS_TABLE)
                .map_err(|e| VfsError::Internal(format!("vault open table error: {e}")))?;
            table
                .insert(key, blob.as_slice())
                .map_err(|e| VfsError::Internal(format!("vault insert error: {e}")))?;
        }
        write_txn
            .commit()
            .map_err(|e| VfsError::Internal(format!("vault commit error: {e}")))?;
        Ok(())
    }

    /// Reads and decrypts the secret stored under `key`, returning `None` if absent.
    pub fn get_secret(&self, key: &str) -> VfsResult<Option<Vec<u8>>> {
        let read_txn = self
            .db
            .begin_read()
            .map_err(|e| VfsError::Internal(format!("vault read txn error: {e}")))?;
        let table = read_txn
            .open_table(SECRETS_TABLE)
            .map_err(|e| VfsError::Internal(format!("vault open table error: {e}")))?;
        let Some(guard) = table
            .get(key)
            .map_err(|e| VfsError::Internal(format!("vault read error: {e}")))?
        else {
            return Ok(None);
        };

        let blob = guard.value();
        if blob.len() < NONCE_LEN {
            return Err(VfsError::PermissionDenied(
                "corrupted credential record".to_string(),
            ));
        }
        let (nonce_bytes, ciphertext) = blob.split_at(NONCE_LEN);
        let plaintext = self
            .cipher
            .decrypt(XNonce::from_slice(nonce_bytes), ciphertext)
            .map_err(|_| VfsError::PermissionDenied("credential decryption failed".to_string()))?;
        Ok(Some(plaintext))
    }

    /// Deletes the secret stored under `key`. Returns `true` if a record existed.
    pub fn delete_secret(&self, key: &str) -> VfsResult<bool> {
        let write_txn = self
            .db
            .begin_write()
            .map_err(|e| VfsError::Internal(format!("vault write txn error: {e}")))?;
        let existed = {
            let mut table = write_txn
                .open_table(SECRETS_TABLE)
                .map_err(|e| VfsError::Internal(format!("vault open table error: {e}")))?;
            let removed = table
                .remove(key)
                .map_err(|e| VfsError::Internal(format!("vault remove error: {e}")))?;
            removed.is_some()
        };
        write_txn
            .commit()
            .map_err(|e| VfsError::Internal(format!("vault commit error: {e}")))?;
        Ok(existed)
    }

    /// Lists all stored secret keys without decrypting values.
    pub fn list_keys(&self) -> VfsResult<Vec<String>> {
        let read_txn = self
            .db
            .begin_read()
            .map_err(|e| VfsError::Internal(format!("vault read txn error: {e}")))?;
        let table = read_txn
            .open_table(SECRETS_TABLE)
            .map_err(|e| VfsError::Internal(format!("vault open table error: {e}")))?;
        let mut keys = Vec::new();
        let iter = table
            .iter()
            .map_err(|e| VfsError::Internal(format!("vault iter error: {e}")))?;
        for entry in iter {
            let (k, _) =
                entry.map_err(|e| VfsError::Internal(format!("vault iter item error: {e}")))?;
            keys.push(k.value().to_string());
        }
        Ok(keys)
    }
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn vault_round_trip_no_plaintext_on_disk_and_wrong_key_fails() {
        let dir = tempdir().expect("tempdir");
        let db_path = dir.path().join("creds.redb");
        let master_key = derive_master_key("correct-horse-battery-staple");
        let secret_bytes = b"ultra-sensitive-oauth-refresh-token-12345";

        let vault = CredentialVault::open(&db_path, master_key).expect("open vault");
        vault
            .put_secret("gdrive:default", secret_bytes)
            .expect("put secret");

        assert_eq!(
            vault.get_secret("gdrive:default").expect("get secret"),
            Some(secret_bytes.to_vec())
        );
        assert_eq!(vault.list_keys().unwrap(), vec!["gdrive:default"]);

        // Ensure plaintext secret never appears anywhere inside the raw redb file on disk.
        drop(vault);
        let raw_db = std::fs::read(&db_path).expect("read raw db bytes");
        assert!(!raw_db
            .windows(secret_bytes.len())
            .any(|w| w == secret_bytes));

        // Wrong key must fail AEAD authentication.
        let wrong_key = derive_master_key("wrong-passphrase");
        let wrong_vault = CredentialVault::open(&db_path, wrong_key).expect("open with wrong key");
        let err = wrong_vault
            .get_secret("gdrive:default")
            .expect_err("wrong key must fail decryption");
        assert!(matches!(err, VfsError::PermissionDenied(_)));
        drop(wrong_vault);

        // Re-open with right key and delete.
        let right_vault = CredentialVault::open(&db_path, master_key).expect("reopen");
        assert!(right_vault.delete_secret("gdrive:default").unwrap());
        assert_eq!(right_vault.get_secret("gdrive:default").unwrap(), None);
        assert!(right_vault.list_keys().unwrap().is_empty());
    }
}
