//! Recurring chores: pruning, alert retries, closing idle players and scheduled backups.

use crate::db::RetentionPolicy;
use crate::state::AppState;
use crate::supervisor::contain;
use crate::{backup, player, s3_ops, updater, webhooks};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

/// Runs the small recurring chores until shutdown. Each run is contained, so one chore that keeps
/// crashing cannot keep the others from ever coming round.
pub async fn run_housekeeping(state: Arc<AppState>, mut shutdown: watch::Receiver<bool>) {
    let mut prune_interval = tokio::time::interval(Duration::from_secs(15 * 60));
    prune_interval.tick().await;
    let mut alert_retry_interval = tokio::time::interval(Duration::from_secs(30));
    alert_retry_interval.tick().await;
    let mut player_reaper_interval = tokio::time::interval(Duration::from_secs(30));
    player_reaper_interval.tick().await;
    let mut retention_interval = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_secs(60),
        Duration::from_secs(24 * 60 * 60),
    );
    loop {
        tokio::select! {
            _ = prune_interval.tick() => {
                contain("pruning expired rows", prune_expired(&state)).await;
                contain("pruning the Music song cache", prune_music_cache(&state)).await;
            }
            _ = retention_interval.tick() => {
                contain("daily retention", apply_retention(&state)).await;
            }
            _ = alert_retry_interval.tick() => {
                contain("alert retry", retry_alerts(&state)).await;
            }
            _ = player_reaper_interval.tick() => {
                contain("idle player cleanup", async { reap_idle_players(&state) }).await;
            }
            _ = shutdown.changed() => {
                break;
            }
        }
    }
}

async fn prune_expired(state: &Arc<AppState>) {
    let db = state.db.clone();
    let res = tokio::task::spawn_blocking(move || {
        let out = (
            db.prune_expired_sessions(),
            db.prune_expired_mutes(),
            db.prune_expired_bans(),
            db.prune_alert_outbox(
                webhooks::OUTBOX_DELIVERED_RETENTION_DAYS,
                webhooks::OUTBOX_FAILED_RETENTION_DAYS,
            ),
        );
        db.optimize();
        out
    })
    .await;
    let (sess_res, mute_res, ban_res, outbox_res) = match res {
        Ok(results) => results,
        Err(err) => {
            tracing::warn!(error = %err, "Pruning expired rows crashed");
            return;
        }
    };
    match sess_res {
        Ok(n) if n > 0 => tracing::debug!(pruned = n, "Pruned expired sessions"),
        Ok(_) => {}
        Err(err) => tracing::warn!(error = %err, "Failed to prune expired sessions"),
    }
    match mute_res {
        Ok(n) if n > 0 => tracing::debug!(pruned = n, "Pruned expired mutes"),
        Ok(_) => {}
        Err(err) => tracing::warn!(error = %err, "Failed to prune expired mutes"),
    }
    match ban_res {
        Ok(n) if n > 0 => tracing::debug!(pruned = n, "Pruned expired bans"),
        Ok(_) => {}
        Err(err) => tracing::warn!(error = %err, "Failed to prune expired bans"),
    }
    match outbox_res {
        Ok(n) if n > 0 => tracing::debug!(pruned = n, "Pruned finished alert outbox rows"),
        Ok(_) => {}
        Err(err) => tracing::warn!(error = %err, "Failed to prune finished alert outbox rows"),
    }
}

async fn prune_music_cache(state: &Arc<AppState>) {
    let state = Arc::clone(state);
    match tokio::task::spawn_blocking(move || state.music.prune_caches()).await {
        Ok(n) if n > 0 => tracing::debug!(pruned = n, "Pruned Music song cache entries"),
        Ok(_) => {}
        Err(err) => tracing::warn!(error = %err, "Pruning the Music song cache crashed"),
    }
}

async fn apply_retention(state: &Arc<AppState>) {
    let db = state.db.clone();
    let policy = RetentionPolicy::from_config(&state.config);
    match tokio::task::spawn_blocking(move || db.prune_retention(&policy)).await {
        Ok(Ok(summary)) => {
            tracing::info!(
                read_notifications = summary.read_notifications,
                unread_notifications = summary.unread_notifications,
                audit_entries = summary.audit_entries,
                drafts = summary.drafts,
                devices = summary.devices,
                total = summary.total(),
                "Daily retention pass complete"
            );
        }
        Ok(Err(err)) => {
            tracing::warn!(error = %err, "Daily retention pass failed");
        }
        Err(err) => {
            tracing::warn!(error = %err, "Daily retention task panicked");
        }
    }
}

async fn retry_alerts(state: &Arc<AppState>) {
    updater::reconcile_receipts_on_startup(state.clone()).await;
    let report = webhooks::process_alert_outbox(state).await;
    if report.delivered > 0 || report.failed > 0 {
        tracing::info!(
            attempted = report.attempted,
            delivered = report.delivered,
            retried = report.retried,
            failed = report.failed,
            "Processed alert outbox tick"
        );
    }
}

fn reap_idle_players(state: &Arc<AppState>) {
    let reaped = player::spawn_reap_idle_handles(state);
    if reaped > 0 {
        tracing::debug!(reaped, "Reaped idle native-player stream handles");
    }
    let reaped_rooms = state.syncplay.reap_idle_rooms();
    if reaped_rooms > 0 {
        tracing::debug!(reaped_rooms, "Reaped idle SyncPlay rooms");
    }
    let reaped_parties = state.music.prune_idle();
    if reaped_parties > 0 {
        tracing::debug!(reaped_parties, "Reaped idle Music parties");
    }
}

/// Runs the scheduled local backups and their S3 upload until shutdown. A restart after a crash
/// waits for the next backup that is due.
pub async fn run_backup_schedule(state: Arc<AppState>, mut shutdown: watch::Receiver<bool>) {
    if !state.config.backup_enabled {
        let _ = shutdown.changed().await;
        return;
    }
    let cfg_for_delay = state.config.clone();
    let initial_delay =
        tokio::task::spawn_blocking(move || backup::next_backup_delay(&cfg_for_delay))
            .await
            .unwrap_or(Duration::ZERO);
    if !initial_delay.is_zero() {
        tokio::select! {
            _ = tokio::time::sleep(initial_delay) => {}
            _ = shutdown.changed() => return,
        }
    }
    let state_for_initial = state.clone();
    match tokio::task::spawn_blocking(move || backup::run_backup(&state_for_initial, None)).await {
        Ok(Ok(info)) => {
            if *shutdown.borrow() {
                return;
            }
            tokio::select! {
                biased;
                _ = shutdown.changed() => {
                    tracing::info!(filename = %info.filename, "Cancelling initial S3 backup upload on shutdown; local snapshot preserved");
                    return;
                }
                _ = async {
                    backup::upload_backup_to_s3_if_configured(
                        &state,
                        &info.filename,
                    )
                    .await;
                    s3_ops::prune_s3_backups_if_configured(&state).await;
                } => {}
            }
        }
        Ok(Err(err)) => tracing::warn!(error = %err, "Initial SQLite backup failed"),
        Err(err) => tracing::warn!(error = %err, "Initial SQLite backup task failed"),
    }
    let secs = state
        .config
        .backup_interval_hours
        .saturating_mul(3600)
        .max(60);
    let mut interval = tokio::time::interval(Duration::from_secs(secs));
    interval.tick().await;
    loop {
        tokio::select! {
            _ = interval.tick() => {
                let state_for_run = state.clone();
                match tokio::task::spawn_blocking(move || {
                    backup::run_backup(&state_for_run, None)
                })
                .await
                {
                    Ok(Ok(info)) => {
                        if *shutdown.borrow() {
                            break;
                        }
                        tokio::select! {
                            biased;
                            _ = shutdown.changed() => {
                                tracing::info!(filename = %info.filename, "Cancelling scheduled S3 backup upload on shutdown; local snapshot preserved");
                                break;
                            }
                            _ = async {
                                backup::upload_backup_to_s3_if_configured(
                                    &state,
                                    &info.filename,
                                )
                                .await;
                                s3_ops::prune_s3_backups_if_configured(&state)
                                    .await;
                            } => {}
                        }
                    }
                    Ok(Err(err)) => tracing::warn!(error = %err, "Scheduled SQLite backup failed"),
                    Err(err) => tracing::warn!(error = %err, "Scheduled SQLite backup task failed"),
                }
            }
            _ = shutdown.changed() => {
                break;
            }
        }
    }
}
