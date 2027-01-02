//! Keeps the instance's YouTube account over restarts: encrypted, in `mchub.sqlite`.

use crate::crypto::Crypto;
use crate::db::Db;
use crate::error::{ApiError, ApiResult};
use axum::http::StatusCode;
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use mchub_youtube::{AccountManager, StoredAccount, YouTubeEngine};
use std::sync::{Arc, Mutex};

const SETTING: &str = "tube_youtube_account";

#[derive(Clone)]
pub struct YouTubeAccountStore {
    db: Db,
    crypto: Crypto,
    /// Held from reading the account until it is written, so that an older one never replaces
    /// a newer one.
    writing: Arc<Mutex<()>>,
}

impl YouTubeAccountStore {
    /// Gives `engine` the stored account and stores every change to it from then on.
    pub fn attach(engine: &YouTubeEngine, db: Db, crypto: Crypto) -> Self {
        let store = Self {
            db,
            crypto,
            writing: Arc::default(),
        };
        let Some(account) = engine.account() else {
            return store;
        };
        store.restore(account);
        let (writer, changed) = (store.clone(), Arc::downgrade(account));
        account.set_change_callback(Arc::new(move || {
            let (writer, changed) = (writer.clone(), changed.clone());
            let write = move || {
                let Some(account) = changed.upgrade() else {
                    return;
                };
                if let Err(err) = writer.save(&account) {
                    tracing::warn!(error = %err, "Failed to store the YouTube account");
                }
            };
            match tokio::runtime::Handle::try_current() {
                Ok(handle) => {
                    handle.spawn_blocking(write);
                }
                Err(_) => write(),
            }
        }));
        store
    }

    fn restore(&self, account: &AccountManager) {
        let text = match self.db.get_app_setting(SETTING) {
            Ok(Some(text)) => text,
            Ok(None) => return,
            Err(err) => {
                tracing::warn!(error = %err, "Failed to read the stored YouTube account");
                return;
            }
        };
        // The row stays: with the right key it can be read again.
        let Some((stored, has_old_key)) = self.open(&text) else {
            tracing::warn!(
                "The stored YouTube account cannot be decrypted; an admin has to sign in again"
            );
            return;
        };
        if let Err(err) = account.restore(&stored) {
            tracing::warn!(error = %err, "The stored YouTube account cannot be used");
            return;
        }
        if has_old_key {
            if let Err(err) = self.save(account) {
                tracing::warn!(error = %err, "Failed to encrypt the YouTube account again");
            }
        }
    }

    /// The account, and whether it is encrypted with a key that is no longer used.
    fn open(&self, text: &str) -> Option<(StoredAccount, bool)> {
        let sealed = STANDARD.decode(text).ok()?;
        let (json, has_old_key) = self.crypto.decrypt_str_checked(&sealed).ok()?;
        Some((serde_json::from_str(&json).ok()?, has_old_key))
    }

    fn save(&self, account: &AccountManager) -> ApiResult<()> {
        let _writing = self.writing.lock().unwrap_or_else(|e| e.into_inner());
        let Some(stored) = account.stored() else {
            self.db.delete_app_setting(SETTING)?;
            return Ok(());
        };
        let internal = |err: String| ApiError::Internal(err);
        let json = serde_json::to_string(&stored).map_err(|e| internal(e.to_string()))?;
        let sealed = self.crypto.encrypt_str(&json);
        let sealed = sealed.map_err(|e| internal(e.to_string()))?;
        self.db
            .set_app_setting(SETTING, &STANDARD.encode(sealed), None)
    }

    /// Stores the account as it is now, for an admin who has to know if that fails.
    pub async fn save_now(&self, engine: &YouTubeEngine) -> ApiResult<()> {
        let Some(account) = engine.account().cloned() else {
            return Ok(());
        };
        let store = self.clone();
        let saved = tokio::task::spawn_blocking(move || store.save(&account)).await;
        let saved = saved.unwrap_or_else(|e| Err(ApiError::Internal(e.to_string())));
        saved.map_err(|err| {
            tracing::error!(error = %err, "Failed to store the YouTube account");
            ApiError::with_code(
                StatusCode::SERVICE_UNAVAILABLE,
                "tube_account_not_saved",
                "McHub uses the change, but could not save it: it is undone when McHub restarts. Check the server log and try again.",
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mchub_models::TubeAccountState;
    use mchub_youtube::{JscMode, YouTubeEngineConfig};

    const COOKIES: &str = "SAPISID=sapi/secret; LOGIN_INFO=AFmmF2s:secret";

    fn engine() -> YouTubeEngine {
        YouTubeEngine::new(YouTubeEngineConfig {
            jsc_mode: JscMode::Off,
            ..Default::default()
        })
        .unwrap()
    }

    fn account() -> StoredAccount {
        StoredAccount {
            cookies: COOKIES.into(),
            added_at: chrono::Utc::now(),
            user_session_id: None,
        }
    }

    fn open_db(dir: &tempfile::TempDir) -> Db {
        Db::open(&dir.path().join("mchub.sqlite")).unwrap()
    }

    fn state_of(engine: &YouTubeEngine) -> TubeAccountState {
        engine.health().account.unwrap().state
    }

    #[test]
    fn the_account_is_encrypted_and_outlives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let (db, crypto) = (open_db(&dir), crate::tube::test_crypto());
        let (first, stored) = (engine(), account());
        let store = YouTubeAccountStore::attach(&first, db.clone(), crypto.clone());
        assert_eq!(state_of(&first), TubeAccountState::Missing);
        first.account().unwrap().restore(&stored).unwrap();
        store.save(first.account().unwrap()).unwrap();

        let row = db.get_app_setting(SETTING).unwrap().unwrap();
        let sealed = STANDARD.decode(&row).unwrap();
        for text in [row.as_bytes(), &sealed] {
            assert!(!String::from_utf8_lossy(text).contains("secret"));
        }

        let second = engine();
        YouTubeAccountStore::attach(&second, db.clone(), crypto.clone());
        assert_eq!(second.account().unwrap().stored(), Some(stored));
        assert_eq!(state_of(&second), TubeAccountState::Unchecked);

        // Nothing is left of it once it is removed.
        assert!(second.sign_out());
        assert_eq!(db.get_app_setting(SETTING).unwrap(), None);
        let third = engine();
        YouTubeAccountStore::attach(&third, db, crypto);
        assert_eq!(state_of(&third), TubeAccountState::Missing);
    }

    #[test]
    fn an_account_that_cannot_be_decrypted_is_kept_but_not_used() {
        let dir = tempfile::tempdir().unwrap();
        let db = open_db(&dir);
        let (first, stored) = (engine(), account());
        let crypto = crate::tube::test_crypto();
        let store = YouTubeAccountStore::attach(&first, db.clone(), crypto);
        first.account().unwrap().restore(&stored).unwrap();
        store.save(first.account().unwrap()).unwrap();
        let row = db.get_app_setting(SETTING).unwrap();

        let second = engine();
        YouTubeAccountStore::attach(&second, db.clone(), Crypto::from_key_bytes([9; 32]));
        assert_eq!(state_of(&second), TubeAccountState::Missing);
        assert_eq!(db.get_app_setting(SETTING).unwrap(), row);
    }
}
