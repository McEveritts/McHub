//! Live TV EPG Timetable Guide (`/api/hub/epg/*`).

pub mod demo;
pub mod jf;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{Query, State};
use axum::http::{header, HeaderValue};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use chrono::{DateTime, Duration as ChronoDuration, SecondsFormat, Utc};
use mchub_models::{normalize_epg_hours, EpgGuideResponse, EPG_DEFAULT_HOURS};
use serde::Deserialize;

use crate::auth::AuthUser;
use crate::error::{ApiError, ApiResult};
use crate::state::{AppState, KeyedAsyncLocks, LoginRateLimiter};

const EPG_RATE_LIMIT_MAX: usize = 30;
const EPG_RATE_LIMIT_WINDOW: Duration = Duration::from_secs(60);
const EPG_CACHE_MAX_ENTRIES: usize = 128;
const EPG_CACHE_POSITIVE_TTL: Duration = Duration::from_secs(60);
const EPG_CACHE_NEGATIVE_TTL: Duration = Duration::from_secs(10);

#[derive(Clone, Debug)]
enum CachedEpgValue {
    Positive(EpgGuideResponse),
    Negative(String),
}

#[derive(Clone, Debug)]
struct CachedEpgEntry {
    fetched_at: Instant,
    value: CachedEpgValue,
}

impl CachedEpgEntry {
    fn is_fresh_at(&self, now: Instant) -> bool {
        let ttl = match self.value {
            CachedEpgValue::Positive(_) => EPG_CACHE_POSITIVE_TTL,
            CachedEpgValue::Negative(_) => EPG_CACHE_NEGATIVE_TTL,
        };
        now.duration_since(self.fetched_at) < ttl
    }
}

enum EpgCacheLookup {
    Hit(EpgGuideResponse),
    NegativeHit(String),
    Miss,
}

pub struct EpgState {
    limiter: LoginRateLimiter,
    cache: Mutex<HashMap<(String, u32), CachedEpgEntry>>,
    in_flight: KeyedAsyncLocks,
}

impl Default for EpgState {
    fn default() -> Self {
        Self::new()
    }
}

impl EpgState {
    pub fn new() -> Self {
        Self {
            limiter: LoginRateLimiter::new(EPG_RATE_LIMIT_MAX, EPG_RATE_LIMIT_WINDOW),
            cache: Mutex::new(HashMap::new()),
            in_flight: KeyedAsyncLocks::new(),
        }
    }

    fn get_cached(&self, user_id: &str, hours: u32) -> EpgCacheLookup {
        let now = Instant::now();
        let guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = guard.get(&(user_id.to_string(), hours)) else {
            return EpgCacheLookup::Miss;
        };
        if !entry.is_fresh_at(now) {
            return EpgCacheLookup::Miss;
        }
        match &entry.value {
            CachedEpgValue::Positive(resp) => EpgCacheLookup::Hit(resp.clone()),
            CachedEpgValue::Negative(err) => EpgCacheLookup::NegativeHit(err.clone()),
        }
    }

    fn insert_cache(&self, user_id: &str, hours: u32, value: CachedEpgValue) {
        let now = Instant::now();
        let key = (user_id.to_string(), hours);
        let mut guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|_, entry| entry.is_fresh_at(now));
        if guard.len() >= EPG_CACHE_MAX_ENTRIES && !guard.contains_key(&key) {
            if let Some(oldest_key) = guard
                .iter()
                .min_by_key(|(_, entry)| entry.fetched_at)
                .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest_key);
            }
        }
        guard.insert(
            key,
            CachedEpgEntry {
                fetched_at: now,
                value,
            },
        );
    }
}

pub fn router() -> Router<Arc<AppState>> {
    Router::new().route("/guide", get(guide_handler))
}

#[derive(Deserialize)]
struct GuideQuery {
    #[serde(default)]
    hours: Option<String>,
    #[serde(default)]
    refresh: Option<String>,
}

/// Floors `now` to the current UTC half-hour boundary and returns `[window_start, window_end]`.
pub(crate) fn aligned_window_utc(now: DateTime<Utc>, hours: u32) -> (DateTime<Utc>, DateTime<Utc>) {
    const HALF_HOUR_SECS: i64 = 30 * 60;
    let aligned_secs = now.timestamp().div_euclid(HALF_HOUR_SECS) * HALF_HOUR_SECS;
    let window_start = DateTime::from_timestamp(aligned_secs, 0).unwrap_or(now);
    let window_end = window_start + ChronoDuration::hours(i64::from(hours));
    (window_start, window_end)
}

pub(crate) fn format_utc_rfc3339(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(SecondsFormat::Secs, true)
}

pub(crate) fn unavailable_guide(hours: u32, err_msg: String) -> EpgGuideResponse {
    let now = Utc::now();
    let (window_start, window_end) = aligned_window_utc(now, hours);
    EpgGuideResponse {
        window_start: format_utc_rfc3339(window_start),
        window_end: format_utc_rfc3339(window_end),
        generated_at: format_utc_rfc3339(now),
        hours,
        demo_mode: false,
        channels: Vec::new(),
        jellyfin_error: Some(err_msg),
    }
}

fn parse_hours_param(raw: Option<&str>) -> ApiResult<u32> {
    let Some(val) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(EPG_DEFAULT_HOURS);
    };
    let parsed: u32 = val.parse().map_err(|_| {
        ApiError::BadRequest("Invalid hours parameter: expected an integer between 1 and 24".into())
    })?;
    normalize_epg_hours(parsed).ok_or_else(|| {
        ApiError::BadRequest("Invalid hours parameter: expected an integer between 1 and 24".into())
    })
}

async fn fetch_cached_or_live(
    state: &AppState,
    auth: &AuthUser,
    hours: u32,
    force_refresh: bool,
) -> ApiResult<EpgGuideResponse> {
    let user_id = &auth.session.user.id;
    if !force_refresh {
        match state.epg.get_cached(user_id, hours) {
            EpgCacheLookup::Hit(resp) => return Ok(resp),
            EpgCacheLookup::NegativeHit(err) => return Ok(unavailable_guide(hours, err)),
            EpgCacheLookup::Miss => {}
        }
    }

    let lock_key = format!("{user_id}:{hours}");
    let _fetch_guard = state.epg.in_flight.lock_owned(&lock_key).await;

    if !force_refresh {
        match state.epg.get_cached(user_id, hours) {
            EpgCacheLookup::Hit(resp) => return Ok(resp),
            EpgCacheLookup::NegativeHit(err) => return Ok(unavailable_guide(hours, err)),
            EpgCacheLookup::Miss => {}
        }
    }

    match jf::fetch_guide(state, auth, hours).await {
        jf::JfGuideOutcome::Ok(resp) => {
            if resp.jellyfin_error.is_none() {
                state
                    .epg
                    .insert_cache(user_id, hours, CachedEpgValue::Positive(resp.clone()));
            }
            Ok(resp)
        }
        jf::JfGuideOutcome::Unconfigured(resp) | jf::JfGuideOutcome::Unauthorized(resp) => Ok(resp),
        jf::JfGuideOutcome::UpstreamError(err) => {
            state
                .epg
                .insert_cache(user_id, hours, CachedEpgValue::Negative(err.clone()));
            Ok(unavailable_guide(hours, err))
        }
    }
}

async fn guide_handler(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
    Query(params): Query<GuideQuery>,
) -> ApiResult<impl IntoResponse> {
    crate::jellyfin::revalidate_session(&state, &mut auth, false).await?;
    let hours = parse_hours_param(params.hours.as_deref())?;
    let force_refresh = params
        .refresh
        .as_deref()
        .map(str::trim)
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));

    if let Err(retry_secs) = state.epg.limiter.check_and_record(&auth.session.user.id) {
        return Err(ApiError::TooManyRequests(format!(
            "Too many TV guide requests. Wait {retry_secs}s and try again."
        )));
    }

    let guide = if crate::player::is_demo_mode(&state) {
        demo::build_demo_guide(hours)
    } else {
        fetch_cached_or_live(&state, &auth, hours, force_refresh).await?
    };

    Ok((
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(guide),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Timelike;

    #[test]
    fn aligned_window_utc_floors_to_half_hour_boundary() {
        let dt = DateTime::parse_from_rfc3339("2026-12-13T02:47:19Z")
            .unwrap()
            .with_timezone(&Utc);
        let (start, end) = aligned_window_utc(dt, 6);
        assert_eq!(start.minute(), 30);
        assert_eq!(start.second(), 0);
        assert_eq!(format_utc_rfc3339(start), "2026-12-13T02:30:00Z");
        assert_eq!(format_utc_rfc3339(end), "2026-12-13T08:30:00Z");

        let dt2 = DateTime::parse_from_rfc3339("2026-12-13T02:14:59Z")
            .unwrap()
            .with_timezone(&Utc);
        let (start2, end2) = aligned_window_utc(dt2, 24);
        assert_eq!(format_utc_rfc3339(start2), "2026-12-13T02:00:00Z");
        assert_eq!(format_utc_rfc3339(end2), "2026-12-14T02:00:00Z");
    }

    #[test]
    fn cache_evicts_oldest_when_at_capacity() {
        let state = EpgState::new();
        for i in 0..(EPG_CACHE_MAX_ENTRIES + 5) {
            state.insert_cache(
                &format!("user-{i}"),
                6,
                CachedEpgValue::Negative(format!("err-{i}")),
            );
        }
        let guard = state.cache.lock().unwrap();
        assert_eq!(guard.len(), EPG_CACHE_MAX_ENTRIES);
    }
}
