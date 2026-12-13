//! Native Minisign signature verification for McHub release checksum manifests.
//!
//! Releases from `0.1.9-0` onward on the official repository carry a classic Minisign v1
//! prehashed Ed25519 signature (`sha256sums.txt.minisig`, capped at 4 KiB) over the exact
//! raw bytes of `sha256sums.txt`, with a cryptographically signed trusted comment binding
//! the release `tag` and `channel`.

use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine as _;
use mchub_models::{UpdateChannel, UpdateSignaturePolicy, UpdateSignatureStatus};
use minisign_verify::{Error as MinisignError, PublicKey, Signature};
use std::fmt;

use super::version::{ParsedVersion, DEFAULT_UPDATE_REPO};

/// Compiled-in production Minisign public key slots (Slot 1 active, Slot 2 reserved for rotation).
pub const PRODUCTION_PUBLIC_KEYS: [Option<&str>; 2] = [
    Some("RWSqBcBX9Sf6nFKNRkWKNes3zZc0W15Lk48DEgkgoy+1lNo6x639EIjt"),
    None,
];

/// Expected Key ID (little-endian hex) for production Slot 1.
pub const PRODUCTION_SLOT1_KEY_ID: &str = "9CFA27F557C005AA";

/// Hard upper bound for `sha256sums.txt.minisig` asset downloads (4 KiB).
pub const MAX_MINISIG_BYTES: usize = 4 * 1024;

/// Release asset name for the detached Minisign signature over `sha256sums.txt`.
pub const MINISIG_ASSET: &str = "sha256sums.txt.minisig";

#[derive(Clone)]
pub struct TrustedPublicKey {
    pub raw_base64: String,
    pub key_id: String,
    pub key: PublicKey,
}

impl fmt::Debug for TrustedPublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TrustedPublicKey")
            .field("key_id", &self.key_id)
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignatureVerificationOutcome {
    pub status: UpdateSignatureStatus,
    pub key_id: Option<String>,
    pub detail: Option<String>,
}

impl SignatureVerificationOutcome {
    pub const fn is_allowed(&self) -> bool {
        !self.status.blocks_apply()
    }
}

pub fn is_official_repo(repo: &str) -> bool {
    repo.trim().eq_ignore_ascii_case(DEFAULT_UPDATE_REPO)
}

/// Returns `true` for all versions at semver `>= 0.1.9-0` (including `0.1.9-nightly.*` and `0.1.9+`).
pub fn version_requires_signature(version: &ParsedVersion) -> bool {
    (version.major, version.minor, version.patch) >= (0, 1, 9)
}

/// Parses a single Minisign base64 public key and extracts its canonical 16-char uppercase Key ID.
pub fn parse_public_key_with_id(raw: &str) -> Result<TrustedPublicKey, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Minisign public key must not be empty".to_string());
    }
    let key = PublicKey::from_base64(trimmed)
        .map_err(|err| format!("Invalid Minisign public key: {err}"))?;
    let decoded = BASE64_STANDARD
        .decode(trimmed)
        .map_err(|err| format!("Invalid Minisign public key base64: {err}"))?;
    if decoded.len() != 42 {
        return Err(format!(
            "Invalid Minisign public key length (expected 42 bytes, got {})",
            decoded.len()
        ));
    }
    let mut id_bytes = [0u8; 8];
    id_bytes.copy_from_slice(&decoded[2..10]);
    let key_id = format!("{:016X}", u64::from_le_bytes(id_bytes));
    Ok(TrustedPublicKey {
        raw_base64: trimmed.to_string(),
        key_id,
        key,
    })
}

/// Parses comma- or newline-separated Minisign public keys from `MCHUB_UPDATE_TRUSTED_KEYS`.
/// Ignores blank entries and `untrusted comment:` header lines if a full `minisign.pub` is pasted.
pub fn parse_trusted_keys_env(raw: &str) -> Result<Vec<String>, String> {
    let mut keys = Vec::new();
    for line in raw.lines() {
        let trimmed_line = line.trim();
        if trimmed_line.is_empty()
            || trimmed_line
                .to_ascii_lowercase()
                .starts_with("untrusted comment:")
        {
            continue;
        }
        for part in trimmed_line.split(',') {
            let trimmed = part.trim();
            if trimmed.is_empty() {
                continue;
            }
            let parsed = parse_public_key_with_id(trimmed)?;
            if !keys.contains(&parsed.raw_base64) {
                keys.push(parsed.raw_base64);
            }
        }
    }
    if keys.is_empty() {
        return Err(
            "MCHUB_UPDATE_TRUSTED_KEYS contained no valid Minisign public keys".to_string(),
        );
    }
    Ok(keys)
}

/// Resolves the effective trusted Minisign public keys for `repo`.
///
/// - When `custom_keys` (`MCHUB_UPDATE_TRUSTED_KEYS`) is non-empty, those keys are used.
/// - Otherwise, for the official `McEveritts/McHub` repository, the compiled-in production
///   key slots are used.
/// - For custom repositories with no `MCHUB_UPDATE_TRUSTED_KEYS`, returns an empty list.
pub fn resolve_trusted_keys(
    repo: &str,
    custom_keys: &[String],
) -> Result<Vec<TrustedPublicKey>, String> {
    if !custom_keys.is_empty() {
        return custom_keys
            .iter()
            .map(|raw| parse_public_key_with_id(raw))
            .collect();
    }
    if is_official_repo(repo) {
        let mut resolved = Vec::new();
        for slot in PRODUCTION_PUBLIC_KEYS.into_iter().flatten() {
            resolved.push(parse_public_key_with_id(slot)?);
        }
        return Ok(resolved);
    }
    Ok(Vec::new())
}

/// Validates that the Minisign trusted comment matches `"mchub release tag=<tag> channel=<channel>"`.
///
/// Rejects control characters, missing or duplicate `tag=` / `channel=` fields, and any tag or
/// channel mismatch (preventing cross-tag or cross-channel signature replay).
pub fn validate_trusted_comment(
    comment: &str,
    expected_tag: &str,
    expected_channel: UpdateChannel,
) -> Result<(), String> {
    if comment.bytes().any(|b| b.is_ascii_control() && b != b'\t') {
        return Err("Minisign trusted comment contains forbidden control characters".to_string());
    }
    let tokens: Vec<&str> = comment.split_ascii_whitespace().collect();
    if tokens.len() < 4 || tokens[0] != "mchub" || tokens[1] != "release" {
        return Err(
            "Minisign trusted comment must begin with 'mchub release tag=<tag> channel=<channel>'"
                .to_string(),
        );
    }
    let mut found_tag: Option<&str> = None;
    let mut found_channel: Option<&str> = None;
    for token in &tokens[2..] {
        if let Some(val) = token.strip_prefix("tag=") {
            if found_tag.is_some() {
                return Err("Minisign trusted comment contains duplicate 'tag=' field".to_string());
            }
            found_tag = Some(val);
        } else if let Some(val) = token.strip_prefix("channel=") {
            if found_channel.is_some() {
                return Err(
                    "Minisign trusted comment contains duplicate 'channel=' field".to_string(),
                );
            }
            found_channel = Some(val);
        }
    }
    let Some(actual_tag) = found_tag else {
        return Err("Minisign trusted comment is missing 'tag=' metadata".to_string());
    };
    if actual_tag != expected_tag {
        return Err(format!(
            "Minisign trusted comment tag '{actual_tag}' does not match target '{expected_tag}'"
        ));
    }
    let Some(actual_channel) = found_channel else {
        return Err("Minisign trusted comment is missing 'channel=' metadata".to_string());
    };
    if actual_channel != expected_channel.as_str() {
        return Err(format!(
            "Minisign trusted comment channel '{actual_channel}' does not match expected '{}'",
            expected_channel.as_str()
        ));
    }
    Ok(())
}

/// Verifies `sha256sums.txt` raw bytes against an optional `sha256sums.txt.minisig` asset
/// according to `policy`, `repo`, `custom_keys`, target release `version`, `tag`, and `channel`.
///
/// Must be called on the exact raw bytes of `sha256sums.txt` **before** parsing checksums.
#[allow(clippy::too_many_arguments)]
pub fn verify_sha256sums_signature(
    policy: UpdateSignaturePolicy,
    repo: &str,
    custom_keys: &[String],
    version: &ParsedVersion,
    expected_tag: &str,
    expected_channel: UpdateChannel,
    sha256sums_raw: &[u8],
    minisig_raw: Option<&[u8]>,
) -> SignatureVerificationOutcome {
    if policy == UpdateSignaturePolicy::Off {
        return SignatureVerificationOutcome {
            status: UpdateSignatureStatus::Disabled,
            key_id: None,
            detail: Some(
                "Signature verification is turned off (MCHUB_UPDATE_SIGNATURE=off).".to_string(),
            ),
        };
    }

    let trusted_keys = match resolve_trusted_keys(repo, custom_keys) {
        Ok(keys) => keys,
        Err(err) => {
            return SignatureVerificationOutcome {
                status: UpdateSignatureStatus::Invalid,
                key_id: None,
                detail: Some(err),
            };
        }
    };

    if let Some(sig_bytes) = minisig_raw {
        if sig_bytes.len() > MAX_MINISIG_BYTES {
            return SignatureVerificationOutcome {
                status: UpdateSignatureStatus::Invalid,
                key_id: None,
                detail: Some(format!(
                    "{MINISIG_ASSET} exceeds maximum size of {MAX_MINISIG_BYTES} bytes"
                )),
            };
        }
        let sig_str = match std::str::from_utf8(sig_bytes) {
            Ok(s) => s,
            Err(_) => {
                return SignatureVerificationOutcome {
                    status: UpdateSignatureStatus::Invalid,
                    key_id: None,
                    detail: Some(format!("{MINISIG_ASSET} is not valid UTF-8")),
                };
            }
        };
        let signature = match Signature::decode(sig_str) {
            Ok(sig) => sig,
            Err(err) => {
                return SignatureVerificationOutcome {
                    status: UpdateSignatureStatus::Invalid,
                    key_id: None,
                    detail: Some(format!("Malformed Minisign signature: {err}")),
                };
            }
        };

        if let Err(err) =
            validate_trusted_comment(signature.trusted_comment(), expected_tag, expected_channel)
        {
            return SignatureVerificationOutcome {
                status: UpdateSignatureStatus::Invalid,
                key_id: None,
                detail: Some(err),
            };
        }

        if trusted_keys.is_empty() {
            return match policy {
                UpdateSignaturePolicy::Required => SignatureVerificationOutcome {
                    status: UpdateSignatureStatus::Invalid,
                    key_id: None,
                    detail: Some(format!(
                        "No trusted Minisign public keys are configured for custom repository '{repo}'."
                    )),
                },
                UpdateSignaturePolicy::Auto => SignatureVerificationOutcome {
                    status: UpdateSignatureStatus::CustomRepoUnsigned,
                    key_id: None,
                    detail: Some(format!(
                        "Custom repository '{repo}' has no MCHUB_UPDATE_TRUSTED_KEYS configured; verified via SHA-256 checksums only."
                    )),
                },
                UpdateSignaturePolicy::Off => unreachable!(),
            };
        }

        let mut saw_key_mismatch_only = true;
        let mut last_error: Option<String> = None;
        for trusted in &trusted_keys {
            match trusted.key.verify(sha256sums_raw, &signature, false) {
                Ok(()) => {
                    return SignatureVerificationOutcome {
                        status: UpdateSignatureStatus::Verified,
                        key_id: Some(trusted.key_id.clone()),
                        detail: Some(format!("Verified with Minisign key {}", trusted.key_id)),
                    };
                }
                Err(MinisignError::UnexpectedKeyId) => {}
                Err(err) => {
                    saw_key_mismatch_only = false;
                    last_error = Some(err.to_string());
                }
            }
        }

        let detail = if saw_key_mismatch_only {
            "Minisign signature was created by an untrusted key ID".to_string()
        } else {
            format!(
                "Minisign signature verification failed: {}",
                last_error.unwrap_or_else(|| "invalid signature".to_string())
            )
        };
        return SignatureVerificationOutcome {
            status: UpdateSignatureStatus::Invalid,
            key_id: None,
            detail: Some(detail),
        };
    }

    // No signature asset present.
    match policy {
        UpdateSignaturePolicy::Required => SignatureVerificationOutcome {
            status: UpdateSignatureStatus::Missing,
            key_id: None,
            detail: Some(if trusted_keys.is_empty() {
                format!(
                    "Signature verification is required, but {MINISIG_ASSET} is missing and no trusted keys are configured for '{repo}'."
                )
            } else {
                format!(
                    "Signature required by policy (MCHUB_UPDATE_SIGNATURE=required), but {MINISIG_ASSET} is missing for {expected_tag}."
                )
            }),
        },
        UpdateSignaturePolicy::Auto => {
            if !is_official_repo(repo) && custom_keys.is_empty() {
                SignatureVerificationOutcome {
                    status: UpdateSignatureStatus::CustomRepoUnsigned,
                    key_id: None,
                    detail: Some(format!(
                        "Custom repository '{repo}' without MCHUB_UPDATE_TRUSTED_KEYS; verified via SHA-256 checksums only."
                    )),
                }
            } else if version_requires_signature(version) {
                SignatureVerificationOutcome {
                    status: UpdateSignatureStatus::Missing,
                    key_id: None,
                    detail: Some(format!(
                        "Release {expected_tag} (>= v0.1.9) requires a valid Minisign signature, but {MINISIG_ASSET} is missing."
                    )),
                }
            } else {
                SignatureVerificationOutcome {
                    status: UpdateSignatureStatus::LegacyUnsigned,
                    key_id: None,
                    detail: Some(format!(
                        "Legacy release {expected_tag} (< v0.1.9) verified via SHA-256 checksums only."
                    )),
                }
            }
        }
        UpdateSignaturePolicy::Off => unreachable!(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::updater::version::parse_release_tag;
    use blake2::{Blake2b512, Digest as _};
    use ring::signature::{Ed25519KeyPair, KeyPair};

    fn make_test_keypair(seed: [u8; 32], key_id: [u8; 8]) -> (Ed25519KeyPair, [u8; 8], String) {
        let kp = Ed25519KeyPair::from_seed_unchecked(&seed).expect("ed25519 keypair");
        let mut pub_bin = Vec::with_capacity(42);
        pub_bin.extend_from_slice(b"Ed");
        pub_bin.extend_from_slice(&key_id);
        pub_bin.extend_from_slice(kp.public_key().as_ref());
        let pub_b64 = BASE64_STANDARD.encode(&pub_bin);
        (kp, key_id, pub_b64)
    }

    fn sign_prehashed_minisig(
        kp: &Ed25519KeyPair,
        key_id: [u8; 8],
        data: &[u8],
        trusted_comment: &str,
    ) -> String {
        let prehash = Blake2b512::digest(data);
        let sig = kp.sign(prehash.as_slice());
        let mut line1_bin = Vec::with_capacity(74);
        line1_bin.extend_from_slice(b"ED");
        line1_bin.extend_from_slice(&key_id);
        line1_bin.extend_from_slice(sig.as_ref());

        let mut global_msg = Vec::with_capacity(64 + trusted_comment.len());
        global_msg.extend_from_slice(sig.as_ref());
        global_msg.extend_from_slice(trusted_comment.as_bytes());
        let global_sig = kp.sign(&global_msg);

        format!(
            "untrusted comment: test signature\n{}\ntrusted comment: {}\n{}\n",
            BASE64_STANDARD.encode(&line1_bin),
            trusted_comment,
            BASE64_STANDARD.encode(global_sig.as_ref())
        )
    }

    #[test]
    fn production_slot1_public_key_parses_and_matches_key_id() {
        let raw = PRODUCTION_PUBLIC_KEYS[0].expect("slot 1 present");
        assert!(PRODUCTION_PUBLIC_KEYS[1].is_none());
        let parsed = parse_public_key_with_id(raw).expect("slot 1 parses cleanly");
        assert_eq!(parsed.key_id, PRODUCTION_SLOT1_KEY_ID);
        assert!(PublicKey::from_base64(raw).is_ok());
    }

    #[test]
    fn version_threshold_enforces_0_1_9_0_and_above() {
        for legacy in ["v0.1.7", "v0.1.8", "v0.1.8-nightly.99.1"] {
            let v = parse_release_tag(legacy).unwrap();
            assert!(!version_requires_signature(&v), "{legacy} should be legacy");
        }
        for modern in [
            "v0.1.9-nightly.1.1",
            "v0.1.9",
            "v0.1.10",
            "v0.2.0-nightly.1.1",
            "v1.0.0",
        ] {
            let v = parse_release_tag(modern).unwrap();
            assert!(
                version_requires_signature(&v),
                "{modern} should require signature"
            );
        }
    }

    #[test]
    fn verifies_valid_signature_and_rejects_tampering_or_comment_mismatch() {
        let (kp, key_id, pub_b64) = make_test_keypair([7u8; 32], [1, 2, 3, 4, 5, 6, 7, 8]);
        let sums = b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa  mchub-v0.1.9-linux-x86_64.tar.gz\n";
        let sig =
            sign_prehashed_minisig(&kp, key_id, sums, "mchub release tag=v0.1.9 channel=stable");
        let ver = parse_release_tag("v0.1.9").unwrap();
        let keys = vec![pub_b64.clone()];

        let ok = verify_sha256sums_signature(
            UpdateSignaturePolicy::Auto,
            DEFAULT_UPDATE_REPO,
            &keys,
            &ver,
            "v0.1.9",
            UpdateChannel::Stable,
            sums,
            Some(sig.as_bytes()),
        );
        assert_eq!(ok.status, UpdateSignatureStatus::Verified);
        assert!(ok.is_allowed());
        assert_eq!(ok.key_id.as_deref(), Some("0807060504030201"));

        // Tampered sha256sums.txt fails.
        let tampered = b"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb  mchub-v0.1.9-linux-x86_64.tar.gz\n";
        let bad = verify_sha256sums_signature(
            UpdateSignaturePolicy::Auto,
            DEFAULT_UPDATE_REPO,
            &keys,
            &ver,
            "v0.1.9",
            UpdateChannel::Stable,
            tampered,
            Some(sig.as_bytes()),
        );
        assert_eq!(bad.status, UpdateSignatureStatus::Invalid);
        assert!(!bad.is_allowed());

        // Channel mismatch fails.
        let wrong_chan = verify_sha256sums_signature(
            UpdateSignaturePolicy::Auto,
            DEFAULT_UPDATE_REPO,
            &keys,
            &ver,
            "v0.1.9",
            UpdateChannel::Nightly,
            sums,
            Some(sig.as_bytes()),
        );
        assert_eq!(wrong_chan.status, UpdateSignatureStatus::Invalid);

        // Tag mismatch fails.
        let ver2 = parse_release_tag("v0.1.10").unwrap();
        let wrong_tag = verify_sha256sums_signature(
            UpdateSignaturePolicy::Auto,
            DEFAULT_UPDATE_REPO,
            &keys,
            &ver2,
            "v0.1.10",
            UpdateChannel::Stable,
            sums,
            Some(sig.as_bytes()),
        );
        assert_eq!(wrong_tag.status, UpdateSignatureStatus::Invalid);

        // Stripped signature on >= 0.1.9-0 blocked in both auto and required.
        let stripped_auto = verify_sha256sums_signature(
            UpdateSignaturePolicy::Auto,
            DEFAULT_UPDATE_REPO,
            &keys,
            &ver,
            "v0.1.9",
            UpdateChannel::Stable,
            sums,
            None,
        );
        assert_eq!(stripped_auto.status, UpdateSignatureStatus::Missing);
        assert!(!stripped_auto.is_allowed());

        // Legacy < 0.1.9-0 unsigned allowed in auto, rejected in required.
        let legacy_ver = parse_release_tag("v0.1.8").unwrap();
        let legacy_auto = verify_sha256sums_signature(
            UpdateSignaturePolicy::Auto,
            DEFAULT_UPDATE_REPO,
            &[],
            &legacy_ver,
            "v0.1.8",
            UpdateChannel::Stable,
            sums,
            None,
        );
        assert_eq!(legacy_auto.status, UpdateSignatureStatus::LegacyUnsigned);
        assert!(legacy_auto.is_allowed());

        let legacy_req = verify_sha256sums_signature(
            UpdateSignaturePolicy::Required,
            DEFAULT_UPDATE_REPO,
            &[],
            &legacy_ver,
            "v0.1.8",
            UpdateChannel::Stable,
            sums,
            None,
        );
        assert_eq!(legacy_req.status, UpdateSignatureStatus::Missing);
        assert!(!legacy_req.is_allowed());

        // Off skips verification explicitly.
        let off = verify_sha256sums_signature(
            UpdateSignaturePolicy::Off,
            DEFAULT_UPDATE_REPO,
            &[],
            &ver,
            "v0.1.9",
            UpdateChannel::Stable,
            sums,
            None,
        );
        assert_eq!(off.status, UpdateSignatureStatus::Disabled);
        assert!(off.is_allowed());
    }

    #[test]
    fn custom_repo_without_keys_warns_in_auto_and_fails_in_required() {
        let ver = parse_release_tag("v0.1.9").unwrap();
        let sums = b"deadbeef";
        let auto = verify_sha256sums_signature(
            UpdateSignaturePolicy::Auto,
            "MyFork/McHub",
            &[],
            &ver,
            "v0.1.9",
            UpdateChannel::Stable,
            sums,
            None,
        );
        assert_eq!(auto.status, UpdateSignatureStatus::CustomRepoUnsigned);
        assert!(auto.is_allowed());

        let req = verify_sha256sums_signature(
            UpdateSignaturePolicy::Required,
            "MyFork/McHub",
            &[],
            &ver,
            "v0.1.9",
            UpdateChannel::Stable,
            sums,
            None,
        );
        assert_eq!(req.status, UpdateSignatureStatus::Missing);
        assert!(!req.is_allowed());
    }

    #[test]
    fn parse_trusted_keys_env_supports_commas_newlines_and_pubfile_header() {
        let raw = format!(
            "untrusted comment: minisign public key\n{}\n, {}\n",
            PRODUCTION_PUBLIC_KEYS[0].unwrap(),
            PRODUCTION_PUBLIC_KEYS[0].unwrap()
        );
        let parsed = parse_trusted_keys_env(&raw).expect("parse env");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0], PRODUCTION_PUBLIC_KEYS[0].unwrap());
        assert!(parse_trusted_keys_env("not-a-valid-key").is_err());
    }
}
