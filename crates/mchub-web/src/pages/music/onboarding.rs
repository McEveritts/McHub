//! Taste-onboarding artist picker dialog, YouTube official-artist pre-fill,
//! data loading, and one-time submission controller.

use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use mchub_models::{
    MusicOnboardingArtist, MusicOnboardingArtistsResponse, MusicOnboardingSubmitRequest,
};
use std::collections::{HashMap, HashSet};
use wasm_bindgen_futures::spawn_local;

use crate::api::{api_post, encode_uri_component, get_json_cancellable, RequestCanceler};
use crate::components::Callout;
use crate::icons::{Icon, IconName};
use crate::music::components::{MusicArtwork, MusicArtworkShape};
use crate::music::music_ctx;
use crate::pages::music::for_you::{classify_api_error, PersonalError, PersonalErrorBanner};

/// Maximum artists accepted by `POST /api/hub/music/onboarding` (matches server contract).
pub const ONBOARDING_MAX_PICKS: usize = 50;
/// Artists needed before "Continue" works; "Skip for now" always does.
pub const ONBOARDING_RECOMMENDED_MIN: usize = 3;
/// Pause after typing before querying YouTube Music artist search via `/onboarding/artists?q=`.
pub const ONBOARDING_SEARCH_DEBOUNCE_MS: u32 = 250;
/// Minimum character count before hitting remote artist search (1-char input filters locally).
pub const ONBOARDING_SEARCH_MIN_CHARS: usize = 2;

/// True when the typed query is long enough to trigger a remote YouTube Music artist search.
pub fn should_trigger_remote_search(query: &str) -> bool {
    query.trim().chars().count() >= ONBOARDING_SEARCH_MIN_CHARS
}

/// Builds the `/api/hub/music/onboarding/artists` URL with optional search query.
pub fn build_onboarding_artists_url(query: Option<&str>) -> String {
    match query.map(str::trim).filter(|q| !q.is_empty()) {
        Some(q) => format!(
            "/api/hub/music/onboarding/artists?q={}",
            encode_uri_component(q)
        ),
        None => "/api/hub/music/onboarding/artists".to_string(),
    }
}

/// Resolves ordered display labels `(id, name)` for selected artists across initial candidates
/// and remembered search picks so selections stay visible after clearing or changing the search box.
pub fn selected_artist_chips(
    selected_ids: &[String],
    remembered: &HashMap<String, MusicOnboardingArtist>,
    base_candidates: &[MusicOnboardingArtist],
) -> Vec<(String, String)> {
    selected_ids
        .iter()
        .map(|id| {
            let name = remembered
                .get(id)
                .or_else(|| base_candidates.iter().find(|c| c.artist.id == *id))
                .map(|c| c.artist.name.clone())
                .unwrap_or_else(|| id.clone());
            (id.clone(), name)
        })
        .collect()
}

/// Result of toggling an artist chip during onboarding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToggleOutcome {
    Selected,
    Deselected,
    AtLimit,
}

/// Ordered, deduplicated set of selected onboarding artist IDs enforcing server caps.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OnboardingSelection {
    selected: Vec<String>,
}

impl OnboardingSelection {
    /// Pre-fills selection from candidates marked `preselected == true` (official artist
    /// YouTube subscriptions from `GET /api/hub/music/onboarding/artists`).
    pub fn from_candidates(candidates: &[MusicOnboardingArtist]) -> Self {
        let mut selected = Vec::new();
        let mut seen = HashSet::new();
        for c in candidates {
            if !c.preselected {
                continue;
            }
            let id = c.artist.id.trim();
            if id.is_empty() || !seen.insert(id.to_string()) {
                continue;
            }
            selected.push(id.to_string());
            if selected.len() >= ONBOARDING_MAX_PICKS {
                break;
            }
        }
        Self { selected }
    }

    pub fn contains(&self, artist_id: &str) -> bool {
        self.selected.iter().any(|id| id == artist_id)
    }

    pub fn len(&self) -> usize {
        self.selected.len()
    }

    pub fn is_empty(&self) -> bool {
        self.selected.is_empty()
    }

    pub fn ids(&self) -> &[String] {
        &self.selected
    }

    pub fn is_at_limit(&self) -> bool {
        self.selected.len() >= ONBOARDING_MAX_PICKS
    }

    pub fn toggle(&mut self, artist_id: &str) -> ToggleOutcome {
        let id = artist_id.trim();
        if id.is_empty() {
            return ToggleOutcome::Deselected;
        }
        if let Some(pos) = self.selected.iter().position(|existing| existing == id) {
            self.selected.remove(pos);
            return ToggleOutcome::Deselected;
        }
        if self.selected.len() >= ONBOARDING_MAX_PICKS {
            return ToggleOutcome::AtLimit;
        }
        self.selected.push(id.to_string());
        ToggleOutcome::Selected
    }

    /// Selects every YouTube-subscribed official artist candidate up to the pick limit.
    pub fn select_all_tube_subscriptions(&mut self, candidates: &[MusicOnboardingArtist]) {
        let mut seen: HashSet<String> = self.selected.iter().cloned().collect();
        for c in candidates {
            if !c.from_tube_subscription {
                continue;
            }
            if self.selected.len() >= ONBOARDING_MAX_PICKS {
                break;
            }
            let id = c.artist.id.trim();
            if !id.is_empty() && seen.insert(id.to_string()) {
                self.selected.push(id.to_string());
            }
        }
    }

    pub fn clear(&mut self) {
        self.selected.clear();
    }

    /// Whether enough artists are picked to go on (skipping is always possible).
    pub fn is_enough(&self) -> bool {
        self.selected.len() >= ONBOARDING_RECOMMENDED_MIN
    }

    /// How far along the picking is.
    pub fn guidance_hint(&self) -> String {
        match self.selected.len() {
            0 => format!("Pick at least {ONBOARDING_RECOMMENDED_MIN}"),
            n if n >= ONBOARDING_MAX_PICKS => {
                format!("{ONBOARDING_MAX_PICKS} picked, that is the most you can choose")
            }
            n if n < ONBOARDING_RECOMMENDED_MIN => {
                format!("{n} of {ONBOARDING_RECOMMENDED_MIN} picked")
            }
            n => format!("{n} picked"),
        }
    }

    pub fn build_submit_request(&self) -> MusicOnboardingSubmitRequest {
        MusicOnboardingSubmitRequest {
            artist_ids: self.selected.clone(),
            skipped: false,
        }
    }

    pub fn build_skip_request() -> MusicOnboardingSubmitRequest {
        MusicOnboardingSubmitRequest {
            artist_ids: Vec::new(),
            skipped: true,
        }
    }
}

/// Splits onboarding candidates into `(from_tube_subscriptions, catalog_suggestions)`.
pub fn partition_candidates(
    candidates: &[MusicOnboardingArtist],
) -> (Vec<MusicOnboardingArtist>, Vec<MusicOnboardingArtist>) {
    let mut from_tube = Vec::new();
    let mut suggested = Vec::new();
    for c in candidates {
        if c.from_tube_subscription {
            from_tube.push(c.clone());
        } else {
            suggested.push(c.clone());
        }
    }
    (from_tube, suggested)
}

/// Filters candidates case-insensitively by artist name or subtitle.
pub fn filter_candidates(
    candidates: &[MusicOnboardingArtist],
    query: &str,
) -> Vec<MusicOnboardingArtist> {
    let needle = query.trim().to_ascii_lowercase();
    if needle.is_empty() {
        return candidates.to_vec();
    }
    candidates
        .iter()
        .filter(|c| {
            c.artist.name.to_ascii_lowercase().contains(&needle)
                || c.artist
                    .subtitle
                    .as_deref()
                    .is_some_and(|s| s.to_ascii_lowercase().contains(&needle))
        })
        .cloned()
        .collect()
}

/// Once onboarding is done (from server response, synced prefs, or local completion),
/// it must never be shown again.
pub fn should_display_onboarding(
    server_already_done: bool,
    prefs_onboarding_done: bool,
    locally_done: bool,
) -> bool {
    !(server_already_done || prefs_onboarding_done || locally_done)
}

/// Lifecycle state for the onboarding flow.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum OnboardingState {
    #[default]
    Loading,
    Ready(MusicOnboardingArtistsResponse),
    AlreadyDone,
    Error(PersonalError),
}

/// Evaluates `GET /api/hub/music/onboarding/artists` response into [`OnboardingState`].
pub fn evaluate_onboarding_state(resp: MusicOnboardingArtistsResponse) -> OnboardingState {
    if resp.already_done {
        OnboardingState::AlreadyDone
    } else {
        OnboardingState::Ready(resp)
    }
}

/// Reactive data loader, debounced artist search, selection state, and submit controller for artist onboarding.
#[derive(Clone, Copy)]
pub struct OnboardingController {
    pub state: RwSignal<OnboardingState>,
    pub selection: RwSignal<OnboardingSelection>,
    pub picked_meta: RwSignal<HashMap<String, MusicOnboardingArtist>>,
    pub search: RwSignal<String>,
    pub search_results: RwSignal<Option<Vec<MusicOnboardingArtist>>>,
    pub searching: RwSignal<bool>,
    pub search_error: RwSignal<Option<PersonalError>>,
    pub submitting: RwSignal<bool>,
    pub limit_notice: RwSignal<bool>,
    search_seq: RwSignal<u32>,
    canceler: StoredValue<RequestCanceler, LocalStorage>,
    search_canceler: StoredValue<RequestCanceler, LocalStorage>,
}

impl OnboardingController {
    pub fn new() -> Self {
        Self {
            state: RwSignal::new(OnboardingState::Loading),
            selection: RwSignal::new(OnboardingSelection::default()),
            picked_meta: RwSignal::new(HashMap::new()),
            search: RwSignal::new(String::new()),
            search_results: RwSignal::new(None),
            searching: RwSignal::new(false),
            search_error: RwSignal::new(None),
            submitting: RwSignal::new(false),
            limit_notice: RwSignal::new(false),
            search_seq: RwSignal::new(0),
            canceler: StoredValue::new_local(RequestCanceler::new()),
            search_canceler: StoredValue::new_local(RequestCanceler::new()),
        }
    }

    pub fn load(&self) {
        self.state.set(OnboardingState::Loading);
        let Some(canceler) = self.canceler.try_get_value() else {
            return;
        };
        let this = *self;
        spawn_local(async move {
            let outcome = get_json_cancellable::<MusicOnboardingArtistsResponse>(
                &build_onboarding_artists_url(None),
                &canceler,
            )
            .await;
            let Some(res) = outcome else {
                return;
            };
            match res {
                Ok(resp) => {
                    if !resp.already_done {
                        let initial = OnboardingSelection::from_candidates(&resp.candidates);
                        let meta: HashMap<String, MusicOnboardingArtist> = resp
                            .candidates
                            .iter()
                            .filter(|c| initial.contains(&c.artist.id))
                            .map(|c| (c.artist.id.clone(), c.clone()))
                            .collect();
                        let _ = this.picked_meta.try_set(meta);
                        let _ = this.selection.try_set(initial);
                    }
                    let _ = this.state.try_set(evaluate_onboarding_state(resp));
                }
                Err(err) => {
                    let _ = this
                        .state
                        .try_set(OnboardingState::Error(classify_api_error(&err)));
                }
            }
        });
    }

    /// Handles typing into the artist picker search box with a short debounce pause and
    /// request cancellation so older YouTube Music searches never overwrite newer results.
    pub fn on_search_input(&self, raw: String) {
        self.search.set(raw.clone());
        let trimmed = raw.trim().to_string();
        let next_seq = self.search_seq.get_untracked().wrapping_add(1);
        self.search_seq.set(next_seq);

        if !should_trigger_remote_search(&trimmed) {
            if let Some(sc) = self.search_canceler.try_get_value() {
                sc.abort();
            }
            self.searching.set(false);
            self.search_error.set(None);
            self.search_results.set(None);
            return;
        }

        let Some(sc) = self.search_canceler.try_get_value() else {
            return;
        };
        sc.abort();
        self.searching.set(true);
        self.search_error.set(None);
        let this = *self;
        spawn_local(async move {
            TimeoutFuture::new(ONBOARDING_SEARCH_DEBOUNCE_MS).await;
            if this.search_seq.try_get_untracked() != Some(next_seq) {
                return;
            }
            let url = build_onboarding_artists_url(Some(&trimmed));
            let outcome = get_json_cancellable::<MusicOnboardingArtistsResponse>(&url, &sc).await;
            if this.search_seq.try_get_untracked() != Some(next_seq) {
                return;
            }
            let Some(res) = outcome else {
                let _ = this.searching.try_set(false);
                return;
            };
            let _ = this.searching.try_set(false);
            match res {
                Ok(resp) => {
                    let _ = this.search_error.try_set(None);
                    let _ = this.search_results.try_set(Some(resp.candidates));
                }
                Err(err) => {
                    let _ = this.search_error.try_set(Some(classify_api_error(&err)));
                }
            }
        });
    }

    pub fn toggle_candidate(&self, candidate: &MusicOnboardingArtist) {
        let artist_id = candidate.artist.id.as_str();
        let mut outcome = ToggleOutcome::Deselected;
        self.selection.update(|sel| {
            outcome = sel.toggle(artist_id);
        });
        match outcome {
            ToggleOutcome::Selected => {
                self.picked_meta.update(|m| {
                    m.insert(candidate.artist.id.clone(), candidate.clone());
                });
                self.limit_notice.set(false);
            }
            ToggleOutcome::Deselected => {
                self.picked_meta.update(|m| {
                    m.remove(artist_id);
                });
                self.limit_notice.set(false);
            }
            ToggleOutcome::AtLimit => {
                self.limit_notice.set(true);
            }
        }
    }

    pub fn toggle_artist(&self, artist_id: &str) {
        let mut outcome = ToggleOutcome::Deselected;
        self.selection.update(|sel| {
            outcome = sel.toggle(artist_id);
        });
        if outcome == ToggleOutcome::Deselected {
            self.picked_meta.update(|m| {
                m.remove(artist_id);
            });
        }
        self.limit_notice.set(outcome == ToggleOutcome::AtLimit);
    }

    pub fn submit(&self, skipped: bool, on_done: Option<Callback<()>>) {
        if self.submitting.get_untracked() {
            return;
        }
        let req = if skipped {
            OnboardingSelection::build_skip_request()
        } else {
            self.selection
                .with_untracked(OnboardingSelection::build_submit_request)
        };
        self.submitting.set(true);
        let this = *self;
        let music = music_ctx();
        let app = crate::app();
        spawn_local(async move {
            let res =
                api_post::<_, MusicOnboardingArtistsResponse>("/api/hub/music/onboarding", &req)
                    .await;
            let _ = this.submitting.try_set(false);
            match res {
                Ok(_) => {
                    let _ = this.state.try_set(OnboardingState::AlreadyDone);
                    // Tell the page first: either step below removes this dialog, and its
                    // callback goes with it.
                    if let Some(cb) = on_done {
                        let _ = cb.try_run(());
                    }
                    if let Some(m) = music {
                        m.update_prefs(|prefs| {
                            prefs.onboarding_done = true;
                        });
                    }
                }
                Err(err) => {
                    app.show_toast("bad", &classify_api_error(&err).message);
                }
            }
        });
    }

    pub fn abort(&self) {
        if let Some(c) = self.canceler.try_get_value() {
            c.abort();
        }
        if let Some(sc) = self.search_canceler.try_get_value() {
            sc.abort();
        }
    }
}

impl Default for OnboardingController {
    fn default() -> Self {
        Self::new()
    }
}

#[component]
fn ArtistPickTile(
    candidate: MusicOnboardingArtist,
    controller: OnboardingController,
) -> impl IntoView {
    let artist_id = candidate.artist.id.clone();
    let id_for_selected = artist_id.clone();
    let cand_for_toggle = candidate.clone();
    let is_selected =
        Memo::new(move |_| controller.selection.with(|s| s.contains(&id_for_selected)));
    let from_tube = candidate.from_tube_subscription;

    view! {
        <button
            type="button"
            class=move || {
                if is_selected.get() {
                    "mu-p-artist-pick mu-p-artist-pick--selected"
                } else {
                    "mu-p-artist-pick"
                }
            }
            aria-pressed=move || is_selected.get().to_string()
            on:click=move |_| controller.toggle_candidate(&cand_for_toggle)
        >
            <span class="mu-p-artist-pick-media">
                <MusicArtwork
                    art=candidate.artist.art.clone()
                    alt=candidate.artist.name.clone()
                    size=88
                    shape=MusicArtworkShape::Circle
                    class="mu-p-artist-pick-art"
                />
                <span class="mu-p-pick-badge" aria-hidden="true">
                    <Icon name=IconName::Check class="af-icon--sm" />
                </span>
            </span>
            <span class="mu-p-artist-pick-name">{candidate.artist.name}</span>
            {from_tube.then(|| view! {
                <span class="mu-p-artist-pick-tag">"YouTube"</span>
            })}
        </button>
    }
}

/// Taste-onboarding picker card/dialog component.
#[component]
pub fn MusicOnboardingDialog(#[prop(optional)] on_done: Option<Callback<()>>) -> impl IntoView {
    let controller = OnboardingController::new();
    let music = music_ctx();

    Effect::new(move |_| {
        let already = music
            .map(|m| m.prefs.with_untracked(|p| p.prefs.onboarding_done))
            .unwrap_or(false);
        if already {
            controller.state.set(OnboardingState::AlreadyDone);
        } else {
            controller.load();
        }
    });

    on_cleanup(move || controller.abort());

    view! {
        {move || match controller.state.get() {
            OnboardingState::AlreadyDone => view! { <span /> }.into_any(),
            OnboardingState::Loading => view! {
                <section class="mu-p-onboard" aria-busy="true" aria-label="Pick your favorite artists">
                    <h2 class="mu-p-onboard-title">"Pick artists you like"</h2>
                    <div class="mu-p-artist-grid" aria-hidden="true">
                        {(0..12)
                            .map(|_| view! { <span class="af-v2-skeleton mu-bone mu-p-artist-bone"></span> })
                            .collect_view()}
                    </div>
                    <div class="mu-p-onboard-foot">
                        <button
                            type="button"
                            class="af-v2-btn"
                            disabled=move || controller.submitting.get()
                            on:click=move |_| controller.submit(true, on_done)
                        >
                            "Skip for now"
                        </button>
                    </div>
                </section>
            }.into_any(),
            OnboardingState::Error(err) => view! {
                <section class="mu-p-onboard" aria-label="Personalize your music">
                    <PersonalErrorBanner
                        err=err
                        what="the artists"
                        on_retry=Callback::new(move |()| controller.load())
                    />
                    <div class="mu-p-onboard-foot">
                        <button
                            type="button"
                            class="af-v2-btn"
                            disabled=move || controller.submitting.get()
                            on:click=move |_| controller.submit(true, on_done)
                        >
                            "Skip for now"
                        </button>
                    </div>
                </section>
            }.into_any(),
            OnboardingState::Ready(resp) => {
                let candidates_sv = StoredValue::new(resp.candidates);
                let has_tube = candidates_sv
                    .with_value(|list| list.iter().any(|c| c.from_tube_subscription));

                view! {
                    <section class="mu-p-onboard" aria-label="Pick your favorite artists">
                        <header class="mu-p-onboard-head">
                            <h2 class="mu-p-onboard-title">"Pick artists you like"</h2>
                            <p class="mu-p-onboard-hint">
                                "Your first mixes start from them."
                            </p>
                        </header>

                        <div class="mu-p-onboard-tools">
                            <div class="mu-br-search-field">
                                <span class="mu-br-search-icon" aria-hidden="true">
                                    <Icon name=IconName::Search class="af-icon--sm" />
                                </span>
                                <input
                                    type="search"
                                    class="mu-search-input mu-br-search-input"
                                    placeholder="Search any artist"
                                    aria-label="Search artists"
                                    prop:value=move || controller.search.get()
                                    on:input=move |ev| {
                                        controller.on_search_input(event_target_value(&ev));
                                    }
                                />
                            </div>
                            <div class="mu-p-onboard-quick">
                                {has_tube.then(|| view! {
                                    <button
                                        type="button"
                                        class="af-v2-btn"
                                        on:click=move |_| {
                                            candidates_sv.with_value(|list| {
                                                controller.selection.update(|sel| {
                                                    sel.select_all_tube_subscriptions(list);
                                                });
                                                controller.picked_meta.update(|m| {
                                                    for c in list {
                                                        if c.from_tube_subscription {
                                                            m.insert(c.artist.id.clone(), c.clone());
                                                        }
                                                    }
                                                });
                                            });
                                        }
                                    >
                                        "Select YouTube artists"
                                    </button>
                                })}
                                <Show when=move || !controller.selection.with(OnboardingSelection::is_empty)>
                                    <button
                                        type="button"
                                        class="af-v2-btn"
                                        data-variant="ghost"
                                        on:click=move |_| {
                                            controller.selection.update(OnboardingSelection::clear);
                                            controller.picked_meta.update(HashMap::clear);
                                            controller.limit_notice.set(false);
                                        }
                                    >
                                        "Clear picks"
                                    </button>
                                </Show>
                            </div>
                        </div>

                        // Picks found by searching are not in the grid below, so they stay listed here.
                        {move || {
                            let chips = controller.selection.with(|sel| {
                                controller.picked_meta.with(|meta| {
                                    candidates_sv.with_value(|base| {
                                        let mut chips = selected_artist_chips(sel.ids(), meta, base);
                                        chips.retain(|(id, _)| !base.iter().any(|c| c.artist.id == *id));
                                        chips
                                    })
                                })
                            });
                            if chips.is_empty() {
                                return ().into_any();
                            }
                            view! {
                                <div class="mu-p-selected-chips" aria-label="Selected artists">
                                    {chips
                                        .into_iter()
                                        .map(|(id, name)| {
                                            let rem_id = id.clone();
                                            let rem_label = format!("Remove {name}");
                                            view! {
                                                <button
                                                    type="button"
                                                    class="af-v2-btn af-v2-btn--sm mu-p-selected-chip"
                                                    data-tone="accent"
                                                    aria-label=rem_label
                                                    on:click=move |_| controller.toggle_artist(&rem_id)
                                                >
                                                    <span>{name}</span>
                                                    <Icon name=IconName::X class="af-icon--xs" />
                                                </button>
                                            }
                                        })
                                        .collect_view()}
                                </div>
                            }
                            .into_any()
                        }}

                        <div class="mu-p-onboard-body">
                            <Show when=move || controller.limit_notice.get()>
                                <Callout
                                    tone="warn"
                                    title="Selection limit reached"
                                    body=format!("You can pick up to {ONBOARDING_MAX_PICKS} artists during setup.")
                                />
                            </Show>

                            {move || controller.search_error.get().map(|err| view! {
                                <PersonalErrorBanner err=err what="more artists" />
                            })}

                            {move || {
                                let query = controller.search.get();
                                let trimmed = query.trim().to_string();
                                let is_searching = controller.searching.get();
                                let remote = controller.search_results.get();
                                let active_list = if should_trigger_remote_search(&trimmed) {
                                    if let Some(list) = remote {
                                        list
                                    } else {
                                        candidates_sv
                                            .with_value(|list| filter_candidates(list, &trimmed))
                                    }
                                } else {
                                    candidates_sv.with_value(|list| filter_candidates(list, &trimmed))
                                };

                                if is_searching && active_list.is_empty() {
                                    return view! {
                                        <p class="mu-br-quiet" aria-live="polite">"Searching…"</p>
                                    }.into_any();
                                }
                                if active_list.is_empty() {
                                    let msg = if trimmed.is_empty() {
                                        "Search for an artist above.".to_string()
                                    } else {
                                        format!("No artists found for \"{trimmed}\".")
                                    };
                                    return view! {
                                        <p class="mu-br-quiet">{msg}</p>
                                    }.into_any();
                                }
                                let (tube_list, suggested_list) = partition_candidates(&active_list);
                                let has_tube_in_view = !tube_list.is_empty();
                                let is_search_mode = should_trigger_remote_search(&trimmed);
                                let suggested_heading = if is_search_mode {
                                    "Search results"
                                } else {
                                    "More artists"
                                };
                                view! {
                                    <div class="mu-p-onboard-groups">
                                        {is_searching.then(|| view! {
                                            <p class="mu-br-quiet" aria-live="polite">"Searching…"</p>
                                        })}
                                        {has_tube_in_view.then(|| view! {
                                            <div class="mu-p-onboard-group">
                                                <div class="mu-p-onboard-group-head">
                                                    <h3 class="mu-p-group-title">"From your YouTube subscriptions"</h3>
                                                </div>
                                                <div class="mu-p-artist-grid">
                                                    {tube_list
                                                        .into_iter()
                                                        .map(|c| view! {
                                                            <ArtistPickTile candidate=c controller=controller />
                                                        })
                                                        .collect_view()}
                                                </div>
                                            </div>
                                        })}
                                        {(!suggested_list.is_empty()).then(|| view! {
                                            <div class="mu-p-onboard-group">
                                                {(has_tube_in_view || is_search_mode).then(|| view! {
                                                    <div class="mu-p-onboard-group-head">
                                                        <h3 class="mu-p-group-title">{suggested_heading}</h3>
                                                    </div>
                                                })}
                                                <div class="mu-p-artist-grid">
                                                    {suggested_list
                                                        .into_iter()
                                                        .map(|c| view! {
                                                            <ArtistPickTile candidate=c controller=controller />
                                                        })
                                                        .collect_view()}
                                                </div>
                                            </div>
                                        })}
                                    </div>
                                }.into_any()
                            }}
                        </div>

                        <footer class="mu-p-onboard-foot">
                            <p class="mu-p-onboard-count" aria-live="polite">
                                {move || controller.selection.with(OnboardingSelection::guidance_hint)}
                            </p>
                            <button
                                type="button"
                                class="af-v2-btn"
                                disabled=move || controller.submitting.get()
                                on:click=move |_| controller.submit(true, on_done)
                            >
                                "Skip for now"
                            </button>
                            <button
                                type="button"
                                class="af-v2-btn-primary"
                                disabled=move || {
                                    controller.submitting.get()
                                        || !controller.selection.with(OnboardingSelection::is_enough)
                                }
                                on:click=move |_| controller.submit(false, on_done)
                            >
                                {move || if controller.submitting.get() { "Saving…" } else { "Continue" }}
                            </button>
                        </footer>
                    </section>
                }.into_any()
            }
        }}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mchub_models::MusicArtistSummary;

    fn candidate(
        id: &str,
        name: &str,
        from_tube: bool,
        preselected: bool,
    ) -> MusicOnboardingArtist {
        MusicOnboardingArtist {
            artist: MusicArtistSummary {
                id: id.to_string(),
                name: name.to_string(),
                subtitle: from_tube.then(|| "From your YouTube subscriptions".to_string()),
                ..Default::default()
            },
            from_tube_subscription: from_tube,
            preselected,
        }
    }

    #[test]
    fn selection_prefills_from_official_tube_artists_dedupes_and_enforces_limit() {
        let candidates = vec![
            candidate("UC_1", "Synth Garden", true, true),
            candidate("UC_1", "Synth Garden Duplicate", true, true),
            candidate("art_a", "The Midnight Signal", false, false),
            candidate("art_b", "Élan Noir", false, false),
        ];

        let mut sel = OnboardingSelection::from_candidates(&candidates);
        assert_eq!(sel.ids(), &["UC_1"]);
        assert!(sel.contains("UC_1"));
        assert!(!sel.contains("art_a"));
        assert!(!sel.is_enough());
        assert_eq!(sel.guidance_hint(), "1 of 3 picked");

        assert_eq!(sel.toggle("art_a"), ToggleOutcome::Selected);
        assert_eq!(sel.toggle("art_b"), ToggleOutcome::Selected);
        assert_eq!(sel.len(), 3);
        assert!(sel.is_enough());
        assert_eq!(sel.guidance_hint(), "3 picked");

        assert_eq!(sel.toggle("UC_1"), ToggleOutcome::Deselected);
        assert!(!sel.contains("UC_1"));
        assert_eq!(sel.ids(), &["art_a", "art_b"]);

        // Re-selecting Tube subscriptions restores UC_1 without duplicating existing picks.
        sel.select_all_tube_subscriptions(&candidates);
        assert_eq!(sel.ids(), &["art_a", "art_b", "UC_1"]);

        // Filling up to ONBOARDING_MAX_PICKS rejects the 51st pick cleanly.
        for i in 0..ONBOARDING_MAX_PICKS {
            let _ = sel.toggle(&format!("art_extra_{i}"));
        }
        assert!(sel.is_at_limit());
        assert_eq!(sel.len(), ONBOARDING_MAX_PICKS);
        assert_eq!(sel.toggle("art_overflow"), ToggleOutcome::AtLimit);
        assert!(!sel.contains("art_overflow"));

        // Clear resets cleanly and produces valid empty / skip requests.
        sel.clear();
        assert!(sel.is_empty());
        assert_eq!(sel.guidance_hint(), "Pick at least 3");
        let skip = OnboardingSelection::build_skip_request();
        assert!(skip.skipped);
        assert!(skip.artist_ids.is_empty());
    }

    #[test]
    fn partition_filter_and_never_shown_again_rules_work() {
        let candidates = vec![
            candidate("UC_1", "Synth Garden", true, true),
            candidate("art_a", "The Midnight Signal", false, false),
            candidate("art_b", "A Quiet Harbor", false, false),
        ];
        let (tube, suggested) = partition_candidates(&candidates);
        assert_eq!(tube.len(), 1);
        assert_eq!(tube[0].artist.id, "UC_1");
        assert_eq!(suggested.len(), 2);

        let filtered = filter_candidates(&candidates, "harbor");
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].artist.id, "art_b");

        let sub_filtered = filter_candidates(&candidates, "youtube");
        assert_eq!(sub_filtered.len(), 1);
        assert_eq!(sub_filtered[0].artist.id, "UC_1");

        // Never shown again once done via server, synced prefs, or local dismissal.
        assert!(should_display_onboarding(false, false, false));
        assert!(!should_display_onboarding(true, false, false));
        assert!(!should_display_onboarding(false, true, false));
        assert!(!should_display_onboarding(false, false, true));

        let done_resp = MusicOnboardingArtistsResponse {
            already_done: true,
            candidates: candidates.clone(),
        };
        assert_eq!(
            evaluate_onboarding_state(done_resp),
            OnboardingState::AlreadyDone
        );

        let open_resp = MusicOnboardingArtistsResponse {
            already_done: false,
            candidates,
        };
        assert!(matches!(
            evaluate_onboarding_state(open_resp),
            OnboardingState::Ready(_)
        ));
    }

    #[test]
    fn remote_search_url_threshold_and_selected_chips_retain_search_picks() {
        assert!(!should_trigger_remote_search(""));
        assert!(!should_trigger_remote_search(" "));
        assert!(!should_trigger_remote_search("a"));
        assert!(should_trigger_remote_search("da"));
        assert!(should_trigger_remote_search("  Radiohead  "));

        assert_eq!(
            build_onboarding_artists_url(None),
            "/api/hub/music/onboarding/artists"
        );
        assert_eq!(
            build_onboarding_artists_url(Some("   ")),
            "/api/hub/music/onboarding/artists"
        );
        assert_eq!(
            build_onboarding_artists_url(Some("Daft Punk")),
            "/api/hub/music/onboarding/artists?q=Daft%20Punk"
        );

        let base = vec![candidate("UC_base", "Base Artist", false, false)];
        let searched = candidate("UC_search_1", "Daft Punk", false, false);
        let mut remembered = HashMap::new();
        remembered.insert("UC_search_1".to_string(), searched);

        let chips = selected_artist_chips(
            &["UC_base".to_string(), "UC_search_1".to_string()],
            &remembered,
            &base,
        );
        assert_eq!(
            chips,
            vec![
                ("UC_base".to_string(), "Base Artist".to_string()),
                ("UC_search_1".to_string(), "Daft Punk".to_string()),
            ]
        );
    }
}
