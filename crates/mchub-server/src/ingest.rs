use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    Json,
};
use mchub_models::{is_safe_media_id, MediaKind, MediaRef, WsServerEvent};
use serde_json::{json, Value};
use tracing::{info, warn};

use crate::{
    auth,
    error::{ApiError, ApiResult},
    notifications,
    state::AppState,
};

const MAX_INGEST_TITLE_CHARS: usize = 256;
const MAX_INGEST_EPISODES_PER_REQUEST: usize = 50;
const MAX_PENDING_BATCHES: usize = 256;
const MAX_EPISODES_PER_BATCH: usize = 200;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct BatchKey {
    channel_slug: String,
    group_key: String,
}

#[derive(Clone, Debug)]
struct EpisodeAdded {
    season: u32,
    episode: u32,
    title: Option<String>,
}

#[derive(Clone, Debug)]
enum BatchPayload {
    Movie {
        title: String,
        year: Option<u32>,
        item_id: Option<String>,
    },
    Tv {
        series_title: String,
        season: u32,
        episodes: Vec<EpisodeAdded>,
        item_id: Option<String>,
        year: Option<u32>,
    },
}

#[derive(Clone, Debug)]
struct PendingBatch {
    generation: u64,
    payload: BatchPayload,
}

#[derive(Debug)]
pub struct JustAddedBatcher {
    debounce: Duration,
    batches: Mutex<HashMap<BatchKey, PendingBatch>>,
    next_gen: Mutex<u64>,
}

impl JustAddedBatcher {
    pub fn new(debounce: Duration) -> Arc<Self> {
        Arc::new(Self {
            debounce,
            batches: Mutex::new(HashMap::new()),
            next_gen: Mutex::new(1),
        })
    }

    pub fn enqueue(self: &Arc<Self>, state: Arc<AppState>, items: Vec<IngestedMediaEvent>) {
        if items.is_empty() {
            return;
        }
        let mut touched: HashMap<BatchKey, u64> = HashMap::new();
        {
            let mut gen_guard = self.next_gen.lock().unwrap_or_else(|e| e.into_inner());
            let mut map = self.batches.lock().unwrap_or_else(|e| e.into_inner());

            for item in items {
                let gen = *gen_guard;
                *gen_guard += 1;

                match item {
                    IngestedMediaEvent::Movie {
                        title,
                        year,
                        item_id,
                    } => {
                        let key = BatchKey {
                            channel_slug: "movies".to_string(),
                            group_key: title.to_ascii_lowercase(),
                        };
                        if !map.contains_key(&key) && map.len() >= MAX_PENDING_BATCHES {
                            warn!(
                                max_batches = MAX_PENDING_BATCHES,
                                "Dropping Just Added batch item because pending batch cap was reached"
                            );
                            continue;
                        }
                        map.insert(
                            key.clone(),
                            PendingBatch {
                                generation: gen,
                                payload: BatchPayload::Movie {
                                    title,
                                    year,
                                    item_id,
                                },
                            },
                        );
                        touched.insert(key, gen);
                    }
                    IngestedMediaEvent::Episode {
                        series_title,
                        season,
                        episode,
                        episode_title,
                        item_id,
                        year,
                    } => {
                        let key = BatchKey {
                            channel_slug: "tv".to_string(),
                            group_key: format!(
                                "{}::s{:02}",
                                series_title.to_ascii_lowercase(),
                                season
                            ),
                        };
                        match map.get_mut(&key) {
                            Some(existing) => {
                                existing.generation = gen;
                                if let BatchPayload::Tv {
                                    ref mut episodes,
                                    item_id: ref mut existing_item,
                                    ..
                                } = existing.payload
                                {
                                    if existing_item.is_none() && item_id.is_some() {
                                        *existing_item = item_id;
                                    }
                                    if episodes.len() < MAX_EPISODES_PER_BATCH
                                        && !episodes
                                            .iter()
                                            .any(|e| e.season == season && e.episode == episode)
                                    {
                                        episodes.push(EpisodeAdded {
                                            season,
                                            episode,
                                            title: episode_title,
                                        });
                                    }
                                }
                            }
                            None => {
                                if map.len() >= MAX_PENDING_BATCHES {
                                    warn!(
                                        max_batches = MAX_PENDING_BATCHES,
                                        "Dropping Just Added batch item because pending batch cap was reached"
                                    );
                                    continue;
                                }
                                map.insert(
                                    key.clone(),
                                    PendingBatch {
                                        generation: gen,
                                        payload: BatchPayload::Tv {
                                            series_title,
                                            season,
                                            episodes: vec![EpisodeAdded {
                                                season,
                                                episode,
                                                title: episode_title,
                                            }],
                                            item_id,
                                            year,
                                        },
                                    },
                                );
                            }
                        }
                        touched.insert(key, gen);
                    }
                }
            }
        }

        let debounce = self.debounce;
        for (key, gen) in touched {
            let batcher = Arc::clone(self);
            let app = Arc::clone(&state);
            tokio::spawn(async move {
                tokio::time::sleep(debounce).await;
                batcher.flush_if_generation(&app, &key, gen).await;
            });
        }
    }

    async fn flush_if_generation(&self, state: &AppState, key: &BatchKey, expected_gen: u64) {
        let taken = {
            let mut map = self.batches.lock().unwrap_or_else(|e| e.into_inner());
            match map.get(key) {
                Some(entry) if entry.generation == expected_gen => map.remove(key),
                _ => None,
            }
        };
        if let Some(batch) = taken {
            publish_batch(state, &key.channel_slug, batch.payload).await;
        }
    }

    pub async fn flush_all(&self, state: &AppState) -> usize {
        let drained: Vec<(BatchKey, PendingBatch)> = {
            let mut map = self.batches.lock().unwrap_or_else(|e| e.into_inner());
            map.drain().collect()
        };
        let count = drained.len();
        for (key, batch) in drained {
            publish_batch(state, &key.channel_slug, batch.payload).await;
        }
        count
    }
}

async fn publish_batch(state: &AppState, channel_slug: &str, payload: BatchPayload) {
    let (thread_title, body, media_ref) = format_batch(payload);
    let db = state.db.clone();
    let slug = channel_slug.to_string();
    let res = tokio::task::spawn_blocking(move || {
        db.insert_message(
            &slug,
            None,
            thread_title.as_deref(),
            "system-mchub-bot",
            &body,
            Some(&media_ref),
        )
    })
    .await;
    match res {
        Ok(Ok(msg)) => {
            info!(channel = channel_slug, msg_id = %msg.id, "Posted batched Just Added update");
            state.media_home_cache.invalidate_all();
            state
                .chat
                .broadcast(WsServerEvent::MessageCreated { message: msg });
        }
        Ok(Err(err)) => {
            warn!(channel = channel_slug, error = %err, "Failed to post batched Just Added update");
        }
        Err(err) => {
            warn!(
                channel = channel_slug,
                error = %err,
                "Blocking task failed while posting batched Just Added update"
            );
        }
    }
}

fn format_batch(payload: BatchPayload) -> (Option<String>, String, MediaRef) {
    match payload {
        BatchPayload::Movie {
            title,
            year,
            item_id,
        } => {
            let year_suffix = year.map(|y| format!(" ({y})")).unwrap_or_default();
            let body = format!("Just added to Movies: **{title}**{year_suffix}");
            let mr = MediaRef {
                item_id,
                title: title.clone(),
                kind: MediaKind::Movie,
                subtitle: year.map(|y| y.to_string()),
                year,
                tmdb_id: None,
            };
            (Some(title), body, mr)
        }
        BatchPayload::Tv {
            series_title,
            season,
            mut episodes,
            item_id,
            year,
        } => {
            episodes.sort_by_key(|e| (e.season, e.episode));
            if episodes.len() == 1 {
                let ep = &episodes[0];
                let code = format!("S{:02}E{:02}", ep.season, ep.episode);
                let title_suffix = ep
                    .title
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(|t| format!(" · {t}"))
                    .unwrap_or_default();
                let body = format!("Just added to TV: **{series_title}** — {code}{title_suffix}");
                let mr = MediaRef {
                    item_id,
                    title: series_title.clone(),
                    kind: MediaKind::Series,
                    subtitle: Some(format!("{code}{title_suffix}")),
                    year,
                    tmdb_id: None,
                };
                return (Some(format!("{series_title} · Season {season}")), body, mr);
            }

            let numbers: BTreeSet<u32> = episodes.iter().map(|e| e.episode).collect();
            let count = numbers.len();
            let range_str = summarize_episode_range(&numbers);
            let body = format!(
                "Just added to TV: **{series_title} Season {season}** — {count} episodes added ({range_str})"
            );
            let mr = MediaRef {
                item_id,
                title: series_title.clone(),
                kind: MediaKind::Series,
                subtitle: Some(format!("Season {season} · {count} episodes")),
                year,
                tmdb_id: None,
            };
            (Some(format!("{series_title} · Season {season}")), body, mr)
        }
    }
}

fn summarize_episode_range(nums: &BTreeSet<u32>) -> String {
    let vec: Vec<u32> = nums.iter().copied().collect();
    if vec.is_empty() {
        return String::new();
    }
    let first = vec[0];
    let last = *vec.last().unwrap_or(&first);
    let contiguous = vec.windows(2).all(|w| w[1] == w[0] + 1);
    if contiguous {
        format!("E{:02}–E{:02}", first, last)
    } else if vec.len() <= 5 {
        vec.iter()
            .map(|n| format!("E{n:02}"))
            .collect::<Vec<_>>()
            .join(", ")
    } else {
        format!("E{:02}…E{:02}", first, last)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IngestedMediaEvent {
    Movie {
        title: String,
        year: Option<u32>,
        item_id: Option<String>,
    },
    Episode {
        series_title: String,
        season: u32,
        episode: u32,
        episode_title: Option<String>,
        item_id: Option<String>,
        year: Option<u32>,
    },
}

pub fn parse_ingest_payload(raw: &Value) -> Result<(Vec<IngestedMediaEvent>, bool), String> {
    // 1. Sonarr / Radarr style (`eventType`)
    if let Some(event_type) = raw.get("eventType").and_then(|v| v.as_str()) {
        if event_type.eq_ignore_ascii_case("Test") {
            return Ok((Vec::new(), true));
        }
        if !matches!(
            event_type.to_ascii_lowercase().as_str(),
            "download" | "import" | "movieadded"
        ) {
            return Ok((Vec::new(), true));
        }

        if let Some(series) = raw.get("series") {
            let series_title = bounded_non_empty_str(series.get("title"), "series.title")?
                .ok_or_else(|| "Sonarr payload missing series.title".to_string())?;
            let series_year = series
                .get("year")
                .and_then(|v| v.as_u64())
                .map(|y| y as u32);
            let mut events = Vec::new();
            if let Some(episodes) = raw.get("episodes").and_then(|v| v.as_array()) {
                if episodes.len() > MAX_INGEST_EPISODES_PER_REQUEST {
                    return Err(format!(
                        "Sonarr payload exceeds maximum {MAX_INGEST_EPISODES_PER_REQUEST} episodes per request"
                    ));
                }
                for ep in episodes {
                    let season =
                        ep.get("seasonNumber").and_then(|v| v.as_u64()).unwrap_or(1) as u32;
                    let episode = ep
                        .get("episodeNumber")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(1) as u32;
                    let ep_title = bounded_non_empty_str(ep.get("title"), "episodes[].title")?;
                    events.push(IngestedMediaEvent::Episode {
                        series_title: series_title.clone(),
                        season,
                        episode,
                        episode_title: ep_title,
                        item_id: None,
                        year: series_year,
                    });
                }
            }
            if events.is_empty() {
                events.push(IngestedMediaEvent::Episode {
                    series_title,
                    season: 1,
                    episode: 1,
                    episode_title: None,
                    item_id: None,
                    year: series_year,
                });
            }
            return Ok((events, false));
        }

        if let Some(movie) = raw.get("movie") {
            let title = bounded_non_empty_str(movie.get("title"), "movie.title")?
                .ok_or_else(|| "Radarr payload missing movie.title".to_string())?;
            let year = movie.get("year").and_then(|v| v.as_u64()).map(|y| y as u32);
            return Ok((
                vec![IngestedMediaEvent::Movie {
                    title,
                    year,
                    item_id: None,
                }],
                false,
            ));
        }
    }

    // 2. Jellyfin Webhook Plugin (`NotificationType` / `ItemType`)
    if raw.get("NotificationType").is_some() || raw.get("ItemType").is_some() {
        if let Some(nt) = raw.get("NotificationType").and_then(|v| v.as_str()) {
            let lower = nt.to_ascii_lowercase();
            if !lower.contains("itemadded") && !lower.contains("test") {
                return Ok((Vec::new(), true));
            }
            if lower.contains("test") {
                return Ok((Vec::new(), true));
            }
        }
        let item_type = non_empty_str(raw.get("ItemType")).unwrap_or_default();
        let item_id = validate_optional_item_id(non_empty_str(raw.get("ItemId")))?;
        let year = raw
            .get("Year")
            .or_else(|| raw.get("ProductionYear"))
            .and_then(|v| v.as_u64())
            .map(|y| y as u32);

        if item_type.eq_ignore_ascii_case("Movie") {
            let title = bounded_non_empty_str(raw.get("Name"), "Name")?
                .ok_or_else(|| "Jellyfin webhook Movie missing Name".to_string())?;
            return Ok((
                vec![IngestedMediaEvent::Movie {
                    title,
                    year,
                    item_id,
                }],
                false,
            ));
        }
        if item_type.eq_ignore_ascii_case("Episode")
            || (item_type.is_empty() && raw.get("SeriesName").is_some())
        {
            let series_title = bounded_non_empty_str(raw.get("SeriesName"), "SeriesName")?
                .or(bounded_non_empty_str(raw.get("Name"), "Name")?)
                .ok_or_else(|| "Jellyfin webhook Episode missing SeriesName".to_string())?;
            let season = raw
                .get("SeasonNumber")
                .or_else(|| raw.get("ParentIndexNumber"))
                .and_then(|v| v.as_u64())
                .unwrap_or(1) as u32;
            let episode = raw
                .get("EpisodeNumber")
                .or_else(|| raw.get("IndexNumber"))
                .and_then(|v| v.as_u64())
                .unwrap_or(1) as u32;
            let episode_title =
                bounded_non_empty_str(raw.get("Name"), "Name")?.filter(|n| n != &series_title);
            return Ok((
                vec![IngestedMediaEvent::Episode {
                    series_title,
                    season,
                    episode,
                    episode_title,
                    item_id,
                    year,
                }],
                false,
            ));
        }
        return Ok((Vec::new(), true));
    }

    // 3. Generic JSON (`{ kind, title, ... }`)
    let kind = non_empty_str(raw.get("kind"))
        .unwrap_or_else(|| "movie".to_string())
        .to_ascii_lowercase();
    let title = bounded_non_empty_str(raw.get("title"), "title")?;
    let series_title = bounded_non_empty_str(raw.get("series_title"), "series_title")?;
    let item_id = validate_optional_item_id(non_empty_str(raw.get("item_id")))?;
    let year = raw.get("year").and_then(|v| v.as_u64()).map(|y| y as u32);

    if matches!(kind.as_str(), "series" | "episode" | "tv") || series_title.is_some() {
        let series = series_title
            .or(title.clone())
            .ok_or_else(|| "Generic TV ingest missing title/series_title".to_string())?;
        let season = raw.get("season").and_then(|v| v.as_u64()).unwrap_or(1) as u32;
        let episode = raw.get("episode").and_then(|v| v.as_u64()).unwrap_or(1) as u32;
        return Ok((
            vec![IngestedMediaEvent::Episode {
                series_title: series,
                season,
                episode,
                episode_title: title,
                item_id,
                year,
            }],
            false,
        ));
    }

    let movie_title =
        title.ok_or_else(|| "Ingest payload missing recognizable title".to_string())?;
    Ok((
        vec![IngestedMediaEvent::Movie {
            title: movie_title,
            year,
            item_id,
        }],
        false,
    ))
}

fn non_empty_str(v: Option<&Value>) -> Option<String> {
    v.and_then(|x| x.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn bounded_non_empty_str(v: Option<&Value>, field: &str) -> Result<Option<String>, String> {
    let Some(val) = non_empty_str(v) else {
        return Ok(None);
    };
    if val.chars().count() > MAX_INGEST_TITLE_CHARS {
        return Err(format!(
            "Ingest field '{field}' exceeds {MAX_INGEST_TITLE_CHARS} characters"
        ));
    }
    Ok(Some(val))
}

fn validate_optional_item_id(raw: Option<String>) -> Result<Option<String>, String> {
    match raw {
        Some(id) if is_safe_media_id(&id) => Ok(Some(id)),
        Some(_) => Err("Invalid media item_id in ingest payload".to_string()),
        None => Ok(None),
    }
}

pub async fn just_added_webhook_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
    Json(payload): Json<Value>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let ip = auth::client_ip_key(&state.config, &headers, remote.0);
    if let Err(retry_secs) = state.webhook_limiter.check_and_record(&ip) {
        return Err(ApiError::TooManyRequests(format!(
            "Too many webhook requests. Wait {retry_secs}s and try again."
        )));
    }
    if let Err(retry_secs) = state.webhook_auth_fail_limiter.check_only(&ip) {
        return Err(ApiError::TooManyRequests(format!(
            "Too many failed webhook authentication attempts. Wait {retry_secs}s and try again."
        )));
    }

    let expected = state
        .config
        .ingest_webhook_secret
        .as_deref()
        .ok_or_else(|| {
            ApiError::ServiceUnavailable("MCHUB_INGEST_WEBHOOK_SECRET is not configured".into())
        })?;

    let Some(provided) = notifications::extract_webhook_secret(&headers) else {
        state.webhook_auth_fail_limiter.record(&ip);
        return Err(ApiError::Unauthorized("Missing webhook secret".into()));
    };

    if !notifications::constant_time_eq(&provided, expected) {
        state.webhook_auth_fail_limiter.record(&ip);
        return Err(ApiError::Unauthorized("Invalid webhook secret".into()));
    }

    let (events, ignored) = parse_ingest_payload(&payload).map_err(ApiError::BadRequest)?;
    if ignored || events.is_empty() {
        return Ok((
            StatusCode::OK,
            Json(json!({ "ok": true, "queued": 0, "ignored": true })),
        ));
    }

    let queued = events.len();
    state.just_added_batcher.enqueue(Arc::clone(&state), events);

    Ok((
        StatusCode::ACCEPTED,
        Json(json!({ "ok": true, "queued": queued, "ignored": false })),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sonarr_radarr_and_jellyfin_and_formats_batch() {
        let sonarr = json!({
            "eventType": "Download",
            "series": { "title": "Severance", "year": 2022 },
            "episodes": [
                { "seasonNumber": 2, "episodeNumber": 1, "title": "Hello, Ms. Cobel" },
                { "seasonNumber": 2, "episodeNumber": 2, "title": "Goodbye, Mrs. Selvig" },
                { "seasonNumber": 2, "episodeNumber": 3, "title": "Who Is Alive?" }
            ]
        });
        let (events, ignored) = parse_ingest_payload(&sonarr).expect("sonarr parse");
        assert!(!ignored);
        assert_eq!(events.len(), 3);

        let eps = events
            .iter()
            .filter_map(|e| match e {
                IngestedMediaEvent::Episode {
                    season,
                    episode,
                    episode_title,
                    ..
                } => Some(EpisodeAdded {
                    season: *season,
                    episode: *episode,
                    title: episode_title.clone(),
                }),
                _ => None,
            })
            .collect();
        let (_, body, mr) = format_batch(BatchPayload::Tv {
            series_title: "Severance".to_string(),
            season: 2,
            episodes: eps,
            item_id: None,
            year: Some(2022),
        });
        assert!(body.contains("Severance Season 2"));
        assert!(body.contains("3 episodes added (E01–E03)"));
        assert_eq!(mr.kind, MediaKind::Series);

        let radarr = json!({
            "eventType": "Download",
            "movie": { "title": "Dune: Part Two", "year": 2024 }
        });
        let (mov_events, _) = parse_ingest_payload(&radarr).expect("radarr parse");
        assert_eq!(
            mov_events,
            vec![IngestedMediaEvent::Movie {
                title: "Dune: Part Two".to_string(),
                year: Some(2024),
                item_id: None
            }]
        );

        let jf = json!({
            "NotificationType": "ItemAdded",
            "ItemType": "Episode",
            "SeriesName": "Andor",
            "Name": "One Way Out",
            "ParentIndexNumber": 1,
            "IndexNumber": 10,
            "ItemId": "jf-andor-10"
        });
        let (jf_events, _) = parse_ingest_payload(&jf).expect("jf parse");
        assert_eq!(jf_events.len(), 1);
    }

    #[test]
    fn ignores_jellyfin_season_and_series_items_with_series_name() {
        let season_payload = json!({
            "NotificationType": "ItemAdded",
            "ItemType": "Season",
            "SeriesName": "Andor",
            "Name": "Season 2",
            "IndexNumber": 2
        });
        let (events, ignored) = parse_ingest_payload(&season_payload).expect("season ignored");
        assert!(ignored);
        assert!(events.is_empty());

        let series_payload = json!({
            "NotificationType": "ItemAdded",
            "ItemType": "Series",
            "SeriesName": "Andor",
            "Name": "Andor"
        });
        let (events, ignored) = parse_ingest_payload(&series_payload).expect("series ignored");
        assert!(ignored);
        assert!(events.is_empty());
    }

    #[test]
    fn enforces_ingest_item_id_episode_count_and_title_bounds() {
        let bad_id = json!({
            "NotificationType": "ItemAdded",
            "ItemType": "Movie",
            "Name": "Inception",
            "ItemId": "../../etc/passwd"
        });
        assert!(parse_ingest_payload(&bad_id).is_err());

        let too_many_eps = json!({
            "eventType": "Download",
            "series": { "title": "Long Show", "year": 2020 },
            "episodes": (1..=51).map(|n| json!({ "seasonNumber": 1, "episodeNumber": n })).collect::<Vec<_>>()
        });
        assert!(parse_ingest_payload(&too_many_eps).is_err());

        let long_title = "A".repeat(MAX_INGEST_TITLE_CHARS + 1);
        let bad_title = json!({ "kind": "movie", "title": long_title });
        assert!(parse_ingest_payload(&bad_title).is_err());
    }
}
