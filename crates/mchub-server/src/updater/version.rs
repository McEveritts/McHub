use mchub_models::{UpdateBuildInfo, UpdateChannel, UpdateSchemaChange, UpdateSkippedRelease};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::HashSet;
use std::fmt;
use subtle::ConstantTimeEq;

pub const DEFAULT_UPDATE_REPO: &str = "McEveritts/McHub";
pub const DEFAULT_ALLOWED_AUTHORS: &[&str] = &["McEveritts", "github-actions[bot]"];
pub const UPDATER_PROTOCOL_VERSION: u32 = 1;
pub const MAX_NOTES_BYTES: usize = 16 * 1024;

const MAX_TAG_LEN: usize = 64;
const MAX_SKIPPED_RELEASES: usize = 15;
const MAX_SKIPPED_TAG_CHARS: usize = 128;
const NOTES_TRUNCATED_SUFFIX: &str = "\n…(truncated)";
const SHA256SUMS_ASSET: &str = "sha256sums.txt";
const SHA256SUMS_MINISIG_ASSET: &str = "sha256sums.txt.minisig";
const RELEASE_MANIFEST_ASSET: &str = "release-manifest.json";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedVersion {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub nightly: Option<(u64, u64)>,
}

impl Ord for ParsedVersion {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (self.nightly, other.nightly) {
                (None, None) => Ordering::Equal,
                (None, Some(_)) => Ordering::Greater,
                (Some(_), None) => Ordering::Less,
                (Some(a), Some(b)) => a.cmp(&b),
            })
    }
}

impl PartialOrd for ParsedVersion {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for ParsedVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.nightly {
            Some((run, attempt)) => write!(
                f,
                "{}.{}.{}-nightly.{}.{}",
                self.major, self.minor, self.patch, run, attempt
            ),
            None => write!(f, "{}.{}.{}", self.major, self.minor, self.patch),
        }
    }
}

impl ParsedVersion {
    pub fn tag(&self) -> String {
        format!("v{self}")
    }

    pub fn is_nightly(&self) -> bool {
        self.nightly.is_some()
    }
}

fn parse_numeric_component(raw: &str) -> Option<u64> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if raw.len() > 1 && raw.starts_with('0') {
        return None;
    }
    raw.parse::<u64>().ok()
}

fn parse_core_triple(raw: &str) -> Option<(u64, u64, u64)> {
    let mut parts = raw.split('.');
    let major = parse_numeric_component(parts.next()?)?;
    let minor = parse_numeric_component(parts.next()?)?;
    let patch = parse_numeric_component(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

fn parse_nightly_pair(raw: &str) -> Option<(u64, u64)> {
    let mut parts = raw.split('.');
    let run = parse_numeric_component(parts.next()?)?;
    let attempt = parse_numeric_component(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    Some((run, attempt))
}

/// Strictly parses a release tag of the form `vMAJOR.MINOR.PATCH` or
/// `vMAJOR.MINOR.PATCH-nightly.RUN.ATTEMPT` (ASCII digits only, no leading
/// zeros for multi-digit numbers, total length at most 64 bytes).
pub fn parse_release_tag(raw: &str) -> Option<ParsedVersion> {
    if raw.is_empty() || raw.len() > MAX_TAG_LEN {
        return None;
    }
    let rest = raw.strip_prefix('v')?;
    let (core, nightly) = match rest.split_once("-nightly.") {
        Some((core_part, nightly_part)) => (core_part, Some(parse_nightly_pair(nightly_part)?)),
        None => (rest, None),
    };
    let (major, minor, patch) = parse_core_triple(core)?;
    Some(ParsedVersion {
        major,
        minor,
        patch,
        nightly,
    })
}

/// Trims surrounding whitespace, drops optional `+...` build metadata, ensures
/// a leading `'v'`, and delegates to [`parse_release_tag`].
pub fn parse_version_lenient(raw: &str) -> Option<ParsedVersion> {
    let trimmed = raw.trim();
    let without_build = match trimmed.split_once('+') {
        Some((base, _)) => base,
        None => trimmed,
    };
    if without_build.starts_with('v') {
        parse_release_tag(without_build)
    } else {
        let prefixed = format!("v{without_build}");
        parse_release_tag(&prefixed)
    }
}

pub fn is_valid_repo_slug(raw: &str) -> bool {
    let Some((owner, repo)) = raw.split_once('/') else {
        return false;
    };
    if repo.contains('/') {
        return false;
    }
    let is_valid_segment = |segment: &str, max_len: usize| {
        !segment.is_empty()
            && segment.len() <= max_len
            && segment != "."
            && segment != ".."
            && segment
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    };
    is_valid_segment(owner, 39) && is_valid_segment(repo, 100)
}

pub fn is_valid_service_name(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 64
        && bytes[0].is_ascii_alphanumeric()
        && !raw.contains("..")
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'@' | b'.' | b'_' | b'-'))
}

pub fn is_valid_sha256_hex(raw: &str) -> bool {
    raw.len() == 64 && raw.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn asset_name_for(tag: &str, arch: &str) -> String {
    format!("mchub-{tag}-linux-{arch}.tar.gz")
}

pub fn expected_tar_prefix(tag: &str, arch: &str) -> String {
    format!("mchub-{tag}-linux-{arch}/")
}

pub fn docker_pull_command(repo: &str, tag_or_channel: &str) -> String {
    format!(
        "docker pull ghcr.io/{}:{}",
        repo.to_ascii_lowercase(),
        tag_or_channel.strip_prefix('v').unwrap_or(tag_or_channel)
    )
}

pub fn current_build_info(slot: Option<String>) -> UpdateBuildInfo {
    let version = env!("MCHUB_EFFECTIVE_VERSION").to_string();
    let tag = format!("v{version}");
    UpdateBuildInfo {
        version,
        tag,
        git_sha: env!("MCHUB_EFFECTIVE_GIT_SHA").to_string(),
        build_id: env!("MCHUB_EFFECTIVE_BUILD_ID").to_string(),
        build_channel: env!("MCHUB_EFFECTIVE_BUILD_CHANNEL").to_string(),
        built_at: env!("MCHUB_EFFECTIVE_BUILD_DATE").to_string(),
        arch: env!("MCHUB_EFFECTIVE_TARGET_ARCH").to_string(),
        updater_protocol: UPDATER_PROTOCOL_VERSION,
        db_schema_version: crate::db::LATEST_SCHEMA_VERSION,
        db_min_reader_version: crate::db::MIN_READER_SCHEMA_VERSION,
        slot,
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReleaseManifestArtifact {
    pub name: String,
    pub arch: String,
    pub sha256: String,
    pub size: u64,
    #[serde(default)]
    pub glibc_max: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReleaseManifest {
    pub manifest: u32,
    pub name: String,
    pub tag: String,
    pub version: String,
    pub channel: UpdateChannel,
    pub git_sha: String,
    #[serde(default)]
    pub source_ref: String,
    #[serde(default)]
    pub built_at: String,
    pub updater_protocol: u32,
    pub db_schema_version: i64,
    pub db_min_reader_version: i64,
    pub artifacts: Vec<ReleaseManifestArtifact>,
}

impl ReleaseManifest {
    /// Validates structural integrity and binds the manifest to the expected
    /// tag, architecture, asset filename, and SHA-256 checksum. Callers remain
    /// responsible for enforcing `updater_protocol` compatibility policy.
    pub fn validate_for(
        &self,
        expected_tag: &str,
        expected_arch: &str,
        expected_asset_name: &str,
        expected_sha256: &str,
    ) -> Result<(), String> {
        if self.manifest != 1 {
            return Err(format!(
                "Unsupported release manifest format version {}",
                self.manifest
            ));
        }
        if self.name != "mchub" {
            return Err(format!(
                "Unexpected release manifest product name '{}'",
                self.name
            ));
        }
        if self.tag != expected_tag {
            return Err(format!(
                "Release manifest tag '{}' does not match expected '{expected_tag}'",
                self.tag
            ));
        }
        let expected_version = expected_tag.strip_prefix('v').unwrap_or(expected_tag);
        if self.version != expected_version {
            return Err(format!(
                "Release manifest version '{}' does not match expected '{expected_version}'",
                self.version
            ));
        }
        if self.git_sha.trim().is_empty() {
            return Err("Release manifest git_sha is empty".to_string());
        }
        if self.db_schema_version < 1 {
            return Err(format!(
                "Release manifest db_schema_version must be >= 1 (got {})",
                self.db_schema_version
            ));
        }
        if self.db_min_reader_version < 1 {
            return Err(format!(
                "Release manifest db_min_reader_version must be >= 1 (got {})",
                self.db_min_reader_version
            ));
        }
        if self.db_min_reader_version > self.db_schema_version {
            return Err(format!(
                "Release manifest db_min_reader_version ({}) exceeds db_schema_version ({})",
                self.db_min_reader_version, self.db_schema_version
            ));
        }
        let mut matches = self
            .artifacts
            .iter()
            .filter(|a| a.arch == expected_arch && a.name == expected_asset_name);
        let Some(artifact) = matches.next() else {
            return Err(format!(
                "Release manifest is missing artifact '{expected_asset_name}' for arch '{expected_arch}'"
            ));
        };
        if matches.next().is_some() {
            return Err(format!(
                "Release manifest contains duplicate artifact entries for '{expected_asset_name}' ({expected_arch})"
            ));
        }
        if !verify_sha256_hex(&artifact.sha256, expected_sha256) {
            return Err(format!(
                "Release manifest SHA-256 mismatch for artifact '{expected_asset_name}'"
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct GitHubAuthor {
    #[serde(default)]
    pub login: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct GitHubAsset {
    pub name: String,
    #[serde(default)]
    pub size: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct GitHubRelease {
    pub tag_name: String,
    #[serde(default)]
    pub target_commitish: Option<String>,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub prerelease: bool,
    #[serde(default)]
    pub published_at: Option<String>,
    #[serde(default)]
    pub html_url: Option<String>,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub author: Option<GitHubAuthor>,
    #[serde(default)]
    pub assets: Vec<GitHubAsset>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectedRelease {
    pub release: GitHubRelease,
    pub version: ParsedVersion,
    pub channel: UpdateChannel,
    pub asset_name: String,
    pub asset_size: Option<u64>,
    pub has_manifest: bool,
    pub has_minisig: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SelectionOutcome {
    pub candidate: Option<SelectedRelease>,
    pub skipped: Vec<UpdateSkippedRelease>,
}

enum ReleaseCheck {
    Eligible(Box<SelectedRelease>),
    SilentSkip,
    Rejected {
        reason: &'static str,
        detail: String,
    },
}

fn is_allowed_author(login: &str, allowed_authors: &[String]) -> bool {
    let trimmed = login.trim();
    if trimmed.is_empty() {
        return false;
    }
    allowed_authors
        .iter()
        .map(|entry| entry.trim())
        .filter(|entry| !entry.is_empty())
        .any(|entry| entry.eq_ignore_ascii_case(trimmed))
}

fn evaluate_release(
    rel: &GitHubRelease,
    channel_filter: Option<UpdateChannel>,
    arch: &str,
    allowed_authors: &[String],
) -> ReleaseCheck {
    let author_login = rel
        .author
        .as_ref()
        .map(|a| a.login.trim())
        .unwrap_or_default();
    if author_login.is_empty() {
        return ReleaseCheck::Rejected {
            reason: "missing_author",
            detail: "Release has no author login".to_string(),
        };
    }
    if !is_allowed_author(author_login, allowed_authors) {
        return ReleaseCheck::Rejected {
            reason: "untrusted_author",
            detail: format!("Author '{author_login}' is not in the allowlist"),
        };
    }
    let Some(version) = parse_release_tag(&rel.tag_name) else {
        return ReleaseCheck::Rejected {
            reason: "invalid_tag",
            detail: "Tag does not match vMAJOR.MINOR.PATCH[-nightly.RUN.ATTEMPT]".to_string(),
        };
    };
    if rel.prerelease != version.is_nightly() {
        return ReleaseCheck::Rejected {
            reason: "prerelease_mismatch",
            detail: format!(
                "GitHub prerelease flag ({}) disagrees with tag '{}'",
                rel.prerelease, rel.tag_name
            ),
        };
    }
    if channel_filter == Some(UpdateChannel::Stable) && version.is_nightly() {
        return ReleaseCheck::SilentSkip;
    }
    let asset_name = asset_name_for(&rel.tag_name, arch);
    let tarball_asset = rel.assets.iter().find(|a| a.name == asset_name);
    let has_checksums = rel.assets.iter().any(|a| a.name == SHA256SUMS_ASSET);
    let Some(tarball) = tarball_asset else {
        return ReleaseCheck::Rejected {
            reason: "missing_assets",
            detail: if has_checksums {
                format!("Missing archive asset '{asset_name}'")
            } else {
                format!("Missing archive asset '{asset_name}' and '{SHA256SUMS_ASSET}'")
            },
        };
    };
    if !has_checksums {
        return ReleaseCheck::Rejected {
            reason: "missing_assets",
            detail: format!("Missing checksum asset '{SHA256SUMS_ASSET}'"),
        };
    }
    let channel = if version.is_nightly() {
        UpdateChannel::Nightly
    } else {
        UpdateChannel::Stable
    };
    let has_manifest = rel.assets.iter().any(|a| a.name == RELEASE_MANIFEST_ASSET);
    let has_minisig = rel
        .assets
        .iter()
        .any(|a| a.name == SHA256SUMS_MINISIG_ASSET);
    ReleaseCheck::Eligible(Box::new(SelectedRelease {
        release: rel.clone(),
        version,
        channel,
        asset_name,
        asset_size: (tarball.size > 0).then_some(tarball.size),
        has_manifest,
        has_minisig,
    }))
}

fn bounded_tag_label(tag: &str) -> String {
    if tag.chars().count() <= MAX_SKIPPED_TAG_CHARS {
        tag.to_string()
    } else {
        tag.chars().take(MAX_SKIPPED_TAG_CHARS).collect()
    }
}

pub fn select_release_for_channel(
    releases: &[GitHubRelease],
    channel: UpdateChannel,
    arch: &str,
    allowed_authors: &[String],
) -> SelectionOutcome {
    let mut seen = HashSet::new();
    let mut candidate: Option<SelectedRelease> = None;
    let mut skipped = Vec::new();

    for rel in releases {
        if rel.draft {
            continue;
        }
        if !seen.insert(rel.tag_name.as_str()) {
            continue;
        }
        match evaluate_release(rel, Some(channel), arch, allowed_authors) {
            ReleaseCheck::Eligible(selected) => {
                let is_newer = match &candidate {
                    Some(current) => selected.version > current.version,
                    None => true,
                };
                if is_newer {
                    candidate = Some(*selected);
                }
            }
            ReleaseCheck::SilentSkip => {}
            ReleaseCheck::Rejected { reason, detail } => {
                if skipped.len() < MAX_SKIPPED_RELEASES {
                    skipped.push(UpdateSkippedRelease {
                        tag: bounded_tag_label(&rel.tag_name),
                        reason: reason.to_string(),
                        detail,
                    });
                }
            }
        }
    }

    SelectionOutcome { candidate, skipped }
}

pub fn find_release_by_tag(
    releases: &[GitHubRelease],
    tag: &str,
    arch: &str,
    allowed_authors: &[String],
) -> Result<SelectedRelease, String> {
    if parse_release_tag(tag).is_none() {
        return Err(format!("Invalid release tag '{tag}'"));
    }
    let mut saw_draft = false;
    let mut matched: Option<&GitHubRelease> = None;
    for rel in releases {
        if rel.tag_name == tag {
            if rel.draft {
                saw_draft = true;
                continue;
            }
            matched = Some(rel);
            break;
        }
    }
    let Some(rel) = matched else {
        return if saw_draft {
            Err(format!("Release '{tag}' is a draft and cannot be used"))
        } else {
            Err(format!("Release '{tag}' was not found"))
        };
    };
    match evaluate_release(rel, None, arch, allowed_authors) {
        ReleaseCheck::Eligible(selected) => Ok(*selected),
        ReleaseCheck::SilentSkip => Err(format!("Release '{tag}' is not eligible")),
        ReleaseCheck::Rejected { reason, detail } => {
            Err(format!("Release '{tag}' rejected ({reason}): {detail}"))
        }
    }
}

pub fn parse_sha256sums(contents: &str, target_filename: &str) -> Result<String, String> {
    if target_filename.is_empty() {
        return Err("Target filename must not be empty".to_string());
    }
    let mut found: Option<String> = None;
    for (idx, raw_line) in contents.lines().enumerate() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.trim().is_empty() {
            continue;
        }
        let bytes = line.as_bytes();
        if bytes.len() < 67 || !bytes[..64].iter().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!(
                "Malformed sha256sums.txt entry on line {}",
                idx + 1
            ));
        }
        let hash_hex = &line[..64];
        let rest = &line[64..];
        let filename = rest
            .strip_prefix("  ")
            .or_else(|| rest.strip_prefix(" *"))
            .ok_or_else(|| format!("Invalid sha256sums.txt separator on line {}", idx + 1))?;
        if filename == target_filename {
            let lower = hash_hex.to_ascii_lowercase();
            match &found {
                None => found = Some(lower),
                Some(existing) if existing == &lower => {}
                Some(_) => {
                    return Err(format!(
                        "Conflicting sha256sums.txt entries for '{target_filename}'"
                    ));
                }
            }
        }
    }
    found.ok_or_else(|| format!("No sha256sums.txt entry found for '{target_filename}'"))
}

pub fn verify_sha256_hex(actual_lower: &str, expected_hex: &str) -> bool {
    if !is_valid_sha256_hex(actual_lower) || !is_valid_sha256_hex(expected_hex) {
        return false;
    }
    let mut actual_buf = [0u8; 64];
    let mut expected_buf = [0u8; 64];
    for (dst, src) in actual_buf.iter_mut().zip(actual_lower.bytes()) {
        *dst = src.to_ascii_lowercase();
    }
    for (dst, src) in expected_buf.iter_mut().zip(expected_hex.bytes()) {
        *dst = src.to_ascii_lowercase();
    }
    bool::from(actual_buf.ct_eq(&expected_buf))
}

pub fn classify_schema_change(
    live_schema_version: i64,
    live_min_reader_version: i64,
    candidate_schema_version: Option<i64>,
    _is_downgrade: bool,
) -> UpdateSchemaChange {
    match candidate_schema_version {
        Some(candidate) if candidate == live_schema_version => UpdateSchemaChange::None,
        Some(candidate) if candidate > live_schema_version => UpdateSchemaChange::Upgrade,
        Some(candidate) => {
            if live_min_reader_version <= candidate {
                UpdateSchemaChange::CompatibleDowngrade
            } else {
                UpdateSchemaChange::IncompatibleDowngrade
            }
        }
        None => UpdateSchemaChange::Unknown,
    }
}

pub fn sanitize_release_notes(raw: Option<&str>) -> String {
    let Some(raw) = raw else {
        return String::new();
    };
    let without_bom = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let mut normalized = String::with_capacity(without_bom.len().min(MAX_NOTES_BYTES + 64));
    let mut chars = without_bom.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            normalized.push('\n');
        } else if ch.is_ascii_control() && ch != '\n' && ch != '\t' {
            continue;
        } else {
            normalized.push(ch);
        }
    }
    let trimmed = normalized.trim();
    if trimmed.len() <= MAX_NOTES_BYTES {
        return trimmed.to_string();
    }
    let budget = MAX_NOTES_BYTES.saturating_sub(NOTES_TRUNCATED_SUFFIX.len());
    let mut end = budget.min(trimmed.len());
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + NOTES_TRUNCATED_SUFFIX.len());
    out.push_str(&trimmed[..end]);
    out.push_str(NOTES_TRUNCATED_SUFFIX);
    out
}

pub fn sanitize_github_html_url(download_base: &str, repo: &str, tag: &str) -> String {
    let base = download_base.trim().trim_end_matches('/');
    format!("{base}/{repo}/releases/tag/{tag}")
}

pub fn build_download_url(download_base: &str, repo: &str, tag: &str, asset: &str) -> String {
    let base = download_base.trim().trim_end_matches('/');
    format!("{base}/{repo}/releases/download/{tag}/{asset}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn allowed() -> Vec<String> {
        DEFAULT_ALLOWED_AUTHORS
            .iter()
            .map(|s| (*s).to_string())
            .collect()
    }

    fn make_release(
        tag: &str,
        author: Option<&str>,
        prerelease: bool,
        assets: &[(&str, u64)],
    ) -> GitHubRelease {
        GitHubRelease {
            tag_name: tag.to_string(),
            target_commitish: Some("main".to_string()),
            draft: false,
            prerelease,
            published_at: Some("2026-01-01T00:00:00Z".to_string()),
            html_url: Some(format!(
                "https://github.com/McEveritts/McHub/releases/tag/{tag}"
            )),
            body: Some("notes".to_string()),
            author: author.map(|login| GitHubAuthor {
                login: login.to_string(),
            }),
            assets: assets
                .iter()
                .map(|(name, size)| GitHubAsset {
                    name: (*name).to_string(),
                    size: *size,
                })
                .collect(),
        }
    }

    fn standard_assets(tag: &str, arch: &str) -> Vec<(String, u64)> {
        vec![
            (asset_name_for(tag, arch), 4096),
            ("sha256sums.txt".to_string(), 128),
            ("release-manifest.json".to_string(), 512),
        ]
    }

    fn make_valid_release(tag: &str, arch: &str, prerelease: bool) -> GitHubRelease {
        let assets = standard_assets(tag, arch);
        let refs: Vec<(&str, u64)> = assets.iter().map(|(n, s)| (n.as_str(), *s)).collect();
        make_release(tag, Some("github-actions[bot]"), prerelease, &refs)
    }

    #[test]
    fn parses_strict_release_tags() {
        let stable = parse_release_tag("v0.1.7").unwrap();
        assert_eq!(
            stable,
            ParsedVersion {
                major: 0,
                minor: 1,
                patch: 7,
                nightly: None,
            }
        );
        assert!(!stable.is_nightly());
        assert_eq!(stable.to_string(), "0.1.7");
        assert_eq!(stable.tag(), "v0.1.7");

        let nightly = parse_release_tag("v0.1.8-nightly.10.2").unwrap();
        assert_eq!(
            nightly,
            ParsedVersion {
                major: 0,
                minor: 1,
                patch: 8,
                nightly: Some((10, 2)),
            }
        );
        assert!(nightly.is_nightly());
        assert_eq!(nightly.to_string(), "0.1.8-nightly.10.2");
        assert_eq!(nightly.tag(), "v0.1.8-nightly.10.2");

        for invalid in [
            "",
            "0.1.7",
            "V0.1.7",
            "v01.1.7",
            "v0.01.7",
            "v0.1.07",
            "v0.1.8-nightly.01.1",
            "v0.1.8-nightly.1.01",
            "v0.1.8-NIGHTLY.1.1",
            "v0.1.8-rc.1",
            "v0.1.8-nightly.1",
            "v0.1.8-nightly.1.2.3",
            "v0.1.7+abc123",
            " v0.1.7",
            "v0.1.7 ",
            "v0.1.7/evil",
            "v0.1.7\\evil",
            "v0..7",
            "v0.1",
            "v0.1.2.3",
            &format!("v1.0.0-nightly.{}.1", "9".repeat(60)),
        ] {
            assert!(
                parse_release_tag(invalid).is_none(),
                "expected tag '{invalid}' to be rejected"
            );
        }
    }

    #[test]
    fn parses_lenient_versions() {
        assert_eq!(
            parse_version_lenient("  0.1.7+deadbeef  "),
            parse_release_tag("v0.1.7")
        );
        assert_eq!(
            parse_version_lenient("v0.1.8-nightly.3.1+sha.1234"),
            parse_release_tag("v0.1.8-nightly.3.1")
        );
        assert!(parse_version_lenient("V0.1.7").is_none());
        assert!(parse_version_lenient("0.1.7 +meta").is_none());
    }

    #[test]
    fn orders_versions_per_semver_11() {
        let ordered = [
            "v0.1.7",
            "v0.1.8-nightly.1.1",
            "v0.1.8-nightly.1.2",
            "v0.1.8-nightly.2.1",
            "v0.1.8-nightly.10.1",
            "v0.1.8",
            "v0.2.0-nightly.1.1",
            "v1.0.0",
        ];
        let parsed: Vec<ParsedVersion> = ordered
            .iter()
            .map(|tag| parse_release_tag(tag).unwrap())
            .collect();
        for pair in parsed.windows(2) {
            assert!(pair[0] < pair[1], "expected {} < {}", pair[0], pair[1]);
        }
    }

    #[test]
    fn validates_slugs_services_and_hashes() {
        assert!(is_valid_repo_slug(DEFAULT_UPDATE_REPO));
        assert!(is_valid_repo_slug("a.b_c-1/repo.name-2_x"));
        for bad in [
            "",
            "noslash",
            "a/b/c",
            "/repo",
            "owner/",
            "./repo",
            "../repo",
            "owner/.",
            "owner/..",
            "owner/repo name",
            &format!("{}/repo", "a".repeat(40)),
            &format!("owner/{}", "a".repeat(101)),
        ] {
            assert!(!is_valid_repo_slug(bad), "expected slug '{bad}' invalid");
        }

        assert!(is_valid_service_name("mchub.service"));
        assert!(is_valid_service_name("mchub@prod_1-a.service"));
        for bad in [
            "",
            ".hidden",
            "-flag",
            "_under",
            "mchub..service",
            "mchub/service",
            "mchub service",
            &"a".repeat(65),
        ] {
            assert!(
                !is_valid_service_name(bad),
                "expected service '{bad}' invalid"
            );
        }

        assert!(is_valid_sha256_hex(&"a".repeat(64)));
        assert!(is_valid_sha256_hex(&"A0".repeat(32)));
        assert!(!is_valid_sha256_hex(&"a".repeat(63)));
        assert!(!is_valid_sha256_hex(&"g".repeat(64)));
    }

    #[test]
    fn formats_release_strings_and_urls() {
        assert_eq!(
            asset_name_for("v0.1.8", "x86_64"),
            "mchub-v0.1.8-linux-x86_64.tar.gz"
        );
        assert_eq!(
            expected_tar_prefix("v0.1.8", "x86_64"),
            "mchub-v0.1.8-linux-x86_64/"
        );
        assert_eq!(
            docker_pull_command("McEveritts/McHub", "v0.1.8"),
            "docker pull ghcr.io/mceveritts/mchub:0.1.8"
        );
        assert_eq!(
            docker_pull_command("McEveritts/McHub", "nightly"),
            "docker pull ghcr.io/mceveritts/mchub:nightly"
        );
        assert_eq!(
            sanitize_github_html_url("https://github.com/", "McEveritts/McHub", "v0.1.8"),
            "https://github.com/McEveritts/McHub/releases/tag/v0.1.8"
        );
        assert_eq!(
            build_download_url(
                "https://github.com/",
                "McEveritts/McHub",
                "v0.1.8",
                "sha256sums.txt"
            ),
            "https://github.com/McEveritts/McHub/releases/download/v0.1.8/sha256sums.txt"
        );
    }

    #[test]
    fn selects_highest_release_and_records_rejections() {
        let arch = "x86_64";
        let mut draft = make_valid_release("v9.9.9", arch, false);
        draft.draft = true;

        let releases = vec![
            draft,
            make_release("v0.2.0", None, false, &[]),
            make_release("v0.2.1", Some("   "), false, &[]),
            make_release("v0.2.2", Some("attacker"), false, &[]),
            make_release("bad-tag", Some("mceveritts"), false, &[]),
            make_valid_release("v0.2.3", arch, true),
            make_release(
                "v0.2.4",
                Some("McEveritts"),
                false,
                &[("sha256sums.txt", 10)],
            ),
            make_valid_release("v0.1.8-nightly.2.1", arch, true),
            make_valid_release("v0.1.8-nightly.10.1", arch, true),
            make_valid_release("v0.1.7", arch, false),
            make_valid_release("v0.1.7", arch, false),
        ];

        let stable = select_release_for_channel(&releases, UpdateChannel::Stable, arch, &allowed());
        assert_eq!(
            stable.candidate.as_ref().unwrap().release.tag_name,
            "v0.1.7"
        );
        assert_eq!(
            stable.candidate.as_ref().unwrap().channel,
            UpdateChannel::Stable
        );
        assert!(stable.candidate.as_ref().unwrap().has_manifest);
        let reasons: Vec<(&str, &str)> = stable
            .skipped
            .iter()
            .map(|s| (s.tag.as_str(), s.reason.as_str()))
            .collect();
        assert_eq!(
            reasons,
            vec![
                ("v0.2.0", "missing_author"),
                ("v0.2.1", "missing_author"),
                ("v0.2.2", "untrusted_author"),
                ("bad-tag", "invalid_tag"),
                ("v0.2.3", "prerelease_mismatch"),
                ("v0.2.4", "missing_assets"),
            ]
        );

        let nightly =
            select_release_for_channel(&releases, UpdateChannel::Nightly, arch, &allowed());
        assert_eq!(
            nightly.candidate.as_ref().unwrap().release.tag_name,
            "v0.1.8-nightly.10.1"
        );
        assert_eq!(
            nightly.candidate.as_ref().unwrap().channel,
            UpdateChannel::Nightly
        );

        let mut with_newer_stable = releases;
        with_newer_stable.push(make_valid_release("v0.1.8", arch, false));
        let nightly_upgrades_to_stable = select_release_for_channel(
            &with_newer_stable,
            UpdateChannel::Nightly,
            arch,
            &allowed(),
        );
        assert_eq!(
            nightly_upgrades_to_stable
                .candidate
                .as_ref()
                .unwrap()
                .release
                .tag_name,
            "v0.1.8"
        );
        assert_eq!(
            nightly_upgrades_to_stable
                .candidate
                .as_ref()
                .unwrap()
                .channel,
            UpdateChannel::Stable
        );
    }

    #[test]
    fn caps_skipped_entries_at_fifteen() {
        let releases: Vec<GitHubRelease> = (0..20)
            .map(|i| make_release(&format!("v0.1.{i}"), Some("stranger"), false, &[]))
            .collect();
        let outcome =
            select_release_for_channel(&releases, UpdateChannel::Stable, "x86_64", &allowed());
        assert!(outcome.candidate.is_none());
        assert_eq!(outcome.skipped.len(), 15);
    }

    #[test]
    fn finds_release_by_tag_with_same_gates() {
        let arch = "x86_64";
        let releases = vec![
            make_release("v0.1.9", Some("stranger"), false, &[]),
            make_valid_release("v0.1.8-nightly.1.1", arch, true),
        ];
        assert!(find_release_by_tag(&releases, "bad", arch, &allowed()).is_err());
        assert!(find_release_by_tag(&releases, "v0.1.9", arch, &allowed()).is_err());
        assert!(find_release_by_tag(&releases, "v0.1.10", arch, &allowed()).is_err());
        let found = find_release_by_tag(&releases, "v0.1.8-nightly.1.1", arch, &allowed()).unwrap();
        assert_eq!(found.channel, UpdateChannel::Nightly);
    }

    #[test]
    fn parses_and_verifies_sha256sums() {
        let digest_a = "A".repeat(64);
        let digest_b = "b".repeat(64);
        let contents = format!(
            "\n{digest_a}  mchub-v0.1.8-linux-x86_64.tar.gz\r\n{digest_b} *release-manifest.json\n"
        );
        let got = parse_sha256sums(&contents, "mchub-v0.1.8-linux-x86_64.tar.gz").unwrap();
        assert_eq!(got, "a".repeat(64));
        assert!(verify_sha256_hex(&got, &digest_a));
        assert!(!verify_sha256_hex(&got, &digest_b));

        let manifest_hash = parse_sha256sums(&contents, "release-manifest.json").unwrap();
        assert_eq!(manifest_hash, digest_b);

        let conflict = format!("{digest_a}  file.tar.gz\n{digest_b}  file.tar.gz\n");
        assert!(parse_sha256sums(&conflict, "file.tar.gz").is_err());

        let same_dup = format!("{digest_a}  file.tar.gz\n{} *file.tar.gz\n", "a".repeat(64));
        assert_eq!(
            parse_sha256sums(&same_dup, "file.tar.gz").unwrap(),
            "a".repeat(64)
        );

        let single_space = format!("{digest_a} file.tar.gz\n");
        assert!(parse_sha256sums(&single_space, "file.tar.gz").is_err());
    }

    #[test]
    fn validates_release_manifest() {
        let sha = "c".repeat(64);
        let manifest = ReleaseManifest {
            manifest: 1,
            name: "mchub".to_string(),
            tag: "v0.1.8".to_string(),
            version: "0.1.8".to_string(),
            channel: UpdateChannel::Stable,
            git_sha: "abcdef12".to_string(),
            source_ref: "refs/tags/v0.1.8".to_string(),
            built_at: "2026-01-01T00:00:00Z".to_string(),
            updater_protocol: 2,
            db_schema_version: 10,
            db_min_reader_version: 9,
            artifacts: vec![ReleaseManifestArtifact {
                name: "mchub-v0.1.8-linux-x86_64.tar.gz".to_string(),
                arch: "x86_64".to_string(),
                sha256: sha.to_ascii_uppercase(),
                size: 1024,
                glibc_max: "2.35".to_string(),
            }],
        };
        assert!(manifest
            .validate_for("v0.1.8", "x86_64", "mchub-v0.1.8-linux-x86_64.tar.gz", &sha)
            .is_ok());
        assert!(manifest
            .validate_for("v0.1.9", "x86_64", "mchub-v0.1.8-linux-x86_64.tar.gz", &sha)
            .is_err());
        assert!(manifest
            .validate_for(
                "v0.1.8",
                "x86_64",
                "mchub-v0.1.8-linux-x86_64.tar.gz",
                &"d".repeat(64)
            )
            .is_err());
    }

    #[test]
    fn classifies_schema_changes() {
        assert_eq!(
            classify_schema_change(10, 9, Some(10), false),
            UpdateSchemaChange::None
        );
        assert_eq!(
            classify_schema_change(10, 9, Some(11), false),
            UpdateSchemaChange::Upgrade
        );
        assert_eq!(
            classify_schema_change(10, 9, Some(9), true),
            UpdateSchemaChange::CompatibleDowngrade
        );
        assert_eq!(
            classify_schema_change(10, 9, Some(8), true),
            UpdateSchemaChange::IncompatibleDowngrade
        );
        assert_eq!(
            classify_schema_change(10, 9, None, true),
            UpdateSchemaChange::Unknown
        );
        assert_eq!(
            classify_schema_change(10, 9, None, false),
            UpdateSchemaChange::Unknown
        );
    }

    #[test]
    fn sanitizes_and_truncates_release_notes() {
        assert_eq!(sanitize_release_notes(None), "");
        assert_eq!(
            sanitize_release_notes(Some("\u{feff}  hello\r\nworld\r\tok\x00\x07\x1b\x7f!  ")),
            "hello\nworld\n\tok!"
        );
        let long = "é".repeat(MAX_NOTES_BYTES);
        let truncated = sanitize_release_notes(Some(&long));
        assert!(truncated.len() <= MAX_NOTES_BYTES);
        assert!(truncated.ends_with(NOTES_TRUNCATED_SUFFIX));
    }
}
