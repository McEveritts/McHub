use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use anyhow::{anyhow, bail, Context};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use rand::rngs::OsRng;
use rand::RngCore;
use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::Arc;

const KEY_DOMAIN_SEPARATOR: &[u8] = b"mchub-session-key-v1:";
const NONCE_LEN: usize = 12;
const TAG_LEN: usize = 16;

#[derive(Clone)]
pub struct Crypto {
    cipher: Arc<Aes256Gcm>,
}

impl Crypto {
    pub fn from_config(data_dir: &Path, env_secret: Option<&str>) -> anyhow::Result<Self> {
        if let Some(secret) = env_secret.map(str::trim).filter(|s| !s.is_empty()) {
            let key = derive_key_from_secret(secret);
            return Ok(Self::from_key_bytes(key));
        }

        fs::create_dir_all(data_dir)
            .with_context(|| format!("Failed to create data dir {}", data_dir.display()))?;

        let key_path = data_dir.join("master.key");
        let key = load_or_create_master_key(&key_path)?;
        Ok(Self::from_key_bytes(key))
    }

    pub fn from_key_bytes(key: [u8; 32]) -> Self {
        let cipher_key = Key::<Aes256Gcm>::from_slice(&key);
        let cipher = Aes256Gcm::new(cipher_key);
        Self {
            cipher: Arc::new(cipher),
        }
    }

    pub fn encrypt_str(&self, plaintext: &str) -> anyhow::Result<Vec<u8>> {
        let mut nonce_bytes = [0u8; NONCE_LEN];
        OsRng.fill_bytes(&mut nonce_bytes);
        let nonce = Nonce::from_slice(&nonce_bytes);

        let ciphertext = self
            .cipher
            .encrypt(nonce, plaintext.as_bytes())
            .map_err(|e| anyhow!("AES-256-GCM encryption failed: {e}"))?;

        let mut out = Vec::with_capacity(NONCE_LEN + ciphertext.len());
        out.extend_from_slice(&nonce_bytes);
        out.extend_from_slice(&ciphertext);
        Ok(out)
    }

    pub fn decrypt_str(&self, blob: &[u8]) -> anyhow::Result<String> {
        if blob.len() < NONCE_LEN + TAG_LEN {
            bail!("Encrypted payload too short");
        }
        let (nonce_bytes, ciphertext) = blob.split_at(NONCE_LEN);
        let nonce = Nonce::from_slice(nonce_bytes);
        let plaintext = self
            .cipher
            .decrypt(nonce, ciphertext)
            .map_err(|e| anyhow!("AES-256-GCM decryption failed: {e}"))?;
        String::from_utf8(plaintext).context("Decrypted payload is not valid UTF-8")
    }

    pub fn generate_session_token() -> String {
        let mut bytes = [0u8; 32];
        OsRng.fill_bytes(&mut bytes);
        URL_SAFE_NO_PAD.encode(bytes)
    }

    pub fn hash_token(token: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(token.as_bytes());
        hex::encode(hasher.finalize())
    }
}

fn derive_key_from_secret(secret: &str) -> [u8; 32] {
    if secret.len() == 64 {
        if let Ok(decoded) = hex::decode(secret) {
            if decoded.len() == 32 {
                let mut key = [0u8; 32];
                key.copy_from_slice(&decoded);
                return key;
            }
        }
    }

    let mut hasher = Sha256::new();
    hasher.update(KEY_DOMAIN_SEPARATOR);
    hasher.update(secret.as_bytes());
    let digest = hasher.finalize();
    let mut key = [0u8; 32];
    key.copy_from_slice(&digest);
    key
}

fn load_or_create_master_key(key_path: &Path) -> anyhow::Result<[u8; 32]> {
    if key_path.exists() {
        return read_master_key(key_path);
    }

    let mut key = [0u8; 32];
    OsRng.fill_bytes(&mut key);
    let encoded = format!("{}\n", hex::encode(key));

    let parent = key_path
        .parent()
        .ok_or_else(|| anyhow!("Invalid master key path {}", key_path.display()))?;
    let tmp_path = parent.join(format!(".master.key.{}.tmp", uuid::Uuid::new_v4().simple()));

    {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp_path).with_context(|| {
            format!("Failed to create temporary key file {}", tmp_path.display())
        })?;
        file.write_all(encoded.as_bytes()).with_context(|| {
            format!("Failed to write temporary key file {}", tmp_path.display())
        })?;
        file.sync_all()
            .with_context(|| format!("Failed to sync temporary key file {}", tmp_path.display()))?;
    }

    match fs::hard_link(&tmp_path, key_path) {
        Ok(()) => {
            let _ = fs::remove_file(&tmp_path);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(key_path, fs::Permissions::from_mode(0o600));
            }
            Ok(key)
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            let _ = fs::remove_file(&tmp_path);
            read_master_key(key_path)
        }
        Err(_) => {
            // Fallback for filesystems that disallow hard links
            if let Err(rename_err) = fs::rename(&tmp_path, key_path) {
                let _ = fs::remove_file(&tmp_path);
                if key_path.exists() {
                    return read_master_key(key_path);
                }
                return Err(rename_err).with_context(|| {
                    format!("Failed to persist master key to {}", key_path.display())
                });
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(key_path, fs::Permissions::from_mode(0o600));
            }
            Ok(key)
        }
    }
}

fn read_master_key(key_path: &Path) -> anyhow::Result<[u8; 32]> {
    let raw = fs::read_to_string(key_path)
        .with_context(|| format!("Failed to read master key {}", key_path.display()))?;
    let trimmed = raw.trim();
    let decoded = hex::decode(trimmed)
        .with_context(|| format!("Master key {} is not valid hex", key_path.display()))?;
    if decoded.len() != 32 {
        bail!(
            "Master key {} must decode to 32 bytes, got {}",
            key_path.display(),
            decoded.len()
        );
    }
    let mut key = [0u8; 32];
    key.copy_from_slice(&decoded);
    Ok(key)
}
