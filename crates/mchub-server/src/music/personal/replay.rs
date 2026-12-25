use super::*;

// =============================================================================================
// Replay (Monthly & Yearly, Timezone-Exact, Streaks, Milestones, Insufficient Data)
// =============================================================================================

const REPLAY_SHORT_MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

const REPLAY_FULL_MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReplayPeriod {
    Year(i32),
    Month(i32, u32),
}

impl ReplayPeriod {
    fn parse(raw: &str) -> ApiResult<Self> {
        let s = raw.trim();
        if s.len() == 4 && s.bytes().all(|b| b.is_ascii_digit()) {
            let year: i32 = s
                .parse()
                .map_err(|_| ApiError::BadRequest("Invalid Replay year".into()))?;
            if !(1970..=9999).contains(&year) {
                return Err(ApiError::BadRequest("Replay year out of range".into()));
            }
            return Ok(Self::Year(year));
        }
        if s.len() == 7 && s.as_bytes()[4] == b'-' {
            let (y_str, m_str) = (&s[..4], &s[5..7]);
            if y_str.bytes().all(|b| b.is_ascii_digit())
                && m_str.bytes().all(|b| b.is_ascii_digit())
            {
                let year: i32 = y_str
                    .parse()
                    .map_err(|_| ApiError::BadRequest("Invalid Replay period".into()))?;
                let month: u32 = m_str
                    .parse()
                    .map_err(|_| ApiError::BadRequest("Invalid Replay period".into()))?;
                if (1970..=9999).contains(&year) && (1..=12).contains(&month) {
                    return Ok(Self::Month(year, month));
                }
            }
        }
        Err(ApiError::BadRequest(
            "period must be 'YYYY' or 'YYYY-MM'".into(),
        ))
    }

    fn format(self) -> String {
        match self {
            Self::Year(y) => format!("{y:04}"),
            Self::Month(y, m) => format!("{y:04}-{m:02}"),
        }
    }

    fn readable_label(self) -> String {
        match self {
            Self::Year(y) => format!("{y:04}"),
            Self::Month(y, m) => {
                let name = REPLAY_FULL_MONTHS
                    .get((m as usize).saturating_sub(1))
                    .copied()
                    .unwrap_or("Month");
                format!("{name} {y:04}")
            }
        }
    }

    fn matches(self, local_date: NaiveDate) -> bool {
        match self {
            Self::Year(y) => local_date.year() == y,
            Self::Month(y, m) => local_date.year() == y && local_date.month() == m,
        }
    }
}

pub(super) fn format_readable_date_span(start: NaiveDate, end: NaiveDate) -> String {
    let sm = REPLAY_SHORT_MONTHS
        .get((start.month() as usize).saturating_sub(1))
        .copied()
        .unwrap_or("Month");
    let em = REPLAY_SHORT_MONTHS
        .get((end.month() as usize).saturating_sub(1))
        .copied()
        .unwrap_or("Month");
    if start == end {
        format!("{sm} {}, {}", start.day(), start.year())
    } else if start.year() == end.year() && start.month() == end.month() {
        format!("{sm} {}–{}, {}", start.day(), end.day(), start.year())
    } else if start.year() == end.year() {
        format!(
            "{sm} {} – {em} {}, {}",
            start.day(),
            end.day(),
            start.year()
        )
    } else {
        format!(
            "{sm} {}, {} – {em} {}, {}",
            start.day(),
            start.year(),
            end.day(),
            end.year()
        )
    }
}

fn validate_tz_offset(tz_offset_min: i32) -> ApiResult<FixedOffset> {
    if !(MIN_TZ_OFFSET_MIN..=MAX_TZ_OFFSET_MIN).contains(&tz_offset_min) {
        return Err(ApiError::BadRequest(
            "tz_offset_min must be between -720 and 840".into(),
        ));
    }
    FixedOffset::east_opt(tz_offset_min * 60)
        .ok_or_else(|| ApiError::BadRequest("Invalid tz_offset_min".into()))
}

struct StreakResult {
    longest_days: u32,
    longest_start: Option<NaiveDate>,
    longest_end: Option<NaiveDate>,
    longest_end_ts: Option<String>,
    current_days: u32,
    current_end_ts: Option<String>,
}

fn compute_day_streaks(
    day_last_ts: &BTreeMap<NaiveDate, String>,
    today_local: NaiveDate,
    period_contains_today: bool,
) -> StreakResult {
    if day_last_ts.is_empty() {
        return StreakResult {
            longest_days: 0,
            longest_start: None,
            longest_end: None,
            longest_end_ts: None,
            current_days: 0,
            current_end_ts: None,
        };
    }

    let mut longest_days: u32 = 0;
    let mut longest_start: Option<NaiveDate> = None;
    let mut longest_end: Option<NaiveDate> = None;
    let mut longest_end_ts: Option<String> = None;

    let mut run_days: u32 = 0;
    let mut run_start: Option<NaiveDate> = None;
    let mut prev_day: Option<NaiveDate> = None;

    for (&day, ts) in day_last_ts {
        if prev_day.and_then(|p| p.succ_opt()) == Some(day) {
            run_days += 1;
        } else {
            run_days = 1;
            run_start = Some(day);
        }
        if run_days > longest_days
            || (run_days == longest_days && longest_end.is_none_or(|e| day > e))
        {
            longest_days = run_days;
            longest_start = run_start;
            longest_end = Some(day);
            longest_end_ts = Some(ts.clone());
        }
        prev_day = Some(day);
    }

    // Active streak anchored at today or yesterday (so a streak is still active before today's first listen).
    let mut current_days: u32 = 0;
    let mut current_end_ts: Option<String> = None;
    if period_contains_today {
        let anchor = if day_last_ts.contains_key(&today_local) {
            Some(today_local)
        } else {
            today_local
                .pred_opt()
                .filter(|y| day_last_ts.contains_key(y))
        };
        if let Some(mut cursor_day) = anchor {
            current_end_ts = day_last_ts.get(&cursor_day).cloned();
            while day_last_ts.contains_key(&cursor_day) {
                current_days += 1;
                let Some(prev) = cursor_day.pred_opt() else {
                    break;
                };
                cursor_day = prev;
            }
        }
    }

    StreakResult {
        longest_days,
        longest_start,
        longest_end,
        longest_end_ts,
        current_days,
        current_end_ts,
    }
}

pub(super) fn build_replay_sync(
    conn: &Connection,
    crypto: &Crypto,
    user_id: &str,
    period_raw: Option<&str>,
    tz_offset_min: i32,
    now: DateTime<Utc>,
) -> ApiResult<MusicReplay> {
    let tz = validate_tz_offset(tz_offset_min)?;
    let now_local = now.with_timezone(&tz);
    let today_local = now_local.date_naive();

    // Load all plays for this user in chronological order with track duration for counted-play rule.
    let mut stmt = conn.prepare(
        "SELECT p.track_id, p.played_at, p.ms_played, p.completed, t.duration_ms
         FROM music_plays p
         LEFT JOIN music_tracks t ON t.id = p.track_id
         WHERE p.user_id = ?1
         ORDER BY p.played_at ASC, p.id ASC",
    )?;
    let rows = stmt.query_map(params![user_id], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?.max(0) as u64,
            r.get::<_, i64>(3)? != 0,
            r.get::<_, Option<i64>>(4)?.map(|d| d.max(0) as u64),
        ))
    })?;

    struct ReplayPlay {
        track_id: String,
        played_at_raw: String,
        local_date: NaiveDate,
        ms_played: u64,
    }

    let mut all_counted: Vec<ReplayPlay> = Vec::new();
    let mut years_set: BTreeSet<i32> = BTreeSet::new();
    let mut months_set: BTreeSet<(i32, u32)> = BTreeSet::new();

    for row in rows {
        let (track_id, played_at_raw, ms_played, completed, duration_ms) = row?;
        if !is_counted_play(ms_played, completed, duration_ms) {
            continue;
        }
        let Ok(dt) = DateTime::parse_from_rfc3339(&played_at_raw) else {
            continue;
        };
        let local_date = dt.with_timezone(&tz).date_naive();
        years_set.insert(local_date.year());
        months_set.insert((local_date.year(), local_date.month()));
        all_counted.push(ReplayPlay {
            track_id,
            played_at_raw,
            local_date,
            ms_played,
        });
    }

    // Always include current local year so empty/new users have a valid default period.
    years_set.insert(today_local.year());

    let mut available_periods: Vec<String> =
        years_set.iter().rev().map(|y| format!("{y:04}")).collect();
    for &(y, m) in months_set.iter().rev() {
        available_periods.push(format!("{y:04}-{m:02}"));
    }

    let selected = match period_raw.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => ReplayPeriod::parse(raw)?,
        None => ReplayPeriod::Year(today_local.year()),
    };
    let selected_str = selected.format();

    let period_plays: Vec<&ReplayPlay> = all_counted
        .iter()
        .filter(|p| selected.matches(p.local_date))
        .collect();

    let total_plays = period_plays.len() as u64;
    let total_ms: u64 = period_plays.iter().map(|p| p.ms_played).sum();
    let total_minutes = if total_ms == 0 {
        0
    } else {
        (total_ms + 30_000) / 60_000
    };

    // Batch-load all tracks played in this period so we can aggregate songs, albums, artists, and streaks cleanly.
    let period_track_ids: Vec<String> = period_plays.iter().map(|p| p.track_id.clone()).collect();
    let tracks_map = load_tracks_batch(conn, crypto, user_id, &period_track_ids)?;

    let mut song_totals: HashMap<String, (u64, u64)> = HashMap::new();
    let mut album_totals: HashMap<String, (u64, u64)> = HashMap::new();
    let mut artist_totals: HashMap<String, (u64, u64)> = HashMap::new();
    let mut day_last_ts: BTreeMap<NaiveDate, String> = BTreeMap::new();
    let mut artist_days: HashMap<String, BTreeMap<NaiveDate, String>> = HashMap::new();

    // Chronological milestone tracking.
    let play_tiers: &[(u64, &str, &str)] = &[
        (25, "plays_25", "25 Songs Played"),
        (100, "plays_100", "100 Songs Played"),
        (250, "plays_250", "250 Songs Played"),
        (500, "plays_500", "500 Songs Played"),
        (1_000, "plays_1000", "1,000 Songs Played"),
        (2_500, "plays_2500", "2,500 Songs Played"),
        (5_000, "plays_5000", "5,000 Songs Played"),
    ];
    let minute_tiers: &[(u64, &str, &str)] = &[
        (300, "minutes_300", "5 Hours Listened"),
        (600, "minutes_600", "10 Hours Listened"),
        (1_500, "minutes_1500", "25 Hours Listened"),
        (3_000, "minutes_3000", "50 Hours Listened"),
        (6_000, "minutes_6000", "100 Hours Listened"),
    ];
    let artist_tiers: &[(usize, &str, &str)] = &[
        (5, "artists_5", "5 Artists Explored"),
        (10, "artists_10", "10 Artists Explored"),
        (25, "artists_25", "25 Artists Explored"),
        (50, "artists_50", "50 Artists Explored"),
        (100, "artists_100", "100 Artists Explored"),
    ];

    let mut running_plays: u64 = 0;
    let mut running_ms: u64 = 0;
    let mut seen_artists: HashSet<String> = HashSet::new();
    let mut play_tier_hit: Vec<(&str, &str, u64, String)> = Vec::new();
    let mut minute_tier_hit: Vec<(&str, &str, u64, String)> = Vec::new();
    let mut artist_tier_hit: Vec<(&str, &str, usize, String)> = Vec::new();
    let mut next_play_tier = 0usize;
    let mut next_min_tier = 0usize;
    let mut next_art_tier = 0usize;

    for p in &period_plays {
        running_plays += 1;
        running_ms += p.ms_played;
        day_last_ts.insert(p.local_date, p.played_at_raw.clone());

        let se = song_totals.entry(p.track_id.clone()).or_insert((0, 0));
        se.0 += 1;
        se.1 += p.ms_played;

        if let Some(track) = tracks_map.get(&p.track_id) {
            if let Some(aid) = track.album.as_ref().and_then(|a| a.id.as_ref()) {
                let ae = album_totals.entry(aid.clone()).or_insert((0, 0));
                ae.0 += 1;
                ae.1 += p.ms_played;
            }
            if let Some(arid) = track.artists.first().and_then(|a| a.id.as_ref()) {
                if arid.as_str() != "art_various" {
                    let are = artist_totals.entry(arid.clone()).or_insert((0, 0));
                    are.0 += 1;
                    are.1 += p.ms_played;
                    seen_artists.insert(arid.clone());
                    artist_days
                        .entry(arid.clone())
                        .or_default()
                        .insert(p.local_date, p.played_at_raw.clone());
                }
            }
        }

        while next_play_tier < play_tiers.len() && running_plays >= play_tiers[next_play_tier].0 {
            let (n, id, title) = play_tiers[next_play_tier];
            play_tier_hit.push((id, title, n, p.played_at_raw.clone()));
            next_play_tier += 1;
        }
        let running_mins = running_ms / 60_000;
        while next_min_tier < minute_tiers.len() && running_mins >= minute_tiers[next_min_tier].0 {
            let (n, id, title) = minute_tiers[next_min_tier];
            minute_tier_hit.push((id, title, n, p.played_at_raw.clone()));
            next_min_tier += 1;
        }
        while next_art_tier < artist_tiers.len()
            && seen_artists.len() >= artist_tiers[next_art_tier].0
        {
            let (n, id, title) = artist_tiers[next_art_tier];
            artist_tier_hit.push((id, title, n, p.played_at_raw.clone()));
            next_art_tier += 1;
        }
    }

    // Rank top songs.
    let mut song_vec: Vec<(String, u64, u64)> = song_totals
        .into_iter()
        .map(|(id, (p, ms))| (id, p, ms))
        .collect();
    song_vec.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| b.2.cmp(&a.2))
            .then_with(|| a.0.cmp(&b.0))
    });
    let top_songs: Vec<MusicReplayEntry<MusicTrack>> = song_vec
        .into_iter()
        .filter_map(|(tid, plays, ms)| tracks_map.get(&tid).cloned().map(|t| (t, plays, ms)))
        .take(15)
        .enumerate()
        .map(|(i, (item, plays, ms))| MusicReplayEntry {
            rank: (i + 1) as u32,
            item,
            plays,
            minutes: if ms == 0 { 0 } else { (ms + 30_000) / 60_000 },
        })
        .collect();

    // Rank top albums (batch loaded).
    let mut alb_vec: Vec<(String, u64, u64)> = album_totals
        .into_iter()
        .map(|(id, (p, ms))| (id, p, ms))
        .collect();
    alb_vec.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| b.2.cmp(&a.2))
            .then_with(|| a.0.cmp(&b.0))
    });
    let top_alb_ids: Vec<String> = alb_vec
        .iter()
        .take(10)
        .map(|(id, _, _)| id.clone())
        .collect();
    let albums_map = load_albums_batch(conn, crypto, user_id, &top_alb_ids)?;
    let top_albums: Vec<MusicReplayEntry<MusicAlbumSummary>> = alb_vec
        .into_iter()
        .take(10)
        .filter_map(|(aid, plays, ms)| albums_map.get(&aid).cloned().map(|a| (a, plays, ms)))
        .enumerate()
        .map(|(i, (item, plays, ms))| MusicReplayEntry {
            rank: (i + 1) as u32,
            item,
            plays,
            minutes: if ms == 0 { 0 } else { (ms + 30_000) / 60_000 },
        })
        .collect();

    // Rank top artists (batch loaded).
    let mut art_vec: Vec<(String, u64, u64)> = artist_totals
        .into_iter()
        .map(|(id, (p, ms))| (id, p, ms))
        .collect();
    art_vec.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| b.2.cmp(&a.2))
            .then_with(|| a.0.cmp(&b.0))
    });
    let top_art_ids: Vec<String> = art_vec
        .iter()
        .take(10)
        .map(|(id, _, _)| id.clone())
        .collect();
    let artists_map = load_artists_batch(conn, crypto, user_id, &top_art_ids)?;
    let top_artists: Vec<MusicReplayEntry<MusicArtistSummary>> = art_vec
        .into_iter()
        .take(10)
        .filter_map(|(arid, plays, ms)| artists_map.get(&arid).cloned().map(|a| (a, plays, ms)))
        .enumerate()
        .map(|(i, (item, plays, ms))| MusicReplayEntry {
            rank: (i + 1) as u32,
            item,
            plays,
            minutes: if ms == 0 { 0 } else { (ms + 30_000) / 60_000 },
        })
        .collect();

    // Build milestones & streaks (or explicit `not_enough_data` when listening is sparse/empty).
    let selected_label = selected.readable_label();
    let mut milestones: Vec<MusicReplayMilestone> = Vec::new();
    if total_plays < REPLAY_MIN_PLAYS {
        let detail = if total_plays == 0 {
            format!(
                "No plays recorded for {selected_label} yet. Start listening to unlock your Replay."
            )
        } else {
            let remaining = REPLAY_MIN_PLAYS - total_plays;
            format!(
                "Listen to {remaining} more song{} in {selected_label} to unlock full Replay milestones and streaks.",
                if remaining == 1 { "" } else { "s" }
            )
        };
        milestones.push(MusicReplayMilestone {
            id: "not_enough_data".to_string(),
            title: "Not enough listening data yet".to_string(),
            detail,
            achieved_at: None,
        });
    } else {
        let streaks = compute_day_streaks(&day_last_ts, today_local, selected.matches(today_local));
        if streaks.longest_days >= 2 {
            let span = match (streaks.longest_start, streaks.longest_end) {
                (Some(s), Some(e)) => format!(" ({})", format_readable_date_span(s, e)),
                _ => String::new(),
            };
            milestones.push(MusicReplayMilestone {
                id: "streak_longest".to_string(),
                title: format!("{}-Day Listening Streak", streaks.longest_days),
                detail: format!("Longest consecutive days listening in {selected_label}{span}."),
                achieved_at: streaks.longest_end_ts,
            });
        }
        if streaks.current_days >= 2 {
            milestones.push(MusicReplayMilestone {
                id: "streak_current".to_string(),
                title: format!("{}-Day Active Streak", streaks.current_days),
                detail: format!(
                    "You have listened {} days in a row up to today.",
                    streaks.current_days
                ),
                achieved_at: streaks.current_end_ts,
            });
        }

        // Longest single-artist streak (>= 3 consecutive days).
        let mut best_artist_streak: Option<(u32, String, Option<String>)> = None;
        for (arid, days) in &artist_days {
            let st = compute_day_streaks(days, today_local, false);
            if st.longest_days >= 3 {
                let replace = best_artist_streak
                    .as_ref()
                    .is_none_or(|(best_d, best_id, _)| {
                        st.longest_days > *best_d || (st.longest_days == *best_d && arid < best_id)
                    });
                if replace {
                    best_artist_streak = Some((st.longest_days, arid.clone(), st.longest_end_ts));
                }
            }
        }
        if let Some((days, arid, ts)) = best_artist_streak {
            let artist_name = artists_map
                .get(&arid)
                .map(|a| a.name.clone())
                .or_else(|| {
                    load_artists_batch(conn, crypto, user_id, std::slice::from_ref(&arid))
                        .ok()
                        .and_then(|m| m.get(&arid).map(|a| a.name.clone()))
                })
                .unwrap_or(arid);
            milestones.push(MusicReplayMilestone {
                id: "streak_artist".to_string(),
                title: format!("{days}-Day Artist Streak"),
                detail: format!("Listened to {artist_name} for {days} consecutive days."),
                achieved_at: ts,
            });
        }

        // Highest crossed play, time, and artist exploration milestones.
        if let Some((id, title, n, ts)) = play_tier_hit.last() {
            milestones.push(MusicReplayMilestone {
                id: (*id).to_string(),
                title: (*title).to_string(),
                detail: format!("Crossed {n} plays in {selected_label}."),
                achieved_at: Some(ts.clone()),
            });
        }
        if let Some((id, title, mins, ts)) = minute_tier_hit.last() {
            let hrs = mins / 60;
            milestones.push(MusicReplayMilestone {
                id: (*id).to_string(),
                title: (*title).to_string(),
                detail: format!(
                    "Passed {hrs} hour{} ({mins} minutes) of listening in {selected_label}.",
                    if hrs == 1 { "" } else { "s" }
                ),
                achieved_at: Some(ts.clone()),
            });
        }
        if let Some((id, title, n, ts)) = artist_tier_hit.last() {
            milestones.push(MusicReplayMilestone {
                id: (*id).to_string(),
                title: (*title).to_string(),
                detail: format!("Listened to {n}+ distinct artists in {selected_label}."),
                achieved_at: Some(ts.clone()),
            });
        }
    }

    Ok(MusicReplay {
        available_periods,
        period: selected_str,
        minutes: total_minutes,
        plays: total_plays,
        songs: top_songs,
        albums: top_albums,
        artists: top_artists,
        milestones,
    })
}
