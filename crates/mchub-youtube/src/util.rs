//! Small shared helpers: bounded body reads, JSON parsing off the async workers and a TTL cache.

use crate::error::YouTubeError;
use bytes::{Bytes, BytesMut};
use std::collections::HashMap;
use std::hash::Hash;
use std::sync::Mutex;
use std::time::Duration;
use tokio::time::Instant;

/// JSON up to this size is parsed right away: a trip to the blocking pool would take longer.
const PARSE_INLINE_MAX: usize = 32 * 1024;

/// Read a response body, failing once it exceeds `limit` bytes.
pub async fn read_body_limited(
    mut resp: reqwest::Response,
    limit: usize,
) -> Result<Bytes, YouTubeError> {
    if let Some(len) = resp.content_length() {
        if len > limit as u64 {
            return Err(YouTubeError::Network(format!(
                "upstream body of {len} bytes exceeds the {limit} byte limit"
            )));
        }
    }
    let mut buf = BytesMut::new();
    while let Some(chunk) = resp.chunk().await? {
        if buf.len() + chunk.len() > limit {
            return Err(YouTubeError::Network(format!(
                "upstream body exceeds the {limit} byte limit"
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf.freeze())
}

/// Read a body as UTF-8 text with a size cap.
pub async fn read_text_limited(
    resp: reqwest::Response,
    limit: usize,
) -> Result<String, YouTubeError> {
    into_text(read_body_limited(resp, limit).await?)
}

/// A body as UTF-8 text, without copying it when nobody else holds it.
pub fn into_text(body: Bytes) -> Result<String, YouTubeError> {
    String::from_utf8(body.into())
        .map_err(|_| YouTubeError::Parse("upstream body is not utf-8".into()))
}

/// Parses `body` and turns the document into `T` with `read`. A `/next` answer is around a
/// megabyte of JSON; reading it on an async worker would hold up every stream that worker serves.
pub async fn read_json<T, F>(body: Bytes, read: F) -> Result<T, YouTubeError>
where
    T: Send + 'static,
    F: FnOnce(serde_json::Value) -> Result<T, YouTubeError> + Send + 'static,
{
    let small = body.len() <= PARSE_INLINE_MAX;
    let work = move || read(serde_json::from_slice(&body)?);
    if small {
        return work();
    }
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| YouTubeError::Parse(format!("reading the answer failed: {e}")))?
}

/// Set (or replace) one query parameter while preserving the raw encoding of
/// every other parameter (signed googlevideo URLs must not be re-encoded).
pub fn with_query_param(url: &url::Url, name: &str, value: &str) -> url::Url {
    let mut out = url.clone();
    let encoded_value = urlencoding::encode(value);
    let mut parts: Vec<String> = url
        .query()
        .unwrap_or_default()
        .split('&')
        .filter(|p| !p.is_empty())
        .filter(|p| p.split('=').next() != Some(name))
        .map(String::from)
        .collect();
    parts.push(format!("{name}={encoded_value}"));
    out.set_query(Some(&parts.join("&")));
    out
}

/// Remove one query parameter, preserving the raw encoding of the rest.
pub fn without_query_param(url: &url::Url, name: &str) -> url::Url {
    let mut out = url.clone();
    let parts: Vec<&str> = url
        .query()
        .unwrap_or_default()
        .split('&')
        .filter(|p| !p.is_empty())
        .filter(|p| p.split('=').next() != Some(name))
        .collect();
    let joined = parts.join("&");
    out.set_query(if joined.is_empty() {
        None
    } else {
        Some(joined.as_str())
    });
    out
}

/// Bounded in-memory cache with per-entry expiry. When full, expired entries
/// are purged first, then the entry closest to expiry is evicted.
pub struct TtlCache<K, V> {
    capacity: usize,
    inner: Mutex<HashMap<K, (Instant, V)>>,
}

impl<K: Eq + Hash + Clone, V: Clone> TtlCache<K, V> {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            inner: Mutex::new(HashMap::new()),
        }
    }

    pub fn get(&self, key: &K) -> Option<V> {
        self.get_with_left(key).map(|(value, _)| value)
    }

    /// The value and how long it is still good for.
    pub fn get_with_left(&self, key: &K) -> Option<(V, Duration)> {
        let now = Instant::now();
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match map.get(key) {
            Some((expiry, value)) if *expiry > now => Some((value.clone(), *expiry - now)),
            Some(_) => {
                map.remove(key);
                None
            }
            None => None,
        }
    }

    pub fn insert(&self, key: K, value: V, ttl: Duration) {
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.insert_locked(&mut map, key, value, ttl);
    }

    fn insert_locked(&self, map: &mut HashMap<K, (Instant, V)>, key: K, value: V, ttl: Duration) {
        let now = Instant::now();
        if !map.contains_key(&key) && map.len() >= self.capacity {
            map.retain(|_, (expiry, _)| *expiry > now);
            if map.len() >= self.capacity {
                if let Some(victim) = map
                    .iter()
                    .min_by_key(|(_, (expiry, _))| *expiry)
                    .map(|(k, _)| k.clone())
                {
                    map.remove(&victim);
                }
            }
        }
        map.insert(key, (now + ttl, value));
    }

    /// Inserts unless there is a live value already. Returns whether it did.
    pub fn insert_new(&self, key: K, value: V, ttl: Duration) -> bool {
        let now = Instant::now();
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if map.get(&key).is_some_and(|(expiry, _)| *expiry > now) {
            return false;
        }
        self.insert_locked(&mut map, key, value, ttl);
        true
    }

    /// Replaces a live value without changing when it expires. `change` returns `None` to leave
    /// it alone. Returns the new value.
    pub fn update(&self, key: &K, change: impl FnOnce(&V) -> Option<V>) -> Option<V> {
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let (_, value) = map
            .get_mut(key)
            .filter(|(expiry, _)| *expiry > Instant::now())?;
        let new = change(value)?;
        *value = new.clone();
        Some(new)
    }

    /// Takes the value out (`None` when there was none, or only an expired one).
    pub fn remove(&self, key: &K) -> Option<V> {
        let (expiry, value) = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(key)?;
        (expiry > Instant::now()).then_some(value)
    }

    /// Number of live (unexpired) entries.
    pub fn len(&self) -> usize {
        let now = Instant::now();
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|(expiry, _)| *expiry > now)
            .count()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn clear(&self) {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_param_helpers_preserve_encoding() {
        let url = url::Url::parse(
            "https://a.googlevideo.com/videoplayback?sparams=expire%2Cei&n=abc&sig=AB%3D%3D",
        )
        .unwrap();
        let replaced = with_query_param(&url, "n", "x y");
        assert_eq!(
            replaced.query(),
            Some("sparams=expire%2Cei&sig=AB%3D%3D&n=x%20y")
        );
        let removed = without_query_param(&url, "n");
        assert_eq!(removed.query(), Some("sparams=expire%2Cei&sig=AB%3D%3D"));
    }

    #[test]
    fn ttl_cache_expires_and_evicts() {
        let cache: TtlCache<&str, u32> = TtlCache::new(2);
        cache.insert("a", 1, Duration::from_secs(60));
        cache.insert("b", 2, Duration::from_secs(120));
        assert_eq!(cache.get(&"a"), Some(1));
        cache.insert("c", 3, Duration::from_secs(180));
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.get(&"a"), None, "closest-to-expiry entry evicted");
        cache.insert("d", 4, Duration::from_millis(0));
        assert_eq!(cache.get(&"d"), None);
        cache.clear();
        assert!(cache.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn ttl_cache_updates_keep_the_expiry() {
        let cache: TtlCache<&str, u32> = TtlCache::new(2);
        cache.insert("a", 1, Duration::from_secs(60));
        tokio::time::advance(Duration::from_secs(20)).await;
        assert_eq!(cache.update(&"a", |_| None), None);
        assert_eq!(cache.update(&"a", |v| Some(v + 1)), Some(2));
        assert_eq!(
            cache.get_with_left(&"a"),
            Some((2, Duration::from_secs(40)))
        );
        tokio::time::advance(Duration::from_secs(40)).await;
        assert_eq!(cache.update(&"a", |v| Some(v + 1)), None, "expired");
        assert_eq!(cache.remove(&"a"), None, "expired");
        cache.insert("b", 7, Duration::from_secs(60));
        assert_eq!(cache.remove(&"b"), Some(7));
        assert!(cache.is_empty());
    }

    #[tokio::test]
    async fn reads_json_of_any_size_and_reports_bad_documents() {
        let long = "x".repeat(PARSE_INLINE_MAX);
        for text in ["short", long.as_str()] {
            let body = Bytes::from(serde_json::json!({ "text": text }).to_string());
            let read = |v: serde_json::Value| Ok(v["text"].as_str().map(str::len));
            assert_eq!(read_json(body, read).await, Ok(Some(text.len())));
            let broken = Bytes::from(format!("{{{text}"));
            assert!(matches!(
                read_json(broken, |_| Ok(())).await,
                Err(YouTubeError::Parse(_))
            ));
        }
    }
}
