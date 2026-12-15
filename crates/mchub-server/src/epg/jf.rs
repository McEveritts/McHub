//! Jellyfin-backed Live TV EPG fetcher.
//!
//! Authenticates upstream requests strictly with the caller's own Jellyfin access token via
//! `crate::jellyfin::build_auth_header` — never an admin API key — so per-user Live TV
//! permissions and parental controls are always honored.

use std::collections::{HashMap, HashSet};

use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use futures::StreamExt;
use mchub_models::{
    epg_label_is_kids, epg_label_is_movie, epg_label_is_news, epg_label_is_sports,
    is_safe_media_id, EpgChannel, EpgGuideResponse, EpgProgram,
};
use serde::Deserialize;

use crate::auth::AuthUser;
use crate::epg::{aligned_window_utc, format_utc_rfc3339, unavailable_guide};
use crate::jellyfin::{build_auth_header, read_json_bounded};
use crate::player::jf::compare_channel_numbers;
use crate::state::AppState;

/// Channels are paged out of Jellyfin until its `TotalRecordCount` is reached, so the guide
/// shows the whole lineup. This ceiling only guards against a runaway upstream.
const MAX_EPG_CHANNELS: usize = 2_000;
const CHANNEL_PAGE_SIZE: usize = 500;
/// `LiveTv/Programs` page size; a batch keeps paging while a page comes back full.
const PROGRAM_PAGE_SIZE: usize = 500;
/// Upper bound on channels per `ChannelIds` batch (keeps the query string short).
const MAX_CHANNEL_BATCH_SIZE: usize = 25;
/// Typical listings density used to size batches so one page usually covers a batch.
const EXPECTED_PROGRAMS_PER_CHANNEL_HOUR: usize = 2;
/// Per-channel budget: 10-minute slots across the window, plus the straddling edges.
const MAX_PROGRAMS_PER_CHANNEL_HOUR: usize = 6;
/// Absolute ceiling on programs in one guide response.
const MAX_EPG_PROGRAMS_TOTAL: usize = 50_000;
const MAX_BATCH_CONCURRENCY: usize = 4;
const MAX_EPG_JSON_BYTES: usize = 8 * 1024 * 1024;
const MAX_EPG_TAGS_PER_CHANNEL: usize = 16;
const MAX_EPG_GENRES_PER_PROGRAM: usize = 16;

fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Ok(Option::deserialize(deserializer)?.unwrap_or_default())
}

/// Channels per program batch for a window of `hours`: narrower batches for longer windows so
/// a single `PROGRAM_PAGE_SIZE` page normally holds the whole batch.
fn channel_batch_size(hours: u32) -> usize {
    let expected_per_channel = (hours as usize).max(1) * EXPECTED_PROGRAMS_PER_CHANNEL_HOUR;
    (PROGRAM_PAGE_SIZE / expected_per_channel).clamp(1, MAX_CHANNEL_BATCH_SIZE)
}

fn per_channel_program_cap(hours: u32) -> usize {
    (hours as usize).max(1) * MAX_PROGRAMS_PER_CHANNEL_HOUR + 2
}

pub(crate) enum JfGuideOutcome {
    Ok(EpgGuideResponse),
    Unconfigured(EpgGuideResponse),
    Unauthorized(EpgGuideResponse),
    UpstreamError(String),
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct JfChannelsEnvelope {
    items: Vec<JfChannelDto>,
    total_record_count: Option<usize>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct JfChannelDto {
    id: String,
    name: String,
    channel_number: Option<String>,
    number: Option<String>,
    #[serde(deserialize_with = "deserialize_null_default")]
    tags: Vec<String>,
    #[serde(deserialize_with = "deserialize_null_default")]
    genres: Vec<String>,
    current_program: Option<JfProgramDto>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct JfProgramsEnvelope {
    items: Vec<JfProgramDto>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct JfProgramDto {
    id: Option<String>,
    channel_id: Option<String>,
    name: Option<String>,
    episode_title: Option<String>,
    overview: Option<String>,
    start_date: Option<String>,
    end_date: Option<String>,
    #[serde(deserialize_with = "deserialize_null_default")]
    is_live: bool,
    #[serde(deserialize_with = "deserialize_null_default")]
    is_new: bool,
    #[serde(deserialize_with = "deserialize_null_default")]
    is_premiere: bool,
    #[serde(deserialize_with = "deserialize_null_default")]
    is_movie: bool,
    #[serde(deserialize_with = "deserialize_null_default")]
    is_sports: bool,
    #[serde(deserialize_with = "deserialize_null_default")]
    is_news: bool,
    #[serde(deserialize_with = "deserialize_null_default")]
    is_kids: bool,
    #[serde(deserialize_with = "deserialize_null_default")]
    is_series: bool,
    #[serde(deserialize_with = "deserialize_null_default")]
    genres: Vec<String>,
    official_rating: Option<String>,
}

enum JfHttpErr {
    Unauthorized(u16),
    Other(String),
}

async fn jf_get_json<T: serde::de::DeserializeOwned>(
    state: &AppState,
    url: &str,
    auth_header: &str,
    context: &str,
) -> Result<T, JfHttpErr> {
    let resp = state
        .http
        .get(url)
        .header("X-Emby-Authorization", auth_header)
        .header("Authorization", auth_header)
        .send()
        .await
        .map_err(|err| {
            let safe = err.without_url();
            tracing::warn!(error = %safe, context, "Jellyfin EPG request failed");
            JfHttpErr::Other("Could not reach Jellyfin server for TV guide data.".to_string())
        })?;

    let status = resp.status();
    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        return Err(JfHttpErr::Unauthorized(status.as_u16()));
    }
    if !status.is_success() {
        tracing::warn!(
            status = status.as_u16(),
            context,
            "Jellyfin EPG non-success status"
        );
        return Err(JfHttpErr::Other(format!(
            "Jellyfin TV guide request failed (HTTP {}).",
            status.as_u16()
        )));
    }

    read_json_bounded(resp, MAX_EPG_JSON_BYTES, context)
        .await
        .map_err(|err| {
            tracing::warn!(error = %err, context, "Failed to decode Jellyfin EPG JSON");
            JfHttpErr::Other("Received invalid TV guide response from Jellyfin.".to_string())
        })
}

fn non_empty_trimmed(raw: Option<String>) -> Option<String> {
    raw.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

fn clean_labels<I>(iter: I, max_len: usize) -> Vec<String>
where
    I: IntoIterator<Item = String>,
{
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for raw in iter {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if seen.insert(trimmed.to_ascii_lowercase()) {
            out.push(trimmed.to_string());
            if out.len() >= max_len {
                break;
            }
        }
    }
    out
}

fn derive_category(
    genres: &[String],
    is_sports: bool,
    is_news: bool,
    is_movie: bool,
    is_kids: bool,
    is_series: bool,
) -> Option<String> {
    if let Some(genre) = genres.first() {
        return Some(genre.clone());
    }
    if is_sports {
        Some("Sports".to_string())
    } else if is_news {
        Some("News".to_string())
    } else if is_movie {
        Some("Movies".to_string())
    } else if is_kids {
        Some("Kids".to_string())
    } else if is_series {
        Some("Series".to_string())
    } else {
        None
    }
}

fn map_program(
    dto: JfProgramDto,
    fallback_channel_id: Option<&str>,
    window_start: DateTime<Utc>,
    window_end: DateTime<Utc>,
) -> Option<(String, EpgProgram)> {
    let start_dt = DateTime::parse_from_rfc3339(dto.start_date.as_deref()?.trim())
        .ok()?
        .with_timezone(&Utc);
    let end_dt = DateTime::parse_from_rfc3339(dto.end_date.as_deref()?.trim())
        .ok()?
        .with_timezone(&Utc);

    if end_dt <= start_dt || end_dt <= window_start || start_dt >= window_end {
        return None;
    }

    let channel_id =
        non_empty_trimmed(dto.channel_id).or_else(|| fallback_channel_id.map(str::to_string))?;
    if !is_safe_media_id(&channel_id) {
        return None;
    }
    let title = non_empty_trimmed(dto.name)?;

    let genres = clean_labels(dto.genres, MAX_EPG_GENRES_PER_PROGRAM);
    let is_movie = dto.is_movie || genres.iter().any(|g| epg_label_is_movie(g));
    let is_sports = dto.is_sports || genres.iter().any(|g| epg_label_is_sports(g));
    let is_news = dto.is_news || genres.iter().any(|g| epg_label_is_news(g));
    let is_kids = dto.is_kids || genres.iter().any(|g| epg_label_is_kids(g));
    let category = derive_category(
        &genres,
        is_sports,
        is_news,
        is_movie,
        is_kids,
        dto.is_series,
    );

    let start_at = format_utc_rfc3339(start_dt);
    let end_at = format_utc_rfc3339(end_dt);
    let id = non_empty_trimmed(dto.id).unwrap_or_else(|| format!("{channel_id}-{start_at}"));

    let program = EpgProgram {
        id,
        channel_id: channel_id.clone(),
        title,
        episode_title: non_empty_trimmed(dto.episode_title),
        overview: non_empty_trimmed(dto.overview),
        start_at,
        end_at,
        is_live: dto.is_live,
        is_new: dto.is_new || dto.is_premiere,
        is_movie,
        is_sports,
        is_news,
        is_kids,
        category,
        genres,
        official_rating: non_empty_trimmed(dto.official_rating),
    };
    Some((channel_id, program))
}

/// Pages `LiveTv/Channels` until Jellyfin's `TotalRecordCount` (or a short page) is reached.
async fn fetch_all_channels(
    state: &AppState,
    base: &str,
    uid: &str,
    auth_header: &str,
) -> Result<Vec<JfChannelDto>, JfHttpErr> {
    let mut all = Vec::new();
    let mut seen = HashSet::new();
    let mut start_index = 0usize;
    let mut total_hint: Option<usize> = None;
    while start_index < MAX_EPG_CHANNELS && total_hint.is_none_or(|t| start_index < t) {
        let url = format!(
            "{base}/LiveTv/Channels?UserId={uid}&StartIndex={start_index}&Limit={CHANNEL_PAGE_SIZE}&SortBy=SortName&Fields=Tags,Genres&AddCurrentProgram=true&EnableUserData=false&EnableImageTypes=Primary"
        );
        let page =
            jf_get_json::<JfChannelsEnvelope>(state, &url, auth_header, "Jellyfin LiveTv/Channels")
                .await?;
        if page.total_record_count.is_some() {
            total_hint = page.total_record_count;
        }
        let page_len = page.items.len();
        if page_len == 0 {
            break;
        }
        start_index = start_index.saturating_add(page_len);
        let mut added = 0usize;
        for ch in page.items {
            if seen.insert(ch.id.clone()) {
                all.push(ch);
                added += 1;
            }
        }
        if added == 0 || page_len < CHANNEL_PAGE_SIZE {
            break;
        }
    }
    Ok(all)
}

/// Fetches every program for one `ChannelIds` batch, paging while pages come back full, up to
/// enough rows to fill each channel's budget. A failure after the first page keeps what loaded.
async fn fetch_program_batch(
    state: &AppState,
    batch_url: &str,
    auth_header: &str,
    max_rows: usize,
) -> Result<Vec<JfProgramDto>, JfHttpErr> {
    let mut all = Vec::new();
    let mut start_index = 0usize;
    while start_index < max_rows {
        let url = format!("{batch_url}&StartIndex={start_index}&Limit={PROGRAM_PAGE_SIZE}");
        let page = match jf_get_json::<JfProgramsEnvelope>(
            state,
            &url,
            auth_header,
            "Jellyfin LiveTv/Programs",
        )
        .await
        {
            Ok(page) => page,
            Err(JfHttpErr::Other(err)) if start_index > 0 => {
                tracing::debug!(error = %err, start_index, "EPG LiveTv/Programs page failed; keeping earlier pages");
                break;
            }
            Err(err) => return Err(err),
        };
        let page_len = page.items.len();
        all.extend(page.items);
        if page_len < PROGRAM_PAGE_SIZE {
            break;
        }
        start_index = start_index.saturating_add(page_len);
    }
    Ok(all)
}

pub(crate) async fn fetch_guide(state: &AppState, auth: &AuthUser, hours: u32) -> JfGuideOutcome {
    let Some(raw_base) = state.config.jellyfin_url.as_deref() else {
        return JfGuideOutcome::Unconfigured(unavailable_guide(
            hours,
            "Jellyfin server URL is not configured.".to_string(),
        ));
    };
    let base = raw_base.trim_end_matches('/');

    let now = Utc::now();
    let (window_start, window_end) = aligned_window_utc(now, hours);
    let window_start_iso = format_utc_rfc3339(window_start);
    let window_end_iso = format_utc_rfc3339(window_end);

    let auth_header = build_auth_header(&auth.session.jf_device_id, Some(&auth.jf_access_token));
    let uid = urlencoding::encode(&auth.session.user.id);

    let fetched_channels = match fetch_all_channels(state, base, &uid, &auth_header).await {
        Ok(channels) => channels,
        Err(JfHttpErr::Unauthorized(code)) => {
            return JfGuideOutcome::Unauthorized(unavailable_guide(
                hours,
                format!(
                    "Jellyfin session expired or unauthorized (HTTP {code}). Sign out and sign in again."
                ),
            ));
        }
        Err(JfHttpErr::Other(msg)) => return JfGuideOutcome::UpstreamError(msg),
    };

    let mut raw_channels: Vec<JfChannelDto> = fetched_channels
        .into_iter()
        .filter(|ch| is_safe_media_id(&ch.id) && !ch.name.trim().is_empty())
        .collect();

    raw_channels.sort_by(|a, b| {
        let na = a.channel_number.as_deref().or(a.number.as_deref());
        let nb = b.channel_number.as_deref().or(b.number.as_deref());
        compare_channel_numbers(na, nb)
            .then_with(|| {
                a.name
                    .trim()
                    .to_ascii_lowercase()
                    .cmp(&b.name.trim().to_ascii_lowercase())
            })
            .then_with(|| a.id.cmp(&b.id))
    });
    raw_channels.truncate(MAX_EPG_CHANNELS);

    if raw_channels.is_empty() {
        return JfGuideOutcome::Ok(EpgGuideResponse {
            window_start: window_start_iso,
            window_end: window_end_iso,
            generated_at: format_utc_rfc3339(now),
            hours,
            demo_mode: false,
            channels: Vec::new(),
            jellyfin_error: None,
        });
    }

    let channel_ids: Vec<String> = raw_channels.iter().map(|ch| ch.id.clone()).collect();
    let batch_size = channel_batch_size(hours);
    let per_channel_cap = per_channel_program_cap(hours);

    let min_end_q = urlencoding::encode(&window_start_iso);
    let max_start_q = urlencoding::encode(&window_end_iso);
    let uid_owned = uid.into_owned();

    let batch_requests: Vec<(String, usize)> = channel_ids
        .chunks(batch_size)
        .map(|ids| {
            let joined = ids.join(",");
            let url = format!(
                "{base}/LiveTv/Programs?UserId={uid_owned}&ChannelIds={}&MinEndDate={min_end_q}&MaxStartDate={max_start_q}&Fields=Overview,Genres&SortBy=StartDate,SortName&SortOrder=Ascending&EnableTotalRecordCount=false",
                urlencoding::encode(&joined),
            );
            (url, ids.len() * per_channel_cap)
        })
        .collect();

    let results: Vec<Result<Vec<JfProgramDto>, JfHttpErr>> = futures::stream::iter(batch_requests)
        .map(|(url, max_rows)| {
            let hdr = auth_header.clone();
            async move { fetch_program_batch(state, &url, &hdr, max_rows).await }
        })
        .buffered(MAX_BATCH_CONCURRENCY)
        .collect()
        .await;

    let mut programs_by_channel: HashMap<String, Vec<EpgProgram>> = HashMap::new();
    let mut seen_ids: HashSet<(String, String)> = HashSet::new();
    let mut seen_slots: HashSet<(String, String, String)> = HashSet::new();
    let mut total_programs: usize = 0;
    let mut succeeded_batches: usize = 0;
    let mut failed_batches: usize = 0;

    for res in results {
        match res {
            Ok(items) => {
                succeeded_batches += 1;
                for dto in items {
                    if total_programs >= MAX_EPG_PROGRAMS_TOTAL {
                        break;
                    }
                    if let Some((ch_id, prog)) = map_program(dto, None, window_start, window_end) {
                        if programs_by_channel
                            .get(&ch_id)
                            .is_some_and(|progs| progs.len() >= per_channel_cap)
                        {
                            continue;
                        }
                        let id_key = (ch_id.clone(), prog.id.clone());
                        let slot_key = (
                            ch_id.clone(),
                            prog.start_at.clone(),
                            prog.title.to_ascii_lowercase(),
                        );
                        if seen_ids.insert(id_key) && seen_slots.insert(slot_key) {
                            programs_by_channel.entry(ch_id).or_default().push(prog);
                            total_programs += 1;
                        }
                    }
                }
            }
            Err(JfHttpErr::Unauthorized(code)) => {
                return JfGuideOutcome::Unauthorized(unavailable_guide(
                    hours,
                    format!(
                        "Jellyfin session expired or unauthorized (HTTP {code}). Sign out and sign in again."
                    ),
                ));
            }
            Err(JfHttpErr::Other(err)) => {
                failed_batches += 1;
                tracing::debug!(error = %err, "EPG LiveTv/Programs batch failed; continuing with remaining data");
            }
        }
    }

    let mut channels = Vec::with_capacity(raw_channels.len());
    for ch in raw_channels {
        let mut progs = programs_by_channel.remove(&ch.id).unwrap_or_default();
        if let Some(cur_dto) = ch.current_program {
            if total_programs < MAX_EPG_PROGRAMS_TOTAL && progs.len() < per_channel_cap {
                if let Some((ch_id, prog)) =
                    map_program(cur_dto, Some(&ch.id), window_start, window_end)
                {
                    let id_key = (ch_id.clone(), prog.id.clone());
                    let slot_key = (
                        ch_id,
                        prog.start_at.clone(),
                        prog.title.to_ascii_lowercase(),
                    );
                    if seen_ids.insert(id_key) && seen_slots.insert(slot_key) {
                        progs.push(prog);
                        total_programs += 1;
                    }
                }
            }
        }
        progs.sort_by(|a, b| {
            a.start_at
                .cmp(&b.start_at)
                .then_with(|| a.end_at.cmp(&b.end_at))
                .then_with(|| a.id.cmp(&b.id))
        });

        let number = non_empty_trimmed(ch.channel_number.or(ch.number));
        let image_url = Some(format!("/api/hub/media/image/{}?max_width=160", ch.id));
        let tags = clean_labels(
            ch.tags.into_iter().chain(ch.genres),
            MAX_EPG_TAGS_PER_CHANNEL,
        );

        channels.push(EpgChannel {
            id: ch.id,
            name: ch.name.trim().to_string(),
            number,
            image_url,
            tags,
            programs: progs,
        });
    }

    let jellyfin_error = if failed_batches > 0 && succeeded_batches == 0 {
        Some("Unable to load Live TV program listings from Jellyfin.".to_string())
    } else {
        None
    };

    JfGuideOutcome::Ok(EpgGuideResponse {
        window_start: window_start_iso,
        window_end: window_end_iso,
        generated_at: format_utc_rfc3339(now),
        hours,
        demo_mode: false,
        channels,
        jellyfin_error,
    })
}
