use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use async_trait::async_trait;
use openipc_core::traits::SecretsStore;
use openipc_core::{CoreError, CoreResult};
use pbkdf2::pbkdf2_hmac;
use rand::RngCore;
use sha2::Sha256;
use tokio::sync::Mutex;

/// AES-256-GCM encrypted key-value store backed by `secrets.bin` and `secrets.salt`.
/// Format of `secrets.bin`: 12-byte nonce || ciphertext+tag of UTF-8 JSON map.
pub struct EncryptedFileSecretsStore {
    bin_path: PathBuf,
    salt_path: PathBuf,
    master_secret: String,
    gate: Arc<Mutex<()>>,
}

impl EncryptedFileSecretsStore {
    const PBKDF2_ITERATIONS: u32 = 100_000;

    pub fn new(bin_path: PathBuf, salt_path: PathBuf) -> Self {
        let master = Self::machine_passphrase(&salt_path);
        Self {
            bin_path,
            salt_path,
            master_secret: master,
            gate: Arc::new(Mutex::new(())),
        }
    }

    pub fn with_passphrase(
        bin_path: PathBuf,
        salt_path: PathBuf,
        passphrase: impl Into<String>,
    ) -> Self {
        Self {
            bin_path,
            salt_path,
            master_secret: passphrase.into(),
            gate: Arc::new(Mutex::new(())),
        }
    }

    fn machine_passphrase(salt_path: &Path) -> String {
        let host = std::env::var("COMPUTERNAME")
            .or_else(|_| std::env::var("HOSTNAME"))
            .unwrap_or_else(|_| "rust-ipc-host".to_string());
        let user = std::env::var("USERNAME")
            .or_else(|_| std::env::var("USER"))
            .unwrap_or_else(|_| "rust-ipc-user".to_string());
        format!("rust-ipc:{host}:{user}:{}", salt_path.display())
    }

    fn load_or_create_salt(&self) -> CoreResult<[u8; 32]> {
        if self.salt_path.exists() {
            let bytes = std::fs::read(&self.salt_path)
                .map_err(|e| CoreError::Storage(format!("read secrets salt: {e}")))?;
            if bytes.len() == 32 {
                let mut salt = [0u8; 32];
                salt.copy_from_slice(&bytes);
                return Ok(salt);
            }
        }
        if let Some(parent) = self.salt_path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| CoreError::Storage(format!("create secrets dir: {e}")))?;
        }
        let mut salt = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut salt);
        std::fs::write(&self.salt_path, salt)
            .map_err(|e| CoreError::Storage(format!("write secrets salt: {e}")))?;
        Ok(salt)
    }

    fn derive_key(&self) -> CoreResult<[u8; 32]> {
        let salt = self.load_or_create_salt()?;
        let mut key = [0u8; 32];
        pbkdf2_hmac::<Sha256>(
            self.master_secret.as_bytes(),
            &salt,
            Self::PBKDF2_ITERATIONS,
            &mut key,
        );
        Ok(key)
    }

    fn read_map(&self) -> CoreResult<HashMap<String, String>> {
        if !self.bin_path.exists() {
            return Ok(HashMap::new());
        }
        let data = std::fs::read(&self.bin_path)
            .map_err(|e| CoreError::Storage(format!("read secrets bin: {e}")))?;
        if data.len() < 12 {
            return Err(CoreError::Storage("corrupt secrets file".into()));
        }
        let key = self.derive_key()?;
        let cipher = Aes256Gcm::new_from_slice(&key)
            .map_err(|e| CoreError::Storage(format!("cipher init: {e}")))?;
        let nonce = Nonce::from_slice(&data[..12]);
        let plaintext = cipher
            .decrypt(nonce, &data[12..])
            .map_err(|_| CoreError::Storage("failed to decrypt secrets store".into()))?;
        serde_json::from_slice(&plaintext)
            .map_err(|e| CoreError::Storage(format!("decode secrets json: {e}")))
    }

    fn write_map(&self, map: &HashMap<String, String>) -> CoreResult<()> {
        if let Some(parent) = self.bin_path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| CoreError::Storage(format!("create secrets dir: {e}")))?;
        }
        let key = self.derive_key()?;
        let cipher = Aes256Gcm::new_from_slice(&key)
            .map_err(|e| CoreError::Storage(format!("cipher init: {e}")))?;
        let mut nonce_bytes = [0u8; 12];
        rand::thread_rng().fill_bytes(&mut nonce_bytes);
        let nonce = Nonce::from_slice(&nonce_bytes);
        let plaintext = serde_json::to_vec(map)
            .map_err(|e| CoreError::Storage(format!("encode secrets json: {e}")))?;
        let ciphertext = cipher
            .encrypt(nonce, plaintext.as_ref())
            .map_err(|_| CoreError::Storage("failed to encrypt secrets store".into()))?;
        let mut out = Vec::with_capacity(12 + ciphertext.len());
        out.extend_from_slice(&nonce_bytes);
        out.extend_from_slice(&ciphertext);
        std::fs::write(&self.bin_path, out)
            .map_err(|e| CoreError::Storage(format!("write secrets bin: {e}")))
    }
}

#[async_trait]
impl SecretsStore for EncryptedFileSecretsStore {
    async fn set(&self, key: &str, value: &str) -> CoreResult<()> {
        let _guard = self.gate.lock().await;
        let mut map = self.read_map()?;
        map.insert(key.to_string(), value.to_string());
        self.write_map(&map)
    }

    async fn get(&self, key: &str) -> CoreResult<Option<String>> {
        let _guard = self.gate.lock().await;
        let map = self.read_map()?;
        Ok(map.get(key).cloned())
    }

    async fn delete(&self, key: &str) -> CoreResult<()> {
        let _guard = self.gate.lock().await;
        let mut map = self.read_map()?;
        if map.remove(key).is_some() {
            self.write_map(&map)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn roundtrips_encrypted_camera_credentials() {
        let dir = std::env::temp_dir().join(format!("rust_ipc_sec_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = EncryptedFileSecretsStore::with_passphrase(
            dir.join("secrets.bin"),
            dir.join("secrets.salt"),
            "test-passphrase",
        );

        let cam_id = uuid::Uuid::new_v4();
        let creds = openipc_core::entities::CameraCredentials::new("root", "openipc123");
        store.set_camera_credentials(cam_id, &creds).await.unwrap();

        let raw = std::fs::read(dir.join("secrets.bin")).unwrap();
        assert!(!String::from_utf8_lossy(&raw).contains("openipc123"));

        let loaded = store.get_camera_credentials(cam_id).await.unwrap();
        assert_eq!(loaded, Some(creds));

        store.delete_camera_credentials(cam_id).await.unwrap();
        assert_eq!(store.get_camera_credentials(cam_id).await.unwrap(), None);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
