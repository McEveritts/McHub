//! Admin Music health, canary, and cache purge endpoints (`/api/hub/admin/music/*`).

use crate::admin::require_admin_revalidated;
use crate::auth::{self, AuthUser, OptionalConnectInfo};
use crate::error::{ApiError, ApiResult};
use crate::state::AppState;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use chrono::{SecondsFormat, Utc};
use mchub_models::{
    MusicAdminCachePurgeResponse, MusicAdminCanaryResponse, MusicAdminHealthResponse,
    TubeClientHealthEntry, UserSummary,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::sync::Arc;

/// Canonical InnerTube metadata clients dedicated to YouTube Music.
const MUSIC_CLIENT_KEYS: [&str; 2] = ["web_remix", "android_music"];

/// Extended response for `GET /api/hub/admin/music/health`.
///
/// Flattens [`MusicAdminHealthResponse`] at the top level so any caller decoding
/// the base contract struct continues to work seamlessly, while also surfacing
/// the two Music InnerTube client health rows (`web_remix`, `android_music`),
/// metadata KV cache footprint, and last Music canary diagnostics for the Admin
/// Pulse Music card.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct MusicAdminHealthDetail {
    #[serde(flatten)]
    pub base: MusicAdminHealthResponse,
    #[serde(default)]
    pub clients: Vec<TubeClientHealthEntry>,
    #[serde(default)]
    pub player_under_pressure: bool,
    #[serde(default)]
    pub kv_cache_entries: u64,
    #[serde(default)]
    pub kv_cache_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_canary_latency_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_canary_client: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_canary_search_ok: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_canary_audio_ok: Option<bool>,
}

fn filter_music_clients(all_clients: &[TubeClientHealthEntry]) -> Vec<TubeClientHealthEntry> {
    let mut out = Vec::with_capacity(MUSIC_CLIENT_KEYS.len());
    for key in MUSIC_CLIENT_KEYS {
        if let Some(entry) = all_clients.iter().find(|c| c.client == key) {
            out.push(entry.clone());
        }
    }
    out
}

pub(crate) async fn build_music_health(state: &AppState) -> ApiResult<MusicAdminHealthDetail> {
    let engine = state.tube.engine.health();
    let player_under_pressure = state.tube.engine.player_under_pressure();
    let song_stats = state.music.song_cache.stats();

    let cache = state.tube.cache.clone();
    let engine_has_music_clients = !filter_music_clients(&engine.clients).is_empty();
    let (kv_entries, kv_bytes, cached_clients) =
        tokio::task::spawn_blocking(move || -> ApiResult<_> {
            let now = Utc::now().timestamp();
            let kv_entries = cache.count_music_kv(now)?;
            let kv_bytes = cache.music_kv_bytes()?;
            let cached_clients = if engine_has_music_clients {
                Vec::new()
            } else {
                cache.client_health_entries(now)?
            };
            Ok((kv_entries, kv_bytes, cached_clients))
        })
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    let clients = if engine_has_music_clients {
        filter_music_clients(&engine.clients)
    } else {
        filter_music_clients(&cached_clients)
    };

    let last_canary = engine.last_music_canary.as_ref();

    Ok(MusicAdminHealthDetail {
        base: MusicAdminHealthResponse {
            enabled: state.music.is_enabled(),
            demo_mode: state.config.demo_mode,
            song_cache_enabled: state.music.song_cache.enabled(),
            song_cache_max_mb: state.music.song_cache.max_mb(),
            song_cache_used_bytes: song_stats.used_bytes,
            song_cache_entries: song_stats.entries,
            last_canary_at: last_canary.map(|c| c.checked_at.clone()),
            last_canary_ok: last_canary.map(|c| c.ok),
            last_canary_error: last_canary.and_then(|c| c.error.clone()),
        },
        clients,
        player_under_pressure,
        kv_cache_entries: u64::try_from(kv_entries).unwrap_or(u64::MAX),
        kv_cache_bytes: u64::try_from(kv_bytes).unwrap_or(u64::MAX),
        last_canary_latency_ms: last_canary.map(|c| c.latency_ms),
        last_canary_client: last_canary.and_then(|c| c.client_used.clone()),
        last_canary_search_ok: last_canary.map(|c| c.search_ok),
        last_canary_audio_ok: last_canary.map(|c| c.audio_ok),
    })
}

async fn execute_music_canary(
    state: &AppState,
    actor: UserSummary,
) -> ApiResult<MusicAdminCanaryResponse> {
    if !state.music.is_enabled() {
        return Err(ApiError::with_code(
            StatusCode::SERVICE_UNAVAILABLE,
            "music_disabled",
            "Music is disabled on this server",
        ));
    }

    let response = if state.config.demo_mode {
        MusicAdminCanaryResponse {
            ok: true,
            checked_at: Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
            latency_ms: 0,
            detail: Some("Demo mode: search + audio ok".to_string()),
        }
    } else {
        let report = state
            .tube
            .engine
            .run_music_canary()
            .await
            .map_err(crate::tube::proxy::map_yt_error)?;
        let detail = if report.ok {
            match (report.client_used.as_deref(), report.itag) {
                (Some(cl), Some(itag)) => Some(format!("web_remix search + {cl} itag {itag}")),
                (Some(cl), None) => Some(format!("web_remix search + {cl}")),
                _ => Some("web_remix search + audio ok".to_string()),
            }
        } else {
            report
                .error
                .clone()
                .or_else(|| Some("Music canary failed".to_string()))
        };
        MusicAdminCanaryResponse {
            ok: report.ok,
            checked_at: report.checked_at,
            latency_ms: report.latency_ms,
            detail,
        }
    };

    let db = state.db.clone();
    let summary = if response.ok {
        format!("Music canary passed ({} ms)", response.latency_ms)
    } else {
        format!(
            "Music canary failed: {}",
            response.detail.as_deref().unwrap_or("unknown error")
        )
    };
    let ok = response.ok;
    let latency_ms = response.latency_ms;
    let detail = response.detail.clone();
    let _ = tokio::task::spawn_blocking(move || {
        let _ = db.record_audit(
            Some(&actor),
            "music_canary_run",
            "music",
            "canary",
            &summary,
            Some(&json!({
                "ok": ok,
                "latency_ms": latency_ms,
                "detail": detail,
            })),
        );
    })
    .await;

    Ok(response)
}

async fn execute_music_cache_purge(
    state: &AppState,
    actor: UserSummary,
) -> ApiResult<MusicAdminCachePurgeResponse> {
    let song_cache = state.music.song_cache.clone();
    let tube_cache = state.tube.cache.clone();
    let db = state.db.clone();

    let (song_removed, song_freed, kv_removed, kv_freed) =
        tokio::task::spawn_blocking(move || -> ApiResult<_> {
            let (song_removed, song_freed) = song_cache.purge();
            let kv_bytes_before = tube_cache.music_kv_bytes().unwrap_or(0);
            let kv_removed = tube_cache.clear_music_kv(None)?;
            let kv_removed_u64 = u64::try_from(kv_removed).unwrap_or(u64::MAX);
            let kv_freed_u64 = if kv_removed > 0 {
                u64::try_from(kv_bytes_before).unwrap_or(u64::MAX)
            } else {
                0
            };

            let total_entries = song_removed.saturating_add(kv_removed_u64);
            let total_bytes = song_freed.saturating_add(kv_freed_u64);
            let summary = format!(
                "Purged Music caches ({song_removed} cached song{}, {kv_removed_u64} metadata entr{})",
                if song_removed == 1 { "" } else { "s" },
                if kv_removed_u64 == 1 { "y" } else { "ies" },
            );
            let _ = db.record_audit(
                Some(&actor),
                "music_cache_purged",
                "music",
                "cache",
                &summary,
                Some(&json!({
                    "song_removed": song_removed,
                    "song_freed_bytes": song_freed,
                    "kv_removed": kv_removed_u64,
                    "kv_freed_bytes": kv_freed_u64,
                    "removed_entries": total_entries,
                    "freed_bytes": total_bytes,
                })),
            );
            Ok((song_removed, song_freed, kv_removed_u64, kv_freed_u64))
        })
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    Ok(MusicAdminCachePurgeResponse {
        ok: true,
        removed_entries: song_removed.saturating_add(kv_removed),
        freed_bytes: song_freed.saturating_add(kv_freed),
    })
}

/// `GET /api/hub/admin/music/health`: Music engine, client, canary, and cache snapshot.
pub async fn health_handler(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
) -> ApiResult<Json<MusicAdminHealthDetail>> {
    require_admin_revalidated(&state, &mut auth).await?;
    Ok(Json(build_music_health(&state).await?))
}

/// `POST /api/hub/admin/music/canary`: runs the live Music canary (search + audio extraction).
pub async fn canary_handler(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
    headers: HeaderMap,
    remote: OptionalConnectInfo,
) -> ApiResult<Json<MusicAdminCanaryResponse>> {
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;
    require_admin_revalidated(&state, &mut auth).await?;
    let res = execute_music_canary(&state, auth.session.user).await?;
    Ok(Json(res))
}

/// `POST /api/hub/admin/music/cache/purge`: clears disk song cache and Music KV metadata cache.
pub async fn cache_purge_handler(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
    headers: HeaderMap,
    remote: OptionalConnectInfo,
) -> ApiResult<Json<MusicAdminCachePurgeResponse>> {
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;
    require_admin_revalidated(&state, &mut auth).await?;
    let res = execute_music_cache_purge(&state, auth.session.user).await?;
    Ok(Json(res))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use std::time::Duration;
    use tempfile::TempDir;

    fn test_admin_state(
        demo_mode: bool,
        music_enabled: bool,
        song_cache_enabled: bool,
    ) -> (TempDir, Arc<AppState>, UserSummary) {
        let dir = TempDir::new().unwrap();
        let mut cfg = Config::default_for_tests(
            "127.0.0.1:0".parse().unwrap(),
            dir.path().to_path_buf(),
            dir.path().join("dist"),
        );
        cfg.public_origin = Some("http://127.0.0.1:8461".into());
        cfg.demo_mode = demo_mode;
        cfg.tube.enabled = true;
        cfg.tube.jsc_mode = "off".into();
        cfg.music.enabled = music_enabled;
        cfg.music.song_cache = song_cache_enabled;
        cfg.music.song_cache_max_mb = 256;
        let state = AppState::new(cfg).unwrap();
        let admin_user = UserSummary {
            id: "admin-1".to_string(),
            username: "admin".to_string(),
            display_name: "Admin".to_string(),
            is_admin: true,
            has_avatar: false,
            avatar_url: None,
        };
        let _ = state.db.upsert_user(
            &admin_user.id,
            &admin_user.username,
            &admin_user.display_name,
            true,
            None,
        );
        (dir, state, admin_user)
    }

    #[tokio::test]
    async fn health_reports_music_clients_caches_and_deserializes_as_base_contract() {
        let (_dir, state, _) = test_admin_state(false, true, true);

        // Seed song cache + music_kv_cache + open web_remix breaker to verify surfacing.
        state
            .music
            .song_cache
            .store_bytes_sync(
                "AdminSong01",
                "audio/mp4",
                &[1u8; 4096],
                180_000,
                Some(-1200),
            )
            .unwrap();
        state
            .tube
            .cache
            .put_music_kv(
                "search:test",
                "search",
                r#"{"tracks":[]}"#,
                Duration::from_secs(300),
            )
            .unwrap();
        state
            .tube
            .engine
            .gate()
            .record_failure("web_remix", "429 too many requests", true);

        let detail = build_music_health(&state).await.unwrap();
        assert!(detail.base.enabled);
        assert!(!detail.base.demo_mode);
        assert!(detail.base.song_cache_enabled);
        assert_eq!(detail.base.song_cache_max_mb, 256);
        assert_eq!(detail.base.song_cache_entries, 1);
        assert_eq!(detail.base.song_cache_used_bytes, 4096);
        assert_eq!(detail.kv_cache_entries, 1);
        assert!(detail.kv_cache_bytes >= 13);

        // Exactly the two Music clients, in canonical order.
        let names: Vec<&str> = detail.clients.iter().map(|c| c.client.as_str()).collect();
        assert_eq!(names, vec!["web_remix", "android_music"]);
        assert!(!detail.clients[0].healthy);
        assert!(detail.clients[1].healthy);

        // JSON payload must remain 100% backwards-compatible with MusicAdminHealthResponse.
        let json_val = serde_json::to_value(&detail).unwrap();
        let base: MusicAdminHealthResponse = serde_json::from_value(json_val).unwrap();
        assert_eq!(base.song_cache_entries, 1);
        assert_eq!(base.song_cache_used_bytes, 4096);
        assert_eq!(base.song_cache_max_mb, 256);
    }

    #[tokio::test]
    async fn health_works_when_music_disabled_and_canary_returns_503_disabled() {
        let (_dir, state, admin) = test_admin_state(true, false, false);

        let detail = build_music_health(&state).await.unwrap();
        assert!(!detail.base.enabled);
        assert!(!detail.base.song_cache_enabled);

        let err = execute_music_canary(&state, admin).await.unwrap_err();
        assert_eq!(err.status_code(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(err.code(), "music_disabled");
    }

    #[tokio::test]
    async fn demo_canary_succeeds_and_records_audit_entry() {
        let (_dir, state, admin) = test_admin_state(true, true, false);

        let res = execute_music_canary(&state, admin).await.unwrap();
        assert!(res.ok);
        assert_eq!(res.latency_ms, 0);
        assert!(res.detail.as_deref().unwrap_or("").contains("Demo mode"));

        let audit = state.db.list_audit_entries(10).unwrap();
        assert!(audit.iter().any(|e| e.action == "music_canary_run"));
    }

    #[tokio::test]
    async fn cache_purge_clears_song_cache_and_kv_cache_and_records_audit() {
        let (_dir, state, admin) = test_admin_state(false, true, true);

        state
            .music
            .song_cache
            .store_bytes_sync("PurgeSng001", "audio/mp4", &[2u8; 2048], 120_000, None)
            .unwrap();
        state
            .music
            .song_cache
            .store_bytes_sync("PurgeSng002", "audio/mp4", &[3u8; 1024], 90_000, None)
            .unwrap();
        state
            .tube
            .cache
            .put_music_kv(
                "home:v1",
                "home",
                r#"{"shelves":[]}"#,
                Duration::from_secs(600),
            )
            .unwrap();

        let purged = execute_music_cache_purge(&state, admin).await.unwrap();
        assert!(purged.ok);
        assert_eq!(purged.removed_entries, 3);
        assert_eq!(
            purged.freed_bytes,
            2048 + 1024 + r#"{"shelves":[]}"#.len() as u64
        );

        // Post-purge health reflects zero entries and zero bytes.
        let after = build_music_health(&state).await.unwrap();
        assert_eq!(after.base.song_cache_entries, 0);
        assert_eq!(after.base.song_cache_used_bytes, 0);
        assert_eq!(after.kv_cache_entries, 0);
        assert_eq!(after.kv_cache_bytes, 0);

        let audit = state.db.list_audit_entries(10).unwrap();
        assert!(audit.iter().any(|e| e.action == "music_cache_purged"));
    }
}
