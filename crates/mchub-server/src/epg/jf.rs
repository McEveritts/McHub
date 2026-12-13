//! Jellyfin-backed Live TV EPG fetcher.
//!
//! Authenticates upstream requests strictly with the caller's own Jellyfin access token via
//! `crate::jellyfin::build_auth_header` — never an admin API key — so per-user Live TV
//! permissions and parental controls are always honored.

use std::collections::{HashMap, HashSet};

use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use futures::StreamExt;
use mchub_models::{is_safe_media_id, EpgChannel, EpgGuideResponse, EpgProgram};
use serde::Deserialize;

use crate::auth::AuthUser;
use crate::epg::{aligned_window_utc, format_utc_rfc3339, unavailable_guide};
use crate::jellyfin::{build_auth_header, read_json_bounded};
use crate::player::jf::compare_channel_numbers;
use crate::state::AppState;

const MAX_EPG_CHANNELS: usize = 80;
const MAX_EPG_PROGRAMS: usize = 1_200;
const CHANNEL_BATCH_SIZE: usize = 25;
const MAX_BATCH_CONCURRENCY: usize = 4;
const MAX_EPG_JSON_BYTES: usize = 8 * 1024 * 1024;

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
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct JfChannelDto {
    id: String,
    name: String,
    channel_number: Option<String>,
    number: Option<String>,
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
    is_live: bool,
    is_new: bool,
    is_premiere: bool,
    is_movie: bool,
    is_sports: bool,
    is_news: bool,
    is_kids: bool,
    is_series: bool,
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

fn derive_category(dto: &JfProgramDto) -> Option<String> {
    if let Some(genre) = dto.genres.iter().map(|g| g.trim()).find(|g| !g.is_empty()) {
        return Some(genre.to_string());
    }
    if dto.is_sports {
        Some("Sports".to_string())
    } else if dto.is_news {
        Some("News".to_string())
    } else if dto.is_movie {
        Some("Movies".to_string())
    } else if dto.is_kids {
        Some("Kids".to_string())
    } else if dto.is_series {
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

    let category = derive_category(&dto);
    let channel_id =
        non_empty_trimmed(dto.channel_id).or_else(|| fallback_channel_id.map(str::to_string))?;
    if !is_safe_media_id(&channel_id) {
        return None;
    }
    let title = non_empty_trimmed(dto.name)?;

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
        is_movie: dto.is_movie,
        is_sports: dto.is_sports,
        is_news: dto.is_news,
        is_kids: dto.is_kids,
        category,
        official_rating: non_empty_trimmed(dto.official_rating),
    };
    Some((channel_id, program))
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

    let channels_url = format!(
        "{base}/LiveTv/Channels?UserId={uid}&Limit={MAX_EPG_CHANNELS}&AddCurrentProgram=true&EnableUserData=false&EnableImageTypes=Primary"
    );

    let channels_env = match jf_get_json::<JfChannelsEnvelope>(
        state,
        &channels_url,
        &auth_header,
        "Jellyfin LiveTv/Channels",
    )
    .await
    {
        Ok(env) => env,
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

    let mut raw_channels: Vec<JfChannelDto> = channels_env
        .items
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
    let batches: Vec<Vec<String>> = channel_ids
        .chunks(CHANNEL_BATCH_SIZE)
        .map(|chunk| chunk.to_vec())
        .collect();
    let batch_count = batches.len().max(1);
    let batch_limit = if batch_count == 1 {
        MAX_EPG_PROGRAMS
    } else {
        (MAX_EPG_PROGRAMS / batch_count).clamp(250, 600)
    };

    let min_end_q = urlencoding::encode(&window_start_iso);
    let max_start_q = urlencoding::encode(&window_end_iso);
    let uid_owned = uid.into_owned();

    let batch_urls: Vec<String> = batches
        .into_iter()
        .map(|ids| {
            let joined = ids.join(",");
            format!(
                "{base}/LiveTv/Programs?UserId={uid_owned}&ChannelIds={}&MinEndDate={min_end_q}&MaxStartDate={max_start_q}&Fields=Overview&SortBy=StartDate&SortOrder=Ascending&EnableTotalRecordCount=false&Limit={batch_limit}",
                urlencoding::encode(&joined),
            )
        })
        .collect();

    let results: Vec<Result<JfProgramsEnvelope, JfHttpErr>> = futures::stream::iter(batch_urls)
        .map(|url| {
            let hdr = auth_header.clone();
            async move {
                jf_get_json::<JfProgramsEnvelope>(state, &url, &hdr, "Jellyfin LiveTv/Programs")
                    .await
            }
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
            Ok(env) => {
                succeeded_batches += 1;
                for dto in env.items {
                    if total_programs >= MAX_EPG_PROGRAMS {
                        break;
                    }
                    if let Some((ch_id, prog)) = map_program(dto, None, window_start, window_end) {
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
            if total_programs < MAX_EPG_PROGRAMS {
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

        channels.push(EpgChannel {
            id: ch.id,
            name: ch.name.trim().to_string(),
            number,
            image_url,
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
