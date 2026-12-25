use mchub_server::build_router;
use mchub_server::config::Config;
use mchub_server::state::AppState;
use mchub_server::supervisor::keep_running;
use std::future::Future;
use std::net::SocketAddr;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use tokio::sync::watch;
use tokio::task::JoinHandle;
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

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    // Startup, accepting connections and shutdown run right here. If that crashes there is no
    // server left to keep going, so end the process and let systemd start a fresh one.
    std::panic::catch_unwind(AssertUnwindSafe(|| runtime.block_on(run_server())))
        .unwrap_or_else(|_| std::process::abort())
}

/// Runs `worker` in the background until shutdown, restarting it if it crashes.
fn spawn_worker<F, Fut>(
    name: &'static str,
    state: &Arc<AppState>,
    shutdown: &watch::Receiver<bool>,
    worker: F,
) -> JoinHandle<()>
where
    F: Fn(Arc<AppState>, watch::Receiver<bool>) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let (state, shutdown) = (Arc::clone(state), shutdown.clone());
    let mut stopping = shutdown.clone();
    tokio::spawn(async move {
        let stop = async {
            let _ = stopping.wait_for(|stop| *stop).await;
        };
        let start = move || worker(Arc::clone(&state), shutdown.clone());
        keep_running(name, stop, start).await;
    })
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

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let workers = [
        spawn_worker(
            "Tube feed scheduler",
            &state,
            &shutdown_rx,
            mchub_server::tube::feed::run_background_feed_scheduler,
        ),
        spawn_worker(
            "Tube import classifier",
            &state,
            &shutdown_rx,
            mchub_server::tube::classify::run_import_classifier,
        ),
        spawn_worker(
            "Tube upkeep",
            &state,
            &shutdown_rx,
            mchub_server::tube::upkeep::run_upkeep,
        ),
        spawn_worker(
            "PO-token helper",
            &state,
            &shutdown_rx,
            mchub_server::tube::pot_helper::run_pot_helper,
        ),
        spawn_worker(
            "Music mood prep",
            &state,
            &shutdown_rx,
            mchub_server::music::personal::run_daily_mood_prep_scheduler,
        ),
        spawn_worker(
            "update checker",
            &state,
            &shutdown_rx,
            mchub_server::updater::run_background_checker,
        ),
        spawn_worker(
            "housekeeping",
            &state,
            &shutdown_rx,
            mchub_server::chores::run_housekeeping,
        ),
        spawn_worker(
            "backup schedule",
            &state,
            &shutdown_rx,
            mchub_server::chores::run_backup_schedule,
        ),
    ];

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
    futures::future::join_all(workers).await;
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
