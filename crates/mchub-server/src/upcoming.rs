use std::time::Duration;

use chrono::{Duration as ChronoDuration, NaiveDate, SecondsFormat, Utc};
use mchub_models::{MediaKind, UpcomingDrop};
use serde::Deserialize;
use tracing::debug;

use crate::{
    auth::AuthUser,
    state::{AppState, CacheLookup},
};

const CACHE_TTL: Duration = Duration::from_secs(300);
const MAX_DROPS: usize = 12;
const MAX_UPCOMING_JSON_BYTES: usize = 4 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SonarrEpisode {
    id: i64,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    season_number: Option<u32>,
    #[serde(default)]
    episode_number: Option<u32>,
    #[serde(default)]
    air_date_utc: Option<String>,
    #[serde(default)]
    air_date: Option<String>,
    #[serde(default)]
    has_file: bool,
    #[serde(default)]
    monitored: bool,
    #[serde(default)]
    series: Option<SonarrSeries>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SonarrSeries {
    #[serde(default)]
    title: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RadarrMovie {
    id: i64,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    year: Option<u32>,
    #[serde(default)]
    in_cinemas: Option<String>,
    #[serde(default)]
    digital_release: Option<String>,
    #[serde(default)]
    physical_release: Option<String>,
    #[serde(default)]
    has_file: bool,
    #[serde(default)]
    monitored: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SeerrDiscoverResponse {
    #[serde(default)]
    results: Vec<SeerrDiscoverItem>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SeerrDiscoverItem {
    id: i64,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    release_date: Option<String>,
    #[serde(default)]
    first_air_date: Option<String>,
    #[serde(default)]
    media_info: Option<SeerrMediaInfo>,
}

#[derive(Deserialize)]
struct SeerrMediaInfo {
    #[serde(default)]
    status: Option<i64>,
}

enum SourceFetch<T> {
    Unconfigured,
    Ok(T),
    Failed { auth_error: bool },
}

pub async fn fetch_upcoming_drops(state: &AppState, auth: &AuthUser) -> Vec<UpcomingDrop> {
    let has_arr = (state.config.sonarr_url.is_some() && state.config.sonarr_api_key.is_some())
        || (state.config.radarr_url.is_some() && state.config.radarr_api_key.is_some());

    if state.config.demo_mode && !has_arr && state.config.jellyseerr_url.is_none() {
        return demo_upcoming_drops();
    }

    if has_arr {
        match state.upcoming_cache.get_fresh_state(CACHE_TTL) {
            CacheLookup::Hit(cached) if !cached.is_empty() => return cached,
            CacheLookup::Hit(_) | CacheLookup::NegativeHit => {}
            CacheLookup::Miss => {
                let _fetch_guard = state.upcoming_cache.lock_fetch().await;
                match state.upcoming_cache.get_fresh_state(CACHE_TTL) {
                    CacheLookup::Hit(cached) if !cached.is_empty() => return cached,
                    CacheLookup::Hit(_) | CacheLookup::NegativeHit => {}
                    CacheLookup::Miss => {
                        let (drops, any_configured, any_succeeded) =
                            fetch_arr_calendar(state).await;
                        if any_succeeded || !any_configured {
                            state.upcoming_cache.set(drops.clone());
                            if !drops.is_empty() {
                                return drops;
                            }
                        } else {
                            state.upcoming_cache.set_negative();
                        }
                    }
                }
            }
        }
    }

    if let (Some(seerr_base), Some(cookies)) = (
        state.config.jellyseerr_url.as_deref(),
        auth.seerr_cookies.as_deref(),
    ) {
        // Keep user-cookie-scoped Seerr discover results uncached globally so per-user
        // locale/region preferences cannot bleed across accounts (still cached inside each
        // user's own `MediaHomeCache` entry on the home view).
        let _ = has_arr;
        return fetch_seerr_upcoming(state, seerr_base, cookies).await.0;
    }

    Vec::new()
}

async fn fetch_arr_calendar(state: &AppState) -> (Vec<UpcomingDrop>, bool, bool) {
    let now = Utc::now();
    let start = now.format("%Y-%m-%d").to_string();
    let end = (now + ChronoDuration::days(14))
        .format("%Y-%m-%d")
        .to_string();

    let (sonarr_res, radarr_res) = tokio::join!(
        fetch_sonarr_calendar(state, &start, &end),
        fetch_radarr_calendar(state, &start, &end),
    );

    let mut any_configured = false;
    let mut any_succeeded = false;
    let mut drops = Vec::new();
    for res in [sonarr_res, radarr_res] {
        match res {
            SourceFetch::Unconfigured => {}
            SourceFetch::Ok(items) => {
                any_configured = true;
                any_succeeded = true;
                drops.extend(items);
            }
            SourceFetch::Failed { .. } => {
                any_configured = true;
            }
        }
    }
    drops.sort_by(|a, b| a.release_date.cmp(&b.release_date));
    drops.truncate(MAX_DROPS);
    (drops, any_configured, any_succeeded)
}

async fn fetch_sonarr_calendar(
    state: &AppState,
    start: &str,
    end: &str,
) -> SourceFetch<Vec<UpcomingDrop>> {
    let (Some(base), Some(api_key)) = (
        state.config.sonarr_url.as_deref(),
        state.config.sonarr_api_key.as_deref(),
    ) else {
        return SourceFetch::Unconfigured;
    };

    let url = format!("{base}/api/v3/calendar?start={start}&end={end}&includeSeries=true");
    let resp = match state
        .http
        .get(&url)
        .header("X-Api-Key", api_key)
        .send()
        .await
    {
        Ok(r) if r.status().is_success() => r,
        Ok(r) => {
            debug!(status = %r.status(), "Sonarr calendar request returned non-2xx");
            return SourceFetch::Failed { auth_error: false };
        }
        Err(err) => {
            debug!(error = %err.without_url(), "Sonarr calendar request failed");
            return SourceFetch::Failed { auth_error: false };
        }
    };

    let episodes: Vec<SonarrEpisode> =
        match crate::jellyfin::read_json_bounded(resp, MAX_UPCOMING_JSON_BYTES, "Sonarr calendar")
            .await
        {
            Ok(list) => list,
            Err(err) => {
                debug!(error = %err, "Failed to parse Sonarr calendar JSON");
                return SourceFetch::Failed { auth_error: false };
            }
        };

    SourceFetch::Ok(
        episodes
            .into_iter()
            .filter(|ep| !ep.has_file)
            .filter_map(|ep| {
                let release_date = ep.air_date_utc.or(ep.air_date)?;
                let series_title = ep
                    .series
                    .and_then(|s| s.title)
                    .filter(|t| !t.trim().is_empty())
                    .unwrap_or_else(|| "Upcoming series".to_string());
                let code = match (ep.season_number, ep.episode_number) {
                    (Some(s), Some(e)) => Some(format!("S{s:02}E{e:02}")),
                    (None, Some(e)) => Some(format!("Ep {e}")),
                    _ => None,
                };
                let detail = match (code, ep.title.as_deref().filter(|t| !t.trim().is_empty())) {
                    (Some(c), Some(t)) => Some(format!("{c} · {t}")),
                    (Some(c), None) => Some(c),
                    (None, Some(t)) => Some(t.to_string()),
                    (None, None) => None,
                };
                Some(UpcomingDrop {
                    id: format!("sonarr-{}", ep.id),
                    title: series_title,
                    kind: MediaKind::Episode,
                    detail,
                    release_date,
                    source: "Sonarr".to_string(),
                    monitored: ep.monitored,
                    available: false,
                })
            })
            .collect(),
    )
}

async fn fetch_radarr_calendar(
    state: &AppState,
    start: &str,
    end: &str,
) -> SourceFetch<Vec<UpcomingDrop>> {
    let (Some(base), Some(api_key)) = (
        state.config.radarr_url.as_deref(),
        state.config.radarr_api_key.as_deref(),
    ) else {
        return SourceFetch::Unconfigured;
    };

    let url = format!("{base}/api/v3/calendar?start={start}&end={end}");
    let resp = match state
        .http
        .get(&url)
        .header("X-Api-Key", api_key)
        .send()
        .await
    {
        Ok(r) if r.status().is_success() => r,
        Ok(r) => {
            debug!(status = %r.status(), "Radarr calendar request returned non-2xx");
            return SourceFetch::Failed { auth_error: false };
        }
        Err(err) => {
            debug!(error = %err.without_url(), "Radarr calendar request failed");
            return SourceFetch::Failed { auth_error: false };
        }
    };

    let movies: Vec<RadarrMovie> =
        match crate::jellyfin::read_json_bounded(resp, MAX_UPCOMING_JSON_BYTES, "Radarr calendar")
            .await
        {
            Ok(list) => list,
            Err(err) => {
                debug!(error = %err, "Failed to parse Radarr calendar JSON");
                return SourceFetch::Failed { auth_error: false };
            }
        };

    SourceFetch::Ok(
        movies
            .into_iter()
            .filter(|m| !m.has_file)
            .filter_map(|m| {
                let release_date = m.digital_release.or(m.physical_release).or(m.in_cinemas)?;
                let title = m
                    .title
                    .filter(|t| !t.trim().is_empty())
                    .unwrap_or_else(|| "Upcoming movie".to_string());
                Some(UpcomingDrop {
                    id: format!("radarr-{}", m.id),
                    title,
                    kind: MediaKind::Movie,
                    detail: m.year.map(|y| y.to_string()),
                    release_date,
                    source: "Radarr".to_string(),
                    monitored: m.monitored,
                    available: false,
                })
            })
            .collect(),
    )
}

async fn fetch_seerr_upcoming(
    state: &AppState,
    seerr_base: &str,
    cookies: &str,
) -> (Vec<UpcomingDrop>, bool, bool) {
    let movies_url = format!("{seerr_base}/api/v1/discover/movies/upcoming?page=1");
    let tv_url = format!("{seerr_base}/api/v1/discover/tv/upcoming?page=1");

    let (movies_res, tv_res) = tokio::join!(
        fetch_seerr_discover(state, &movies_url, cookies),
        fetch_seerr_discover(state, &tv_url, cookies),
    );

    let today = Utc::now().date_naive();
    let cutoff = today + ChronoDuration::days(30);
    let mut any_succeeded = false;
    let mut any_auth_error = false;
    let mut drops = Vec::new();

    for (res, kind) in [(movies_res, MediaKind::Movie), (tv_res, MediaKind::Series)] {
        match res {
            SourceFetch::Unconfigured => {}
            SourceFetch::Ok(items) => {
                any_succeeded = true;
                for item in items {
                    if let Some(drop_item) = map_seerr_upcoming(item, kind, today, cutoff) {
                        drops.push(drop_item);
                    }
                }
            }
            SourceFetch::Failed { auth_error } => {
                any_auth_error |= auth_error;
            }
        }
    }

    drops.sort_by(|a, b| a.release_date.cmp(&b.release_date));
    drops.truncate(MAX_DROPS);
    (drops, any_succeeded, any_auth_error)
}

async fn fetch_seerr_discover(
    state: &AppState,
    url: &str,
    cookies: &str,
) -> SourceFetch<Vec<SeerrDiscoverItem>> {
    let resp = match state
        .http
        .get(url)
        .header(reqwest::header::COOKIE, cookies)
        .send()
        .await
    {
        Ok(r) if r.status().is_success() => r,
        Ok(r) => {
            let status = r.status();
            debug!(status = %status, "Seerr discover request returned non-2xx");
            let auth_error = matches!(
                status,
                reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN
            );
            return SourceFetch::Failed { auth_error };
        }
        Err(err) => {
            debug!(error = %err.without_url(), "Seerr discover request failed");
            return SourceFetch::Failed { auth_error: false };
        }
    };
    match crate::jellyfin::read_json_bounded::<SeerrDiscoverResponse>(
        resp,
        MAX_UPCOMING_JSON_BYTES,
        "Seerr discover",
    )
    .await
    {
        Ok(r) => SourceFetch::Ok(r.results),
        Err(err) => {
            debug!(error = %err, "Failed to parse Seerr discover JSON");
            SourceFetch::Failed { auth_error: false }
        }
    }
}

fn map_seerr_upcoming(
    item: SeerrDiscoverItem,
    kind: MediaKind,
    today: NaiveDate,
    cutoff: NaiveDate,
) -> Option<UpcomingDrop> {
    let status = item.media_info.as_ref().and_then(|m| m.status);
    if status == Some(5) {
        return None;
    }
    let raw_date = match kind {
        MediaKind::Movie => item.release_date,
        _ => item.first_air_date,
    }?;
    let parsed_date = NaiveDate::parse_from_str(raw_date.trim(), "%Y-%m-%d").ok()?;
    if parsed_date < today || parsed_date > cutoff {
        return None;
    }
    let title = match kind {
        MediaKind::Movie => item.title.or(item.name),
        _ => item.name.or(item.title),
    }?;
    if title.trim().is_empty() {
        return None;
    }

    Some(UpcomingDrop {
        id: format!("seerr-{}-{}", kind.as_str(), item.id),
        title,
        kind,
        detail: Some(kind.label().to_string()),
        release_date: format!("{raw_date}T00:00:00Z"),
        source: "Seerr".to_string(),
        monitored: status.is_some_and(|s| s >= 2),
        available: false,
    })
}

fn demo_upcoming_drops() -> Vec<UpcomingDrop> {
    let now = Utc::now();
    let rel = |hours: i64| -> String {
        (now + ChronoDuration::hours(hours)).to_rfc3339_opts(SecondsFormat::Secs, true)
    };
    vec![
        UpcomingDrop {
            id: "demo-up-severance-s2e5".to_string(),
            title: "Severance".to_string(),
            kind: MediaKind::Episode,
            detail: Some("S02E05 · Trojan's Horse".to_string()),
            release_date: rel(14),
            source: "Sonarr".to_string(),
            monitored: true,
            available: false,
        },
        UpcomingDrop {
            id: "demo-up-silo-s2e7".to_string(),
            title: "Silo".to_string(),
            kind: MediaKind::Episode,
            detail: Some("S02E07 · The Dive".to_string()),
            release_date: rel(38),
            source: "Sonarr".to_string(),
            monitored: true,
            available: false,
        },
        UpcomingDrop {
            id: "demo-up-mickey17".to_string(),
            title: "Mickey 17".to_string(),
            kind: MediaKind::Movie,
            detail: Some("2025 · Digital Release".to_string()),
            release_date: rel(72),
            source: "Radarr".to_string(),
            monitored: true,
            available: false,
        },
        UpcomingDrop {
            id: "demo-up-andor-s2e1".to_string(),
            title: "Andor".to_string(),
            kind: MediaKind::Episode,
            detail: Some("S02E01 · Season Premiere".to_string()),
            release_date: rel(120),
            source: "Sonarr".to_string(),
            monitored: true,
            available: false,
        },
        UpcomingDrop {
            id: "demo-up-slowhorses-s5e1".to_string(),
            title: "Slow Horses".to_string(),
            kind: MediaKind::Episode,
            detail: Some("S05E01 · Bad Dates".to_string()),
            release_date: rel(168),
            source: "Seerr".to_string(),
            monitored: false,
            available: false,
        },
    ]
}
