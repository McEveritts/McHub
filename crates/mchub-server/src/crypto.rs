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

const LEGACY_KEY_DOMAIN_SEPARATOR: &[u8] = b"mchub-session-key-v1:";
const HKDF_SALT_V2: &[u8] = b"mchub-vault-hkdf-sha256-salt-v2";
const HKDF_INFO_V2: &[u8] = b"mchub-aes256gcm-master-key-v2";
const MIN_PASSPHRASE_CHARS: usize = 32;
const NONCE_LEN: usize = 12;
const TAG_LEN: usize = 16;

#[derive(Clone)]
pub struct Crypto {
    cipher: Arc<Aes256Gcm>,
    legacy_cipher: Option<Arc<Aes256Gcm>>,
}

impl Crypto {
    pub fn from_config(data_dir: &Path, env_secret: Option<&str>) -> anyhow::Result<Self> {
        if let Some(secret) = env_secret.map(str::trim).filter(|s| !s.is_empty()) {
            let (key, legacy_key) = derive_keys_from_secret(secret)?;
            return Ok(Self::from_key_bytes_with_legacy(key, legacy_key));
        }

        fs::create_dir_all(data_dir)
            .with_context(|| format!("Failed to create data dir {}", data_dir.display()))?;
        tighten_dir_permissions(data_dir);

        let key_path = data_dir.join("master.key");
        let key = load_or_create_master_key(&key_path)?;
        Ok(Self::from_key_bytes(key))
    }

    pub fn from_key_bytes(key: [u8; 32]) -> Self {
        Self::from_key_bytes_with_legacy(key, None)
    }

    fn from_key_bytes_with_legacy(key: [u8; 32], legacy_key: Option<[u8; 32]>) -> Self {
        let cipher_key = Key::<Aes256Gcm>::from_slice(&key);
        let cipher = Aes256Gcm::new(cipher_key);
        let legacy_cipher = legacy_key.map(|lk| {
            let lkey = Key::<Aes256Gcm>::from_slice(&lk);
            Arc::new(Aes256Gcm::new(lkey))
        });
        Self {
            cipher: Arc::new(cipher),
            legacy_cipher,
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
        self.decrypt_str_checked(blob).map(|(plain, _)| plain)
    }

    /// Decrypts a ciphertext blob, falling back to the legacy SHA-256 passphrase key
    /// when configured. Returns `(plaintext, used_legacy_key)` so callers can re-encrypt
    /// legacy ciphertexts with the primary HKDF-derived key.
    pub fn decrypt_str_checked(&self, blob: &[u8]) -> anyhow::Result<(String, bool)> {
        if blob.len() < NONCE_LEN + TAG_LEN {
            bail!("Encrypted payload too short");
        }
        let (nonce_bytes, ciphertext) = blob.split_at(NONCE_LEN);
        let nonce = Nonce::from_slice(nonce_bytes);

        if let Ok(plaintext) = self.cipher.decrypt(nonce, ciphertext) {
            let text =
                String::from_utf8(plaintext).context("Decrypted payload is not valid UTF-8")?;
            return Ok((text, false));
        }

        if let Some(ref legacy) = self.legacy_cipher {
            if let Ok(plaintext) = legacy.decrypt(nonce, ciphertext) {
                let text =
                    String::from_utf8(plaintext).context("Decrypted payload is not valid UTF-8")?;
                return Ok((text, true));
            }
        }

        Err(anyhow!("AES-256-GCM decryption failed"))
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

fn derive_keys_from_secret(secret: &str) -> anyhow::Result<([u8; 32], Option<[u8; 32]>)> {
    if secret.len() == 64 {
        if let Ok(decoded) = hex::decode(secret) {
            if decoded.len() == 32 {
                let mut key = [0u8; 32];
                key.copy_from_slice(&decoded);
                return Ok((key, None));
            }
        }
    }

    if secret.chars().count() < MIN_PASSPHRASE_CHARS {
        bail!(
            "MCHUB_SESSION_SECRET must be either a 64-character hex key (e.g. `openssl rand -hex 32`) \
             or a passphrase of at least {MIN_PASSPHRASE_CHARS} characters"
        );
    }

    let primary = hkdf_sha256_32(HKDF_SALT_V2, secret.as_bytes(), HKDF_INFO_V2);
    let legacy = derive_legacy_sha256_key(secret);
    Ok((primary, Some(legacy)))
}

fn derive_legacy_sha256_key(secret: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(LEGACY_KEY_DOMAIN_SEPARATOR);
    hasher.update(secret.as_bytes());
    let digest = hasher.finalize();
    let mut key = [0u8; 32];
    key.copy_from_slice(&digest);
    key
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    const BLOCK_SIZE: usize = 64;
    let mut key_block = [0u8; BLOCK_SIZE];
    if key.len() > BLOCK_SIZE {
        let digest = Sha256::digest(key);
        key_block[..32].copy_from_slice(&digest);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }

    let mut ipad = [0x36u8; BLOCK_SIZE];
    let mut opad = [0x5cu8; BLOCK_SIZE];
    for i in 0..BLOCK_SIZE {
        ipad[i] ^= key_block[i];
        opad[i] ^= key_block[i];
    }

    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    let mut out = [0u8; 32];
    out.copy_from_slice(&outer.finalize());
    out
}

/// RFC 5869 HKDF-SHA256 producing a 32-byte output key material (L = 32 = HashLen).
fn hkdf_sha256_32(salt: &[u8], ikm: &[u8], info: &[u8]) -> [u8; 32] {
    let effective_salt = if salt.is_empty() {
        &[0u8; 32][..]
    } else {
        salt
    };
    let prk = hmac_sha256(effective_salt, ikm);
    let mut expand_input = Vec::with_capacity(info.len() + 1);
    expand_input.extend_from_slice(info);
    expand_input.push(1u8);
    hmac_sha256(&prk, &expand_input)
}

pub(crate) fn tighten_dir_permissions(dir: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = fs::metadata(dir) {
            let mode = meta.permissions().mode() & 0o777;
            if mode & 0o077 != 0 {
                if let Err(err) = fs::set_permissions(dir, fs::Permissions::from_mode(0o700)) {
                    tracing::warn!(
                        path = %dir.display(),
                        error = %err,
                        "Could not tighten directory permissions to 0700"
                    );
                }
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
    }
}

pub(crate) fn tighten_file_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = fs::metadata(path) {
            let mode = meta.permissions().mode() & 0o777;
            if mode & 0o077 != 0 {
                if let Err(err) = fs::set_permissions(path, fs::Permissions::from_mode(0o600)) {
                    tracing::warn!(
                        path = %path.display(),
                        error = %err,
                        "Could not tighten file permissions to 0600"
                    );
                }
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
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
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = fs::metadata(key_path)
            .with_context(|| format!("Failed to stat master key {}", key_path.display()))?;
        let mode = meta.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            tracing::warn!(
                path = %key_path.display(),
                mode = format!("{mode:04o}"),
                "Existing master.key has overly permissive mode; tightening to 0600"
            );
            fs::set_permissions(key_path, fs::Permissions::from_mode(0o600)).with_context(
                || {
                    format!(
                        "Failed to tighten permissions on master key {} to 0600",
                        key_path.display()
                    )
                },
            )?;
        }
    }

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hkdf_sha256_matches_rfc5869_test_case_1_first_32_bytes() {
        let ikm = hex::decode("0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b").unwrap();
        let salt = hex::decode("000102030405060708090a0b0c").unwrap();
        let info = hex::decode("f0f1f2f3f4f5f6f7f8f9").unwrap();
        let okm = hkdf_sha256_32(&salt, &ikm, &info);
        assert_eq!(
            hex::encode(okm),
            "3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf"
        );
    }

    #[test]
    fn rejects_short_passphrase_and_accepts_64_hex_or_long_passphrase() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(Crypto::from_config(tmp.path(), Some("too-short-secret")).is_err());

        let hex_key = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let c_hex = Crypto::from_config(tmp.path(), Some(hex_key)).expect("64-hex accepted");
        assert!(c_hex.legacy_cipher.is_none());
        let enc = c_hex.encrypt_str("token-abc").unwrap();
        assert_eq!(
            c_hex.decrypt_str_checked(&enc).unwrap(),
            ("token-abc".to_string(), false)
        );

        let long_pass = "correct-horse-battery-staple-vault-passphrase-2026";
        let c_pass = Crypto::from_config(tmp.path(), Some(long_pass)).expect("32+ char accepted");
        assert!(c_pass.legacy_cipher.is_some());
    }

    #[test]
    fn decrypts_legacy_sha256_ciphertext_and_flags_reencrypt() {
        let tmp = tempfile::tempdir().unwrap();
        let pass = "my-existing-long-passphrase-from-v0-1-deployment";
        let legacy_key = derive_legacy_sha256_key(pass);
        let legacy_only = Crypto::from_key_bytes(legacy_key);
        let legacy_blob = legacy_only.encrypt_str("jf-legacy-token").unwrap();

        let upgraded = Crypto::from_config(tmp.path(), Some(pass)).unwrap();
        let (plain, used_legacy) = upgraded.decrypt_str_checked(&legacy_blob).unwrap();
        assert_eq!(plain, "jf-legacy-token");
        assert!(used_legacy);

        let fresh_blob = upgraded.encrypt_str(&plain).unwrap();
        let (plain2, used_legacy2) = upgraded.decrypt_str_checked(&fresh_blob).unwrap();
        assert_eq!(plain2, "jf-legacy-token");
        assert!(!used_legacy2);
        // Legacy-only crypto cannot decrypt the new HKDF-derived ciphertext.
        assert!(legacy_only.decrypt_str(&fresh_blob).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn tightens_existing_permissive_master_key_to_0600() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let key_path = tmp.path().join("master.key");
        fs::write(&key_path, format!("{}\n", "aa".repeat(32))).unwrap();
        fs::set_permissions(&key_path, fs::Permissions::from_mode(0o644)).unwrap();

        let _crypto = Crypto::from_config(tmp.path(), None).expect("load existing key");
        let mode = fs::metadata(&key_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}
