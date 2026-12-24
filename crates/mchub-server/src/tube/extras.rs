//! What other people say about a video: SponsorBlock segments, the DeArrow title and thumbnail,
//! the number of dislikes.
//!
//! All of it comes from small community services that are slow or down now and then, so a page
//! waits for them only a moment. A lookup that takes longer goes on in the background and
//! leaves its result in the caches. `GET /segments/{id}` delivers it, and joins the lookup if it
//! is still running.

use super::dearrow::DeArrowBranding;
use super::proxied_img_url;
use super::sponsorblock::{filter_segments, SponsorLookup};
use crate::crypto::Crypto;
use crate::state::AppState;
use futures::FutureExt;
use mchub_models::{SponsorSegment, TubePrefs, TubeVideoSummary};
use mchub_youtube::limits::Flight;
use mchub_youtube::SingleFlight;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;
use tokio::time::{timeout_at, Instant};

/// How long a page waits for all of this together once the video itself is ready.
pub const EXTRAS_BUDGET: Duration = Duration::from_millis(200);
/// Lists of videos whose titles are looked up at the same time.
const LISTS_AT_ONCE: usize = 8;

/// The segments, or why there are none.
type Segments = Result<Vec<SponsorSegment>, String>;

/// Lookups under way, shared by everybody who opens the same video.
pub struct ExtrasFlights {
    segments: SingleFlight<String, Segments>,
    branding: SingleFlight<String, Option<DeArrowBranding>>,
    dislikes: SingleFlight<String, Option<u64>>,
    lists: Arc<Semaphore>,
}

impl Default for ExtrasFlights {
    fn default() -> Self {
        Self {
            segments: SingleFlight::new(),
            branding: SingleFlight::new(),
            dislikes: SingleFlight::new(),
            lists: Arc::new(Semaphore::new(LISTS_AT_ONCE)),
        }
    }
}

/// The lookups one viewer's preferences ask for (`None`: not wanted).
pub struct Lookups {
    segments: Option<Flight<Segments>>,
    branding: Option<Flight<Option<DeArrowBranding>>>,
    dislikes: Option<Flight<Option<u64>>>,
}

/// What came of them.
#[derive(Debug, Default)]
pub struct Extras {
    pub segments: Option<Segments>,
    pub branding: Option<DeArrowBranding>,
    pub dislikes: Option<u64>,
    /// Something is still being looked up.
    pub pending: bool,
}

/// Starts or joins the lookups for a video. They run whether or not anybody waits for them.
pub fn look_up(state: &Arc<AppState>, video_id: &str, prefs: &TubePrefs) -> Lookups {
    let flights = &state.tube.extras;
    let key = || video_id.to_string();
    let segments = prefs.sponsorblock.enabled.then(|| {
        if let Some(known) = state.tube.sponsorblock.cached_segments(video_id) {
            return futures::future::ready(Ok(known)).boxed().shared();
        }
        let (st, vid) = (Arc::clone(state), key());
        flights.segments.start(key(), move || async move {
            let found = st.tube.sponsorblock.fetch_segments(&vid).await;
            found.map_err(|err| {
                tracing::debug!(error = %err, video_id = %vid, "SponsorBlock lookup unavailable");
                err.to_string()
            })
        })
    });
    let branding = (prefs.dearrow.titles || prefs.dearrow.thumbnails).then(|| {
        let (st, vid) = (Arc::clone(state), key());
        flights.branding.start(key(), move || async move {
            st.tube.branding.dearrow_for(&vid, &st.tube.cache).await
        })
    });
    let dislikes = prefs.dearrow.return_dislikes.then(|| {
        let (st, vid) = (Arc::clone(state), key());
        flights.dislikes.start(key(), move || async move {
            st.tube.branding.dislikes_for(&vid, &st.tube.cache).await
        })
    });
    Lookups {
        segments,
        branding,
        dislikes,
    }
}

impl Lookups {
    /// What is there within `budget` from now.
    pub async fn within(self, budget: Duration) -> Extras {
        let deadline = Instant::now() + budget;
        let (segments, branding, dislikes) = tokio::join!(
            by(deadline, self.segments),
            by(deadline, self.branding),
            by(deadline, self.dislikes),
        );
        Extras {
            pending: segments.is_err() || branding.is_err() || dislikes.is_err(),
            segments: segments.ok().flatten(),
            branding: branding.ok().flatten().flatten(),
            dislikes: dislikes.ok().flatten().flatten(),
        }
    }

    /// Everything. Each lookup has a time limit of its own.
    pub async fn finish(self) -> Extras {
        self.within(Duration::from_secs(10)).await
    }
}

/// `Err` when a wanted lookup is not through by `deadline`.
async fn by<T: Clone>(deadline: Instant, flight: Option<Flight<T>>) -> Result<Option<T>, ()> {
    match flight {
        Some(flight) => timeout_at(deadline, flight).await.map(Some).map_err(|_| ()),
        None => Ok(None),
    }
}

impl Extras {
    /// The segments this viewer wants to know about.
    pub fn sponsor_lookup(&self, prefs: &TubePrefs, duration_secs: f64) -> SponsorLookup {
        match &self.segments {
            Some(Ok(raw)) => filter_segments(raw, &prefs.sponsorblock, duration_secs),
            _ => SponsorLookup::default(),
        }
    }
}

/// Puts the community title and thumbnail on a video if the viewer wants them.
pub fn brand(
    video: &mut TubeVideoSummary,
    branding: DeArrowBranding,
    prefs: &TubePrefs,
    crypto: &Crypto,
) {
    if prefs.dearrow.titles {
        video.dearrow_title = branding.title;
    }
    if prefs.dearrow.thumbnails {
        let url = branding.thumbnail_url.as_deref();
        video.dearrow_thumbnail_url = url.and_then(|u| proxied_img_url(crypto, u));
    }
}

/// Looks up the titles of a list of videos, for at most [`EXTRAS_BUDGET`] of the caller's time.
/// What takes longer is there for the next view.
pub async fn look_up_list(state: &Arc<AppState>, ids: &[String]) {
    let Ok(turn) = Arc::clone(&state.tube.extras.lists).try_acquire_owned() else {
        return;
    };
    let (st, ids) = (Arc::clone(state), ids.to_vec());
    let lookup = tokio::spawn(async move {
        let _turn = turn;
        let tube = &st.tube;
        tube.branding.prefetch_dearrow(&ids, &tube.cache).await
    });
    let _goes_on = tokio::time::timeout(EXTRAS_BUDGET, lookup).await;
}
