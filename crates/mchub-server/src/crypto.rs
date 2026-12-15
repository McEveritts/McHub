use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use anyhow::{anyhow, bail, Context};
use argon2::{Algorithm, Argon2, Params, Version};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use rand::rngs::SysRng;
use rand::TryRng;
use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use zeroize::{Zeroize, Zeroizing};

const LEGACY_KEY_DOMAIN_SEPARATOR: &[u8] = b"mchub-session-key-v1:";
const HKDF_SALT_V2: &[u8] = b"mchub-vault-hkdf-sha256-salt-v2";
const HKDF_INFO_V2: &[u8] = b"mchub-aes256gcm-master-key-v2";
const ARGON2_MEMORY_KIB: u32 = 19_456;
const ARGON2_ITERATIONS: u32 = 2;
const ARGON2_PARALLELISM: u32 = 1;
const PASSPHRASE_SALT_LEN: usize = 16;
const MIN_PASSPHRASE_CHARS: usize = 32;
const NONCE_LEN: usize = 12;
const TAG_LEN: usize = 16;

#[derive(Clone)]
pub struct Crypto {
    cipher: Arc<Aes256Gcm>,
    legacy_ciphers: Vec<Arc<Aes256Gcm>>,
    signing_key: Arc<Zeroizing<[u8; 32]>>,
    passphrase_salt_hex: Option<String>,
}

impl Crypto {
    pub fn uses_passphrase_secret(env_secret: Option<&str>) -> bool {
        let Some(secret) = env_secret.map(str::trim).filter(|s| !s.is_empty()) else {
            return false;
        };
        parse_hex_key_secret(secret).is_none() && secret.chars().count() >= MIN_PASSPHRASE_CHARS
    }

    pub fn passphrase_salt_hex(&self) -> Option<&str> {
        self.passphrase_salt_hex.as_deref()
    }

    /// Materializes `data_dir/passphrase.salt` (mode `0600`) atomically via temp-file + link from
    /// a persisted 32-char hex salt (e.g. mirrored inside `app_settings` on a restored SQLite
    /// backup) only when the file does not already exist. Returns `Ok(true)` if written,
    /// `Ok(false)` if already present.
    pub fn restore_passphrase_salt_from_hex(
        data_dir: &Path,
        salt_hex: &str,
    ) -> anyhow::Result<bool> {
        let trimmed = salt_hex.trim();
        let decoded = hex::decode(trimmed).context("Invalid hex passphrase salt in SQLite")?;
        if decoded.len() != PASSPHRASE_SALT_LEN {
            bail!(
                "Invalid passphrase salt length in SQLite (expected {PASSPHRASE_SALT_LEN} bytes, got {})",
                decoded.len()
            );
        }
        let mut salt = [0u8; PASSPHRASE_SALT_LEN];
        salt.copy_from_slice(&decoded);
        ensure_data_dir(data_dir)?;
        let salt_path = data_dir.join("passphrase.salt");
        write_hex_file_atomic_if_absent(&salt_path, "passphrase salt", &salt)
    }

    pub fn from_config(data_dir: &Path, env_secret: Option<&str>) -> anyhow::Result<Self> {
        if let Some(secret) = env_secret.map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(key) = parse_hex_key_secret(secret) {
                return Ok(Self::from_key_bytes_with_legacy(&key, &[], None));
            }

            if secret.chars().count() < MIN_PASSPHRASE_CHARS {
                bail!(
                    "MCHUB_SESSION_SECRET must be either a 64-character hex key (e.g. `openssl rand -hex 32`) \
                     or a passphrase of at least {MIN_PASSPHRASE_CHARS} characters"
                );
            }

            ensure_data_dir(data_dir)?;
            let salt_path = data_dir.join("passphrase.salt");
            let salt = load_or_create_hex_file::<PASSPHRASE_SALT_LEN>(
                &salt_path,
                "passphrase salt",
                false,
            )?;
            let salt_hex = hex::encode(salt.as_slice());
            let key = derive_argon2id_key(secret.as_bytes(), salt.as_slice())?;
            let (hkdf_key, sha256_key) = derive_legacy_passphrase_keys(secret);
            return Ok(Self::from_key_bytes_with_legacy(
                &key,
                &[hkdf_key, sha256_key],
                Some(salt_hex),
            ));
        }

        ensure_data_dir(data_dir)?;
        let key_path = data_dir.join("master.key");
        let key = load_or_create_hex_file::<32>(&key_path, "master key", true)?;
        Ok(Self::from_key_bytes_with_legacy(&key, &[], None))
    }

    pub fn from_key_bytes(mut key: [u8; 32]) -> Self {
        let crypto = Self::from_key_bytes_with_legacy(&key, &[], None);
        key.zeroize();
        crypto
    }

    fn from_key_bytes_with_legacy(
        key: &[u8; 32],
        legacy_keys: &[Zeroizing<[u8; 32]>],
        passphrase_salt_hex: Option<String>,
    ) -> Self {
        let cipher = build_cipher(key);
        let legacy_ciphers = legacy_keys.iter().map(|lk| build_cipher(lk)).collect();
        let mut signing_hasher = Sha256::new();
        signing_hasher.update(b"mchub-deterministic-signing-subkey-v1:");
        signing_hasher.update(key);
        let mut signing_raw = [0u8; 32];
        signing_raw.copy_from_slice(&signing_hasher.finalize());
        Self {
            cipher,
            legacy_ciphers,
            signing_key: Arc::new(Zeroizing::new(signing_raw)),
            passphrase_salt_hex,
        }
    }

    pub fn encrypt_str(&self, plaintext: &str) -> anyhow::Result<Vec<u8>> {
        let mut nonce_bytes = [0u8; NONCE_LEN];
        SysRng
            .try_fill_bytes(&mut nonce_bytes)
            .map_err(|e| anyhow!("OS CSPRNG failed to generate AES-GCM nonce: {e}"))?;
        let nonce = Nonce::from(nonce_bytes);

        let ciphertext = self
            .cipher
            .encrypt(&nonce, plaintext.as_bytes())
            .map_err(|e| anyhow!("AES-256-GCM encryption failed: {e}"))?;

        let mut out = Vec::with_capacity(NONCE_LEN + ciphertext.len());
        out.extend_from_slice(&nonce_bytes);
        out.extend_from_slice(&ciphertext);
        Ok(out)
    }

    pub fn decrypt_str(&self, blob: &[u8]) -> anyhow::Result<String> {
        self.decrypt_str_checked(blob).map(|(plain, _)| plain)
    }

    /// Decrypts a ciphertext blob, falling back to legacy passphrase keys (HKDF-SHA256 v2,
    /// then domain-separated SHA-256 v1) when configured. Returns `(plaintext, used_legacy_key)`
    /// so callers can re-encrypt legacy ciphertexts with the primary Argon2id-derived key.
    pub fn decrypt_str_checked(&self, blob: &[u8]) -> anyhow::Result<(String, bool)> {
        if blob.len() < NONCE_LEN + TAG_LEN {
            bail!("Encrypted payload too short");
        }
        let (nonce_bytes, ciphertext) = blob.split_at(NONCE_LEN);
        let nonce_arr: [u8; NONCE_LEN] = nonce_bytes
            .try_into()
            .map_err(|_| anyhow!("Invalid AES-GCM nonce length"))?;
        let nonce = Nonce::from(nonce_arr);

        if let Ok(plaintext) = self.cipher.decrypt(&nonce, ciphertext) {
            let text = plaintext_into_utf8(plaintext)?;
            return Ok((text, false));
        }

        for legacy in &self.legacy_ciphers {
            if let Ok(plaintext) = legacy.decrypt(&nonce, ciphertext) {
                let text = plaintext_into_utf8(plaintext)?;
                return Ok((text, true));
            }
        }

        Err(anyhow!("AES-256-GCM decryption failed"))
    }

    pub fn generate_session_token() -> String {
        let mut bytes = Zeroizing::new([0u8; 32]);
        SysRng
            .try_fill_bytes(bytes.as_mut_slice())
            .expect("OS CSPRNG failed to generate session token");
        URL_SAFE_NO_PAD.encode(bytes.as_slice())
    }

    pub fn hash_token(token: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(token.as_bytes());
        hex::encode(hasher.finalize())
    }

    /// Derives a deterministic, one-way, opaque public session identifier from a stored
    /// `token_hash` so API clients can reference and revoke sessions without ever seeing
    /// either the raw session token or the internal database key.
    pub fn session_public_id(token_hash: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(b"mchub-session-public-id-v1:");
        hasher.update(token_hash.as_bytes());
        let digest = hasher.finalize();
        hex::encode(&digest[..16])
    }

    /// Computes a deterministic 128-bit keyed MAC (32 lowercase hex chars) using a
    /// domain-separated SHA-256 HMAC subkey derived from the server master key.
    /// Used for cookie-free signed proxy URLs (such as YouTube thumbnails/avatars).
    pub fn sign_deterministic_hex(&self, domain: &str, payload: &str) -> String {
        let mut inner = [0x36u8; 64];
        let mut outer = [0x5cu8; 64];
        for (i, &b) in self.signing_key.iter().enumerate() {
            inner[i] ^= b;
            outer[i] ^= b;
        }
        let mut ih = Sha256::new();
        ih.update(inner);
        ih.update(domain.as_bytes());
        ih.update(b":");
        ih.update(payload.as_bytes());
        let inner_digest = ih.finalize();

        let mut oh = Sha256::new();
        oh.update(outer);
        oh.update(inner_digest);
        let mac = oh.finalize();
        hex::encode(&mac[..16])
    }

    /// Constant-time verification of a `sign_deterministic_hex` signature.
    pub fn verify_deterministic_hex(&self, domain: &str, payload: &str, sig_hex: &str) -> bool {
        use subtle::ConstantTimeEq;
        let expected = self.sign_deterministic_hex(domain, payload);
        expected.len() == sig_hex.len()
            && bool::from(expected.as_bytes().ct_eq(sig_hex.as_bytes()))
    }
}

fn zeroize_bytes(bytes: &mut [u8]) {
    bytes.zeroize();
}

fn build_cipher(key: &[u8; 32]) -> Arc<Aes256Gcm> {
    let mut cipher_key = Key::<Aes256Gcm>::from(*key);
    let cipher = Aes256Gcm::new(&cipher_key);
    zeroize_bytes(&mut cipher_key);
    Arc::new(cipher)
}

fn plaintext_into_utf8(plaintext: Vec<u8>) -> anyhow::Result<String> {
    String::from_utf8(plaintext).map_err(|err| {
        let mut bytes = err.into_bytes();
        bytes.zeroize();
        anyhow!("Decrypted payload is not valid UTF-8")
    })
}

fn ensure_data_dir(data_dir: &Path) -> anyhow::Result<()> {
    fs::create_dir_all(data_dir)
        .with_context(|| format!("Failed to create data dir {}", data_dir.display()))?;
    tighten_dir_permissions(data_dir);
    Ok(())
}

fn parse_hex_key_secret(secret: &str) -> Option<Zeroizing<[u8; 32]>> {
    if secret.len() != 64 {
        return None;
    }
    let decoded = Zeroizing::new(hex::decode(secret).ok()?);
    if decoded.len() != 32 {
        return None;
    }
    let mut key = Zeroizing::new([0u8; 32]);
    key.copy_from_slice(decoded.as_slice());
    Some(key)
}

fn derive_argon2id_key(password: &[u8], salt: &[u8]) -> anyhow::Result<Zeroizing<[u8; 32]>> {
    let params = Params::new(
        ARGON2_MEMORY_KIB,
        ARGON2_ITERATIONS,
        ARGON2_PARALLELISM,
        Some(32),
    )
    .map_err(|e| anyhow!("Invalid Argon2id parameters: {e}"))?;
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut key = Zeroizing::new([0u8; 32]);
    argon2
        .hash_password_into(password, salt, key.as_mut_slice())
        .map_err(|e| anyhow!("Argon2id key derivation failed: {e}"))?;
    Ok(key)
}

fn derive_legacy_passphrase_keys(secret: &str) -> (Zeroizing<[u8; 32]>, Zeroizing<[u8; 32]>) {
    let hkdf_key = Zeroizing::new(hkdf_sha256_32(
        HKDF_SALT_V2,
        secret.as_bytes(),
        HKDF_INFO_V2,
    ));
    let sha256_key = Zeroizing::new(derive_legacy_sha256_key(secret));
    (hkdf_key, sha256_key)
}

fn derive_legacy_sha256_key(secret: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(LEGACY_KEY_DOMAIN_SEPARATOR);
    hasher.update(secret.as_bytes());
    let mut digest = hasher.finalize();
    let mut key = [0u8; 32];
    key.copy_from_slice(&digest);
    zeroize_bytes(&mut digest);
    key
}

pub(crate) fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    const BLOCK_SIZE: usize = 64;
    let mut key_block = Zeroizing::new([0u8; BLOCK_SIZE]);
    if key.len() > BLOCK_SIZE {
        let mut digest = Sha256::digest(key);
        key_block[..32].copy_from_slice(&digest);
        zeroize_bytes(&mut digest);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }

    let mut ipad = Zeroizing::new([0x36u8; BLOCK_SIZE]);
    let mut opad = Zeroizing::new([0x5cu8; BLOCK_SIZE]);
    for i in 0..BLOCK_SIZE {
        ipad[i] ^= key_block[i];
        opad[i] ^= key_block[i];
    }
    key_block.zeroize();

    let mut inner = Sha256::new();
    inner.update(ipad.as_slice());
    inner.update(data);
    let mut inner_hash = inner.finalize();
    ipad.zeroize();

    let mut outer = Sha256::new();
    outer.update(opad.as_slice());
    let inner_bytes: &[u8] = &inner_hash;
    outer.update(inner_bytes);
    let mut outer_hash = outer.finalize();
    opad.zeroize();
    zeroize_bytes(&mut inner_hash);

    let mut out = [0u8; 32];
    out.copy_from_slice(&outer_hash);
    zeroize_bytes(&mut outer_hash);
    out
}

/// RFC 5869 HKDF-SHA256 producing a 32-byte output key material (L = 32 = HashLen).
fn hkdf_sha256_32(salt: &[u8], ikm: &[u8], info: &[u8]) -> [u8; 32] {
    let effective_salt = if salt.is_empty() {
        &[0u8; 32][..]
    } else {
        salt
    };
    let prk = Zeroizing::new(hmac_sha256(effective_salt, ikm));
    let mut expand_input = Zeroizing::new(Vec::with_capacity(info.len() + 1));
    expand_input.extend_from_slice(info);
    expand_input.push(1u8);
    hmac_sha256(prk.as_slice(), expand_input.as_slice())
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

struct TempFileCleanup<'a> {
    path: &'a Path,
    active: bool,
}

impl<'a> TempFileCleanup<'a> {
    fn new(path: &'a Path) -> Self {
        Self { path, active: true }
    }

    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for TempFileCleanup<'_> {
    fn drop(&mut self) {
        if self.active {
            let _ = fs::remove_file(self.path);
        }
    }
}

fn sync_parent_dir(dir: &Path) {
    #[cfg(unix)]
    {
        if let Ok(handle) = fs::File::open(dir) {
            let _ = handle.sync_all();
        }
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
    }
}

pub(crate) fn write_hex_file_atomic_if_absent<const N: usize>(
    path: &Path,
    label: &str,
    value: &[u8; N],
) -> anyhow::Result<bool> {
    if path.exists() {
        return Ok(false);
    }
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("Invalid {label} path {}", path.display()))?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("secret");
    let tmp_path = parent.join(format!(
        ".{file_name}.{}.tmp",
        uuid::Uuid::new_v4().simple()
    ));
    let mut cleanup = TempFileCleanup::new(&tmp_path);

    {
        let mut encoded = Zeroizing::new(String::with_capacity(N * 2 + 1));
        let hex_value = Zeroizing::new(hex::encode(value.as_slice()));
        encoded.push_str(hex_value.as_str());
        encoded.push('\n');

        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp_path).with_context(|| {
            format!(
                "Failed to create temporary {label} file {}",
                tmp_path.display()
            )
        })?;
        file.write_all(encoded.as_bytes()).with_context(|| {
            format!(
                "Failed to write temporary {label} file {}",
                tmp_path.display()
            )
        })?;
        file.sync_all().with_context(|| {
            format!(
                "Failed to sync temporary {label} file {}",
                tmp_path.display()
            )
        })?;
    }

    match fs::hard_link(&tmp_path, path) {
        Ok(()) => {
            sync_parent_dir(parent);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
            }
            Ok(true)
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(err) if err.kind() == std::io::ErrorKind::Unsupported => {
            if path.exists() {
                return Ok(false);
            }
            if let Err(rename_err) = fs::rename(&tmp_path, path) {
                if path.exists() {
                    return Ok(false);
                }
                return Err(rename_err)
                    .with_context(|| format!("Failed to persist {label} to {}", path.display()));
            }
            cleanup.disarm();
            sync_parent_dir(parent);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
            }
            Ok(true)
        }
        Err(err) => {
            Err(err).with_context(|| format!("Failed to link {label} into {}", path.display()))
        }
    }
}

pub(crate) fn read_hex_file_strict<const N: usize>(
    path: &Path,
    label: &str,
) -> anyhow::Result<Zeroizing<[u8; N]>> {
    read_hex_file(path, label, true)
}

pub(crate) fn load_or_create_hex_file<const N: usize>(
    path: &Path,
    label: &str,
    strict_mode: bool,
) -> anyhow::Result<Zeroizing<[u8; N]>> {
    if path.exists() {
        return read_hex_file(path, label, strict_mode);
    }

    let mut value = Zeroizing::new([0u8; N]);
    SysRng
        .try_fill_bytes(value.as_mut_slice())
        .map_err(|e| anyhow!("OS CSPRNG failed to generate {label}: {e}"))?;

    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("Invalid {label} path {}", path.display()))?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("secret");
    let tmp_path = parent.join(format!(
        ".{file_name}.{}.tmp",
        uuid::Uuid::new_v4().simple()
    ));
    let mut cleanup = TempFileCleanup::new(&tmp_path);

    {
        let mut encoded = Zeroizing::new(String::with_capacity(N * 2 + 1));
        let hex_value = Zeroizing::new(hex::encode(value.as_slice()));
        encoded.push_str(hex_value.as_str());
        encoded.push('\n');

        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp_path).with_context(|| {
            format!(
                "Failed to create temporary {label} file {}",
                tmp_path.display()
            )
        })?;
        file.write_all(encoded.as_bytes()).with_context(|| {
            format!(
                "Failed to write temporary {label} file {}",
                tmp_path.display()
            )
        })?;
        file.sync_all().with_context(|| {
            format!(
                "Failed to sync temporary {label} file {}",
                tmp_path.display()
            )
        })?;
    }

    match fs::hard_link(&tmp_path, path) {
        Ok(()) => {
            sync_parent_dir(parent);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
            }
            Ok(value)
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            read_hex_file(path, label, strict_mode)
        }
        Err(err) if err.kind() == std::io::ErrorKind::Unsupported => {
            if path.exists() {
                return read_hex_file(path, label, strict_mode);
            }
            if let Err(rename_err) = fs::rename(&tmp_path, path) {
                if path.exists() {
                    return read_hex_file(path, label, strict_mode);
                }
                return Err(rename_err)
                    .with_context(|| format!("Failed to persist {label} to {}", path.display()));
            }
            cleanup.disarm();
            sync_parent_dir(parent);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
            }
            Ok(value)
        }
        Err(err) => {
            Err(err).with_context(|| format!("Failed to link {label} into {}", path.display()))
        }
    }
}

fn read_hex_file<const N: usize>(
    path: &Path,
    label: &str,
    strict_mode: bool,
) -> anyhow::Result<Zeroizing<[u8; N]>> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = fs::metadata(path)
            .with_context(|| format!("Failed to stat {label} {}", path.display()))?;
        let mode = meta.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            tracing::warn!(
                path = %path.display(),
                mode = format!("{mode:04o}"),
                label,
                "Existing key material file has overly permissive mode; tightening to 0600"
            );
            if let Err(err) = fs::set_permissions(path, fs::Permissions::from_mode(0o600)) {
                if strict_mode
                    || !matches!(
                        err.kind(),
                        std::io::ErrorKind::PermissionDenied
                            | std::io::ErrorKind::ReadOnlyFilesystem
                    )
                {
                    return Err(err).with_context(|| {
                        format!(
                            "Failed to tighten permissions on {label} {} to 0600",
                            path.display()
                        )
                    });
                }
                tracing::warn!(
                    path = %path.display(),
                    error = %err,
                    label,
                    "Could not tighten permissions on read-only non-secret file; continuing"
                );
            }
        }
    }

    let raw = Zeroizing::new(
        fs::read_to_string(path)
            .with_context(|| format!("Failed to read {label} {}", path.display()))?,
    );
    let trimmed = raw.trim();
    let decoded = Zeroizing::new(
        hex::decode(trimmed)
            .with_context(|| format!("Invalid hex in {label} {}", path.display()))?,
    );
    if decoded.len() != N {
        bail!(
            "Expected {N} decoded bytes in {label} {}, got {}",
            path.display(),
            decoded.len()
        );
    }
    let mut out = Zeroizing::new([0u8; N]);
    out.copy_from_slice(decoded.as_slice());
    Ok(out)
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
        assert!(c_hex.legacy_ciphers.is_empty());
        let enc = c_hex.encrypt_str("token-abc").unwrap();
        assert_eq!(
            c_hex.decrypt_str_checked(&enc).unwrap(),
            ("token-abc".to_string(), false)
        );

        let long_pass = "correct-horse-battery-staple-vault-passphrase-2026";
        let c_pass = Crypto::from_config(tmp.path(), Some(long_pass)).expect("32+ char accepted");
        assert_eq!(c_pass.legacy_ciphers.len(), 2);
    }

    #[test]
    fn passphrase_mode_persists_salt_and_reloads_without_legacy_flag() {
        let tmp = tempfile::tempdir().unwrap();
        let pass = "correct-horse-battery-staple-vault-passphrase-2026";
        let initial = Crypto::from_config(tmp.path(), Some(pass)).unwrap();

        let salt_path = tmp.path().join("passphrase.salt");
        let salt_raw = fs::read_to_string(&salt_path).expect("passphrase.salt created");
        assert_eq!(salt_raw.trim().len(), PASSPHRASE_SALT_LEN * 2);
        assert_eq!(
            hex::decode(salt_raw.trim()).unwrap().len(),
            PASSPHRASE_SALT_LEN
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&salt_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let blob = initial.encrypt_str("vault-secret-value").unwrap();
        let reloaded = Crypto::from_config(tmp.path(), Some(pass)).unwrap();
        assert_eq!(
            reloaded.decrypt_str_checked(&blob).unwrap(),
            ("vault-secret-value".to_string(), false)
        );
        assert_eq!(fs::read_to_string(&salt_path).unwrap(), salt_raw);
    }

    #[test]
    fn passphrase_mode_uses_distinct_salts_and_keys_per_data_dir() {
        let tmp_a = tempfile::tempdir().unwrap();
        let tmp_b = tempfile::tempdir().unwrap();
        let pass = "shared-passphrase-across-two-independent-deployments";

        let crypto_a = Crypto::from_config(tmp_a.path(), Some(pass)).unwrap();
        let crypto_b = Crypto::from_config(tmp_b.path(), Some(pass)).unwrap();

        let salt_a = fs::read_to_string(tmp_a.path().join("passphrase.salt")).unwrap();
        let salt_b = fs::read_to_string(tmp_b.path().join("passphrase.salt")).unwrap();
        assert_ne!(salt_a.trim(), salt_b.trim());

        let blob_a = crypto_a.encrypt_str("secret-a").unwrap();
        let blob_b = crypto_b.encrypt_str("secret-b").unwrap();
        assert!(crypto_b.decrypt_str(&blob_a).is_err());
        assert!(crypto_a.decrypt_str(&blob_b).is_err());
    }

    #[test]
    fn decrypts_legacy_hkdf_and_sha256_ciphertexts_and_flags_reencrypt() {
        let tmp = tempfile::tempdir().unwrap();
        let pass = "my-existing-long-passphrase-from-v0-1-deployment";
        let (hkdf_key, sha256_key) = derive_legacy_passphrase_keys(pass);
        let hkdf_only = Crypto::from_key_bytes(*hkdf_key);
        let sha256_only = Crypto::from_key_bytes(*sha256_key);
        let hkdf_blob = hkdf_only.encrypt_str("jf-hkdf-v2-token").unwrap();
        let sha256_blob = sha256_only.encrypt_str("jf-sha256-v1-token").unwrap();

        let upgraded = Crypto::from_config(tmp.path(), Some(pass)).unwrap();
        let (plain_v2, used_legacy_v2) = upgraded.decrypt_str_checked(&hkdf_blob).unwrap();
        assert_eq!(plain_v2, "jf-hkdf-v2-token");
        assert!(used_legacy_v2);

        let (plain_v1, used_legacy_v1) = upgraded.decrypt_str_checked(&sha256_blob).unwrap();
        assert_eq!(plain_v1, "jf-sha256-v1-token");
        assert!(used_legacy_v1);

        let fresh_blob = upgraded.encrypt_str("jf-argon2id-token").unwrap();
        let (plain_fresh, used_legacy_fresh) = upgraded.decrypt_str_checked(&fresh_blob).unwrap();
        assert_eq!(plain_fresh, "jf-argon2id-token");
        assert!(!used_legacy_fresh);
        // Neither legacy key can decrypt freshly encrypted Argon2id ciphertext.
        assert!(hkdf_only.decrypt_str(&fresh_blob).is_err());
        assert!(sha256_only.decrypt_str(&fresh_blob).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn tightens_existing_permissive_master_key_to_0600() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let key_path = tmp.path().join("master.key");
        fs::write(&key_path, format!("{}\n", "aa".repeat(32))).unwrap();
        fs::set_permissions(&key_path, fs::Permissions::from_mode(0o644)).unwrap();

        let crypto = Crypto::from_config(tmp.path(), None).expect("load existing key");
        assert!(crypto.legacy_ciphers.is_empty());
        let mode = fs::metadata(&key_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn sha256_token_and_session_public_id_known_answers() {
        let token_hash = Crypto::hash_token("mchub-kat-session-token-v014");
        assert_eq!(
            token_hash,
            "7efc2a721f184eb9ad5e081a56d9aa81af66b3dd3213af4671207244b5a7e0b9"
        );
        assert_eq!(
            Crypto::hash_token(""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            Crypto::session_public_id(&token_hash),
            "98e0e26218ae7e2f4c16d1829d0f8127"
        );
        assert_eq!(
            Crypto::session_public_id(
                "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
            ),
            "ef6f77c2649bcdcf6a091fa4d2c0237b"
        );
    }

    #[test]
    fn legacy_kdf_hmac_and_hkdf_known_answers() {
        let pass = "my-existing-long-passphrase-from-v0-1-deployment";
        let (hkdf_key, sha256_key) = derive_legacy_passphrase_keys(pass);

        assert_eq!(
            hex::encode(hkdf_key.as_slice()),
            "e6c90aedea1f7215bb0ed96bd0d0e9cfe62e0ac8e58771cc718340774211c9b2"
        );
        assert_eq!(
            hex::encode(sha256_key.as_slice()),
            "b93ef15870bdc1780f961ed092b92a9a51d4e491913f9233466d5441b2f3d249"
        );
        assert_eq!(
            hex::encode(derive_legacy_sha256_key(pass)),
            "b93ef15870bdc1780f961ed092b92a9a51d4e491913f9233466d5441b2f3d249"
        );
        assert_eq!(
            hex::encode(hmac_sha256(
                b"mchub-kat-hmac-key",
                b"mchub-kat-hmac-message"
            )),
            "6cbdf81cca7d2e676180cec9159eaec34db1e6093100eb530600564d769613be"
        );
        assert_eq!(
            hex::encode(hmac_sha256(&[0x42u8; 80], b"mchub-kat-long-key-message")),
            "1ceb78c84c66ea68eb602428205650e07da07db395d570d0f6c5839f6d8bb3a2"
        );
        assert_eq!(
            hex::encode(hkdf_sha256_32(HKDF_SALT_V2, pass.as_bytes(), HKDF_INFO_V2)),
            "e6c90aedea1f7215bb0ed96bd0d0e9cfe62e0ac8e58771cc718340774211c9b2"
        );
        assert_eq!(
            hex::encode(hkdf_sha256_32(b"", b"empty-salt-ikm", b"empty-salt-info")),
            "60622bcd255413b9e602ed945f07c5992e567a619596c692a82c184b99915e7a"
        );
    }
}
