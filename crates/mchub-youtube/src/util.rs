//! Small shared helpers: bounded body reads and a TTL cache.

use crate::error::YouTubeError;
use bytes::{Bytes, BytesMut};
use std::collections::HashMap;
use std::hash::Hash;
use std::sync::Mutex;
use std::time::{Duration, Instant};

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
    let bytes = read_body_limited(resp, limit).await?;
    String::from_utf8(bytes.to_vec())
        .map_err(|_| YouTubeError::Parse("upstream body is not utf-8".into()))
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
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match map.get(key) {
            Some((expiry, value)) if *expiry > Instant::now() => Some(value.clone()),
            Some(_) => {
                map.remove(key);
                None
            }
            None => None,
        }
    }

    pub fn insert(&self, key: K, value: V, ttl: Duration) {
        let now = Instant::now();
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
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

    pub fn remove(&self, key: &K) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(key);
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
}
