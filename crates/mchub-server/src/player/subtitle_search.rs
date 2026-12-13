//! Remote subtitle search and download (`/api/hub/media/{item_id}/subtitles/{search,download}`).
//!
//! Security invariants:
//! - Both search and download are strictly gated on `user_can_manage_subtitles(&state, &auth)`
//!   (`Policy.EnableSubtitleManagement || Policy.IsAdministrator` from `GET /Users/Me`).
//! - Upstream Jellyfin calls ALWAYS authenticate with the caller's own Jellyfin session token,
//!   never with `JELLYFIN_API_KEY`.
//! - `item_id` is validated via `is_safe_media_id`; `language` is validated as `[a-z]{2,3}`;
//!   `subtitle_id` is strictly validated as `^[A-Za-z0-9._-]{1,128}$` (no `.` or `..`) and
//!   percent-encoded when building the upstream URL.

use crate::auth::{self, AuthUser, OptionalConnectInfo};
use crate::error::{ApiError, ApiResult};
use crate::jellyfin::build_auth_header;
use crate::player::jf::{jellyfin_base, user_can_manage_subtitles};
use crate::player::remote::is_safe_segment_128;
use crate::player::{bad_gateway, is_demo_mode, not_allowed, rate_limited};
use crate::state::{AppState, LoginRateLimiter};
use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{DefaultBodyLimit, Extension, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use mchub_models::{
    is_safe_media_id, RemoteSubtitleCandidate, RemoteSubtitleDownloadRequest,
    RemoteSubtitleDownloadResponse, RemoteSubtitleSearchResponse,
};
use serde::Deserialize;
use std::sync::Arc;
use std::time::Duration;

const MAX_SUBTITLE_DOWNLOAD_BODY_BYTES: usize = 4 * 1024;
const MAX_SUBTITLE_SEARCH_JSON_BYTES: usize = 2 * 1024 * 1024;
const MAX_SUBTITLE_SEARCH_RESULTS: usize = 50;
const SUBTITLE_SEARCH_LIMIT_PER_MIN: usize = 20;
const SUBTITLE_DOWNLOAD_LIMIT_PER_MIN: usize = 15;

struct SubtitleSearchState {
    search_limiter: LoginRateLimiter,
    download_limiter: LoginRateLimiter,
}

impl SubtitleSearchState {
    fn new() -> Self {
        Self {
            search_limiter: LoginRateLimiter::new(
                SUBTITLE_SEARCH_LIMIT_PER_MIN,
                Duration::from_secs(60),
            ),
            download_limiter: LoginRateLimiter::new(
                SUBTITLE_DOWNLOAD_LIMIT_PER_MIN,
                Duration::from_secs(60),
            ),
        }
    }
}

/// Sub-router merged into `crate::player::router()` under `/api/hub`.
pub fn router() -> Router<Arc<AppState>> {
    let sub_state = Arc::new(SubtitleSearchState::new());

    let download_route = Router::new()
        .route(
            "/media/{item_id}/subtitles/download",
            post(download_handler),
        )
        .layer(DefaultBodyLimit::max(MAX_SUBTITLE_DOWNLOAD_BODY_BYTES));

    Router::new()
        .route("/media/{item_id}/subtitles/search", get(search_handler))
        .merge(download_route)
        .layer(Extension(sub_state))
}

#[derive(Deserialize)]
struct SubtitleSearchQuery {
    #[serde(default)]
    language: Option<String>,
}

fn normalize_iso_language(raw: &str) -> ApiResult<String> {
    if !(2..=3).contains(&raw.len()) || !raw.bytes().all(|b| b.is_ascii_alphabetic()) {
        return Err(ApiError::BadRequest(
            "Language must be a 2- or 3-letter ISO language code".into(),
        ));
    }
    Ok(raw.to_ascii_lowercase())
}

fn non_empty_trimmed(opt: Option<&str>) -> Option<String> {
    opt.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct JfRemoteSubtitleInfo {
    id: Option<String>,
    name: Option<String>,
    #[serde(
        rename = "ThreeLetterISOLanguageName",
        alias = "ThreeLetterIsoLanguageName",
        alias = "Language"
    )]
    language: Option<String>,
    format: Option<String>,
    #[serde(alias = "Provider")]
    provider_name: Option<String>,
    community_rating: Option<f32>,
    download_count: Option<i64>,
    is_hash_match: Option<bool>,
    #[serde(alias = "IsForced")]
    forced: Option<bool>,
    #[serde(alias = "IsHearingImpaired")]
    hearing_impaired: Option<bool>,
}

fn sanitize_candidates(raw: Vec<JfRemoteSubtitleInfo>) -> Vec<RemoteSubtitleCandidate> {
    let mut out = Vec::with_capacity(raw.len().min(MAX_SUBTITLE_SEARCH_RESULTS));
    for entry in raw {
        let Some(raw_id) = entry.id.as_deref().map(str::trim) else {
            continue;
        };
        if !is_safe_segment_128(raw_id) {
            continue;
        }
        let format = non_empty_trimmed(entry.format.as_deref());
        let name = non_empty_trimmed(entry.name.as_deref()).unwrap_or_else(|| match &format {
            Some(fmt) => format!("Subtitle ({fmt})"),
            None => "Subtitle".to_string(),
        });
        out.push(RemoteSubtitleCandidate {
            id: raw_id.to_string(),
            name,
            language: non_empty_trimmed(entry.language.as_deref()),
            format,
            provider: non_empty_trimmed(entry.provider_name.as_deref()),
            community_rating: entry.community_rating.filter(|r| r.is_finite()),
            download_count: entry.download_count.and_then(|n| u64::try_from(n).ok()),
            is_hash_match: entry.is_hash_match.unwrap_or(false),
            is_forced: entry.forced.unwrap_or(false),
            is_hearing_impaired: entry.hearing_impaired.unwrap_or(false),
        });
        if out.len() >= MAX_SUBTITLE_SEARCH_RESULTS {
            break;
        }
    }
    out
}

fn demo_subtitle_candidates(lang: &str) -> Vec<RemoteSubtitleCandidate> {
    match lang {
        "eng" | "en" => vec![
            RemoteSubtitleCandidate {
                id: "demo-sub-eng-hash-1".to_string(),
                name: "English (Hash Match) · Complete".to_string(),
                language: Some("eng".to_string()),
                format: Some("srt".to_string()),
                provider: Some("OpenSubtitles (Demo)".to_string()),
                community_rating: Some(9.4),
                download_count: Some(1842),
                is_hash_match: true,
                is_forced: false,
                is_hearing_impaired: false,
            },
            RemoteSubtitleCandidate {
                id: "demo-sub-eng-sdh-2".to_string(),
                name: "English SDH · Hearing Impaired".to_string(),
                language: Some("eng".to_string()),
                format: Some("srt".to_string()),
                provider: Some("OpenSubtitles (Demo)".to_string()),
                community_rating: Some(9.1),
                download_count: Some(965),
                is_hash_match: false,
                is_forced: false,
                is_hearing_impaired: true,
            },
            RemoteSubtitleCandidate {
                id: "demo-sub-eng-forced-3".to_string(),
                name: "English Forced Signs & Songs".to_string(),
                language: Some("eng".to_string()),
                format: Some("ass".to_string()),
                provider: Some("SubDB (Demo)".to_string()),
                community_rating: Some(8.8),
                download_count: Some(412),
                is_hash_match: false,
                is_forced: true,
                is_hearing_impaired: false,
            },
        ],
        "spa" | "es" => vec![
            RemoteSubtitleCandidate {
                id: "demo-sub-spa-hash-1".to_string(),
                name: "Español (Hash Match)".to_string(),
                language: Some("spa".to_string()),
                format: Some("srt".to_string()),
                provider: Some("OpenSubtitles (Demo)".to_string()),
                community_rating: Some(9.2),
                download_count: Some(1210),
                is_hash_match: true,
                is_forced: false,
                is_hearing_impaired: false,
            },
            RemoteSubtitleCandidate {
                id: "demo-sub-spa-sdh-2".to_string(),
                name: "Español (SDH)".to_string(),
                language: Some("spa".to_string()),
                format: Some("srt".to_string()),
                provider: Some("OpenSubtitles (Demo)".to_string()),
                community_rating: Some(8.7),
                download_count: Some(530),
                is_hash_match: false,
                is_forced: false,
                is_hearing_impaired: true,
            },
        ],
        "fre" | "fra" | "fr" => vec![
            RemoteSubtitleCandidate {
                id: "demo-sub-fre-hash-1".to_string(),
                name: "Français (Hash Match)".to_string(),
                language: Some("fre".to_string()),
                format: Some("srt".to_string()),
                provider: Some("OpenSubtitles (Demo)".to_string()),
                community_rating: Some(9.0),
                download_count: Some(840),
                is_hash_match: true,
                is_forced: false,
                is_hearing_impaired: false,
            },
            RemoteSubtitleCandidate {
                id: "demo-sub-fre-sdh-2".to_string(),
                name: "Français (Malentendants)".to_string(),
                language: Some("fre".to_string()),
                format: Some("srt".to_string()),
                provider: Some("OpenSubtitles (Demo)".to_string()),
                community_rating: Some(8.5),
                download_count: Some(310),
                is_hash_match: false,
                is_forced: false,
                is_hearing_impaired: true,
            },
        ],
        other => vec![
            RemoteSubtitleCandidate {
                id: format!("demo-sub-{other}-hash-1"),
                name: format!("{} (Hash Match)", other.to_ascii_uppercase()),
                language: Some(other.to_string()),
                format: Some("srt".to_string()),
                provider: Some("OpenSubtitles (Demo)".to_string()),
                community_rating: Some(8.9),
                download_count: Some(620),
                is_hash_match: true,
                is_forced: false,
                is_hearing_impaired: false,
            },
            RemoteSubtitleCandidate {
                id: format!("demo-sub-{other}-sdh-2"),
                name: format!("{} SDH", other.to_ascii_uppercase()),
                language: Some(other.to_string()),
                format: Some("srt".to_string()),
                provider: Some("OpenSubtitles (Demo)".to_string()),
                community_rating: Some(8.4),
                download_count: Some(245),
                is_hash_match: false,
                is_forced: false,
                is_hearing_impaired: true,
            },
        ],
    }
}

async fn read_bytes_bounded(
    mut resp: reqwest::Response,
    max_bytes: usize,
    context: &str,
) -> ApiResult<Vec<u8>> {
    if resp
        .content_length()
        .is_some_and(|len| len > max_bytes as u64)
    {
        return Err(bad_gateway(format!(
            "{context} response exceeded size limit"
        )));
    }
    let initial_cap = resp
        .content_length()
        .and_then(|len| usize::try_from(len).ok())
        .map_or(0, |len| len.min(max_bytes).min(64 * 1024));
    let mut buf = Vec::with_capacity(initial_cap);
    while let Some(chunk) = resp.chunk().await.map_err(|err| {
        tracing::warn!(error = %err.without_url(), "{context} read failed");
        bad_gateway(format!("{context} read failed"))
    })? {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(bad_gateway(format!(
                "{context} response exceeded size limit"
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

async fn search_handler(
    State(state): State<Arc<AppState>>,
    Extension(sub_state): Extension<Arc<SubtitleSearchState>>,
    auth: AuthUser,
    Path(item_id): Path<String>,
    query: Result<Query<SubtitleSearchQuery>, QueryRejection>,
) -> ApiResult<Json<RemoteSubtitleSearchResponse>> {
    if !is_safe_media_id(&item_id) {
        return Err(ApiError::BadRequest("Invalid media item ID".into()));
    }
    let Query(params) =
        query.map_err(|_| ApiError::BadRequest("Invalid subtitle search query".into()))?;
    let raw_lang = params.language.as_deref().ok_or_else(|| {
        ApiError::BadRequest("Language must be a 2- or 3-letter ISO language code".into())
    })?;
    let language = normalize_iso_language(raw_lang)?;

    if let Err(retry_secs) = sub_state
        .search_limiter
        .check_and_record(&auth.session.user.id)
    {
        return Err(rate_limited(format!(
            "Too many subtitle searches. Wait {retry_secs}s and try again."
        )));
    }

    if !user_can_manage_subtitles(&state, &auth).await? {
        return Err(not_allowed(
            "Your account is not allowed to search or download subtitles",
        ));
    }

    if is_demo_mode(&state) {
        let results = demo_subtitle_candidates(&language);
        return Ok(Json(RemoteSubtitleSearchResponse {
            item_id,
            language,
            results,
        }));
    }

    let base = jellyfin_base(&state)?;
    let auth_header = build_auth_header(&auth.session.jf_device_id, Some(&auth.jf_access_token));
    let url = format!("{base}/Items/{item_id}/RemoteSearch/Subtitles/{language}");
    let resp = state
        .http
        .get(&url)
        .header("Authorization", &auth_header)
        .send()
        .await
        .map_err(|err| {
            tracing::warn!(error = %err.without_url(), "Jellyfin remote subtitle search GET failed");
            bad_gateway("Could not reach Jellyfin server")
        })?;
    let status = resp.status();
    let results = match status {
        StatusCode::OK => {
            let bytes = read_bytes_bounded(
                resp,
                MAX_SUBTITLE_SEARCH_JSON_BYTES,
                "Jellyfin subtitle search",
            )
            .await?;
            if bytes.iter().all(|b| b.is_ascii_whitespace()) {
                Vec::new()
            } else {
                let raw: Option<Vec<JfRemoteSubtitleInfo>> = serde_json::from_slice(&bytes)
                    .map_err(|err| {
                        tracing::warn!(
                            error = %err,
                            "Failed decoding Jellyfin remote subtitle search JSON"
                        );
                        bad_gateway("Invalid subtitle search response from Jellyfin server")
                    })?;
                sanitize_candidates(raw.unwrap_or_default())
            }
        }
        StatusCode::NO_CONTENT => Vec::new(),
        StatusCode::FORBIDDEN => {
            return Err(not_allowed(
                "Subtitle search is not allowed for this account",
            ));
        }
        StatusCode::NOT_FOUND => {
            return Err(ApiError::NotFound("Media item not found".into()));
        }
        StatusCode::UNAUTHORIZED => {
            return Err(ApiError::Unauthorized(
                "Jellyfin session expired or invalid".into(),
            ));
        }
        StatusCode::TOO_MANY_REQUESTS => {
            return Err(rate_limited("Jellyfin rate limit exceeded"));
        }
        _ => {
            tracing::warn!(
                status = status.as_u16(),
                "Unexpected Jellyfin remote subtitle search status"
            );
            return Err(bad_gateway(format!(
                "Jellyfin subtitle search failed (HTTP {})",
                status.as_u16()
            )));
        }
    };

    Ok(Json(RemoteSubtitleSearchResponse {
        item_id,
        language,
        results,
    }))
}

async fn download_handler(
    State(state): State<Arc<AppState>>,
    Extension(sub_state): Extension<Arc<SubtitleSearchState>>,
    headers: HeaderMap,
    remote: OptionalConnectInfo,
    auth: AuthUser,
    Path(item_id): Path<String>,
    payload: Result<Json<RemoteSubtitleDownloadRequest>, JsonRejection>,
) -> ApiResult<Json<RemoteSubtitleDownloadResponse>> {
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;
    if !is_safe_media_id(&item_id) {
        return Err(ApiError::BadRequest("Invalid media item ID".into()));
    }
    let Json(req) = match payload {
        Ok(json) => json,
        Err(rejection) if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE => {
            return Err(ApiError::PayloadTooLarge(
                "Subtitle download payload exceeds 4 KiB".into(),
            ));
        }
        Err(rejection) => {
            return Err(ApiError::with_code(
                rejection.status(),
                "bad_request",
                "Invalid subtitle download JSON",
            ));
        }
    };
    if !is_safe_segment_128(&req.subtitle_id) {
        return Err(ApiError::BadRequest("Invalid subtitle ID".into()));
    }

    if let Err(retry_secs) = sub_state
        .download_limiter
        .check_and_record(&auth.session.user.id)
    {
        return Err(rate_limited(format!(
            "Too many subtitle downloads. Wait {retry_secs}s and try again."
        )));
    }

    if !user_can_manage_subtitles(&state, &auth).await? {
        return Err(not_allowed(
            "Your account is not allowed to search or download subtitles",
        ));
    }

    if is_demo_mode(&state) {
        return Ok(Json(RemoteSubtitleDownloadResponse {
            ok: true,
            accepted: true,
        }));
    }

    let base = jellyfin_base(&state)?;
    let auth_header = build_auth_header(&auth.session.jf_device_id, Some(&auth.jf_access_token));
    let encoded_sub_id = urlencoding::encode(&req.subtitle_id);
    let url = format!("{base}/Items/{item_id}/RemoteSearch/Subtitles/{encoded_sub_id}");
    let resp = state
        .http
        .post(&url)
        .header("Authorization", &auth_header)
        .send()
        .await
        .map_err(|err| {
            tracing::warn!(error = %err.without_url(), "Jellyfin remote subtitle download POST failed");
            bad_gateway("Could not reach Jellyfin server")
        })?;
    let status = resp.status();
    if status.is_success() {
        return Ok(Json(RemoteSubtitleDownloadResponse {
            ok: true,
            accepted: true,
        }));
    }
    match status {
        StatusCode::FORBIDDEN => Err(not_allowed(
            "Subtitle download is not allowed for this account",
        )),
        StatusCode::NOT_FOUND => Err(ApiError::NotFound(
            "Media item or subtitle candidate not found".into(),
        )),
        StatusCode::UNAUTHORIZED => Err(ApiError::Unauthorized(
            "Jellyfin session expired or invalid".into(),
        )),
        StatusCode::TOO_MANY_REQUESTS => Err(rate_limited("Jellyfin rate limit exceeded")),
        _ => {
            tracing::warn!(
                status = status.as_u16(),
                "Unexpected Jellyfin remote subtitle download status"
            );
            Err(bad_gateway(format!(
                "Jellyfin subtitle download failed (HTTP {})",
                status.as_u16()
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn language_normalization_enforces_strict_iso_codes() {
        assert_eq!(normalize_iso_language("eng").unwrap(), "eng");
        assert_eq!(normalize_iso_language("ENG").unwrap(), "eng");
        assert_eq!(normalize_iso_language("en").unwrap(), "en");
        assert_eq!(normalize_iso_language("Fr").unwrap(), "fr");

        for bad in [
            "", "e", "engl", "en-US", "en_US", "eng/", "../", "e1g", " en",
        ] {
            assert!(
                normalize_iso_language(bad).is_err(),
                "should reject {bad:?}"
            );
        }
    }

    #[test]
    fn sanitize_candidates_drops_unsafe_ids_and_caps_results() {
        let mut raw = vec![
            JfRemoteSubtitleInfo {
                id: Some("../evil".into()),
                name: Some("Evil".into()),
                ..Default::default()
            },
            JfRemoteSubtitleInfo {
                id: Some("bad/slash".into()),
                name: Some("Slash".into()),
                ..Default::default()
            },
            JfRemoteSubtitleInfo {
                id: Some("has space".into()),
                name: Some("Space".into()),
                ..Default::default()
            },
            JfRemoteSubtitleInfo {
                id: Some("good_id.1-en".into()),
                name: Some("English SRT".into()),
                language: Some("eng".into()),
                format: Some("srt".into()),
                provider_name: Some("OpenSubtitles".into()),
                community_rating: Some(9.5),
                download_count: Some(420),
                is_hash_match: Some(true),
                forced: Some(false),
                hearing_impaired: Some(true),
            },
        ];
        for i in 0..70 {
            raw.push(JfRemoteSubtitleInfo {
                id: Some(format!("sub-{i}")),
                name: Some(format!("Sub {i}")),
                download_count: Some(-1),
                community_rating: Some(f32::NAN),
                ..Default::default()
            });
        }
        let cleaned = sanitize_candidates(raw);
        assert_eq!(cleaned.len(), MAX_SUBTITLE_SEARCH_RESULTS);
        assert_eq!(cleaned[0].id, "good_id.1-en");
        assert_eq!(cleaned[0].provider.as_deref(), Some("OpenSubtitles"));
        assert!(cleaned[0].is_hash_match);
        assert!(cleaned[0].is_hearing_impaired);
        assert!(!cleaned[0].is_forced);
        assert_eq!(cleaned[0].download_count, Some(420));
        assert_eq!(cleaned[1].download_count, None);
        assert_eq!(cleaned[1].community_rating, None);
    }
}
