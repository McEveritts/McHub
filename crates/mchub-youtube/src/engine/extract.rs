//! Getting a video: what the player needs as soon as it is there, the rest of the page when it
//! arrives.
//!
//! A watch page is made of two answers. `/player` holds the streams and is all it takes to
//! start; `/next` holds the related videos, likes, chapters and comments. Each is fetched once
//! per video however many people ask, in whatever order: both run on tasks of their own
//! ([`SingleFlight`]) and meet in the watch cache, where the second one to arrive completes the
//! entry the first one made.

use super::*;
use crate::hedge::AttemptClock;
use crate::limits::{Flight, GatePermit};
use futures::stream::{FuturesUnordered, StreamExt};
use std::collections::HashMap;
use std::sync::Weak;
use tokio::sync::watch;

/// How long a watch page waits for `/next` once the video is ready to play.
pub(super) const NEXT_PATIENCE: Duration = Duration::from_secs(4);
/// How long `/next` metadata is reused when the streams of a video are extracted again.
const NEXT_TTL: Duration = Duration::from_secs(30 * 60);
/// The same for a video without comments: a premiere or broadcast gets them when it is over.
const NEXT_WITHOUT_COMMENTS_TTL: Duration = Duration::from_secs(60);
/// How long "this video cannot be played" is believed. Pressing play asks twice within a moment
/// (once to start, once for the page), and so do the retries of a player that got the error.
const REFUSAL_TTL: Duration = Duration::from_secs(10);
/// How long after a guess (see [`Lane::Likely`]) the viewer may still prove it right.
const GUESS_TTL: Duration = Duration::from_secs(10 * 60);
/// Player clients asked at the same time for one video.
const MAX_ATTEMPTS_AT_ONCE: usize = 2;
/// Streams in use are renewed when their cache entry has less than this left.
const RENEW_BEFORE: Duration = Duration::from_secs(15 * 60);
/// Pause between two tries to renew the same streams.
const RENEW_RETRY: Duration = Duration::from_secs(5 * 60);

/// Whether somebody is waiting for the result.
fn is_awaited(lane: Lane) -> bool {
    matches!(lane, Lane::Playback | Lane::Foreground)
}

/// Whether an error describes the video rather than our luck in asking for it.
fn is_about_the_video(err: &YouTubeError) -> bool {
    matches!(
        err,
        YouTubeError::NotFound(_) | YouTubeError::Playability { .. }
    ) && !err.is_client_refusal()
}

/// Whether a viewer waits for an extraction. Changes when one joins a guess that is under way.
pub(super) type Awaited = watch::Sender<bool>;

/// The extractions under way that a viewer may join.
#[derive(Default)]
pub(super) struct Audience(Mutex<HashMap<String, Weak<Awaited>>>);

impl Audience {
    /// What everybody who asks for this video at the moment shares.
    fn of(&self, video_id: &str, awaited: bool) -> Arc<Awaited> {
        let mut running = self.0.lock().unwrap_or_else(|e| e.into_inner());
        running.retain(|_, shared| shared.strong_count() > 0);
        let shared = running
            .get(video_id)
            .and_then(Weak::upgrade)
            .unwrap_or_else(|| {
                let new = Arc::new(Awaited::new(false));
                running.insert(video_id.to_string(), Arc::downgrade(&new));
                new
            });
        if awaited {
            shared.send_replace(true);
        }
        shared
    }
}

/// One client being asked for a video.
struct Attempt {
    /// Position in the fallback order.
    idx: usize,
    profile: ClientProfile,
    clock: AttemptClock,
    patience: Duration,
}

impl Attempt {
    fn is_late(&self) -> bool {
        self.clock.elapsed() >= self.patience
    }
}

impl ExtractedWatch {
    fn with_next(&self, next: &NextInfo) -> Self {
        let mut watch = self.clone();
        merge_next(&mut watch.player, next.clone());
        if watch.player.chapters.is_empty() {
            watch.player.chapters = chapters_from_description(&watch.player.description);
        }
        watch.complete = true;
        watch
    }

    /// The same page with the streams of a newer extraction.
    fn with_streams(&self, fresh: &ExtractedPlayer, max_height: u16) -> Self {
        let mut watch = self.clone();
        watch.player.formats = fresh.formats.clone();
        watch.player.captions = fresh.captions.clone();
        watch.player.storyboard = fresh.storyboard.clone();
        watch.player.hls_manifest_url = fresh.hls_manifest_url.clone();
        watch.player.expires_at = fresh.expires_at;
        watch.player.expires_in_secs = fresh.expires_in_secs;
        watch.player.session_at = fresh.session_at;
        watch.selection = select_formats(&watch.player.formats, max_height);
        watch.audio_tracks = watch.selection.audio_tracks();
        watch.qualities = watch.selection.qualities();
        watch
    }
}

impl YouTubeEngine {
    /// Everything about a video, for somebody waiting for it.
    pub async fn extract_watch(
        &self,
        video_id: &str,
        force_refresh: bool,
    ) -> Result<Arc<ExtractedWatch>, YouTubeError> {
        self.extract_watch_with(video_id, force_refresh, Lane::Foreground)
            .await
    }

    /// [`Self::extract_watch`] on an explicit politeness lane.
    ///
    /// Only a failure of `/player` is an error. When `/next` fails or takes too long, the watch
    /// comes back without what it would have added ([`ExtractedWatch::complete`] is false) and
    /// the next call asks for it again.
    pub async fn extract_watch_with(
        &self,
        video_id: &str,
        force_refresh: bool,
        lane: Lane,
    ) -> Result<Arc<ExtractedWatch>, YouTubeError> {
        self.extract_watch_as(video_id, force_refresh, lane, false)
            .await
    }

    /// [`Self::extract_watch_with`]; `retry_refused` asks even for a video that was refused by
    /// several clients a moment ago (the admin self-test).
    pub(super) async fn extract_watch_as(
        &self,
        video_id: &str,
        force_refresh: bool,
        lane: Lane,
        retry_refused: bool,
    ) -> Result<Arc<ExtractedWatch>, YouTubeError> {
        validate_video_id(video_id)?;
        let inner = &self.inner;
        if force_refresh && !retry_refused {
            inner.check_video_pressure(video_id)?;
        }
        inner.settle_guess(video_id, lane);
        let look = || match force_refresh {
            true => None,
            false => inner.known(video_id),
        };
        let mut known = look();
        let mut _admission = None;
        if !matches!(&known, Some(Ok(watch)) if watch.complete) {
            _admission = inner.admit(video_id, lane).await?;
            known = look();
        }
        let (watch, next) = match known {
            Some(watch) => {
                let watch = watch?;
                if watch.complete {
                    return Ok(watch);
                }
                (watch, inner.start_next(video_id))
            }
            None => {
                // Without a client to ask there will be no video, so do not ask for the rest.
                inner.available_player_chain(video_id)?;
                let next = inner.start_next(video_id);
                let play = inner.start_play(video_id, lane, force_refresh);
                (play.await?, next)
            }
        };
        if watch.complete {
            return Ok(watch);
        }
        match tokio::time::timeout(NEXT_PATIENCE, next).await {
            Ok(Ok(next)) => Ok(inner.complete(video_id, &watch, &next)),
            Ok(Err(err)) => {
                tracing::debug!(video_id, error = %err, "next metadata unavailable; serving player metadata only");
                Ok(watch)
            }
            Err(_) => {
                tracing::debug!(
                    video_id,
                    "next metadata is late; serving player metadata only"
                );
                Ok(watch)
            }
        }
    }

    /// What it takes to start playing: ready as soon as a player client has answered. If
    /// somebody is waiting, `/next` is fetched meanwhile and completes the cached watch, so an
    /// [`Self::extract_watch`] at the same time or later costs no further request.
    pub async fn extract_play(
        &self,
        video_id: &str,
        lane: Lane,
    ) -> Result<Arc<ExtractedWatch>, YouTubeError> {
        validate_video_id(video_id)?;
        let inner = &self.inner;
        inner.settle_guess(video_id, lane);
        if let Some(known) = inner.known(video_id) {
            return known;
        }
        let _admission = inner.admit(video_id, lane).await?;
        if is_awaited(lane) {
            inner.available_player_chain(video_id)?;
            let _runs_on_its_own = inner.start_next(video_id);
        }
        inner.start_play(video_id, lane, false).await
    }

    /// The sound of a video as a single stream: `/player` only, without the rest of the page.
    /// Reuses what is known from an earlier song or watch page unless `force_refresh`.
    pub async fn extract_audio(
        &self,
        video_id: &str,
        force_refresh: bool,
        lane: Lane,
    ) -> Result<ExtractedAudio, YouTubeError> {
        validate_video_id(video_id)?;
        let inner = &self.inner;
        inner.settle_guess(video_id, lane);
        let known = || match force_refresh {
            true => None,
            false => self.lookup_cached_audio(video_id),
        };
        if let Some(audio) = known() {
            return Ok(audio);
        }
        inner.check_video_pressure(video_id)?;
        let _admission = inner.admit(video_id, lane).await?;
        // Somebody else may have asked while this one was held back.
        if let Some(audio) = known() {
            return Ok(audio);
        }
        let audio = inner.start_audio(video_id, lane).await?;
        Ok((*audio).clone())
    }

    /// The cached watch, complete or not.
    pub fn cached_watch(&self, video_id: &str) -> Option<Arc<ExtractedWatch>> {
        self.inner.watches.get(&video_id.to_string())
    }

    /// Whether [`Self::extract_play`] would ask YouTube for this video, rather than know it or
    /// join somebody who is asking already.
    pub fn needs_extraction(&self, video_id: &str) -> bool {
        let inner = &self.inner;
        inner.known(video_id).is_none() && !inner.play_flight.is_running(&video_id.to_string())
    }

    /// Housekeeping that would otherwise be done in a viewer's request. Call it at startup and
    /// every few minutes.
    pub async fn upkeep(&self) {
        let registry = self.inner.registry();
        if let Ok(web) = registry.metadata_profile() {
            self.inner.api.renew_visitor_ahead(web).await;
            self.inner.api.renew_account_ahead(web).await;
        }
    }
}

impl EngineInner {
    fn known(&self, video_id: &str) -> Option<WatchResult> {
        let key = video_id.to_string();
        if let Some(watch) = self.watches.get(&key) {
            return Some(Ok(watch));
        }
        let refusal = self.refusals.get(&key);
        refusal
            .or_else(|| self.check_video_pressure(video_id).err())
            .map(Err)
    }

    /// Gives a guess back when somebody asks for the video.
    fn settle_guess(&self, video_id: &str, lane: Lane) {
        if is_awaited(lane) && self.guesses.remove(&video_id.to_string()).is_some() {
            self.gate.refund_likely();
        }
    }

    /// Holds back an extraction nobody is waiting for until it may run. This happens before it
    /// joins or starts anything shared, so a viewer who asks for the same video never waits
    /// behind the background lane.
    async fn admit(&self, video_id: &str, lane: Lane) -> Result<Option<GatePermit>, YouTubeError> {
        match lane {
            Lane::Playback | Lane::Foreground => Ok(None),
            Lane::Background => {
                self.check_background_pressure(lane)?;
                Ok(Some(self.gate.background().await))
            }
            Lane::Opportunistic | Lane::Likely => {
                if !self.gate.admit_likely() {
                    return Err(YouTubeError::RateLimited(
                        "politeness gate busy (likely lane)".into(),
                    ));
                }
                self.guesses.insert(video_id.to_string(), (), GUESS_TTL);
                Ok(None)
            }
        }
    }

    /// Starts or joins the `/player` extraction of a video.
    fn start_play(
        self: &Arc<Self>,
        video_id: &str,
        lane: Lane,
        fresh: bool,
    ) -> Flight<WatchResult> {
        let inner = Arc::clone(self);
        let vid = video_id.to_string();
        let awaited = self.audience.of(video_id, is_awaited(lane));
        self.play_flight.start(vid.clone(), move || async move {
            // The previous flight may have landed between the caller's look and now.
            if let Some(known) = inner.known(&vid).filter(|_| !fresh) {
                return known;
            }
            let result = inner.play(&vid, &awaited).await;
            if let Err(err) = &result {
                if is_about_the_video(err) {
                    inner.refusals.insert(vid, err.clone(), REFUSAL_TTL);
                }
            }
            result
        })
    }

    async fn play(&self, video_id: &str, awaited: &Awaited) -> WatchResult {
        let (player, profile) = self
            .extract_chain(video_id, awaited, ChainMode::FullWatch)
            .await?;
        let mut player = (*player).clone();
        player.chapters = chapters_from_description(&player.description);
        let selection = select_formats(&player.formats, self.config.max_height);
        let live = player
            .live
            .as_ref()
            .filter(|_| !selection.supports_dash())
            .map(|_| select_live_formats(&player.formats, self.config.max_height));
        let offered = live.as_ref().unwrap_or(&selection);
        if offered.capped_by_max_height {
            append_note(
                &mut player.quality_note,
                format!("Limited to {}p by server policy", self.config.max_height),
            );
        }
        let watch = Arc::new(ExtractedWatch {
            audio_tracks: offered.audio_tracks(),
            qualities: offered.qualities(),
            player,
            selection,
            client_profile: profile,
            complete: false,
        });
        self.cache_watch(video_id, &watch);
        // `/next` completes the watch it finds in the cache; if it was faster it found none.
        Ok(match self.nexts.get(&video_id.to_string()) {
            Some(next) => self.complete(video_id, &watch, &next),
            None => watch,
        })
    }

    /// Starts or joins the audio-only extraction of a video.
    fn start_audio(self: &Arc<Self>, video_id: &str, lane: Lane) -> Flight<AudioResult> {
        let inner = Arc::clone(self);
        let vid = video_id.to_string();
        let awaited = self.audio_audience.of(video_id, is_awaited(lane));
        self.audio_flight.start(vid.clone(), move || async move {
            inner.build_audio(&vid, &awaited).await.map(Arc::new)
        })
    }

    pub(super) async fn build_audio(
        &self,
        video_id: &str,
        awaited: &Awaited,
    ) -> Result<ExtractedAudio, YouTubeError> {
        let (player, profile) = self
            .extract_chain(video_id, awaited, ChainMode::AudioOnly)
            .await?;
        let audio =
            audio_from_player(&player, &profile, false).ok_or(YouTubeError::NoPlayableFormats)?;
        self.cache_audio(video_id, &audio);
        Ok(audio)
    }

    fn cache_audio(&self, video_id: &str, audio: &ExtractedAudio) {
        let ttl = audio_ttl(audio);
        if !ttl.is_zero() {
            self.audios
                .insert(video_id.to_string(), Arc::new(audio.clone()), ttl);
        }
    }

    fn cache_watch(&self, video_id: &str, watch: &Arc<ExtractedWatch>) {
        let ttl = player_ttl(&watch.player);
        self.watches
            .insert(video_id.to_string(), Arc::clone(watch), ttl);
    }

    /// Starts or joins the `/next` request of a video.
    fn start_next(self: &Arc<Self>, video_id: &str) -> Flight<Result<Arc<NextInfo>, YouTubeError>> {
        let inner = Arc::clone(self);
        let vid = video_id.to_string();
        self.next_flight.start(vid.clone(), move || async move {
            if let Some(next) = inner.nexts.get(&vid) {
                return Ok(next);
            }
            let next = Arc::new(inner.fetch_next(&vid, Lane::Foreground).await?);
            let ttl = match next.comments_cursor {
                Some(_) => NEXT_TTL,
                None => NEXT_WITHOUT_COMMENTS_TTL,
            };
            inner.nexts.insert(vid.clone(), Arc::clone(&next), ttl);
            inner.complete_cached(&vid, &next);
            Ok(next)
        })
    }

    /// The `/next` metadata of a video, from the cache if possible.
    pub(super) async fn next_info(
        self: &Arc<Self>,
        video_id: &str,
    ) -> Result<Arc<NextInfo>, YouTubeError> {
        self.start_next(video_id).await
    }

    pub(super) async fn fetch_next(
        &self,
        video_id: &str,
        lane: Lane,
    ) -> Result<NextInfo, YouTubeError> {
        self.metadata_call("next", build_next_body(video_id), lane, |json| {
            parse_next_response(&json)
        })
        .await
    }

    fn complete_cached(&self, video_id: &str, next: &NextInfo) -> Option<Arc<ExtractedWatch>> {
        self.watches.update(&video_id.to_string(), |watch| {
            (!watch.complete).then(|| Arc::new(watch.with_next(next)))
        })
    }

    /// `watch` with `next` merged in, preferring what the cache holds.
    fn complete(
        &self,
        video_id: &str,
        watch: &Arc<ExtractedWatch>,
        next: &NextInfo,
    ) -> Arc<ExtractedWatch> {
        self.complete_cached(video_id, next)
            .or_else(|| self.watches.get(&video_id.to_string()))
            .filter(|cached| cached.complete)
            .unwrap_or_else(|| Arc::new(watch.with_next(next)))
    }

    /// Asks the player clients in fallback order until one has what `mode` needs. The next one
    /// is asked when the last one failed; the first good answer wins.
    ///
    /// While somebody waits for the picture, the next one is also asked when the last one is
    /// clearly late. Not once YouTube has refused a client, though: a second request at that
    /// moment is what gets the address limited. And not if it takes more than one request to ask
    /// that client: the player script alone is 2.5 MB.
    pub(super) async fn extract_chain(
        &self,
        video_id: &str,
        awaited: &Awaited,
        mode: ChainMode,
    ) -> Result<(Arc<ExtractedPlayer>, ClientProfile), YouTubeError> {
        let (available, chain_len) = self.available_player_chain(video_id)?;
        let shortened = available.len() < chain_len;
        let mut upcoming = available.into_iter().enumerate().peekable();
        let mut running = FuturesUnordered::new();
        // The attempts in `running`, oldest first.
        let mut asked: Vec<Arc<Attempt>> = Vec::with_capacity(MAX_ATTEMPTS_AT_ONCE);
        let mut errors = Vec::new();
        let mut made_for_kids = false;
        // Stop cascading across remaining anonymous (non-POT) clients once two
        // distinct non-POT clients hit IP-level bot-checks / 429s in one call,
        // while still letting any available PO-token client attempt recovery.
        let mut non_pot_pressure_hits = 0usize;
        let mut tripped_clients: Vec<String> = Vec::new();
        // First progressive-only result, served only if no client yields DASH.
        let mut degraded: Option<(ExtractedPlayer, ClientProfile)> = None;
        // The attempt whose lateness or failure brings in the next one; none once all were asked.
        let mut last: Option<Arc<Attempt>> = None;
        // The next one is due, but may have to wait until nobody else is being asked.
        let mut ask_next = true;
        let mut viewer = awaited.subscribe();
        loop {
            let has_viewer = *viewer.borrow_and_update();
            let lane = match has_viewer {
                true => Lane::Playback,
                false => Lane::Foreground,
            };
            let may_ask_two = has_viewer
                && non_pot_pressure_hits == 0
                && upcoming
                    .peek()
                    .is_some_and(|(_, next)| !next.needs_js && !next.needs_pot);
            if ask_next && (may_ask_two || running.is_empty()) {
                ask_next = false;
                last = upcoming
                    .find(|(_, profile)| {
                        profile.needs_pot || non_pot_pressure_hits < MAX_NON_POT_PRESSURE_HITS
                    })
                    .map(|(idx, profile)| {
                        Arc::new(Attempt {
                            idx,
                            clock: AttemptClock::default(),
                            patience: self.answer_times.patience(&profile.key),
                            profile,
                        })
                    });
                if let Some(attempt) = &last {
                    let attempt = Arc::clone(attempt);
                    asked.push(Arc::clone(&attempt));
                    running.push(async move {
                        let result = self
                            .extract_player_for(
                                video_id,
                                &attempt.profile,
                                lane,
                                Some(&attempt.clock),
                            )
                            .await;
                        (attempt, result)
                    });
                }
            }
            let late = async {
                match &last {
                    Some(attempt) => attempt.clock.overdue(attempt.patience).await,
                    None => std::future::pending().await,
                }
            };
            let (attempt, result) = tokio::select! {
                biased;
                answer = running.next() => match answer {
                    Some(answer) => answer,
                    None => break,
                },
                () = late, if !ask_next && running.len() < MAX_ATTEMPTS_AT_ONCE => {
                    ask_next = true;
                    continue;
                }
                Ok(()) = viewer.changed(), if !has_viewer => continue,
            };
            asked.retain(|a| a.idx != attempt.idx);
            ask_next |= last.as_ref().is_some_and(|a| a.idx == attempt.idx);
            let profile = &attempt.profile;
            match result {
                Ok(mut player) => {
                    self.gate.record_success(&profile.key);
                    self.answer_times
                        .note(&profile.key, attempt.clock.elapsed());
                    self.pressure_failed_videos.remove(&video_id.to_string());
                    if mode == ChainMode::AudioOnly {
                        if select_audio_format(&player.formats).is_none() {
                            tracing::debug!(client = %profile.key, video_id, "client returned no usable audio-only format");
                            errors.push(YouTubeError::NoPlayableFormats);
                            continue;
                        }
                    } else if !is_full_quality(&player) {
                        tracing::debug!(client = %profile.key, video_id, "client returned no DASH-capable formats");
                        if player.is_live {
                            // Nothing plays a broadcast without HLS or adaptive formats.
                            errors.push(YouTubeError::NoPlayableFormats);
                        } else {
                            degraded.get_or_insert((player, profile.clone()));
                        }
                        continue;
                    }
                    player.is_made_for_kids |= made_for_kids;
                    if attempt.idx > 0 || shortened {
                        append_note(
                            &mut player.quality_note,
                            format!("Served via fallback client {}", profile.key),
                        );
                    }
                    self.strike_overtaken(&asked, &attempt);
                    let player = self.cache_player(video_id, profile, player);
                    return Ok((player, profile.clone()));
                }
                Err(err) => {
                    if err.is_bot_or_rate_limit() {
                        tracing::warn!(
                            client = %profile.key,
                            video_id,
                            error = %err,
                            "player client hit upstream rate-limit or bot-check"
                        );
                        if !profile.needs_pot {
                            non_pot_pressure_hits += 1;
                        }
                        tripped_clients.push(profile.key.clone());
                    } else {
                        tracing::debug!(client = %profile.key, video_id, error = %err, "player client failed");
                    }
                    if is_made_for_kids_reason(&err) {
                        made_for_kids = true;
                    }
                    self.note_client_error(&profile.key, &err);
                    if err.is_definitive() {
                        self.strike_overtaken(&asked, &attempt);
                        return Err(err);
                    }
                    errors.push(err);
                }
            }
        }
        if let Some((mut player, profile)) = degraded {
            player.is_made_for_kids |= made_for_kids;
            append_note(
                &mut player.quality_note,
                format!(
                    "Adaptive streams unavailable; serving progressive fallback via client {}",
                    profile.key
                ),
            );
            return Ok((self.cache_player(video_id, &profile, player), profile));
        }
        let err = aggregate_chain_errors(errors);
        if non_pot_pressure_hits >= MAX_NON_POT_PRESSURE_HITS && err.is_bot_or_rate_limit() {
            let ttl = tripped_clients
                .iter()
                .filter_map(|key| self.gate.open_remaining(key))
                .min()
                .unwrap_or_else(|| self.gate.breaker_base());
            if !ttl.is_zero() {
                self.pressure_failed_videos
                    .insert(video_id.to_string(), err.to_string(), ttl);
            }
        }
        Err(err)
    }

    /// Counts a client as failed when one that was asked after it answered first, so that one
    /// that hangs every time is benched like one that answers with errors. When the answer was
    /// late as well, YouTube or the line is slow and nobody is to blame.
    fn strike_overtaken(&self, given_up: &[Arc<Attempt>], winner: &Attempt) {
        if winner.is_late() {
            return;
        }
        for attempt in given_up.iter().filter(|a| a.idx < winner.idx) {
            if attempt.is_late() {
                let waited = attempt.clock.elapsed();
                let error = format!("no answer within {} ms", waited.as_millis());
                self.gate
                    .record_failure(&attempt.profile.key, &error, false);
            }
        }
    }

    pub(super) fn cache_player(
        &self,
        video_id: &str,
        profile: &ClientProfile,
        player: ExtractedPlayer,
    ) -> Arc<ExtractedPlayer> {
        self.note_served(video_id, profile);
        let player = Arc::new(player);
        self.players.insert(
            (video_id.to_string(), profile.key.clone()),
            player.clone(),
            player_ttl(&player),
        );
        player
    }

    /// Extracts streams again in the background when somebody is using them and they are about
    /// to run out, so that playback does not have to stop for it.
    pub(super) fn renew_if_due(
        self: &Arc<Self>,
        video_id: &str,
        profile: &ClientProfile,
        player: &Arc<ExtractedPlayer>,
        left: Duration,
    ) {
        if left >= RENEW_BEFORE.min(player_ttl(player) / 4)
            || player.live.is_some()
            || player.is_upcoming
            || profile.reextract_unstable
        {
            return;
        }
        let key = (video_id.to_string(), profile.key.clone());
        if !self.renewals.insert_new(key, (), RENEW_RETRY) {
            return;
        }
        let inner = Arc::clone(self);
        let (vid, profile, player) = (video_id.to_string(), profile.clone(), Arc::clone(player));
        tokio::spawn(async move {
            let _admission = inner.gate.background().await;
            if !inner.gate.is_available(&profile.key) {
                return;
            }
            match inner.ask_client(&vid, &profile, Lane::Foreground).await {
                Ok(fresh) if holds_the_same_files(&player, &fresh) => {
                    inner.replace_streams(&vid, &profile, fresh);
                }
                Ok(_) => {
                    tracing::debug!(video_id = %vid, "the files behind a video changed; not renewing its streams")
                }
                Err(err) => {
                    tracing::debug!(video_id = %vid, error = %err, "could not renew streams ahead of time")
                }
            }
        });
    }

    fn replace_streams(&self, video_id: &str, profile: &ClientProfile, fresh: ExtractedPlayer) {
        let fresh = self.cache_player(video_id, profile, fresh);
        let cached = self.watches.get(&video_id.to_string());
        if let Some(watch) = cached.filter(|w| w.client_profile.key == profile.key) {
            let watch = Arc::new(watch.with_streams(&fresh, self.config.max_height));
            self.cache_watch(video_id, &watch);
        }
        let cached = self.audios.get(&video_id.to_string());
        if cached.is_some_and(|a| a.client_profile.key == profile.key) {
            if let Some(audio) = audio_from_player(&fresh, profile, false) {
                self.cache_audio(video_id, &audio);
            }
        }
    }
}

/// Whether `fresh` still offers every stream of `old`, byte for byte as long. Players hold on to
/// byte positions, which only mean something in the file they were read from.
fn holds_the_same_files(old: &ExtractedPlayer, fresh: &ExtractedPlayer) -> bool {
    old.formats.iter().all(|format| {
        find_format(fresh, format.itag, &format.xtags_hash())
            .is_some_and(|f| f.effective_content_length() == format.effective_content_length())
    })
}

#[cfg(test)]
mod tests;
