//! `GET /img/{kind}/{id}?sig=...`: cookie-free signed images, fetched once and kept on disk.
//!
//! The signature covers the kind and the id. What may be asked for beyond that (`q`, `Accept`)
//! only picks one of a few fixed renditions of the same picture.

use super::cache::ThumbDiskCache;
use super::flights::Flights;
use super::{
    decode_remote_img_ref, demo, verify_img_sig, IMG_KIND_DEMO_AVATAR, IMG_KIND_DEMO_BANNER,
    IMG_KIND_REMOTE, IMG_KIND_VIDEO,
};
use crate::error::ApiError;
use crate::state::AppState;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use futures::StreamExt;
use mchub_models::is_valid_yt_video_id;
use mchub_youtube::util::TtlCache;
use mchub_youtube::validate_yt_image_url;
use serde::Deserialize;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;

/// Remote image types the image proxy relays (SVG is never accepted from upstream).
pub const IMG_MIME_ALLOWLIST: [&str; 4] = ["image/jpeg", "image/webp", "image/png", "image/avif"];
/// Largest proxied remote image.
pub const MAX_PROXIED_IMAGE_BYTES: usize = 4 * 1024 * 1024;
const IMAGE_FETCH_TIMEOUT: Duration = Duration::from_secs(10);
/// Downloads at the same time, over everybody.
const MAX_DOWNLOADS: usize = 32;
/// A rendition YouTube does not have is not asked for again for this long. Not forever: the large
/// ones appear a while after the upload.
const MISSING_FOR: Duration = Duration::from_secs(60 * 60);
const MAX_MISSING: usize = 4_096;
const SVG_CSP: &str = "default-src 'none'; style-src 'unsafe-inline'; sandbox";
const IMMUTABLE_IMG_CACHE: &str = "public, max-age=604800, immutable";

#[derive(Clone, Debug, PartialEq, Eq)]
struct Image {
    bytes: Bytes,
    mime: &'static str,
}

/// An image, or the status to answer with.
type Fetched = Result<Image, u16>;

/// One place an image can come from.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Rendition {
    cache_key: String,
    url: String,
}

pub struct ImageProxy {
    running: Flights<Fetched>,
    missing: TtlCache<String, ()>,
    downloads: Arc<Semaphore>,
}

impl Default for ImageProxy {
    fn default() -> Self {
        Self {
            running: Flights::default(),
            missing: TtlCache::new(MAX_MISSING),
            downloads: Arc::new(Semaphore::new(MAX_DOWNLOADS)),
        }
    }
}

impl ImageProxy {
    /// The image from disk or from `fetch`. Everybody asking meanwhile shares one download, and
    /// nobody waits for it to be written down.
    async fn load<F, Fut>(&self, disk: &ThumbDiskCache, wanted: Rendition, fetch: F) -> Fetched
    where
        F: FnOnce(String) -> Fut + Send + 'static,
        Fut: Future<Output = Fetched> + Send,
    {
        let Rendition { cache_key, url } = wanted;
        let disk = disk.clone();
        let downloads = Arc::clone(&self.downloads);
        let key = cache_key.clone();
        self.running
            .run(&key, move |answer| async move {
                let stored = disk.get(&cache_key).await;
                if let Some((bytes, mime)) =
                    stored.and_then(|bytes| sniff_image_mime(&bytes).map(|mime| (bytes, mime)))
                {
                    return answer.send(Ok(Image { bytes, mime }));
                }
                let fetched = match downloads.acquire().await {
                    Ok(_turn) => fetch(url).await,
                    Err(_) => Err(502),
                };
                answer.send(fetched.clone());
                if let Ok(image) = fetched {
                    if let Err(err) = disk.put(&cache_key, image.bytes).await {
                        tracing::debug!(error = %err, "Failed to cache proxied image");
                    }
                }
            })
            .await
            .unwrap_or(Err(502))
    }

    /// The first of `renditions` that can be had. A download that fails says nothing about the
    /// others, which may even be on disk.
    async fn first_of<F, Fut>(
        &self,
        disk: &ThumbDiskCache,
        renditions: Vec<Rendition>,
        fetch: F,
    ) -> Fetched
    where
        F: Fn(String) -> Fut + Clone + Send + 'static,
        Fut: Future<Output = Fetched> + Send,
    {
        let mut failed = 404;
        for rendition in renditions {
            if self.missing.get(&rendition.cache_key).is_some() {
                continue;
            }
            let key = rendition.cache_key.clone();
            match self.load(disk, rendition, fetch.clone()).await {
                Err(404) => self.missing.insert(key, (), MISSING_FOR),
                Err(status) => failed = status,
                found => return found,
            }
        }
        Err(failed)
    }
}

/// Where to look for a video's thumbnail, best first. WebP is a quarter to a third smaller, but
/// some videos only have JPEGs, and small or old ones have no large size.
fn video_renditions(id: &str, quality: Option<&str>, webp: bool) -> Vec<Rendition> {
    let sizes: &[&str] = match quality.map(str::trim) {
        Some("sd") => &["sd", "hq"],
        Some("hq") => &["hq"],
        Some("maxres") => &["maxres", "hq"],
        _ => &["mq"],
    };
    let mut out = Vec::with_capacity(sizes.len() * 2);
    for size in sizes {
        if webp {
            out.push(Rendition {
                cache_key: format!("vi_webp/{id}/{size}"),
                url: format!("https://i.ytimg.com/vi_webp/{id}/{size}default.webp"),
            });
        }
        out.push(Rendition {
            cache_key: format!("vi/{id}/{size}"),
            url: format!("https://i.ytimg.com/vi/{id}/{size}default.jpg"),
        });
    }
    out
}

fn accepts_webp(headers: &HeaderMap) -> bool {
    headers
        .get_all(header::ACCEPT)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|v| v.contains("image/webp"))
}

#[derive(Debug, Default, Deserialize)]
pub struct ImageQuery {
    #[serde(default)]
    pub sig: Option<String>,
    #[serde(default)]
    pub q: Option<String>,
}

/// Magic-byte sniffing for the remote image allowlist.
pub fn sniff_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else if bytes.len() >= 12
        && &bytes[4..8] == b"ftyp"
        && matches!(&bytes[8..12], b"avif" | b"avis")
    {
        Some("image/avif")
    } else {
        None
    }
}

fn image_response(image: Image) -> Response {
    let mut resp = (StatusCode::OK, image.bytes).into_response();
    let h = resp.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(image.mime));
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(IMMUTABLE_IMG_CACHE),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    resp
}

fn svg_response(svg: String) -> Response {
    let mut resp = (StatusCode::OK, svg).into_response();
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("image/svg+xml"),
    );
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(IMMUTABLE_IMG_CACHE),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(SVG_CSP),
    );
    resp
}

async fn fetch_remote_image(http: reqwest::Client, upstream: String) -> Fetched {
    let resp = http
        .get(upstream)
        .header("Accept", "image/avif,image/webp,image/png,image/jpeg")
        .timeout(IMAGE_FETCH_TIMEOUT)
        .send()
        .await
        .map_err(|_| 502u16)?;
    let status = resp.status();
    if status == reqwest::StatusCode::NOT_FOUND {
        return Err(404);
    }
    if !status.is_success() {
        return Err(502);
    }
    let declared = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .map(|v| v.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if !IMG_MIME_ALLOWLIST.contains(&declared.as_str()) {
        return Err(502);
    }
    if resp
        .content_length()
        .is_some_and(|len| len > MAX_PROXIED_IMAGE_BYTES as u64)
    {
        return Err(502);
    }
    let mut buf = Vec::new();
    let mut body = resp.bytes_stream();
    while let Some(item) = body.next().await {
        let chunk = item.map_err(|_| 502u16)?;
        if buf.len() + chunk.len() > MAX_PROXIED_IMAGE_BYTES {
            return Err(502);
        }
        buf.extend_from_slice(&chunk);
    }
    let mime = sniff_image_mime(&buf).ok_or(502u16)?;
    Ok(Image {
        bytes: Bytes::from(buf),
        mime,
    })
}

fn image_error(status: u16) -> Response {
    match status {
        404 => ApiError::NotFound("Image not found".into()).into_response(),
        _ => ApiError::BadGateway("Image unavailable".into()).into_response(),
    }
}

/// `GET /api/hub/tube/img/{kind}/{id}?sig=...[&q=mq|sd|hq|maxres]`: cookie-free signed images.
pub async fn image_handler(
    State(state): State<Arc<AppState>>,
    Path((kind, id)): Path<(String, String)>,
    Query(query): Query<ImageQuery>,
    headers: HeaderMap,
) -> Response {
    let sig = query.sig.as_deref().unwrap_or_default();
    if sig.is_empty() || !verify_img_sig(&state.crypto, &kind, &id, sig) {
        return ApiError::Forbidden("Invalid image signature".into()).into_response();
    }
    let tube = &state.tube;
    let http = tube.engine.media_http().clone();
    let fetch = move |url| fetch_remote_image(http.clone(), url);
    match kind.as_str() {
        IMG_KIND_DEMO_AVATAR | IMG_KIND_DEMO_BANNER => match demo::demo_image_svg(&kind, &id) {
            Some(svg) => svg_response(svg),
            None => ApiError::NotFound("Image not found".into()).into_response(),
        },
        IMG_KIND_VIDEO => {
            if !is_valid_yt_video_id(&id) {
                return ApiError::BadRequest("Invalid YouTube video id".into()).into_response();
            }
            if demo::is_demo_video(&id) {
                return match demo::demo_image_svg(&kind, &id) {
                    Some(svg) => svg_response(svg),
                    None => ApiError::NotFound("Image not found".into()).into_response(),
                };
            }
            let renditions = video_renditions(&id, query.q.as_deref(), accepts_webp(&headers));
            if renditions
                .iter()
                .any(|r| validate_yt_image_url(&r.url).is_err())
            {
                return ApiError::BadRequest("Invalid image".into()).into_response();
            }
            let mut resp = tube
                .images
                .first_of(&tube.thumbs, renditions, fetch)
                .await
                .map_or_else(image_error, image_response);
            resp.headers_mut()
                .insert(header::VARY, HeaderValue::from_static("accept"));
            resp
        }
        IMG_KIND_REMOTE => {
            let Some(upstream) = decode_remote_img_ref(&id) else {
                return ApiError::BadRequest("Invalid image reference".into()).into_response();
            };
            let wanted = Rendition {
                cache_key: format!("r/{upstream}"),
                url: upstream,
            };
            tube.images
                .first_of(&tube.thumbs, vec![wanted], fetch)
                .await
                .map_or_else(image_error, image_response)
        }
        _ => ApiError::NotFound("Image not found".into()).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    const JPEG: &[u8] = &[0xFF, 0xD8, 0xFF, 0xE0];
    const ID: &str = "dQw4w9WgXcQ";

    #[test]
    fn sniffs_allowlisted_images_only() {
        assert_eq!(sniff_image_mime(JPEG), Some("image/jpeg"));
        assert_eq!(
            sniff_image_mime(b"\x89PNG\r\n\x1a\nrest"),
            Some("image/png")
        );
        assert_eq!(
            sniff_image_mime(b"RIFF\0\0\0\0WEBPVP8 "),
            Some("image/webp")
        );
        assert_eq!(
            sniff_image_mime(b"\0\0\0\x1cftypavif\0\0"),
            Some("image/avif")
        );
        assert_eq!(
            sniff_image_mime(b"<svg xmlns='http://www.w3.org/2000/svg'/>"),
            None
        );
    }

    #[test]
    fn renditions_are_fixed_and_end_with_one_every_video_has() {
        let urls = |q, webp| -> Vec<String> {
            video_renditions(ID, q, webp)
                .into_iter()
                .map(|r| {
                    assert!(validate_yt_image_url(&r.url).is_ok(), "{}", r.url);
                    r.url.replace("https://i.ytimg.com/", "").replace(ID, "id")
                })
                .collect()
        };
        assert_eq!(urls(None, false), ["vi/id/mqdefault.jpg"]);
        assert_eq!(
            urls(Some("mq"), true),
            ["vi_webp/id/mqdefault.webp", "vi/id/mqdefault.jpg"]
        );
        assert_eq!(
            urls(Some("sd"), true),
            [
                "vi_webp/id/sddefault.webp",
                "vi/id/sddefault.jpg",
                "vi_webp/id/hqdefault.webp",
                "vi/id/hqdefault.jpg"
            ]
        );
        assert_eq!(
            urls(Some("maxres"), false),
            ["vi/id/maxresdefault.jpg", "vi/id/hqdefault.jpg"]
        );
        assert_eq!(urls(Some("../../x"), false), ["vi/id/mqdefault.jpg"]);
    }

    #[test]
    fn webp_only_for_browsers_that_ask_for_it() {
        let mut headers = HeaderMap::new();
        assert!(!accepts_webp(&headers));
        headers.insert(header::ACCEPT, HeaderValue::from_static("*/*"));
        assert!(!accepts_webp(&headers));
        headers.insert(
            header::ACCEPT,
            HeaderValue::from_static("image/avif,image/webp,*/*;q=0.8"),
        );
        assert!(accepts_webp(&headers));
    }

    #[tokio::test]
    async fn one_download_per_image_and_missing_sizes_are_remembered() {
        let dir = tempfile::tempdir().unwrap();
        let disk = ThumbDiskCache::open(dir.path()).unwrap();
        let images = ImageProxy::default();
        let asked = Arc::new(Mutex::new(Vec::<String>::new()));
        let log = Arc::clone(&asked);
        // Only the small sizes exist.
        let fetch = move |url: String| {
            log.lock().unwrap().push(url.clone());
            async move {
                tokio::task::yield_now().await;
                if url.contains("sddefault") {
                    return Err(404);
                }
                Ok(Image {
                    bytes: Bytes::from_static(JPEG),
                    mime: "image/jpeg",
                })
            }
        };
        let taken = || std::mem::take(&mut *asked.lock().unwrap()).len();

        let mq = || video_renditions(ID, None, false);
        let (a, b, c) = tokio::join!(
            images.first_of(&disk, mq(), fetch.clone()),
            images.first_of(&disk, mq(), fetch.clone()),
            images.first_of(&disk, mq(), fetch.clone())
        );
        assert!(a.is_ok() && a == b && b == c);
        assert_eq!(taken(), 1);

        let sd = || video_renditions(ID, Some("sd"), false);
        assert!(images.first_of(&disk, sd(), fetch.clone()).await.is_ok());
        assert_eq!(taken(), 2, "the large size, then the one below");

        // The answer does not wait for the disk, so give the writer a moment.
        let mut stored = None;
        for _ in 0..200 {
            stored = disk.get(&format!("vi/{ID}/hq")).await;
            if stored.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(stored.as_deref(), Some(JPEG));
        assert!(images.first_of(&disk, sd(), fetch.clone()).await.is_ok());
        assert_eq!(taken(), 0, "from disk, without asking for the missing one");
    }

    #[tokio::test]
    async fn a_failed_download_leaves_the_other_renditions() {
        let dir = tempfile::tempdir().unwrap();
        let disk = ThumbDiskCache::open(dir.path()).unwrap();
        let jpeg = Bytes::from_static(JPEG);
        disk.put(&format!("vi/{ID}/mq"), jpeg).await.unwrap();
        let images = ImageProxy::default();
        let down = |_| async { Err(502) };
        let mq = video_renditions(ID, None, true);
        let shown = images.first_of(&disk, mq, down).await;
        assert_eq!(shown.map(|image| image.mime), Ok("image/jpeg"));

        // One size does not exist and the other cannot be fetched: that may pass.
        let no_sd = |url: String| async move { Err(if url.contains("/sd") { 404 } else { 502 }) };
        let sd = video_renditions(ID, Some("sd"), true);
        assert_eq!(images.first_of(&disk, sd, no_sd).await, Err(502));
    }

    #[tokio::test]
    async fn a_failed_download_is_tried_again() {
        let dir = tempfile::tempdir().unwrap();
        let disk = ThumbDiskCache::open(dir.path()).unwrap();
        let images = ImageProxy::default();
        let one = || video_renditions(ID, None, false);
        let failed = images.first_of(&disk, one(), |_| async { Err(502) }).await;
        assert_eq!(failed, Err(502));
        let image = Image {
            bytes: Bytes::from_static(JPEG),
            mime: "image/jpeg",
        };
        let again = image.clone();
        let fetched = images
            .first_of(&disk, one(), move |_| {
                let image = again.clone();
                async move { Ok(image) }
            })
            .await;
        assert_eq!(fetched, Ok(image));
    }
}
