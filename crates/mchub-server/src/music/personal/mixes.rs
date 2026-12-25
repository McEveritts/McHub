use super::*;

// =============================================================================================
// Mix Definitions & Personalized Mix Builder
// =============================================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum MixKind {
    Favorites,
    HeavyRotation,
    NewMusic,
    Discovery,
    Chill,
    Focus,
    Energy,
    LateNight,
}

pub(super) const ALL_MIX_KINDS: [MixKind; 8] = [
    MixKind::Favorites,
    MixKind::HeavyRotation,
    MixKind::NewMusic,
    MixKind::Discovery,
    MixKind::Chill,
    MixKind::Focus,
    MixKind::Energy,
    MixKind::LateNight,
];

impl MixKind {
    pub(super) fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().replace('-', "_").as_str() {
            "favorites" | "favourites" => Some(Self::Favorites),
            "heavy_rotation" | "heavy" => Some(Self::HeavyRotation),
            "new_music" | "new" => Some(Self::NewMusic),
            "discovery" | "discover" => Some(Self::Discovery),
            "chill" => Some(Self::Chill),
            "focus" => Some(Self::Focus),
            "energy" | "get_up" | "workout" => Some(Self::Energy),
            "late_night" | "night" => Some(Self::LateNight),
            _ => None,
        }
    }

    pub(super) fn slug(self) -> &'static str {
        match self {
            Self::Favorites => "favorites",
            Self::HeavyRotation => "heavy_rotation",
            Self::NewMusic => "new_music",
            Self::Discovery => "discovery",
            Self::Chill => "chill",
            Self::Focus => "focus",
            Self::Energy => "energy",
            Self::LateNight => "late_night",
        }
    }

    pub(super) fn title(self) -> &'static str {
        match self {
            Self::Favorites => "Favorites Mix",
            Self::HeavyRotation => "Heavy Rotation Mix",
            Self::NewMusic => "New Music Mix",
            Self::Discovery => "Discovery Mix",
            Self::Chill => "Chill Mix",
            Self::Focus => "Focus Mix",
            Self::Energy => "Energy Mix",
            Self::LateNight => "Late Night Mix",
        }
    }

    pub(super) fn subtitle(self) -> &'static str {
        match self {
            Self::Favorites => "Updated weekly",
            Self::HeavyRotation => "Updated daily",
            Self::NewMusic => "Fresh releases · Weekly",
            Self::Discovery => "New finds · Weekly",
            Self::Chill => "Mood Mix · Weekly",
            Self::Focus => "Mood Mix · Weekly",
            Self::Energy => "Mood Mix · Weekly",
            Self::LateNight => "Mood Mix · Weekly",
        }
    }

    pub(super) fn description(self) -> &'static str {
        match self {
            Self::Favorites => "The songs you love and keep coming back to, refreshed each week.",
            Self::HeavyRotation => "The tracks you have had on repeat over the last 30 days.",
            Self::NewMusic => "Recent releases and fresh cuts from artists you listen to.",
            Self::Discovery => "Unplayed tracks and adjacent artists tailored to your taste.",
            Self::Chill => "Laid-back ambient, acoustic, lo-fi, and mellow cuts for winding down.",
            Self::Focus => {
                "Steady instrumental, classical, electronic, and lo-fi tracks for deep focus."
            }
            Self::Energy => {
                "Upbeat hip-hop, rock, funk, and electronic tracks to keep momentum high."
            }
            Self::LateNight => "After-hours synthwave, noir electronic, jazz, and moody indie.",
        }
    }

    pub(super) fn tint(self) -> &'static str {
        match self {
            Self::Favorites => "#831843",
            Self::HeavyRotation => "#2e4078",
            Self::NewMusic => "#4c1d95",
            Self::Discovery => "#134e4a",
            Self::Chill => "#0c4a6e",
            Self::Focus => "#064e3b",
            Self::Energy => "#7c2d12",
            Self::LateNight => "#1e1b4b",
        }
    }

    pub(super) fn cadence_bucket(self, now: DateTime<Utc>) -> String {
        match self {
            Self::HeavyRotation => day_bucket(now),
            _ => week_bucket(now),
        }
    }

    pub(super) fn is_mood(self) -> bool {
        matches!(
            self,
            Self::Chill | Self::Focus | Self::Energy | Self::LateNight
        )
    }

    /// Priority-ordered YouTube Music mood category titles matched dynamically against
    /// `catalog::moods_page` (never hardcoded playlist IDs, never song title keywords).
    pub(super) fn mood_category_labels(self) -> &'static [&'static str] {
        match self {
            Self::Chill => &["chill", "relax", "unwind"],
            Self::Focus => &["focus", "study", "concentration"],
            Self::Energy => &["energize", "energy", "workout", "pump up"],
            Self::LateNight => &["late night", "sleep", "night", "evening"],
            _ => &[],
        }
    }
}

const MOOD_MIX_KINDS: [MixKind; 4] = [
    MixKind::Chill,
    MixKind::Focus,
    MixKind::Energy,
    MixKind::LateNight,
];

#[derive(Clone, Debug, Serialize, Deserialize)]
enum CachedMoodsDirEntry {
    Hit(Vec<MusicMood>),
    Negative,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) enum CachedMoodPoolEntry {
    Hit(Vec<MusicTrack>),
    Empty,
}

fn select_matching_mood(moods: &[MusicMood], kind: MixKind) -> Option<&MusicMood> {
    let labels = kind.mood_category_labels();
    if labels.is_empty() {
        return None;
    }
    // Pass 1: exact normalized title match in priority order (e.g. "Chill", "Focus", "Energize", "Sleep").
    for &wanted in labels {
        if let Some(found) = moods
            .iter()
            .find(|m| m.title.trim().eq_ignore_ascii_case(wanted))
        {
            return Some(found);
        }
    }
    // Pass 2: word-level match in priority order (handles regional titles like "Chill & Relax").
    for &wanted in labels {
        if let Some(found) = moods.iter().find(|m| {
            let norm = m.title.trim().to_ascii_lowercase();
            norm.split(|c: char| !c.is_alphanumeric())
                .any(|tok| tok == wanted)
                || (wanted.contains(' ') && norm.contains(wanted))
        }) {
            return Some(found);
        }
    }
    None
}

/// Cache-only read of all shared mood pools (`Fresh` or `Stale`) plus a plan of which moods
/// need background refresh. NEVER calls YouTube Music or waits on any network lane.
pub(super) fn read_cached_shared_mood_pools(
    cache: &TubeCache,
    now: DateTime<Utc>,
) -> (HashMap<MixKind, Vec<MusicTrack>>, MoodRefreshPlan) {
    let now_unix = now.timestamp();
    let mut pools: HashMap<MixKind, Vec<MusicTrack>> = HashMap::new();
    let mut plan = MoodRefreshPlan::default();

    let dir_status =
        read_stale_kv::<CachedMoodsDirEntry>(cache, "personal:moods_directory", now_unix);
    let dir_backoff = is_backoff_active(cache, "personal:backoff:moods_directory", now_unix);
    match dir_status {
        CacheStatus::Fresh(CachedMoodsDirEntry::Hit(_))
        | CacheStatus::Fresh(CachedMoodsDirEntry::Negative) => {}
        CacheStatus::Stale(_) | CacheStatus::Missing => {
            if !dir_backoff {
                plan.needs_dir = true;
            }
        }
    }

    for kind in MOOD_MIX_KINDS {
        let pool_key = format!("personal:mood_pool:{}", kind.slug());
        let backoff_key = format!("personal:backoff:mood_pool:{}", kind.slug());
        let backoff = is_backoff_active(cache, &backoff_key, now_unix);
        match read_stale_kv::<CachedMoodPoolEntry>(cache, &pool_key, now_unix) {
            CacheStatus::Fresh(CachedMoodPoolEntry::Hit(tracks)) => {
                if !tracks.is_empty() {
                    pools.insert(kind, tracks);
                }
            }
            CacheStatus::Fresh(CachedMoodPoolEntry::Empty) => {}
            CacheStatus::Stale(CachedMoodPoolEntry::Hit(tracks)) => {
                if !tracks.is_empty() {
                    pools.insert(kind, tracks);
                }
                if !backoff {
                    plan.kinds_to_refresh.push(kind);
                }
            }
            CacheStatus::Stale(CachedMoodPoolEntry::Empty) | CacheStatus::Missing => {
                if !backoff {
                    plan.kinds_to_refresh.push(kind);
                }
            }
        }
    }

    (pools, plan)
}

/// Cache-only read of one shared mood pool (`Fresh` or `Stale`), returning
/// `(tracks, is_warming_up, needs_background_refresh)`. NEVER calls YouTube Music.
fn read_cached_single_mood_pool(
    cache: &TubeCache,
    kind: MixKind,
    now: DateTime<Utc>,
) -> (Vec<MusicTrack>, bool, bool) {
    if !kind.is_mood() {
        return (Vec::new(), false, false);
    }
    let now_unix = now.timestamp();
    let pool_key = format!("personal:mood_pool:{}", kind.slug());
    let backoff_key = format!("personal:backoff:mood_pool:{}", kind.slug());
    let backoff = is_backoff_active(cache, &backoff_key, now_unix);
    match read_stale_kv::<CachedMoodPoolEntry>(cache, &pool_key, now_unix) {
        CacheStatus::Fresh(CachedMoodPoolEntry::Hit(tracks)) => (tracks, false, false),
        CacheStatus::Fresh(CachedMoodPoolEntry::Empty) => (Vec::new(), false, false),
        CacheStatus::Stale(CachedMoodPoolEntry::Hit(tracks)) => {
            let empty = tracks.is_empty();
            (tracks, empty, !backoff)
        }
        CacheStatus::Stale(CachedMoodPoolEntry::Empty) | CacheStatus::Missing => {
            (Vec::new(), true, !backoff)
        }
    }
}

/// Server-wide background task refreshing missing/stale moods directory and shared mood pools
/// on `Lane::Background`. Stops immediately on throttling or server shutdown, preserves any
/// existing stale pools on error, and notifies waiting/connected clients when new pools land.
#[allow(clippy::too_many_arguments)]
pub(super) async fn run_shared_mood_refresh<U, T, N>(
    coordinator: Arc<PersonalRefreshCoordinator>,
    cache: TubeCache,
    upstream: Arc<U>,
    priority_kind: Option<MixKind>,
    is_throttled: T,
    mut shutdown: watch::Receiver<bool>,
    on_added: N,
    now: DateTime<Utc>,
) -> usize
where
    U: PersonalUpstream + 'static,
    T: Fn() -> bool + Send + Sync + 'static,
    N: Fn(&[String]) + Send + Sync + 'static,
{
    let now_unix = now.timestamp();
    let dir_key = "personal:moods_directory";
    let dir_backoff_key = "personal:backoff:moods_directory";

    // Step 1: Ensure we have a moods directory (fresh, freshly fetched, or stale fallback).
    let (dir_stale, dir_fresh) =
        match read_stale_kv::<CachedMoodsDirEntry>(&cache, dir_key, now_unix) {
            CacheStatus::Fresh(CachedMoodsDirEntry::Hit(m)) => (None, Some(m)),
            CacheStatus::Fresh(CachedMoodsDirEntry::Negative) => return 0,
            CacheStatus::Stale(CachedMoodsDirEntry::Hit(m)) => (Some(m), None),
            CacheStatus::Stale(CachedMoodsDirEntry::Negative) | CacheStatus::Missing => {
                (None, None)
            }
        };

    let mut moods_dir_is_fresh = dir_fresh.is_some();
    let moods_dir: Vec<MusicMood> = if let Some(m) = dir_fresh {
        m
    } else if is_throttled() || *shutdown.borrow() {
        return 0;
    } else {
        let fetched = tokio::select! {
            biased;
            _ = shutdown.changed() => return 0,
            res = upstream.moods_page(Lane::Background) => res,
        };
        match fetched {
            Ok(page) => {
                let moods: Vec<MusicMood> = page
                    .shelves
                    .into_iter()
                    .flat_map(|s| s.items)
                    .filter_map(|it| match it {
                        MusicItem::Mood(m) => Some(m),
                        _ => None,
                    })
                    .collect();
                if moods.is_empty() {
                    if let Some(stale) = dir_stale {
                        set_backoff(&cache, dir_backoff_key, now_unix);
                        stale
                    } else {
                        write_stale_kv(
                            &cache,
                            dir_key,
                            "personal_moods_dir",
                            &CachedMoodsDirEntry::Negative,
                            NEGATIVE_CACHE_TTL,
                            NEGATIVE_CACHE_TTL,
                            now_unix,
                        );
                        return 0;
                    }
                } else {
                    write_stale_kv(
                        &cache,
                        dir_key,
                        "personal_moods_dir",
                        &CachedMoodsDirEntry::Hit(moods.clone()),
                        ARTIST_CACHE_TTL,
                        STALE_RETENTION_TTL,
                        now_unix,
                    );
                    clear_backoff(&cache, dir_backoff_key);
                    moods_dir_is_fresh = true;
                    moods
                }
            }
            Err(err) => {
                if is_throttle_api_error(&err) {
                    return 0;
                }
                if let Some(stale) = dir_stale {
                    set_backoff(&cache, dir_backoff_key, now_unix);
                    stale
                } else {
                    write_stale_kv(
                        &cache,
                        dir_key,
                        "personal_moods_dir",
                        &CachedMoodsDirEntry::Negative,
                        NEGATIVE_CACHE_TTL,
                        NEGATIVE_CACHE_TTL,
                        now_unix,
                    );
                    return 0;
                }
            }
        }
    };

    // Order moods so an explicitly opened mix (e.g. /music/mix/chill) is fetched first.
    let mut ordered_kinds: Vec<MixKind> = Vec::with_capacity(MOOD_MIX_KINDS.len());
    if let Some(pk) = priority_kind.filter(|k| k.is_mood()) {
        ordered_kinds.push(pk);
    }
    for k in MOOD_MIX_KINDS {
        if !ordered_kinds.contains(&k) {
            ordered_kinds.push(k);
        }
    }

    let mut total_added = 0usize;
    let mut added_since_notify = 0usize;

    for kind in ordered_kinds {
        if is_throttled() || *shutdown.borrow() {
            break;
        }
        let pool_key = format!("personal:mood_pool:{}", kind.slug());
        let backoff_key = format!("personal:backoff:mood_pool:{}", kind.slug());
        let current = read_stale_kv::<CachedMoodPoolEntry>(&cache, &pool_key, now_unix);
        if current.is_fresh() {
            continue;
        }
        let has_stale_hit = matches!(current, CacheStatus::Stale(CachedMoodPoolEntry::Hit(_)));

        let Some(matched_mood) = select_matching_mood(&moods_dir, kind) else {
            if !has_stale_hit && moods_dir_is_fresh {
                write_stale_kv(
                    &cache,
                    &pool_key,
                    "personal_mood_pool",
                    &CachedMoodPoolEntry::Empty,
                    ARTIST_CACHE_TTL,
                    ARTIST_CACHE_TTL,
                    now_unix,
                );
                coordinator.bump_cache_generation();
            }
            continue;
        };

        let detail_res = tokio::select! {
            biased;
            _ = shutdown.changed() => break,
            res = upstream.mood_detail_page(&matched_mood.token.0, Lane::Background) => res,
        };
        let detail = match detail_res {
            Ok(page) => page,
            Err(err) => {
                if is_throttle_api_error(&err) {
                    break;
                }
                if has_stale_hit {
                    set_backoff(&cache, &backoff_key, now_unix);
                } else {
                    write_stale_kv(
                        &cache,
                        &pool_key,
                        "personal_mood_pool",
                        &CachedMoodPoolEntry::Empty,
                        NEGATIVE_CACHE_TTL,
                        NEGATIVE_CACHE_TTL,
                        now_unix,
                    );
                }
                continue;
            }
        };

        let mut tracks: Vec<MusicTrack> = Vec::new();
        let mut seen_refs: HashSet<String> = HashSet::new();
        let mut seen_vids: HashSet<String> = HashSet::new();
        let mut playlist_ids: Vec<String> = Vec::new();
        let mut seen_pls: HashSet<String> = HashSet::new();

        let push_mood_track = |tracks: &mut Vec<MusicTrack>,
                               seen_refs: &mut HashSet<String>,
                               seen_vids: &mut HashSet<String>,
                               t: MusicTrack| {
            if tracks.len() >= MOOD_POOL_TRACK_CAP {
                return;
            }
            let clean = strip_track_user_state(t);
            if !seen_refs.insert(clean.track_ref.clone()) {
                return;
            }
            if let Some(ref vid) = clean.video_id {
                if !seen_vids.insert(vid.clone()) {
                    return;
                }
            }
            tracks.push(clean);
        };

        for shelf in detail.shelves {
            for item in shelf.items {
                match item {
                    MusicItem::Track(t) => {
                        push_mood_track(&mut tracks, &mut seen_refs, &mut seen_vids, t)
                    }
                    MusicItem::Playlist(pl) => {
                        let pid = pl.id.trim();
                        if !pid.is_empty() && seen_pls.insert(pid.to_string()) {
                            playlist_ids.push(pid.to_string());
                        }
                    }
                    _ => {}
                }
            }
        }

        let mut hit_throttle = false;
        let mut hit_shutdown = false;
        for pl_id in playlist_ids.into_iter().take(MOOD_PLAYLISTS_PER_MIX) {
            if tracks.len() >= MOOD_POOL_MIN_TRACKS {
                break;
            }
            if is_throttled() || *shutdown.borrow() {
                hit_throttle = is_throttled();
                hit_shutdown = *shutdown.borrow();
                break;
            }
            let pl_res = tokio::select! {
                biased;
                _ = shutdown.changed() => {
                    hit_shutdown = true;
                    break;
                }
                res = upstream.ytm_playlist_page(&pl_id, None, Lane::Background) => res,
            };
            match pl_res {
                Ok(page) => {
                    for item in page.items {
                        push_mood_track(&mut tracks, &mut seen_refs, &mut seen_vids, item.track);
                    }
                }
                Err(err) => {
                    if is_throttle_api_error(&err) {
                        hit_throttle = true;
                        break;
                    }
                }
            }
        }

        if hit_shutdown {
            break;
        }

        if !tracks.is_empty() {
            write_stale_kv(
                &cache,
                &pool_key,
                "personal_mood_pool",
                &CachedMoodPoolEntry::Hit(tracks),
                ARTIST_CACHE_TTL,
                STALE_RETENTION_TTL,
                now_unix,
            );
            clear_backoff(&cache, &backoff_key);
            coordinator.bump_cache_generation();
            total_added += 1;
            added_since_notify += 1;
            if Some(kind) == priority_kind {
                let waiters = coordinator.snapshot_mood_waiters();
                on_added(&waiters);
                added_since_notify = 0;
            }
        } else if !hit_throttle {
            if has_stale_hit {
                set_backoff(&cache, &backoff_key, now_unix);
            } else {
                write_stale_kv(
                    &cache,
                    &pool_key,
                    "personal_mood_pool",
                    &CachedMoodPoolEntry::Empty,
                    NEGATIVE_CACHE_TTL,
                    NEGATIVE_CACHE_TTL,
                    now_unix,
                );
                coordinator.bump_cache_generation();
            }
        }

        if hit_throttle {
            break;
        }
    }

    if added_since_notify > 0 {
        let waiters = coordinator.snapshot_mood_waiters();
        on_added(&waiters);
    }

    total_added
}

/// Per-user background task refreshing missing/stale personal radio & artist snippets
/// on `Lane::Background` strictly within `MAX_DAILY_UPSTREAM_CALLS_PER_USER`.
#[allow(clippy::too_many_arguments)]
pub(super) async fn run_user_personal_refresh<U, T, N>(
    coordinator: Arc<PersonalRefreshCoordinator>,
    cache: TubeCache,
    upstream: Arc<U>,
    user_id: String,
    plan: PersonalRefreshPlan,
    is_throttled: T,
    mut shutdown: watch::Receiver<bool>,
    on_added: N,
    now: DateTime<Utc>,
) -> usize
where
    U: PersonalUpstream + 'static,
    T: Fn() -> bool + Send + Sync + 'static,
    N: Fn(&str) + Send + Sync + 'static,
{
    let now_unix = now.timestamp();
    let mut added = 0usize;

    if let Some(seed_ref) = plan.radio_seed {
        if !is_throttled() && !*shutdown.borrow() && is_valid_music_track_ref(&seed_ref) {
            let cache_key = format!("personal:radio:{seed_ref}:first");
            let backoff_key = format!("personal:backoff:radio:{seed_ref}");
            let cur = read_stale_kv::<CachedRadioEntry>(&cache, &cache_key, now_unix);
            let has_stale_hit = matches!(cur, CacheStatus::Stale(CachedRadioEntry::Hit(_)));
            if !cur.is_fresh()
                && !is_backoff_active(&cache, &backoff_key, now_unix)
                && consume_daily_budget(&cache, &user_id, now)
            {
                let res = tokio::select! {
                    biased;
                    _ = shutdown.changed() => return added,
                    res = upstream.radio_tracks(&seed_ref, None, Lane::Background) => res,
                };
                match res {
                    Ok(mut page) => {
                        page.tracks = page
                            .tracks
                            .into_iter()
                            .map(strip_track_user_state)
                            .collect();
                        write_stale_kv(
                            &cache,
                            &cache_key,
                            "personal_radio",
                            &CachedRadioEntry::Hit(page),
                            PERSONAL_RADIO_CACHE_TTL,
                            STALE_RETENTION_TTL,
                            now_unix,
                        );
                        clear_backoff(&cache, &backoff_key);
                        coordinator.bump_cache_generation();
                        added += 1;
                    }
                    Err(err) => {
                        if is_throttle_api_error(&err) {
                            return added;
                        }
                        if has_stale_hit {
                            set_backoff(&cache, &backoff_key, now_unix);
                        } else {
                            write_stale_kv(
                                &cache,
                                &cache_key,
                                "personal_radio",
                                &CachedRadioEntry::Negative,
                                NEGATIVE_CACHE_TTL,
                                NEGATIVE_CACHE_TTL,
                                now_unix,
                            );
                        }
                    }
                }
            }
        }
    }

    if let Some(arid) = plan.artist_id {
        if !is_throttled()
            && !*shutdown.borrow()
            && is_valid_music_entity_id(&arid)
            && arid != "art_various"
        {
            let cache_key = format!("personal:artist:{arid}");
            let backoff_key = format!("personal:backoff:artist:{arid}");
            let cur = read_stale_kv::<CachedArtistEntry>(&cache, &cache_key, now_unix);
            let has_stale_hit = matches!(cur, CacheStatus::Stale(CachedArtistEntry::Hit(_)));
            if !cur.is_fresh()
                && !is_backoff_active(&cache, &backoff_key, now_unix)
                && consume_daily_budget(&cache, &user_id, now)
            {
                let res = tokio::select! {
                    biased;
                    _ = shutdown.changed() => {
                        if added > 0 {
                            on_added(&user_id);
                        }
                        return added;
                    }
                    res = upstream.artist_page(&arid, Lane::Background) => res,
                };
                match res {
                    Ok(page) => {
                        let snippet = extract_artist_snippet(page);
                        write_stale_kv(
                            &cache,
                            &cache_key,
                            "personal_artist",
                            &CachedArtistEntry::Hit(snippet),
                            ARTIST_CACHE_TTL,
                            STALE_RETENTION_TTL,
                            now_unix,
                        );
                        clear_backoff(&cache, &backoff_key);
                        coordinator.bump_cache_generation();
                        added += 1;
                    }
                    Err(err) => {
                        if is_throttle_api_error(&err) {
                            if added > 0 {
                                on_added(&user_id);
                            }
                            return added;
                        }
                        if has_stale_hit {
                            set_backoff(&cache, &backoff_key, now_unix);
                        } else {
                            write_stale_kv(
                                &cache,
                                &cache_key,
                                "personal_artist",
                                &CachedArtistEntry::Negative,
                                NEGATIVE_CACHE_TTL,
                                NEGATIVE_CACHE_TTL,
                                now_unix,
                            );
                        }
                    }
                }
            }
        }
    }

    if added > 0 {
        on_added(&user_id);
    }
    added
}

/// Returns true if any user interacted with Music (plays, library adds, or prefs updates)
/// within the last `DAILY_MOOD_PREP_ACTIVE_DAYS` (7 days).
pub(super) fn has_recent_music_activity(conn: &Connection, now: DateTime<Utc>) -> ApiResult<bool> {
    let cutoff = iso_utc(now - ChronoDuration::days(DAILY_MOOD_PREP_ACTIVE_DAYS));
    let active: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM music_plays WHERE played_at >= ?1 LIMIT 1)
             OR EXISTS(SELECT 1 FROM music_library_tracks WHERE added_at >= ?1 LIMIT 1)
             OR EXISTS(SELECT 1 FROM music_prefs WHERE updated_at >= ?1 LIMIT 1)",
        params![cutoff],
        |r| r.get(0),
    )?;
    Ok(active)
}

pub(super) fn daily_mood_prep_jitter_secs(seed: u64, min_secs: u64, max_secs: u64) -> u64 {
    if max_secs <= min_secs {
        return min_secs;
    }
    let span = max_secs - min_secs + 1;
    min_secs + (pool_sample_hash(seed, "mood_prep_jitter") % span)
}

/// Daily quiet background task that warms shared YouTube Music mood pools once per day
/// after a jittered delay, strictly when Music is enabled, not in demo mode, not throttled,
/// and at least one person used Music in the last 7 days.
pub async fn run_daily_mood_prep_scheduler(
    state: Arc<AppState>,
    mut shutdown: watch::Receiver<bool>,
) {
    if !state.music.is_enabled() || state.config.demo_mode {
        let _ = shutdown.changed().await;
        return;
    }

    let startup_seed = Utc::now().timestamp_nanos_opt().unwrap_or(1) as u64;
    let initial_delay =
        Duration::from_secs(daily_mood_prep_jitter_secs(startup_seed, 10 * 60, 45 * 60));
    tokio::select! {
        biased;
        _ = shutdown.changed() => return,
        _ = tokio::time::sleep(initial_delay) => {}
    }

    let mut cycle: u64 = 0;
    loop {
        if *shutdown.borrow() {
            break;
        }
        if state.music.is_enabled() && !state.config.demo_mode && !classify::check_paused(&state) {
            let now = Utc::now();
            let db_c = state.db.clone();
            let recent = blocking(move || {
                let conn = db_c.conn()?;
                has_recent_music_activity(&conn, now)
            })
            .await
            .unwrap_or(false);

            if recent {
                let (_, mood_plan) = read_cached_shared_mood_pools(&state.tube.cache, now);
                if mood_plan.needs_refresh() {
                    let upstream = Arc::new(LiveUpstream::new(Arc::clone(&state)));
                    let st_thr = Arc::clone(&state);
                    let st_notify = Arc::clone(&state);
                    let handle = state.music.personal.try_spawn_shared_mood_refresh(
                        state.tube.cache.clone(),
                        upstream,
                        "__daily_mood_prep__".to_string(),
                        None,
                        move || classify::check_paused(&st_thr),
                        shutdown.clone(),
                        move |waiters| notify_users_library_changed(&st_notify, waiters),
                        now,
                    );
                    if let Some(h) = handle {
                        let _ = h.await;
                        if *shutdown.borrow() {
                            break;
                        }
                    }
                }
            }
        }

        cycle = cycle.wrapping_add(1);
        let next_delay = Duration::from_secs(daily_mood_prep_jitter_secs(
            startup_seed ^ cycle.wrapping_mul(0x9e37_79b9_7f4a_7c15),
            23 * 3_600 + 30 * 60,
            24 * 3_600 + 30 * 60,
        ));
        tokio::select! {
            biased;
            _ = shutdown.changed() => break,
            _ = tokio::time::sleep(next_delay) => {}
        }
    }
}

/// Orders a shared YouTube Music mood playlist pool strictly by this user's listening taste,
/// with zero title/album/genre word matching and zero fallback to unrelated local tracks.
pub(super) fn build_mood_mix_tracks(
    profile: &UserProfile,
    shared_pool: &[MusicTrack],
    user_id: &str,
    kind: MixKind,
    now: DateTime<Utc>,
) -> Vec<MusicTrack> {
    if shared_pool.is_empty() {
        return Vec::new();
    }
    let bucket = kind.cadence_bucket(now);
    let seed = deterministic_seed(user_id, kind.slug(), &bucket);
    let mut scored: Vec<(i64, MusicTrack)> = Vec::new();

    for (pos, track) in shared_pool.iter().enumerate() {
        if !profile.is_track_eligible(track) {
            continue;
        }
        let aff = profile
            .track_affinity
            .get(&track.track_ref)
            .copied()
            .unwrap_or(0);
        let artist_aff = track
            .artists
            .iter()
            .filter_map(|a| {
                a.id.as_deref()
                    .and_then(|id| profile.artist_affinity.get(id))
            })
            .copied()
            .max()
            .unwrap_or(0);
        let adj_aff = profile.adjacent_artist_affinity(track);
        let (comp_cnt, play_cnt) = profile
            .completion_stats
            .get(&track.track_ref)
            .copied()
            .unwrap_or((0, 0));
        let high_completion = play_cnt > 0 && comp_cnt * 10 >= play_cnt * 7;
        let late_cnt = profile
            .late_night_plays
            .get(&track.track_ref)
            .copied()
            .unwrap_or(0);

        let mut score: i64 =
            (aff * 2).clamp(-2_000, 6_000) + (artist_aff / 2).min(2_500) + (adj_aff / 2).min(1_500);
        if track.state.favorite {
            score += 2_000;
        }
        if high_completion {
            score += 400;
        }
        if kind == MixKind::LateNight && late_cnt > 0 {
            score += (late_cnt.min(6) as i64) * 450;
        }
        // Preserve mild editorial relevance from the YTM mood playlist order, broken per user/week.
        score += (40i64 - (pos as i64).min(40)) * 10;
        score += (deterministic_tie_break(seed, &track.track_ref) % 900) as i64;
        scored.push((score, track.clone()));
    }

    select_curated_tracks(scored, seed, MIX_TARGET_TRACKS, 3)
}

pub(super) fn build_mix_tracks(
    profile: &UserProfile,
    upstream_tracks: &[MusicTrack],
    user_id: &str,
    kind: MixKind,
    now: DateTime<Utc>,
) -> Vec<MusicTrack> {
    let bucket = kind.cadence_bucket(now);
    let seed = deterministic_seed(user_id, kind.slug(), &bucket);
    let jitter = |tid: &str, amplitude: i64| -> i64 {
        if amplitude <= 0 {
            return 0;
        }
        (deterministic_tie_break(seed, tid) % (amplitude as u64)) as i64
    };

    // Merge local tracks + deduplicated upstream radio/artist tracks (already annotated for user)
    // by reference so we only clone the winning `<= MIX_TARGET_TRACKS` tracks at the end.
    let mut candidate_map: HashMap<&str, &MusicTrack> =
        HashMap::with_capacity(profile.tracks.len() + upstream_tracks.len());
    for (tid, track) in &profile.tracks {
        if profile.is_track_eligible(track) {
            candidate_map.insert(tid.as_str(), track);
        }
    }
    for track in upstream_tracks {
        if profile.is_track_eligible(track) {
            candidate_map
                .entry(track.track_ref.as_str())
                .or_insert(track);
        }
    }

    if candidate_map.is_empty() {
        return Vec::new();
    }

    let current_year = now.year() as u16;
    let recent_added_cutoff = now - ChronoDuration::days(30);
    let mut scored: Vec<(i64, &MusicTrack)> = Vec::new();

    match kind {
        MixKind::Favorites => {
            for &track in candidate_map.values() {
                let sig = profile.track_user.get(&track.track_ref);
                let aff = profile
                    .track_affinity
                    .get(&track.track_ref)
                    .copied()
                    .unwrap_or(0);
                let is_fav = sig.is_some_and(|s| s.favorite) || track.state.favorite;
                let rating = sig.and_then(|s| s.rating);
                if rating.is_some_and(|r| r <= 2) {
                    continue;
                }
                let plays = profile.effective_play_count(&track.track_ref);
                let artist_aff = track
                    .artists
                    .iter()
                    .filter_map(|a| {
                        a.id.as_deref()
                            .and_then(|id| profile.artist_affinity.get(id))
                    })
                    .copied()
                    .max()
                    .unwrap_or(0);
                let eligible_fav = is_fav
                    || rating.is_some_and(|r| r >= 4)
                    || plays >= 2
                    || aff >= 600
                    || artist_aff >= 1_200;
                if eligible_fav {
                    let mut score = aff * 2 + artist_aff / 3;
                    if is_fav {
                        score += 4_000;
                    }
                    if let Some(r) = rating {
                        score += i64::from(r) * 700;
                    }
                    score += jitter(&track.track_ref, 650);
                    scored.push((score, track));
                }
            }
            // Little/zero history fallback: include user library tracks or starter pool.
            if scored.len() < 8 {
                for &track in candidate_map.values() {
                    if scored.iter().any(|(_, t)| t.track_ref == track.track_ref) {
                        continue;
                    }
                    let in_lib_bonus = if profile.library_tracks.contains_key(&track.track_ref) {
                        1_500
                    } else {
                        100
                    };
                    let score = in_lib_bonus + jitter(&track.track_ref, 500);
                    scored.push((score, track));
                }
            }
        }

        MixKind::HeavyRotation => {
            for &track in candidate_map.values() {
                if let Some(&rscore) = profile.recent_30d_score.get(&track.track_ref) {
                    if rscore > 0 {
                        let fav_bonus = if track.state.favorite { 600 } else { 0 };
                        let score = rscore * 3 + fav_bonus + jitter(&track.track_ref, 450);
                        scored.push((score, track));
                    }
                }
            }
            // Fallback when user has few 30-day plays: draw from all-time plays then library.
            if scored.len() < 10 {
                for &track in candidate_map.values() {
                    if scored.iter().any(|(_, t)| t.track_ref == track.track_ref) {
                        continue;
                    }
                    let aff = profile
                        .track_affinity
                        .get(&track.track_ref)
                        .copied()
                        .unwrap_or(0);
                    if aff > 0 {
                        scored.push((aff + jitter(&track.track_ref, 400), track));
                    }
                }
            }
            if scored.is_empty() {
                for &track in candidate_map.values() {
                    let artist_aff = track
                        .artists
                        .iter()
                        .filter_map(|a| {
                            a.id.as_deref()
                                .and_then(|id| profile.artist_affinity.get(id))
                        })
                        .copied()
                        .max()
                        .unwrap_or(0);
                    scored.push((artist_aff + jitter(&track.track_ref, 500), track));
                }
            }
        }

        MixKind::NewMusic => {
            for &track in candidate_map.values() {
                let year = track.year.unwrap_or(0);
                let is_recent_release = year >= current_year.saturating_sub(1);
                let is_recently_added = profile
                    .library_tracks
                    .get(&track.track_ref)
                    .is_some_and(|added| *added >= recent_added_cutoff);
                let artist_aff = track
                    .artists
                    .iter()
                    .filter_map(|a| {
                        a.id.as_deref()
                            .and_then(|id| profile.artist_affinity.get(id))
                    })
                    .copied()
                    .max()
                    .unwrap_or(0);
                let genre_aff = track
                    .genre
                    .as_deref()
                    .and_then(|g| profile.genre_affinity.get(&g.to_ascii_lowercase()))
                    .copied()
                    .unwrap_or(0);
                let adj_aff = profile.adjacent_artist_affinity(track);
                let plays = profile.effective_play_count(&track.track_ref);

                let mut score: i64 = 0;
                if year >= current_year {
                    score += 3_200;
                } else if is_recent_release {
                    score += 2_000;
                } else if year > 0 {
                    score += i64::from(year.saturating_sub(2000)) * 20;
                }
                if is_recently_added {
                    score += 1_400;
                }
                score += (artist_aff / 2).min(3_500);
                score += adj_aff.max(genre_aff / 4).min(1_500);
                // Prefer fresher/less-played songs over overplayed catalog staples.
                if plays == 0 {
                    score += 900;
                } else if plays <= 2 {
                    score += 450;
                } else {
                    score -= (plays.min(15) as i64) * 80;
                }
                score += jitter(&track.track_ref, 900);
                scored.push((score, track));
            }
        }

        MixKind::Discovery => {
            for &track in candidate_map.values() {
                let plays = profile.effective_play_count(&track.track_ref);
                let in_lib = profile.library_tracks.contains_key(&track.track_ref);
                let is_fav = track.state.favorite;
                // Strictly prefer unplayed/non-library songs for Discovery!
                let novelty_score: i64 = if plays == 0 && !in_lib && !is_fav {
                    4_000
                } else if plays <= 1 && !is_fav {
                    2_000
                } else if plays <= 2 {
                    600
                } else {
                    -2_000
                };
                let is_upstream_candidate = !profile.tracks.contains_key(&track.track_ref);
                let genre_aff = track
                    .genre
                    .as_deref()
                    .and_then(|g| profile.genre_affinity.get(&g.to_ascii_lowercase()))
                    .copied()
                    .unwrap_or(0);
                let adj_aff = profile.adjacent_artist_affinity(track);
                let artist_aff = track
                    .artists
                    .iter()
                    .filter_map(|a| {
                        a.id.as_deref()
                            .and_then(|id| profile.artist_affinity.get(id))
                    })
                    .copied()
                    .max()
                    .unwrap_or(0);

                // Boost adjacent-artist, genre-adjacent (if any), and upstream-radio songs above
                // same-artist repeats so Discovery surfaces fresh artists even when `genre = None`.
                let mut score = novelty_score
                    + adj_aff.max(genre_aff / 2).min(2_500)
                    + (artist_aff / 5).min(1_200)
                    + jitter(&track.track_ref, 1_100);
                if is_upstream_candidate {
                    score += 1_200;
                }
                if novelty_score > 0 || scored.len() < 12 {
                    scored.push((score, track));
                }
            }
            // If all tracks in a tiny library were played >= 3 times, allow least-played fallback.
            if scored.iter().all(|(s, _)| *s <= 0) {
                scored.clear();
                for &track in candidate_map.values() {
                    let plays = profile.effective_play_count(&track.track_ref) as i64;
                    let score = 2_000 - plays * 120 + jitter(&track.track_ref, 800);
                    scored.push((score, track));
                }
            }
        }

        MixKind::Chill | MixKind::Focus | MixKind::Energy | MixKind::LateNight => {
            // Mood mixes are built exclusively via `build_mood_mix_tracks` from cached YouTube
            // Music mood playlists. Never fabricate them from local songs.
            return Vec::new();
        }
    }

    select_curated_track_refs(scored, seed, MIX_TARGET_TRACKS, 3)
}

/// Cover of a mix: the first of its covers that no mix before it shows (`taken`), or else its
/// first one.
pub(super) fn mix_art(
    kind: MixKind,
    tracks: &[MusicTrack],
    demo_mode: bool,
    taken: &mut HashSet<String>,
) -> Option<MusicArt> {
    if demo_mode {
        return Some(demo_art("mix", kind.slug()));
    }
    let covers = || {
        tracks
            .iter()
            .filter_map(|t| Some((cover_key(t)?, t.art.as_ref()?)))
    };
    let (key, art) = covers()
        .find(|(key, _)| !taken.contains(key))
        .or_else(|| covers().next())?;
    taken.insert(key);
    Some(MusicArt {
        url: art.url.clone(),
        thumb_url: art.thumb_url.clone().or_else(|| Some(art.url.clone())),
        tint: art.tint.clone().or_else(|| Some(kind.tint().to_string())),
    })
}

/// Songs of one album share its cover.
fn cover_key(track: &MusicTrack) -> Option<String> {
    let art = track.art.as_ref().filter(|a| !a.url.trim().is_empty())?;
    Some(
        track
            .album
            .as_ref()
            .and_then(|a| a.id.as_deref())
            .filter(|id| !id.is_empty())
            .map(|id| format!("alb:{id}"))
            .unwrap_or_else(|| format!("url:{}", art.url)),
    )
}

fn mix_cover_arts(tracks: &[MusicTrack], demo_mode: bool) -> Vec<MusicArt> {
    if demo_mode {
        return Vec::new();
    }
    let mut seen_keys: HashSet<String> = HashSet::new();
    let mut out: Vec<MusicArt> = Vec::new();
    for track in tracks {
        let (Some(key), Some(art)) = (cover_key(track), track.art.as_ref()) else {
            continue;
        };
        if seen_keys.insert(key) {
            out.push(art.clone());
            if out.len() >= 4 {
                break;
            }
        }
    }
    out
}

/// Cache-only read of personal upstream pools (`Fresh` or `Stale`) plus the refresh plan for
/// missing/expired daily radio & artist seeds. NEVER calls YouTube Music.
pub(super) fn read_cached_personal_upstream_pool(
    cache: &TubeCache,
    profile: &UserProfile,
    user_id: &str,
    now: DateTime<Utc>,
) -> (
    Vec<MusicTrack>,
    HashMap<String, CachedArtistSnippet>,
    PersonalRefreshPlan,
) {
    let now_unix = now.timestamp();
    let mut radio_tracks_raw: Vec<MusicTrack> = Vec::new();
    let mut artist_snippets: HashMap<String, CachedArtistSnippet> = HashMap::new();
    let mut plan = PersonalRefreshPlan::default();

    // First load any already-cached snippets (Fresh or Stale) for onboarding picks and top seed artists.
    let mut prewarmed_ids = load_onboarding_pick_ids(cache, user_id, now);
    for arid in profile.top_seed_artists(ONBOARDING_WARMUP_MAX_ARTISTS) {
        if !prewarmed_ids.iter().any(|x| x == &arid) {
            prewarmed_ids.push(arid);
        }
    }
    for arid in prewarmed_ids {
        if let Some(snippet) = load_cached_artist_snippet(cache, &arid, now) {
            radio_tracks_raw.extend(snippet.top_tracks.clone());
            artist_snippets.insert(arid, snippet);
        }
    }

    // Deterministic daily seed selection (1 radio seed + 1 artist seed max).
    let day = day_bucket(now);
    let seed = deterministic_seed(user_id, "upstream_seeds", &day);

    let mut candidate_seeds = profile.top_seed_tracks(4);
    if candidate_seeds.len() > 1 {
        let mut rng = SplitMix64::new(seed);
        rng.shuffle(&mut candidate_seeds);
    }
    if let Some(seed_ref) = candidate_seeds.into_iter().next() {
        if is_valid_music_track_ref(&seed_ref) {
            let cache_key = format!("personal:radio:{seed_ref}:first");
            let backoff_key = format!("personal:backoff:radio:{seed_ref}");
            let backoff = is_backoff_active(cache, &backoff_key, now_unix);
            match read_stale_kv::<CachedRadioEntry>(cache, &cache_key, now_unix) {
                CacheStatus::Fresh(CachedRadioEntry::Hit(page)) => {
                    radio_tracks_raw.extend(page.tracks);
                }
                CacheStatus::Fresh(CachedRadioEntry::Negative) => {}
                CacheStatus::Stale(CachedRadioEntry::Hit(page)) => {
                    radio_tracks_raw.extend(page.tracks);
                    if !backoff {
                        plan.radio_seed = Some(seed_ref);
                    }
                }
                CacheStatus::Stale(CachedRadioEntry::Negative) | CacheStatus::Missing => {
                    if !backoff {
                        plan.radio_seed = Some(seed_ref);
                    }
                }
            }
        }
    }

    let mut artist_seeds = profile.top_seed_artists(4);
    if artist_seeds.len() > 1 {
        let mut rng = SplitMix64::new(seed ^ 0x55aa_55aa);
        rng.shuffle(&mut artist_seeds);
    }
    if let Some(arid) = artist_seeds.into_iter().next() {
        if is_valid_music_entity_id(&arid) && arid != "art_various" {
            let cache_key = format!("personal:artist:{arid}");
            let backoff_key = format!("personal:backoff:artist:{arid}");
            let backoff = is_backoff_active(cache, &backoff_key, now_unix);
            match read_stale_kv::<CachedArtistEntry>(cache, &cache_key, now_unix) {
                CacheStatus::Fresh(CachedArtistEntry::Hit(snippet)) => {
                    if let std::collections::hash_map::Entry::Vacant(entry) =
                        artist_snippets.entry(arid)
                    {
                        radio_tracks_raw.extend(snippet.top_tracks.clone());
                        entry.insert(snippet);
                    }
                }
                CacheStatus::Fresh(CachedArtistEntry::Negative) => {}
                CacheStatus::Stale(CachedArtistEntry::Hit(snippet)) => {
                    if !artist_snippets.contains_key(&arid) {
                        radio_tracks_raw.extend(snippet.top_tracks.clone());
                        artist_snippets.insert(arid.clone(), snippet);
                    }
                    if !backoff {
                        plan.artist_id = Some(arid);
                    }
                }
                CacheStatus::Stale(CachedArtistEntry::Negative) | CacheStatus::Missing => {
                    if !backoff {
                        plan.artist_id = Some(arid);
                    }
                }
            }
        }
    }

    (radio_tracks_raw, artist_snippets, plan)
}

#[derive(Default)]
pub(super) struct ForYouSpawnedTasks {
    pub(super) mood_task: Option<tokio::task::JoinHandle<usize>>,
    pub(super) personal_task: Option<tokio::task::JoinHandle<usize>>,
}

#[cfg(test)]
impl ForYouSpawnedTasks {
    pub(super) async fn join_all(self) -> (usize, usize) {
        let m = match self.mood_task {
            Some(h) => h.await.unwrap_or(0),
            None => 0,
        };
        let p = match self.personal_task {
            Some(h) => h.await.unwrap_or(0),
            None => 0,
        };
        (m, p)
    }
}

pub(super) fn compute_for_you_fingerprint(
    conn: &Connection,
    user_id: &str,
    demo_mode: bool,
    cache_generation: u64,
    now: DateTime<Utc>,
) -> ApiResult<ForYouFingerprint> {
    let row = conn.query_row(
        "SELECT
            COALESCE((SELECT revision FROM music_library_revision WHERE user_id = ?1), 0),
            COALESCE((SELECT revision FROM music_prefs WHERE user_id = ?1), 0),
            (SELECT COUNT(*) FROM music_plays WHERE user_id = ?1),
            COALESCE((SELECT MAX(id) FROM music_plays WHERE user_id = ?1), 0),
            (SELECT COUNT(*) FROM music_track_user WHERE user_id = ?1),
            COALESCE((SELECT SUM(favorite * 17 + hidden * 31 + COALESCE(rating, 0) * 7 + play_count * 3 + skip_count) FROM music_track_user WHERE user_id = ?1), 0),
            (SELECT COUNT(*) FROM music_skips WHERE user_id = ?1),
            COALESCE((SELECT MAX(id) FROM music_skips WHERE user_id = ?1), 0),
            (SELECT COUNT(*) FROM music_stations WHERE user_id = ?1),
            COALESCE((SELECT MAX(created_at) FROM music_stations WHERE user_id = ?1), ''),
            COALESCE((SELECT SUM(revision) FROM music_playlists WHERE user_id = ?1), 0),
            COALESCE((SELECT MAX(id) FROM music_plays), 0),
            COALESCE((SELECT MAX(updated_at) FROM music_prefs), '')",
        params![user_id],
        |r| {
            Ok(ForYouFingerprint {
                day: day_bucket(now),
                demo_mode,
                cache_generation,
                library_revision: r.get(0)?,
                prefs_revision: r.get(1)?,
                user_plays_count: r.get(2)?,
                user_plays_max_id: r.get(3)?,
                user_track_state_count: r.get(4)?,
                user_track_state_sig: r.get(5)?,
                user_skips_count: r.get(6)?,
                user_skips_max_id: r.get(7)?,
                user_stations_count: r.get(8)?,
                user_stations_max_created: r.get(9)?,
                user_playlists_rev_sum: r.get(10)?,
                global_plays_max_id: r.get(11)?,
                global_prefs_max_updated: r.get(12)?,
                minute_bucket: now.timestamp() / 60,
            })
        },
    )?;
    Ok(row)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn mix_detail_with<U, T, NM, NP>(
    db: &Db,
    cache: &TubeCache,
    crypto: &Crypto,
    coordinator: &Arc<PersonalRefreshCoordinator>,
    upstream: Arc<U>,
    user_id: &str,
    kind: MixKind,
    demo_mode: bool,
    is_throttled: T,
    shutdown: watch::Receiver<bool>,
    on_mood_added: NM,
    on_personal_added: NP,
    now: DateTime<Utc>,
) -> ApiResult<(MusicPlaylistPage, ForYouSpawnedTasks)>
where
    U: PersonalUpstream + 'static,
    T: Fn() -> bool + Send + Sync + Clone + 'static,
    NM: Fn(&[String]) + Send + Sync + 'static,
    NP: Fn(&str) + Send + Sync + 'static,
{
    let throttled_now = is_throttled();
    let db_c = db.clone();
    let cache_c = cache.clone();
    let crypto_c = crypto.clone();
    let uid = user_id.to_string();

    let (page, needs_mood_refresh, personal_plan) = blocking(move || {
        let conn = db_c.conn()?;
        let profile = load_user_profile(&conn, &crypto_c, &uid, now)?;

        let mut needs_mood_refresh = false;
        let mut warming_up = false;
        let mut personal_plan = PersonalRefreshPlan::default();

        let mut taken_covers = HashSet::new();
        let tracks = if kind.is_mood() {
            let (mut shared_pool, is_warming, needs_ref) =
                read_cached_single_mood_pool(&cache_c, kind, now);
            warming_up = is_warming;
            needs_mood_refresh = needs_ref;
            if !shared_pool.is_empty() {
                store::annotate(&conn, &uid, &mut shared_pool)?;
            }
            build_mood_mix_tracks(&profile, &shared_pool, &uid, kind, now)
        } else {
            let upstream_tracks = match kind {
                MixKind::Discovery | MixKind::NewMusic => {
                    let (mut tracks_raw, _, plan) =
                        read_cached_personal_upstream_pool(&cache_c, &profile, &uid, now);
                    personal_plan = plan;
                    if !tracks_raw.is_empty() {
                        store::annotate(&conn, &uid, &mut tracks_raw)?;
                    }
                    tracks_raw
                }
                _ => Vec::new(),
            };
            // The same cover as on Home, where this mix stands behind the ones before it.
            if !demo_mode {
                for before in ALL_MIX_KINDS.into_iter().take_while(|k| *k != kind) {
                    let songs = build_mix_tracks(&profile, &upstream_tracks, &uid, before, now);
                    mix_art(before, &songs, demo_mode, &mut taken_covers);
                }
            }
            build_mix_tracks(&profile, &upstream_tracks, &uid, kind, now)
        };

        let art = mix_art(kind, &tracks, demo_mode, &mut taken_covers);
        let cover_arts = mix_cover_arts(&tracks, demo_mode);
        let duration_ms: u64 = tracks.iter().filter_map(|t| t.duration_ms).sum();
        let slug = kind.slug();
        let is_warming_empty = tracks.is_empty() && warming_up;
        let description = if is_warming_empty {
            if throttled_now {
                "Getting this mix ready — YouTube Music is briefly cooling down and tracks will appear automatically once requests resume.".to_string()
            } else {
                "Getting this mix ready — tracks will appear here automatically in a moment."
                    .to_string()
            }
        } else if tracks.is_empty() {
            format!(
                "{} Listen to a few songs to start filling this mix.",
                kind.description()
            )
        } else {
            kind.description().to_string()
        };

        let items: Vec<MusicPlaylistItem> = tracks
            .into_iter()
            .enumerate()
            .map(|(i, track)| MusicPlaylistItem {
                item_id: format!("mix_{slug}_{i}"),
                track,
                added_by: None,
                added_at: None,
            })
            .collect();

        let page = MusicPlaylistPage {
            playlist: MusicPlaylistSummary {
                id: format!("mix:{slug}"),
                source: MusicPlaylistSource::Local,
                kind: MusicPlaylistKind::Mix,
                title: kind.title().to_string(),
                description,
                owner: Some("Made for You".to_string()),
                art,
                cover_arts,
                track_count: items.len() as u32,
                duration_ms: Some(duration_ms),
                folder_id: None,
                pinned: false,
                collaborative: false,
                can_edit: false,
                is_owner: false,
                revision: 1,
                updated_at: (!is_warming_empty).then(|| iso_utc(now)),
            },
            items,
            next_cursor: None,
            rules: None,
        };
        Ok((page, needs_mood_refresh, personal_plan))
    })
    .await?;

    let mut spawned = ForYouSpawnedTasks::default();
    if needs_mood_refresh {
        spawned.mood_task = coordinator.try_spawn_shared_mood_refresh(
            cache.clone(),
            Arc::clone(&upstream),
            user_id.to_string(),
            Some(kind),
            is_throttled.clone(),
            shutdown.clone(),
            on_mood_added,
            now,
        );
    }
    if personal_plan.needs_refresh() {
        spawned.personal_task = coordinator.try_spawn_user_personal_refresh(
            cache.clone(),
            upstream,
            user_id.to_string(),
            personal_plan,
            is_throttled,
            shutdown,
            on_personal_added,
            now,
        );
    }

    Ok((page, spawned))
}
