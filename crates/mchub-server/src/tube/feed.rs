//! Subscription feed maintenance: the background RSS poller and on-demand user refresh.
//!
//! RSS (`/feeds/videos.xml`) is the primary discovery path. When the RSS circuit breaker is
//! open (many distinct channels failing, see [`super::service::RssBreakerState`]) channels are
//! polled through an InnerTube channel `videos` browse on the background lane instead.

use super::cache::{CachedVideo, ChannelMetaUpdate};
use super::service::blocking;
use super::{iso_to_unix, now_unix};
use crate::error::{ApiError, ApiResult};
use crate::state::AppState;
use futures::StreamExt;
use mchub_models::TubeChannelDetail;
use mchub_youtube::{Lane, RssFeedEntry, YouTubeError};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

/// Background scheduler cadence.
pub const FEED_TICK: Duration = Duration::from_secs(60);
/// Delay before the first background tick after startup.
pub const FEED_STARTUP_DELAY: Duration = Duration::from_secs(20);
/// Channels polled per background tick.
pub const FEED_CHANNELS_PER_TICK: usize = 8;
/// Channels polled by an explicit `POST /feed/refresh`.
pub const FEED_REFRESH_MAX_CHANNELS: usize = 10;
/// A channel counts as active when some subscriber used Tube within this many days.
pub const FEED_ACTIVE_DAYS: i64 = 14;
/// Cache / party pruning cadence, in ticks.
const PRUNE_EVERY_TICKS: u64 = 15;
/// Concurrent channel polls inside one tick / refresh.
const POLL_CONCURRENCY: usize = 3;

/// Approximate unix time from YouTube relative text (`"3 days ago"`, `"Streamed 1 year ago"`).
pub fn approx_published_from_text(text: &str, now: i64) -> Option<i64> {
    let lower = text.trim().to_ascii_lowercase();
    if !lower.ends_with("ago") {
        return None;
    }
    let words: Vec<&str> = lower.split_whitespace().collect();
    let (idx, amount) = words
        .iter()
        .enumerate()
        .find_map(|(i, w)| w.parse::<i64>().ok().map(|n| (i, n)))?;
    let unit = words.get(idx + 1)?.trim_end_matches('s');
    let secs = match unit {
        "second" | "sec" => 1,
        "minute" | "min" => 60,
        "hour" | "hr" => 3_600,
        "day" => 86_400,
        "week" | "wk" => 7 * 86_400,
        "month" | "mo" => 30 * 86_400,
        "year" | "yr" => 365 * 86_400,
        _ => return None,
    };
    Some(now - amount.max(0).saturating_mul(secs))
}

fn rss_entries_to_cached(entries: &[RssFeedEntry], now: i64) -> Vec<CachedVideo> {
    entries
        .iter()
        .filter(|e| mchub_models::is_valid_yt_video_id(&e.video_id))
        .map(|e| CachedVideo {
            video_id: e.video_id.clone(),
            channel_id: e.channel_id.clone(),
            title: e.title.clone(),
            published_at: e
                .published_at
                .as_deref()
                .and_then(iso_to_unix)
                .unwrap_or(now),
            duration_secs: None,
            kind: e.kind,
            views: e.views,
            is_members_only: false,
            enriched: false,
        })
        .collect()
}

fn browse_videos_to_cached(
    detail: &TubeChannelDetail,
    channel_id: &str,
    known_published: &std::collections::HashMap<String, i64>,
    now: i64,
) -> Vec<CachedVideo> {
    detail
        .videos
        .iter()
        .filter(|v| mchub_models::is_valid_yt_video_id(&v.video_id))
        .map(|v| {
            let published_at = known_published
                .get(&v.video_id)
                .copied()
                .filter(|p| *p > 0)
                .or_else(|| v.published_at.as_deref().and_then(iso_to_unix))
                .or_else(|| {
                    v.published_text
                        .as_deref()
                        .and_then(|t| approx_published_from_text(t, now))
                })
                .unwrap_or(now);
            CachedVideo {
                video_id: v.video_id.clone(),
                channel_id: if v.channel_id.is_empty() {
                    channel_id.to_string()
                } else {
                    v.channel_id.clone()
                },
                title: v.title.clone(),
                published_at,
                duration_secs: v.duration_secs,
                kind: v.kind,
                views: v.views,
                is_members_only: v.is_members_only,
                enriched: true,
            }
        })
        .collect()
}

/// Polls one channel: RSS unless the breaker is open, else (or when RSS trips it) an
/// InnerTube channel browse. Updates the feed cache; returns `true` on success.
pub async fn poll_channel(state: &Arc<AppState>, channel_id: &str, lane: Lane) -> bool {
    let tube = &state.tube;
    let use_rss = !tube.rss_breaker_open();
    if use_rss {
        match tube.engine.fetch_rss_with_lane(channel_id, lane).await {
            Ok(entries) => {
                tube.record_rss_result(channel_id, true);
                let now = now_unix();
                let videos = rss_entries_to_cached(&entries, now);
                let channel_name = entries
                    .first()
                    .map(|e| e.channel_name.clone())
                    .filter(|n| !n.trim().is_empty());
                let st = Arc::clone(state);
                let ch = channel_id.to_string();
                let stored = blocking(move || {
                    let cache = &st.tube.cache;
                    if channel_name.is_some() {
                        cache.upsert_channel(
                            &ChannelMetaUpdate {
                                channel_id: ch.clone(),
                                name: channel_name,
                                ..ChannelMetaUpdate::default()
                            },
                            now,
                        )?;
                    }
                    cache.upsert_videos(&videos, now)?;
                    cache.record_rss_success(&ch, None, now)?;
                    Ok(())
                })
                .await;
                if let Err(err) = stored {
                    tracing::warn!(error = %err, channel_id, "Failed to store RSS feed");
                    return false;
                }
                return true;
            }
            Err(err) => {
                // Definitive per-channel answers (deleted channel, bad id) are not a sign of
                // RSS being blocked, so they do not feed the breaker.
                let counts = !matches!(
                    err,
                    YouTubeError::NotFound(_) | YouTubeError::InvalidInput(_)
                );
                let tripped = counts && tube.record_rss_result(channel_id, false);
                if tripped {
                    tracing::warn!("Tube RSS circuit breaker opened; falling back to InnerTube");
                } else {
                    record_failure(state, channel_id, &err.to_string()).await;
                    return false;
                }
            }
        }
    }
    poll_channel_browse(state, channel_id, lane).await
}

async fn record_failure(state: &Arc<AppState>, channel_id: &str, error: &str) {
    let st = Arc::clone(state);
    let ch = channel_id.to_string();
    let error = error.to_string();
    let now = now_unix();
    if let Err(err) = blocking(move || st.tube.cache.record_rss_failure(&ch, &error, now)).await {
        tracing::debug!(error = %err, "Failed to record feed poll failure");
    }
}

async fn poll_channel_browse(state: &Arc<AppState>, channel_id: &str, lane: Lane) -> bool {
    let detail = match state
        .tube
        .engine
        .channel_with_lane(channel_id, "videos", None, lane)
        .await
    {
        Ok(detail) => detail,
        Err(err) => {
            record_failure(state, channel_id, &err.to_string()).await;
            return false;
        }
    };
    let st = Arc::clone(state);
    let ch = channel_id.to_string();
    let now = now_unix();
    let stored = blocking(move || {
        let cache = &st.tube.cache;
        let ids: Vec<String> = detail.videos.iter().map(|v| v.video_id.clone()).collect();
        let known: std::collections::HashMap<String, i64> = cache
            .get_videos(&ids)?
            .into_iter()
            .map(|(id, row)| (id, row.published_at))
            .collect();
        let videos = browse_videos_to_cached(&detail, &ch, &known, now);
        let meta = &detail.channel;
        cache.upsert_channel(
            &ChannelMetaUpdate {
                channel_id: ch.clone(),
                name: Some(meta.name.clone()).filter(|n| !n.trim().is_empty()),
                handle: meta.handle.clone(),
                avatar_url: meta
                    .avatar_url
                    .as_deref()
                    .and_then(super::normalize_stored_img_url),
                verified: Some(meta.verified),
                subscriber_count_text: meta.subscriber_count_text.clone(),
                enriched: true,
            },
            now,
        )?;
        cache.upsert_videos(&videos, now)?;
        cache.record_rss_success(&ch, None, now)?;
        Ok(())
    })
    .await;
    match stored {
        Ok(()) => true,
        Err(err) => {
            tracing::warn!(error = %err, channel_id, "Failed to store channel browse feed");
            false
        }
    }
}

async fn poll_many(state: &Arc<AppState>, channel_ids: Vec<String>, lane: Lane) -> usize {
    futures::stream::iter(channel_ids)
        .map(|ch| {
            let st = Arc::clone(state);
            async move { poll_channel(&st, &ch, lane).await }
        })
        .buffer_unordered(POLL_CONCURRENCY)
        .filter(|ok| futures::future::ready(*ok))
        .count()
        .await
}

async fn background_tick(state: &Arc<AppState>, tick: u64) {
    let tube = &state.tube;
    if tick.is_multiple_of(PRUNE_EVERY_TICKS) {
        let st = Arc::clone(state);
        let pruned = blocking(move || {
            let now = now_unix();
            let stats = st.tube.cache.prune(now)?;
            st.tube.cache.checkpoint();
            Ok(stats)
        })
        .await;
        if let Err(err) = pruned {
            tracing::debug!(error = %err, "Tube cache prune failed");
        }
        tube.party.prune_expired();
    }
    if !state.config.tube.enabled || state.config.demo_mode || tube.is_shutting_down() {
        return;
    }
    let st = Arc::clone(state);
    let due = blocking(move || {
        let active = st
            .tube
            .account
            .list_all_active_channel_ids(FEED_ACTIVE_DAYS)?;
        if active.is_empty() {
            return Ok(Vec::new());
        }
        st.tube
            .cache
            .due_channels(&active, now_unix(), FEED_CHANNELS_PER_TICK)
    })
    .await;
    let due = match due {
        Ok(due) => due,
        Err(err) => {
            tracing::warn!(error = %err, "Failed to list due Tube channels");
            return;
        }
    };
    if due.is_empty() {
        return;
    }
    let total = due.len();
    let ok = poll_many(state, due, Lane::Background).await;
    tracing::debug!(polled = total, ok, "Tube feed tick");
}

/// Runs the background feed scheduler until `shutdown_rx` turns `true`.
pub async fn run_background_feed_scheduler(
    state: Arc<AppState>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    tokio::select! {
        _ = tokio::time::sleep(FEED_STARTUP_DELAY) => {}
        _ = shutdown_rx.wait_for(|v| *v) => return,
    }
    let mut interval = tokio::time::interval(FEED_TICK);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut tick: u64 = 0;
    loop {
        tokio::select! {
            _ = interval.tick() => {}
            _ = shutdown_rx.wait_for(|v| *v) => break,
        }
        tokio::select! {
            _ = background_tick(&state, tick) => {}
            _ = shutdown_rx.wait_for(|v| *v) => break,
        }
        tick = tick.wrapping_add(1);
    }
    tracing::debug!("Tube feed scheduler stopped");
}

/// `POST /api/hub/tube/feed/refresh`: polls up to [`FEED_REFRESH_MAX_CHANNELS`] of the user's
/// subscriptions now (rate limited to once a minute per user). Returns channels refreshed.
pub async fn refresh_user_feed(state: &Arc<AppState>, user_id: &str) -> ApiResult<usize> {
    if let Err(retry_after) = state.tube.feed_refresh_limiter.check_and_record(user_id) {
        return Err(ApiError::TooManyRequests(format!(
            "Feed was refreshed recently; try again in {retry_after}s"
        )));
    }
    if state.config.demo_mode {
        return Ok(0);
    }
    let st = Arc::clone(state);
    let uid = user_id.to_string();
    let due = blocking(move || {
        let ids = st.tube.account.list_subscribed_channel_ids(&uid)?;
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let now = now_unix();
        st.tube.cache.ensure_channels(&ids, now)?;
        // Treat every subscribed channel as due; most overdue first.
        st.tube
            .cache
            .due_channels(&ids, i64::MAX, FEED_REFRESH_MAX_CHANNELS)
    })
    .await?;
    if due.is_empty() {
        return Ok(0);
    }
    Ok(poll_many(state, due, Lane::Foreground).await)
}

/// Polls a single (newly subscribed) channel in the background.
pub fn spawn_channel_poll(state: &Arc<AppState>, channel_id: &str) {
    if state.config.demo_mode || !state.config.tube.enabled {
        return;
    }
    let st = Arc::clone(state);
    let ch = channel_id.to_string();
    tokio::spawn(async move {
        poll_channel(&st, &ch, Lane::Background).await;
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approximates_relative_published_text() {
        let now = 1_000_000_000;
        assert_eq!(
            approx_published_from_text("3 days ago", now),
            Some(now - 3 * 86_400)
        );
        assert_eq!(
            approx_published_from_text("Streamed 1 year ago", now),
            Some(now - 365 * 86_400)
        );
        assert_eq!(
            approx_published_from_text("2 hours ago", now),
            Some(now - 7_200)
        );
        assert_eq!(approx_published_from_text("Premieres tomorrow", now), None);
        assert_eq!(approx_published_from_text("", now), None);
    }
}
