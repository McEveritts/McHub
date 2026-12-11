use std::time::Duration;

use chrono::{Duration as ChronoDuration, NaiveDate, SecondsFormat, Utc};
use mchub_models::{MediaKind, UpcomingDrop};
use serde::Deserialize;
use tracing::debug;

use crate::{auth::AuthUser, state::AppState};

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

pub async fn fetch_upcoming_drops(state: &AppState, auth: &AuthUser) -> Vec<UpcomingDrop> {
    let has_arr = (state.config.sonarr_url.is_some() && state.config.sonarr_api_key.is_some())
        || (state.config.radarr_url.is_some() && state.config.radarr_api_key.is_some());

    if state.config.demo_mode && !has_arr && state.config.jellyseerr_url.is_none() {
        return demo_upcoming_drops();
    }

    if has_arr {
        if let Some(cached) = state.upcoming_cache.get_fresh(CACHE_TTL) {
            return cached;
        }
        let drops = fetch_arr_calendar(state).await;
        if !drops.is_empty() {
            state.upcoming_cache.set(drops.clone());
            return drops;
        }
        // Cache empty vector briefly only if *arr succeeded; otherwise let Seerr fallback run.
    }

    if let (Some(seerr_base), Some(cookies)) = (
        state.config.jellyseerr_url.as_deref(),
        auth.seerr_cookies.as_deref(),
    ) {
        return fetch_seerr_upcoming(state, seerr_base, cookies).await;
    }

    Vec::new()
}

async fn fetch_arr_calendar(state: &AppState) -> Vec<UpcomingDrop> {
    let now = Utc::now();
    let start = now.format("%Y-%m-%d").to_string();
    let end = (now + ChronoDuration::days(14))
        .format("%Y-%m-%d")
        .to_string();

    let (sonarr_items, radarr_items) = tokio::join!(
        fetch_sonarr_calendar(state, &start, &end),
        fetch_radarr_calendar(state, &start, &end),
    );

    let mut drops = Vec::new();
    drops.extend(sonarr_items);
    drops.extend(radarr_items);
    drops.sort_by(|a, b| a.release_date.cmp(&b.release_date));
    drops.truncate(MAX_DROPS);
    drops
}

async fn fetch_sonarr_calendar(state: &AppState, start: &str, end: &str) -> Vec<UpcomingDrop> {
    let (Some(base), Some(api_key)) = (
        state.config.sonarr_url.as_deref(),
        state.config.sonarr_api_key.as_deref(),
    ) else {
        return Vec::new();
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
            return Vec::new();
        }
        Err(err) => {
            debug!(error = %err.without_url(), "Sonarr calendar request failed");
            return Vec::new();
        }
    };

    let episodes: Vec<SonarrEpisode> =
        match crate::jellyfin::read_json_bounded(resp, MAX_UPCOMING_JSON_BYTES, "Sonarr calendar")
            .await
        {
            Ok(list) => list,
            Err(err) => {
                debug!(error = %err, "Failed to parse Sonarr calendar JSON");
                return Vec::new();
            }
        };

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
        .collect()
}

async fn fetch_radarr_calendar(state: &AppState, start: &str, end: &str) -> Vec<UpcomingDrop> {
    let (Some(base), Some(api_key)) = (
        state.config.radarr_url.as_deref(),
        state.config.radarr_api_key.as_deref(),
    ) else {
        return Vec::new();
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
            return Vec::new();
        }
        Err(err) => {
            debug!(error = %err.without_url(), "Radarr calendar request failed");
            return Vec::new();
        }
    };

    let movies: Vec<RadarrMovie> =
        match crate::jellyfin::read_json_bounded(resp, MAX_UPCOMING_JSON_BYTES, "Radarr calendar")
            .await
        {
            Ok(list) => list,
            Err(err) => {
                debug!(error = %err, "Failed to parse Radarr calendar JSON");
                return Vec::new();
            }
        };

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
        .collect()
}

async fn fetch_seerr_upcoming(
    state: &AppState,
    seerr_base: &str,
    cookies: &str,
) -> Vec<UpcomingDrop> {
    let movies_url = format!("{seerr_base}/api/v1/discover/movies/upcoming?page=1");
    let tv_url = format!("{seerr_base}/api/v1/discover/tv/upcoming?page=1");

    let (movies_res, tv_res) = tokio::join!(
        fetch_seerr_discover(state, &movies_url, cookies),
        fetch_seerr_discover(state, &tv_url, cookies),
    );

    let today = Utc::now().date_naive();
    let cutoff = today + ChronoDuration::days(30);
    let mut drops = Vec::new();

    for item in movies_res {
        if let Some(drop_item) = map_seerr_upcoming(item, MediaKind::Movie, today, cutoff) {
            drops.push(drop_item);
        }
    }
    for item in tv_res {
        if let Some(drop_item) = map_seerr_upcoming(item, MediaKind::Series, today, cutoff) {
            drops.push(drop_item);
        }
    }

    drops.sort_by(|a, b| a.release_date.cmp(&b.release_date));
    drops.truncate(MAX_DROPS);
    drops
}

async fn fetch_seerr_discover(
    state: &AppState,
    url: &str,
    cookies: &str,
) -> Vec<SeerrDiscoverItem> {
    let resp = match state
        .http
        .get(url)
        .header(reqwest::header::COOKIE, cookies)
        .send()
        .await
    {
        Ok(r) if r.status().is_success() => r,
        Ok(r) => {
            debug!(status = %r.status(), "Seerr discover request returned non-2xx");
            return Vec::new();
        }
        Err(err) => {
            debug!(error = %err.without_url(), "Seerr discover request failed");
            return Vec::new();
        }
    };
    match crate::jellyfin::read_json_bounded::<SeerrDiscoverResponse>(
        resp,
        MAX_UPCOMING_JSON_BYTES,
        "Seerr discover",
    )
    .await
    {
        Ok(r) => r.results,
        Err(err) => {
            debug!(error = %err, "Failed to parse Seerr discover JSON");
            Vec::new()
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
