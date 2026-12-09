use mchub_server::build_router;
use mchub_server::config::Config;
use mchub_server::state::AppState;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::sync::watch;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    dotenvy::dotenv().ok();

    let env_filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("mchub_server=info,tower_http=info"));
    tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .with_target(false)
        .init();

    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();

    let config = Config::from_env()?;
    let bind_addr = config.bind_addr;
    let public_url = config.public_url.clone();
    let demo_mode = config.demo_mode;
    let jf_configured = config.jellyfin_url.is_some();
    let seerr_configured = config.jellyseerr_url.is_some();

    let state = AppState::new(config)?;

    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let pruner_state = state.clone();
    let mut pruner_shutdown = shutdown_rx.clone();
    let pruner_handle = tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(15 * 60));
        interval.tick().await;
        loop {
            tokio::select! {
                _ = interval.tick() => {
                    match pruner_state.db.prune_expired_sessions() {
                        Ok(n) if n > 0 => tracing::debug!(pruned = n, "Pruned expired sessions"),
                        Ok(_) => {}
                        Err(err) => tracing::warn!(error = %err, "Failed to prune expired sessions"),
                    }
                    match pruner_state.db.prune_expired_mutes() {
                        Ok(n) if n > 0 => tracing::debug!(pruned = n, "Pruned expired mutes"),
                        Ok(_) => {}
                        Err(err) => tracing::warn!(error = %err, "Failed to prune expired mutes"),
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
        if mchub_server::backup::list_backups(&backup_state.config)
            .is_ok_and(|list| list.backups.is_empty())
        {
            if let Err(err) = mchub_server::backup::run_backup(&backup_state, None) {
                tracing::warn!(error = %err, "Initial SQLite backup failed");
            }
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
                    if let Err(err) = mchub_server::backup::run_backup(&backup_state, None) {
                        tracing::warn!(error = %err, "Scheduled SQLite backup failed");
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

    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal(shutdown_tx))
    .await?;

    let flushed = shutdown_state
        .just_added_batcher
        .flush_all(&shutdown_state)
        .await;
    if flushed > 0 {
        tracing::info!(flushed, "Flushed pending Just Added batches on shutdown");
    }
    let _ = tokio::join!(pruner_handle, backup_handle);
    tracing::info!("McHub server shut down cleanly");
    Ok(())
}

async fn shutdown_signal(shutdown_tx: watch::Sender<bool>) {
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

    let _ = shutdown_tx.send(true);
}
