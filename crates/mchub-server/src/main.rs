use mchub_server::build_router;
use mchub_server::config::Config;
use mchub_server::state::AppState;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::sync::watch;
use tracing_subscriber::EnvFilter;

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    // The YouTube JS-challenge sandbox re-executes this binary as a stdio worker: dispatch it
    // before any env / logging / runtime setup so the worker stays minimal.
    if args.get(1).map(String::as_str) == Some(mchub_youtube::JSC_WORKER_ARG) {
        std::process::exit(mchub_youtube::run_jsc_worker_stdio());
    }
    if args.get(1).map(String::as_str) == Some("healthcheck") {
        let _ = dotenvy::dotenv();
        std::process::exit(mchub_server::metrics::run_healthcheck_cli(&args[2..]));
    }
    if let Some(exit_code) = mchub_server::updater::manager::maybe_run_cli(&args) {
        std::process::exit(exit_code);
    }

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run_server())
}

async fn run_server() -> anyhow::Result<()> {
    dotenvy::dotenv().ok();

    let env_filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("mchub_server=info,mchub_youtube=info,tower_http=info"));
    let log_format = std::env::var("MCHUB_LOG_FORMAT")
        .ok()
        .map(|v| v.trim().to_ascii_lowercase())
        .unwrap_or_else(|| "compact".to_string());
    match log_format.as_str() {
        "json" => tracing_subscriber::fmt()
            .json()
            .with_env_filter(env_filter)
            .with_target(false)
            .with_current_span(true)
            .init(),
        "pretty" => tracing_subscriber::fmt()
            .pretty()
            .with_env_filter(env_filter)
            .with_target(false)
            .init(),
        _ => tracing_subscriber::fmt()
            .with_env_filter(env_filter)
            .with_target(false)
            .init(),
    }

    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();

    let config = Config::from_env()?;
    let bind_addr = config.bind_addr;
    let public_url = config.public_url.clone();
    let demo_mode = config.demo_mode;
    let jf_configured = config.jellyfin_url.is_some();
    let seerr_configured = config.jellyseerr_url.is_some();

    let state = AppState::new(config)?;
    mchub_server::updater::reconcile_receipts_on_startup(state.clone()).await;

    let archive_store = state.tube.archive.clone();
    match tokio::task::spawn_blocking(move || archive_store.fail_interrupted_jobs()).await {
        Ok(Ok(n)) if n > 0 => {
            tracing::info!(failed = n, "Marked interrupted Tube archive jobs as failed")
        }
        Ok(Ok(_)) => {}
        Ok(Err(err)) => tracing::warn!(error = %err, "Failed to reconcile Tube archive jobs"),
        Err(err) => tracing::warn!(error = %err, "Tube archive reconcile task failed"),
    }

    if state.config.tube.enabled
        && !state.config.demo_mode
        && state.config.tube.pot_provider_url.is_some()
    {
        let pot_state = state.clone();
        tokio::spawn(async move {
            match pot_state.tube.engine.pot_health().await {
                Some(true) => {
                    tracing::info!("YouTube PO-token provider ping succeeded");
                }
                Some(false) => {
                    let err = pot_state
                        .tube
                        .engine
                        .health()
                        .pot_last_error
                        .unwrap_or_else(|| "unreachable".to_string());
                    tracing::warn!(
                        error = %err,
                        "YouTube PO-token provider ping failed on startup; playback will use non-POT clients until reachable"
                    );
                }
                None => {}
            }
        });
    }

    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let tube_feed_handle = tokio::spawn(mchub_server::tube::feed::run_background_feed_scheduler(
        state.clone(),
        shutdown_rx.clone(),
    ));
    let tube_classifier_handle = tokio::spawn(mchub_server::tube::classify::run_import_classifier(
        state.clone(),
        shutdown_rx.clone(),
    ));
    let tube_upkeep_handle = tokio::spawn(mchub_server::tube::upkeep::run_upkeep(
        state.clone(),
        shutdown_rx.clone(),
    ));
    let pot_helper_handle = tokio::spawn(mchub_server::tube::pot_helper::run_pot_helper(
        state.clone(),
        shutdown_rx.clone(),
    ));
    let updater_state = state.clone();
    let updater_shutdown = shutdown_rx.clone();
    let updater_handle = tokio::spawn(async move {
        mchub_server::updater::run_background_checker(updater_state, updater_shutdown).await;
    });
    let pruner_state = state.clone();
    let mut pruner_shutdown = shutdown_rx.clone();
    let pruner_handle = tokio::spawn(async move {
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
                    let db = pruner_state.db.clone();
                    let res = tokio::task::spawn_blocking(move || {
                        let out = (
                            db.prune_expired_sessions(),
                            db.prune_expired_mutes(),
                            db.prune_expired_bans(),
                            db.prune_delivered_alert_outbox(
                                mchub_server::webhooks::OUTBOX_DELIVERED_RETENTION_DAYS,
                            ),
                        );
                        db.optimize();
                        out
                    })
                    .await;
                    if let Ok((sess_res, mute_res, ban_res, outbox_res)) = res {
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
                            Ok(n) if n > 0 => tracing::debug!(pruned = n, "Pruned delivered alert outbox rows"),
                            Ok(_) => {}
                            Err(err) => tracing::warn!(error = %err, "Failed to prune delivered alert outbox rows"),
                        }
                    }
                }
                _ = retention_interval.tick() => {
                    let db = pruner_state.db.clone();
                    let policy = mchub_server::db::RetentionPolicy::from_config(&pruner_state.config);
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
                _ = alert_retry_interval.tick() => {
                    mchub_server::updater::reconcile_receipts_on_startup(pruner_state.clone())
                        .await;
                    let report = mchub_server::webhooks::process_alert_outbox(&pruner_state).await;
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
                _ = player_reaper_interval.tick() => {
                    let reaped = mchub_server::player::spawn_reap_idle_handles(&pruner_state);
                    if reaped > 0 {
                        tracing::debug!(reaped, "Reaped idle native-player stream handles");
                    }
                    let reaped_rooms = pruner_state.syncplay.reap_idle_rooms();
                    if reaped_rooms > 0 {
                        tracing::debug!(reaped_rooms, "Reaped idle SyncPlay rooms");
                    }
                }
                _ = pruner_shutdown.changed() => {
                    break;
                }
            }
        }
    });

    let backup_state = state.clone();
    let backup_handle = tokio::spawn(async move {
        if !backup_state.config.backup_enabled {
            let _ = shutdown_rx.changed().await;
            return;
        }
        let cfg_for_delay = backup_state.config.clone();
        let initial_delay = tokio::task::spawn_blocking(move || {
            mchub_server::backup::next_backup_delay(&cfg_for_delay)
        })
        .await
        .unwrap_or(Duration::ZERO);
        if !initial_delay.is_zero() {
            tokio::select! {
                _ = tokio::time::sleep(initial_delay) => {}
                _ = shutdown_rx.changed() => return,
            }
        }
        let state_for_initial = backup_state.clone();
        match tokio::task::spawn_blocking(move || {
            mchub_server::backup::run_backup(&state_for_initial, None)
        })
        .await
        {
            Ok(Ok(info)) => {
                if *shutdown_rx.borrow() {
                    return;
                }
                tokio::select! {
                    biased;
                    _ = shutdown_rx.changed() => {
                        tracing::info!(filename = %info.filename, "Cancelling initial S3 backup upload on shutdown; local snapshot preserved");
                        return;
                    }
                    _ = async {
                        mchub_server::backup::upload_backup_to_s3_if_configured(
                            &backup_state,
                            &info.filename,
                        )
                        .await;
                        mchub_server::s3_ops::prune_s3_backups_if_configured(&backup_state).await;
                    } => {}
                }
            }
            Ok(Err(err)) => tracing::warn!(error = %err, "Initial SQLite backup failed"),
            Err(err) => tracing::warn!(error = %err, "Initial SQLite backup task failed"),
        }
        let secs = backup_state
            .config
            .backup_interval_hours
            .saturating_mul(3600)
            .max(60);
        let mut interval = tokio::time::interval(Duration::from_secs(secs));
        interval.tick().await;
        loop {
            tokio::select! {
                _ = interval.tick() => {
                    let state_for_run = backup_state.clone();
                    match tokio::task::spawn_blocking(move || {
                        mchub_server::backup::run_backup(&state_for_run, None)
                    })
                    .await
                    {
                        Ok(Ok(info)) => {
                            if *shutdown_rx.borrow() {
                                break;
                            }
                            tokio::select! {
                                biased;
                                _ = shutdown_rx.changed() => {
                                    tracing::info!(filename = %info.filename, "Cancelling scheduled S3 backup upload on shutdown; local snapshot preserved");
                                    break;
                                }
                                _ = async {
                                    mchub_server::backup::upload_backup_to_s3_if_configured(
                                        &backup_state,
                                        &info.filename,
                                    )
                                    .await;
                                    mchub_server::s3_ops::prune_s3_backups_if_configured(&backup_state)
                                        .await;
                                } => {}
                            }
                        }
                        Ok(Err(err)) => tracing::warn!(error = %err, "Scheduled SQLite backup failed"),
                        Err(err) => tracing::warn!(error = %err, "Scheduled SQLite backup task failed"),
                    }
                }
                _ = shutdown_rx.changed() => {
                    break;
                }
            }
        }
    });

    let shutdown_state = state.clone();
    let app = build_router(state);
    let listener = tokio::net::TcpListener::bind(bind_addr).await?;

    tracing::info!(
        bind = %bind_addr,
        public_url = %public_url,
        demo_mode = demo_mode,
        jellyfin_configured = jf_configured,
        seerr_configured = seerr_configured,
        "McHub server listening"
    );

    let signal_chat = shutdown_state.chat.clone();
    let signal_syncplay = std::sync::Arc::clone(&shutdown_state.syncplay);
    let signal_tube = std::sync::Arc::clone(&shutdown_state.tube);
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal(
        shutdown_tx,
        signal_chat,
        signal_syncplay,
        signal_tube,
    ))
    .await?;

    let flushed = shutdown_state
        .just_added_batcher
        .flush_all(&shutdown_state)
        .await;
    if flushed > 0 {
        tracing::info!(flushed, "Flushed pending Just Added batches on shutdown");
    }
    let _ = tokio::join!(
        pruner_handle,
        backup_handle,
        updater_handle,
        tube_feed_handle,
        tube_classifier_handle,
        tube_upkeep_handle,
        pot_helper_handle
    );
    let tube_cache = shutdown_state.tube.cache.clone();
    let _ = tokio::task::spawn_blocking(move || tube_cache.checkpoint()).await;
    let db_for_checkpoint = shutdown_state.db.clone();
    let _ = tokio::task::spawn_blocking(move || db_for_checkpoint.wal_checkpoint_passive()).await;
    tracing::info!("McHub server shut down cleanly");
    Ok(())
}

async fn shutdown_signal(
    shutdown_tx: watch::Sender<bool>,
    chat: mchub_server::chat::ChatHub,
    syncplay: std::sync::Arc<mchub_server::syncplay::SyncPlayState>,
    tube: std::sync::Arc<mchub_server::tube::service::TubeService>,
) {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        } else {
            std::future::pending::<()>().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }

    chat.close_all_for_restart();
    syncplay.close_all();
    // Abort in-flight Tube media relays so graceful shutdown is not held open by streams.
    tube.signal_shutdown();
    let _ = shutdown_tx.send(true);
}
