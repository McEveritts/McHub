use std::time::Duration;

use chrono::{Duration as ChronoDuration, SecondsFormat, Utc};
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
    tmdb_id: Option<u64>,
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

enum SourceFetch<T> {
    Unconfigured,
    Ok(T),
    Failed,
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

    if state.config.jellyseerr_url.is_some() && auth.seerr_cookies.is_some() {
        // Keep user-cookie-scoped Seerr discover results uncached globally so per-user
        // locale/region preferences cannot bleed across accounts (still cached inside each
        // user's own `MediaHomeCache` entry on the home view).
        return crate::requests::client::fetch_seerr_upcoming(state, auth).await;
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
            SourceFetch::Failed => {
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
            return SourceFetch::Failed;
        }
        Err(err) => {
            debug!(error = %err.without_url(), "Sonarr calendar request failed");
            return SourceFetch::Failed;
        }
    };

    let episodes: Vec<SonarrEpisode> =
        match crate::jellyfin::read_json_bounded(resp, MAX_UPCOMING_JSON_BYTES, "Sonarr calendar")
            .await
        {
            Ok(list) => list,
            Err(err) => {
                debug!(error = %err, "Failed to parse Sonarr calendar JSON");
                return SourceFetch::Failed;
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
                    tmdb_id: None,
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
            return SourceFetch::Failed;
        }
        Err(err) => {
            debug!(error = %err.without_url(), "Radarr calendar request failed");
            return SourceFetch::Failed;
        }
    };

    let movies: Vec<RadarrMovie> =
        match crate::jellyfin::read_json_bounded(resp, MAX_UPCOMING_JSON_BYTES, "Radarr calendar")
            .await
        {
            Ok(list) => list,
            Err(err) => {
                debug!(error = %err, "Failed to parse Radarr calendar JSON");
                return SourceFetch::Failed;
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
                    tmdb_id: m.tmdb_id.filter(|&id| id > 0),
                })
            })
            .collect(),
    )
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
            tmdb_id: Some(95396),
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
            tmdb_id: Some(125988),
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
            tmdb_id: Some(696506),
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
            tmdb_id: Some(83867),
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
            tmdb_id: Some(95480),
        },
    ]
}
