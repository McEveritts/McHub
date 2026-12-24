//! What YouTube answered for searches, channels, playlists, comments and suggestions, kept for a
//! few minutes.
//!
//! Going back to a page, opening it on a second device or two people opening the same channel
//! costs one request, and every request saved leaves more of the YouTube allowance for playback.
//!
//! Only YouTube's own answer is kept. Watched marks, subscriptions, filters, community titles and
//! signed image links belong to one viewer and are added to a copy afterwards. What somebody
//! typed is kept for that person alone: a search that answers at once would otherwise tell
//! others that it had just been made.

use super::flights::Flights;
use mchub_models::{
    TubeChannelDetail, TubeCommentsResponse, TubeRemotePlaylistDetail, TubeSearchResponse,
};
use mchub_youtube::YouTubeError;
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::time::Instant;

pub const SEARCH_FRESH: Duration = Duration::from_secs(10 * 60);
pub const CHANNEL_FRESH: Duration = Duration::from_secs(5 * 60);
/// The "Live" tab says who is live right now.
pub const CHANNEL_LIVE_FRESH: Duration = Duration::from_secs(60);
pub const PLAYLIST_FRESH: Duration = Duration::from_secs(10 * 60);
pub const COMMENTS_FRESH: Duration = Duration::from_secs(5 * 60);
pub const SUGGESTIONS_FRESH: Duration = Duration::from_secs(60 * 60);
/// While YouTube refuses to answer, an older copy is better than an error page.
const KEEP_FOR: Duration = Duration::from_secs(6 * 60 * 60);

type Answer<T> = Result<Arc<T>, YouTubeError>;

struct Kept<T> {
    value: Arc<T>,
    stored: Instant,
    used: Instant,
}

/// A bounded cache whose misses are shared by everybody who asks meanwhile.
pub struct PageCache<T> {
    kept: Arc<Mutex<HashMap<String, Kept<T>>>>,
    running: Flights<Answer<T>>,
    max_entries: usize,
}

fn lock<T>(kept: &Mutex<HashMap<String, Kept<T>>>) -> MutexGuard<'_, HashMap<String, Kept<T>>> {
    kept.lock().unwrap_or_else(|e| e.into_inner())
}

/// A copy no older than `max_age`.
fn read<T>(kept: &Mutex<HashMap<String, Kept<T>>>, key: &str, max_age: Duration) -> Option<Arc<T>> {
    let mut kept = lock(kept);
    let found = kept.get_mut(key).filter(|k| k.stored.elapsed() < max_age)?;
    found.used = Instant::now();
    Some(Arc::clone(&found.value))
}

fn store<T>(kept: &Mutex<HashMap<String, Kept<T>>>, key: String, value: &Arc<T>, max: usize) {
    let now = Instant::now();
    let mut kept = lock(kept);
    if kept.len() >= max && !kept.contains_key(&key) {
        kept.retain(|_, k| k.stored.elapsed() < KEEP_FOR);
        if kept.len() >= max {
            let oldest = kept
                .iter()
                .min_by_key(|(_, k)| k.used)
                .map(|(key, _)| key.clone());
            if let Some(oldest) = oldest {
                kept.remove(&oldest);
            }
        }
    }
    kept.insert(
        key,
        Kept {
            value: Arc::clone(value),
            stored: now,
            used: now,
        },
    );
}

/// Whether YouTube answered that there is no such page, as opposed to not answering properly.
fn is_gone(err: &YouTubeError) -> bool {
    matches!(
        err,
        YouTubeError::NotFound(_)
            | YouTubeError::InvalidInput(_)
            | YouTubeError::Playability { .. }
    )
}

impl<T: Send + Sync + 'static> PageCache<T> {
    fn new(max_entries: usize) -> Self {
        Self {
            kept: Arc::default(),
            running: Flights::default(),
            max_entries,
        }
    }

    /// Whether [`Self::get`] would answer without asking YouTube.
    pub fn has(&self, key: &str, fresh: Duration) -> bool {
        lock(&self.kept)
            .get(key)
            .is_some_and(|k| k.stored.elapsed() < fresh)
    }

    /// The page for `key`: a copy younger than `fresh`, or what `load` brings. Once started,
    /// `load` finishes even if the caller goes away.
    pub async fn get<Fut>(&self, key: &str, fresh: Duration, load: Fut) -> Answer<T>
    where
        Fut: Future<Output = Result<T, YouTubeError>> + Send + 'static,
    {
        if let Some(value) = read(&self.kept, key, fresh) {
            return Ok(value);
        }
        let kept = Arc::clone(&self.kept);
        let own_key = key.to_string();
        let max = self.max_entries;
        self.running
            .run(key, move |answer| async move {
                // Somebody else's load may have ended just before this one began.
                if let Some(value) = read(&kept, &own_key, fresh) {
                    return answer.send(Ok(value));
                }
                answer.send(match load.await.map(Arc::new) {
                    Ok(value) => {
                        store(&kept, own_key, &value, max);
                        Ok(value)
                    }
                    Err(err) if is_gone(&err) => {
                        lock(&kept).remove(&own_key);
                        Err(err)
                    }
                    Err(err) => match read(&kept, &own_key, KEEP_FOR) {
                        Some(older) => {
                            tracing::debug!(error = %err, "Showing an older copy of a YouTube page");
                            Ok(older)
                        }
                        None => Err(err),
                    },
                });
            })
            .await
            .unwrap_or_else(|| Err(YouTubeError::Network("the request was cut short".into())))
    }
}

/// One cache per kind of page. A page is some 20 to 100 KB, so full caches stay below 25 MB.
pub struct TubePages {
    pub search: PageCache<TubeSearchResponse>,
    pub channels: PageCache<TubeChannelDetail>,
    pub playlists: PageCache<TubeRemotePlaylistDetail>,
    pub comments: PageCache<TubeCommentsResponse>,
    pub suggestions: PageCache<Vec<String>>,
}

impl Default for TubePages {
    fn default() -> Self {
        Self {
            search: PageCache::new(200),
            channels: PageCache::new(200),
            playlists: PageCache::new(64),
            comments: PageCache::new(128),
            suggestions: PageCache::new(512),
        }
    }
}

/// Joins what identifies a page. The parts are quoted, so different ones never make the same key.
pub fn page_key(parts: &[&str]) -> String {
    format!("{parts:?}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const FRESH: Duration = Duration::from_secs(60);

    struct Upstream(Arc<AtomicUsize>);

    impl Upstream {
        fn new() -> Self {
            Self(Arc::default())
        }

        fn answers(
            &self,
            answer: Result<&str, YouTubeError>,
        ) -> impl Future<Output = Result<String, YouTubeError>> + Send + 'static {
            let calls = Arc::clone(&self.0);
            let answer = answer.map(str::to_string);
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                tokio::task::yield_now().await;
                answer
            }
        }

        fn calls(&self) -> usize {
            self.0.load(Ordering::SeqCst)
        }
    }

    #[tokio::test(start_paused = true)]
    async fn repeats_and_simultaneous_requests_cost_one_call() {
        let cache = PageCache::<String>::new(8);
        let yt = Upstream::new();
        assert!(!cache.has("a", FRESH));
        let (one, two) = tokio::join!(
            cache.get("a", FRESH, yt.answers(Ok("page"))),
            cache.get("a", FRESH, yt.answers(Ok("page")))
        );
        assert_eq!(*one.unwrap(), "page");
        assert_eq!(*two.unwrap(), "page");
        assert!(cache.has("a", FRESH));
        cache.get("a", FRESH, yt.answers(Ok("x"))).await.unwrap();
        assert_eq!(yt.calls(), 1);
        cache.get("b", FRESH, yt.answers(Ok("x"))).await.unwrap();
        assert_eq!(yt.calls(), 2);

        tokio::time::advance(FRESH).await;
        assert!(!cache.has("a", FRESH));
        let newer = cache.get("a", FRESH, yt.answers(Ok("newer"))).await;
        assert_eq!(*newer.unwrap(), "newer");
        assert_eq!(yt.calls(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn an_older_copy_stands_in_while_youtube_refuses() {
        let cache = PageCache::<String>::new(8);
        let yt = Upstream::new();
        let refused = || YouTubeError::RateLimited("busy".into());
        assert_eq!(
            cache.get("a", FRESH, yt.answers(Err(refused()))).await,
            Err(refused()),
            "errors are passed on and not kept"
        );
        cache.get("a", FRESH, yt.answers(Ok("old"))).await.unwrap();
        tokio::time::advance(FRESH * 2).await;
        let copy = cache.get("a", FRESH, yt.answers(Err(refused()))).await;
        assert_eq!(*copy.unwrap(), "old");

        // Gone for good: the copy goes too.
        let gone = || YouTubeError::NotFound("gone".into());
        let answer = cache.get("a", FRESH, yt.answers(Err(gone()))).await;
        assert_eq!(answer, Err(gone()));
        let answer = cache.get("a", FRESH, yt.answers(Err(refused()))).await;
        assert_eq!(answer, Err(refused()));

        cache.get("a", FRESH, yt.answers(Ok("old"))).await.unwrap();
        tokio::time::advance(KEEP_FOR).await;
        let answer = cache.get("a", FRESH, yt.answers(Err(refused()))).await;
        assert_eq!(answer, Err(refused()), "too old to show");
    }

    #[test]
    fn keys_cannot_be_forged_by_what_somebody_typed() {
        assert_ne!(page_key(&["a", "b", ""]), page_key(&["a", "", "b"]));
        assert_ne!(page_key(&["a\", \"b"]), page_key(&["a", "b"]));
        assert_eq!(page_key(&["a", "b"]), page_key(&["a", "b"]));
    }

    #[tokio::test(start_paused = true)]
    async fn the_least_recently_used_page_makes_room() {
        let cache = PageCache::<String>::new(2);
        let yt = Upstream::new();
        for key in ["a", "b", "a", "c"] {
            cache.get(key, FRESH, yt.answers(Ok(key))).await.unwrap();
            tokio::time::advance(Duration::from_secs(1)).await;
        }
        assert!(cache.has("a", FRESH) && cache.has("c", FRESH));
        assert!(!cache.has("b", FRESH));
        assert_eq!(lock(&cache.kept).len(), 2);
    }
}
