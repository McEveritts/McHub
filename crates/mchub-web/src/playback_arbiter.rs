//! Shared playback exclusivity arbiter and Media Session lease coordinator across
//! McHub's three players: Jellyfin (`/watch/{id}`), YouTube (`<TubePlayerHost/>`),
//! and Music (`<MusicPlayerHost/>`).
//!
//! Guarantees:
//! 1. Starting or claiming playback on any player pauses the other two registered players.
//! 2. Only the holder of the current [`MediaSessionLease`] may write or clear
//!    `navigator.mediaSession`, preventing a closing or paused player's `Drop`/`clear`
//!    from wiping another active player's lock-screen controls.

use std::cell::RefCell;
use std::rc::Rc;

use leptos::prelude::*;
use wasm_bindgen::JsCast;

/// Identifies which of McHub's three media players owns playback / Media Session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PlayerSource {
    Jellyfin,
    Tube,
    Music,
}

/// Whether a media element outside the Music player is playing.
fn is_other_media_playing() -> bool {
    let Some(list) = web_sys::window().and_then(|w| w.document()).and_then(|d| {
        d.query_selector_all("video, audio:not(.mu-audio-host)")
            .ok()
    }) else {
        return false;
    };
    (0..list.length())
        .filter_map(|i| list.item(i)?.dyn_into::<web_sys::HtmlMediaElement>().ok())
        .any(|media| !media.paused() && !media.ended())
}

type PauseCallback = Rc<RefCell<Box<dyn FnMut()>>>;

struct HookEntry {
    id: u64,
    source: PlayerSource,
    pause: PauseCallback,
}

#[derive(Default)]
struct ArbiterInner {
    next_hook_id: u64,
    generation: u64,
    active: Option<(PlayerSource, u64)>,
    hooks: Vec<HookEntry>,
}

/// Coordinates exclusive playback and Media Session ownership between Jellyfin,
/// YouTube, and Music.
#[derive(Clone)]
pub struct PlaybackArbiter {
    inner: Rc<RefCell<ArbiterInner>>,
}

impl std::fmt::Debug for PlaybackArbiter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let active = self.inner.borrow().active;
        f.debug_struct("PlaybackArbiter")
            .field("active", &active)
            .finish()
    }
}

impl Default for PlaybackArbiter {
    fn default() -> Self {
        Self::new()
    }
}

/// RAII handle returned by [`PlaybackArbiter::register`]. Dropping it unregisters
/// the player's pause callback.
pub struct PauseHookGuard {
    inner: Rc<RefCell<ArbiterInner>>,
    id: u64,
}

impl Drop for PauseHookGuard {
    fn drop(&mut self) {
        self.inner.borrow_mut().hooks.retain(|h| h.id != self.id);
    }
}

/// Proof of current `navigator.mediaSession` ownership returned by [`PlaybackArbiter::claim`].
///
/// A lease becomes stale the moment another [`PlaybackArbiter::claim`] runs (even for the
/// same source). Stale leases never write or clear `navigator.mediaSession`.
#[derive(Clone)]
pub struct MediaSessionLease {
    inner: Rc<RefCell<ArbiterInner>>,
    source: PlayerSource,
    generation: u64,
}

impl std::fmt::Debug for MediaSessionLease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MediaSessionLease")
            .field("source", &self.source)
            .field("generation", &self.generation)
            .field("current", &self.is_current())
            .finish()
    }
}

impl MediaSessionLease {
    /// Which player this lease belongs to.
    pub fn source(&self) -> PlayerSource {
        self.source
    }

    /// True while this exact lease still owns `navigator.mediaSession`.
    pub fn is_current(&self) -> bool {
        self.inner.borrow().active == Some((self.source, self.generation))
    }

    /// Runs `f` only if this lease is still the current owner. Returns `true` if `f` ran.
    pub fn if_current(&self, f: impl FnOnce()) -> bool {
        if self.is_current() {
            f();
            true
        } else {
            false
        }
    }

    /// If this lease is still the current owner, releases ownership and calls `clear`
    /// to wipe `navigator.mediaSession`. If another player already claimed ownership,
    /// does nothing and returns `false`.
    pub fn release_and_clear(&self, clear: impl FnOnce()) -> bool {
        let should_clear = {
            let mut guard = self.inner.borrow_mut();
            if guard.active == Some((self.source, self.generation)) {
                guard.active = None;
                true
            } else {
                false
            }
        };
        if should_clear {
            clear();
        }
        should_clear
    }
}

impl PlaybackArbiter {
    /// Creates an isolated arbiter instance (used by unit tests and the app singleton).
    pub fn new() -> Self {
        Self {
            inner: Rc::new(RefCell::new(ArbiterInner::default())),
        }
    }

    /// Registers a pause hook for `source`. When either of the other two players calls
    /// [`Self::claim`], `pause` is invoked synchronously. Drop the returned [`PauseHookGuard`]
    /// when the player unmounts.
    pub fn register(&self, source: PlayerSource, pause: impl FnMut() + 'static) -> PauseHookGuard {
        let mut guard = self.inner.borrow_mut();
        guard.next_hook_id = guard.next_hook_id.wrapping_add(1).max(1);
        let id = guard.next_hook_id;
        guard.hooks.push(HookEntry {
            id,
            source,
            pause: Rc::new(RefCell::new(Box::new(pause))),
        });
        PauseHookGuard {
            inner: Rc::clone(&self.inner),
            id,
        }
    }

    /// Claims active playback and `navigator.mediaSession` ownership for `source`,
    /// pausing all registered hooks belonging to the other two players.
    pub fn claim(&self, source: PlayerSource) -> MediaSessionLease {
        let (generation, to_pause) = {
            let mut guard = self.inner.borrow_mut();
            guard.generation = guard.generation.wrapping_add(1).max(1);
            let gen = guard.generation;
            guard.active = Some((source, gen));
            let callbacks: Vec<PauseCallback> = guard
                .hooks
                .iter()
                .filter(|h| h.source != source)
                .map(|h| Rc::clone(&h.pause))
                .collect();
            (gen, callbacks)
        };

        // Invoke callbacks after dropping the `ArbiterInner` borrow so pause handlers
        // can safely query or release leases without re-entrancy panics.
        for cb in to_pause {
            if let Ok(mut f) = cb.try_borrow_mut() {
                f();
            }
        }

        MediaSessionLease {
            inner: Rc::clone(&self.inner),
            source,
            generation,
        }
    }

    /// True while another player than `source` has the sound. A video that is only open, but
    /// paused, still owns the lock screen and does not count.
    pub fn is_other_player_audible(&self, source: PlayerSource) -> bool {
        self.active_owner().is_some_and(|owner| owner != source) && is_other_media_playing()
    }

    /// Returns whichever player currently owns playback / Media Session, if any.
    pub fn active_owner(&self) -> Option<PlayerSource> {
        self.inner.borrow().active.map(|(src, _)| src)
    }

    /// True if `lease` is currently the active lease on this arbiter.
    pub fn is_current(&self, lease: &MediaSessionLease) -> bool {
        Rc::ptr_eq(&self.inner, &lease.inner) && lease.is_current()
    }

    /// True if `source` is currently the active playback owner.
    pub fn is_source_active(&self, source: PlayerSource) -> bool {
        self.active_owner() == Some(source)
    }
}

thread_local! {
    static GLOBAL_ARBITER: PlaybackArbiter = PlaybackArbiter::new();
}

/// Provides the shared [`PlaybackArbiter`] in Leptos context (backed by the single
/// thread-local instance so non-reactive engine callbacks and `Drop` impls always share it).
pub fn provide_playback_arbiter() -> PlaybackArbiter {
    let arbiter = GLOBAL_ARBITER.with(Clone::clone);
    provide_context(StoredValue::new_local(arbiter.clone()));
    arbiter
}

/// Returns the active [`PlaybackArbiter`] from Leptos context or the thread-local singleton.
pub fn playback_arbiter() -> PlaybackArbiter {
    use_context::<StoredValue<PlaybackArbiter, LocalStorage>>()
        .and_then(|slot| slot.try_get_value())
        .unwrap_or_else(|| GLOBAL_ARBITER.with(Clone::clone))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn claiming_any_player_pauses_the_other_two() {
        let arbiter = PlaybackArbiter::new();
        let jf_pauses = Rc::new(Cell::new(0u32));
        let tube_pauses = Rc::new(Cell::new(0u32));
        let music_pauses = Rc::new(Cell::new(0u32));

        let jf_c = Rc::clone(&jf_pauses);
        let _g_jf = arbiter.register(PlayerSource::Jellyfin, move || {
            jf_c.set(jf_c.get() + 1);
        });
        let tube_c = Rc::clone(&tube_pauses);
        let _g_tube = arbiter.register(PlayerSource::Tube, move || {
            tube_c.set(tube_c.get() + 1);
        });
        let music_c = Rc::clone(&music_pauses);
        let _g_music = arbiter.register(PlayerSource::Music, move || {
            music_c.set(music_c.get() + 1);
        });

        let lease_music = arbiter.claim(PlayerSource::Music);
        assert_eq!(arbiter.active_owner(), Some(PlayerSource::Music));
        assert!(lease_music.is_current());
        assert_eq!(jf_pauses.get(), 1);
        assert_eq!(tube_pauses.get(), 1);
        assert_eq!(music_pauses.get(), 0);

        let lease_tube = arbiter.claim(PlayerSource::Tube);
        assert_eq!(arbiter.active_owner(), Some(PlayerSource::Tube));
        assert!(!lease_music.is_current());
        assert!(lease_tube.is_current());
        assert_eq!(jf_pauses.get(), 2);
        assert_eq!(tube_pauses.get(), 1);
        assert_eq!(music_pauses.get(), 1);

        let lease_jf = arbiter.claim(PlayerSource::Jellyfin);
        assert_eq!(arbiter.active_owner(), Some(PlayerSource::Jellyfin));
        assert!(!lease_tube.is_current());
        assert!(lease_jf.is_current());
        assert_eq!(jf_pauses.get(), 2);
        assert_eq!(tube_pauses.get(), 2);
        assert_eq!(music_pauses.get(), 2);
    }

    #[test]
    fn stale_lease_cannot_set_or_clear_current_owners_controls() {
        let arbiter = PlaybackArbiter::new();
        let jf_lease = arbiter.claim(PlayerSource::Jellyfin);
        let music_lease = arbiter.claim(PlayerSource::Music);

        assert!(!jf_lease.is_current());
        assert!(music_lease.is_current());

        let wrote = Cell::new(false);
        assert!(!jf_lease.if_current(|| wrote.set(true)));
        assert!(!wrote.get());

        let cleared = Cell::new(false);
        assert!(!jf_lease.release_and_clear(|| cleared.set(true)));
        assert!(!cleared.get());
        assert_eq!(arbiter.active_owner(), Some(PlayerSource::Music));

        // Current owner can update and then clear its own controls.
        assert!(music_lease.if_current(|| wrote.set(true)));
        assert!(wrote.get());
        assert!(music_lease.release_and_clear(|| cleared.set(true)));
        assert!(cleared.get());
        assert_eq!(arbiter.active_owner(), None);
        assert!(!music_lease.is_current());
    }

    #[test]
    fn dropping_pause_hook_guard_unregisters_callback() {
        let arbiter = PlaybackArbiter::new();
        let calls = Rc::new(Cell::new(0u32));
        let c = Rc::clone(&calls);
        let guard = arbiter.register(PlayerSource::Tube, move || c.set(c.get() + 1));

        let _l1 = arbiter.claim(PlayerSource::Music);
        assert_eq!(calls.get(), 1);

        drop(guard);
        let _l2 = arbiter.claim(PlayerSource::Jellyfin);
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn reentrant_pause_callback_does_not_panic() {
        let arbiter = PlaybackArbiter::new();
        let first_lease = Rc::new(RefCell::new(Some(arbiter.claim(PlayerSource::Tube))));
        let lease_ref = Rc::clone(&first_lease);
        let cleared = Rc::new(Cell::new(false));
        let cleared_ref = Rc::clone(&cleared);
        let arbiter_ref = arbiter.clone();

        let _guard = arbiter.register(PlayerSource::Tube, move || {
            assert_eq!(arbiter_ref.active_owner(), Some(PlayerSource::Music));
            if let Some(lease) = lease_ref.borrow_mut().take() {
                let did_clear = lease.release_and_clear(|| cleared_ref.set(true));
                assert!(!did_clear);
            }
        });

        let music_lease = arbiter.claim(PlayerSource::Music);
        assert!(music_lease.is_current());
        assert!(!cleared.get());
    }
}
