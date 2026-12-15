//! Hardened same-origin TMDB artwork proxy (`GET /api/hub/requests/image/{size}/{file}`)
//! and flat AetherFlow SVG generator for demo mode.
//!
//! Security controls (see `docs/NATIVE_REQUESTS.md` §3.4):
//! - Authenticated `AuthUser` required; rate-limited (600/min) and concurrency-capped (24/user, 192 global).
//! - `{size}` and `{file}` validated against strict allowlists (`original` and `.svg` are banned).
//! - Upstream URL constructed strictly server-side against `https://image.tmdb.org/t/p/{size}/{file}`
//!   (or `{JELLYSEERR_URL}/imageproxy/tmdb/t/p/{size}/{file}` only when explicitly configured).
//! - Redirects disabled (`state.http`), raster-only `Content-Type` allowlist + magic-byte
//!   verification (JPEG/PNG/WebP only), and hard 4 MiB cap (`MAX_TMDB_IMAGE_BYTES`).

use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::Response;
use bytes::Bytes;
use mchub_models::{is_safe_tmdb_image_file, is_safe_tmdb_image_size, MAX_TMDB_IMAGE_BYTES};
use tracing::warn;

use crate::auth::AuthUser;
use crate::error::{ApiError, ApiResult};
use crate::state::AppState;

use super::demo::{self, DemoArtworkMeta};

const DEMO_PALETTES: [(&str, &str, &str); 7] = [
    ("#818cf8", "#161936", "#25295c"), // indigo
    ("#2dd4bf", "#0d2427", "#143c40"), // teal
    ("#fbbf24", "#241d0e", "#3d3013"), // amber
    ("#fb7185", "#26121a", "#3f1c28"), // rose
    ("#38bdf8", "#0c1f2e", "#12344c"), // sky
    ("#c084fc", "#1e1433", "#332253"), // violet
    ("#34d399", "#0d241d", "#134232"), // emerald
];

const DEMO_SVG_BASE: &str = "#0a0d14";
const DEMO_SVG_FONT: &str = "Inter, system-ui, -apple-system, Segoe UI, sans-serif";

pub async fn image_handler(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
    Path((size, file)): Path<(String, String)>,
) -> ApiResult<Response> {
    crate::jellyfin::revalidate_session(&state, &mut auth, false).await?;

    if !is_safe_tmdb_image_size(&size) || !is_safe_tmdb_image_file(&file) {
        return Err(ApiError::BadRequest(
            "Invalid artwork size or filename.".to_string(),
        ));
    }

    if let Err(retry_secs) = state
        .requests
        .image_limiter
        .check_and_record(&auth.session.user.id)
    {
        return Err(ApiError::TooManyRequests(format!(
            "Too many artwork requests. Try again in {retry_secs}s."
        )));
    }

    if super::is_demo_mode(&state.config) {
        let stem = file.rsplit_once('.').map_or(file.as_str(), |(s, _)| s);
        let svg = render_demo_request_svg(&size, stem);
        return Response::builder()
            .status(StatusCode::OK)
            .header(
                header::CONTENT_TYPE,
                HeaderValue::from_static("image/svg+xml; charset=utf-8"),
            )
            .header(
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, max-age=300"),
            )
            .header(
                "cross-origin-resource-policy",
                HeaderValue::from_static("same-origin"),
            )
            .header(
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            )
            .body(Body::from(svg))
            .map_err(|e| {
                ApiError::Internal(format!("Failed to build demo artwork response: {e}"))
            });
    }

    if let Some(cached) = state.requests.cache.get_image(&size, &file) {
        return build_raster_response(cached.content_type, cached.bytes);
    }

    let _permit = state
        .requests
        .image_concurrency
        .try_acquire(&auth.session.user.id)
        .ok_or_else(|| {
            ApiError::TooManyRequests("Too many concurrent artwork downloads.".to_string())
        })?;

    let upstream_url = if state.config.requests_image_via_seerr {
        let base = state
            .config
            .jellyseerr_url
            .as_deref()
            .map(|s| s.trim_end_matches('/'))
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ApiError::ServiceUnavailable("Requests service is not configured.".to_string())
            })?;
        format!("{base}/imageproxy/tmdb/t/p/{size}/{file}")
    } else {
        format!("https://image.tmdb.org/t/p/{size}/{file}")
    };

    let mut resp = state.http.get(&upstream_url).send().await.map_err(|err| {
        warn!(error = %err.without_url(), "Failed fetching TMDB artwork upstream");
        ApiError::BadGateway("Failed to load artwork.".to_string())
    })?;

    let status = resp.status();
    if status == StatusCode::NOT_FOUND {
        return Err(ApiError::NotFound("Artwork not found.".to_string()));
    }
    if !status.is_success() {
        warn!(
            status = status.as_u16(),
            "Upstream artwork server returned non-2xx status"
        );
        return Err(ApiError::BadGateway("Failed to load artwork.".to_string()));
    }

    let claimed_mime = normalize_allowed_raster_mime(
        resp.headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
    )
    .ok_or_else(|| {
        ApiError::BadGateway("Unsupported upstream artwork content type.".to_string())
    })?;

    if resp
        .content_length()
        .is_some_and(|len| len > MAX_TMDB_IMAGE_BYTES as u64)
    {
        return Err(ApiError::PayloadTooLarge(
            "Artwork exceeds maximum allowed size.".to_string(),
        ));
    }

    let initial_cap = resp
        .content_length()
        .and_then(|len| usize::try_from(len).ok())
        .map_or(0, |len| len.min(MAX_TMDB_IMAGE_BYTES).min(128 * 1024));
    let mut buf = Vec::with_capacity(initial_cap);
    while let Some(chunk) = resp.chunk().await.map_err(|err| {
        warn!(error = %err.without_url(), "Failed streaming TMDB artwork body");
        ApiError::BadGateway("Failed reading artwork bytes.".to_string())
    })? {
        if buf.len().saturating_add(chunk.len()) > MAX_TMDB_IMAGE_BYTES {
            return Err(ApiError::PayloadTooLarge(
                "Artwork exceeds maximum allowed size.".to_string(),
            ));
        }
        buf.extend_from_slice(&chunk);
    }

    let verified_mime = validate_raster_magic_bytes(claimed_mime, &buf).ok_or_else(|| {
        ApiError::BadGateway("Upstream artwork failed raster validation.".to_string())
    })?;

    let bytes = Bytes::from(buf);
    state
        .requests
        .cache
        .put_image(&size, &file, verified_mime, bytes.clone());

    build_raster_response(verified_mime, bytes)
}

fn build_raster_response(content_type: &'static str, bytes: Bytes) -> ApiResult<Response> {
    let len = bytes.len();
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, HeaderValue::from_static(content_type))
        .header(header::CONTENT_LENGTH, len)
        .header(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, max-age=604800, immutable"),
        )
        .header(
            "cross-origin-resource-policy",
            HeaderValue::from_static("same-origin"),
        )
        .header(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        )
        .body(Body::from(bytes))
        .map_err(|e| ApiError::Internal(format!("Failed to build artwork response: {e}")))
}

/// Strictly allowlists raster MIME types (`image/jpeg`, `image/png`, `image/webp`).
/// Explicitly rejects `image/svg+xml`, HTML, and unknown binary payloads.
pub fn normalize_allowed_raster_mime(raw: Option<&str>) -> Option<&'static str> {
    let base = raw?
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match base.as_str() {
        "image/jpeg" | "image/jpg" => Some("image/jpeg"),
        "image/png" => Some("image/png"),
        "image/webp" => Some("image/webp"),
        _ => None,
    }
}

/// Verifies leading raster magic bytes match the allowlisted `claimed_mime`.
pub fn validate_raster_magic_bytes(
    claimed_mime: &'static str,
    bytes: &[u8],
) -> Option<&'static str> {
    let detected = if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        Some("image/jpeg")
    } else if bytes.len() >= 8 && &bytes[..8] == b"\x89PNG\r\n\x1a\n" {
        Some("image/png")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    };

    detected.filter(|&actual| actual == claimed_mime)
}

fn xml_escape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

fn demo_monogram(title: &str) -> String {
    let words: Vec<&str> = title
        .split_whitespace()
        .filter(|w| !matches!(w.to_ascii_lowercase().as_str(), "the" | "a" | "an" | "of"))
        .collect();
    let mut out = String::new();
    for w in words.iter().take(2) {
        if let Some(ch) = w.chars().find(|c| c.is_alphanumeric()) {
            for uc in ch.to_uppercase() {
                out.push(uc);
            }
        }
    }
    if out.is_empty() {
        for ch in title.chars().filter(|c| c.is_alphanumeric()).take(2) {
            for uc in ch.to_uppercase() {
                out.push(uc);
            }
        }
    }
    if out.is_empty() {
        "MH".to_string()
    } else {
        out
    }
}

fn demo_motif_svg(variant: u64, accent: &str, deep: &str, mid: &str) -> String {
    let base = DEMO_SVG_BASE;
    match variant % 6 {
        0 => format!(
            r##"<rect width="300" height="300" fill="{base}"/>
    <circle cx="176" cy="156" r="84" fill="{accent}" fill-opacity="0.9"/>
    <rect x="80" y="170" width="200" height="3" fill="{base}"/>
    <rect x="80" y="184" width="200" height="4" fill="{base}"/>
    <rect x="80" y="199" width="200" height="5" fill="{base}"/>
    <rect x="80" y="215" width="200" height="7" fill="{base}"/>
    <rect y="232" width="300" height="68" fill="{deep}"/>
    <rect y="232" width="300" height="1" fill="{accent}" fill-opacity="0.55"/>
    <rect y="258" width="300" height="42" fill="{mid}" fill-opacity="0.7"/>"##
        ),
        1 => format!(
            r##"<rect width="300" height="300" fill="{base}"/>
    <rect x="14" y="104" width="42" height="136" fill="{mid}"/>
    <rect x="64" y="58" width="30" height="182" fill="{deep}"/>
    <rect x="102" y="132" width="34" height="108" fill="{mid}" fill-opacity="0.7"/>
    <rect x="146" y="22" width="38" height="218" fill="{accent}" fill-opacity="0.88"/>
    <rect x="194" y="92" width="56" height="148" fill="{deep}"/>
    <rect x="258" y="150" width="28" height="90" fill="{mid}"/>
    <rect y="240" width="300" height="1" fill="{accent}" fill-opacity="0.6"/>
    <rect x="146" y="246" width="38" height="44" fill="{accent}" fill-opacity="0.16"/>
    <rect y="252" width="300" height="48" fill="{deep}" fill-opacity="0.45"/>"##
        ),
        2 => format!(
            r##"<rect width="300" height="300" fill="{base}"/>
    <rect y="149.5" width="300" height="1" fill="{accent}" fill-opacity="0.18"/>
    <rect x="149.5" width="1" height="300" fill="{accent}" fill-opacity="0.18"/>
    <circle cx="150" cy="150" r="136" fill="none" stroke="{accent}" stroke-opacity="0.16" stroke-width="1"/>
    <circle cx="150" cy="150" r="106" fill="{deep}" stroke="{accent}" stroke-opacity="0.3" stroke-width="1.5"/>
    <circle cx="150" cy="150" r="74" fill="{mid}" stroke="{accent}" stroke-opacity="0.5" stroke-width="2"/>
    <circle cx="150" cy="150" r="42" fill="{deep}"/>
    <circle cx="150" cy="150" r="18" fill="{accent}" fill-opacity="0.92"/>"##
        ),
        3 => format!(
            r##"<rect width="300" height="300" fill="{base}"/>
    <path d="M 30 300 V 140 A 120 120 0 0 1 270 140 V 300 Z" fill="{deep}"/>
    <path d="M 66 300 V 146 A 84 84 0 0 1 234 146 V 300 Z" fill="{mid}"/>
    <path d="M 104 300 V 156 A 46 46 0 0 1 196 156 V 300 Z" fill="{base}"/>
    <circle cx="150" cy="154" r="24" fill="{accent}" fill-opacity="0.9"/>
    <rect x="30" y="256" width="240" height="1" fill="{accent}" fill-opacity="0.45"/>"##
        ),
        4 => format!(
            r##"<rect width="300" height="300" fill="{base}"/>
    <polygon points="0,240 160,0 208,0 48,240" fill="{deep}"/>
    <polygon points="56,300 228,42 268,42 96,300" fill="{mid}"/>
    <polygon points="132,300 282,76 300,76 300,118 178,300" fill="{accent}" fill-opacity="0.88"/>
    <polygon points="212,300 300,168 300,214 242,300" fill="{deep}"/>
    <rect x="24" y="264" width="112" height="2" fill="{accent}" fill-opacity="0.45"/>"##
        ),
        _ => format!(
            r##"<rect width="300" height="300" fill="{base}"/>
    <rect x="24" y="24" width="252" height="252" fill="{deep}" stroke="{accent}" stroke-opacity="0.22" stroke-width="1"/>
    <rect x="60" y="60" width="180" height="180" fill="{mid}" stroke="{accent}" stroke-opacity="0.38" stroke-width="1.5"/>
    <rect x="96" y="96" width="108" height="108" fill="{base}" stroke="{accent}" stroke-opacity="0.55" stroke-width="1.5"/>
    <rect x="126" y="126" width="48" height="48" fill="{accent}" fill-opacity="0.9"/>
    <rect x="24" y="149.5" width="72" height="1" fill="{accent}" fill-opacity="0.35"/>
    <rect x="204" y="149.5" width="72" height="1" fill="{accent}" fill-opacity="0.35"/>"##
        ),
    }
}

/// Portrait (360×540) thumbnail form of the nested-squares motif: each ring takes
/// the frame's proportions, so the deep field runs edge to edge.
fn demo_thumb_rings_svg(accent: &str, deep: &str, mid: &str) -> String {
    let base = DEMO_SVG_BASE;
    format!(
        r##"<rect width="360" height="540" fill="{deep}"/>
  <rect x="54" y="81" width="252" height="378" fill="{mid}" stroke="{accent}" stroke-opacity="0.38" stroke-width="3"/>
  <rect x="102" y="153" width="156" height="234" fill="{base}" stroke="{accent}" stroke-opacity="0.55" stroke-width="3"/>
  <rect x="144" y="234" width="72" height="72" fill="{accent}" fill-opacity="0.9"/>
  <rect y="269" width="54" height="2" fill="{accent}" fill-opacity="0.35"/>
  <rect x="306" y="269" width="54" height="2" fill="{accent}" fill-opacity="0.35"/>"##
    )
}

/// Wide (960×220) banner composition of each motif, centred so 21:9 heroes from
/// tablet to desktop show it whole. Library title backdrops draw it too.
pub(crate) fn demo_banner_motif_svg(variant: u64, accent: &str, deep: &str, mid: &str) -> String {
    let base = DEMO_SVG_BASE;
    match variant % 6 {
        0 => format!(
            r##"<rect width="960" height="220" fill="{base}"/>
  <rect y="162" width="960" height="58" fill="{deep}" fill-opacity="0.78"/>
  <rect y="188" width="960" height="32" fill="{mid}" fill-opacity="0.55"/>
  <rect x="120" y="111.5" width="240" height="1" fill="{accent}" fill-opacity="0.22"/>
  <rect x="600" y="111.5" width="240" height="1" fill="{accent}" fill-opacity="0.22"/>
  <circle cx="480" cy="112" r="64" fill="{accent}" fill-opacity="0.88"/>
  <rect x="396" y="124" width="168" height="3" fill="{base}"/>
  <rect x="396" y="135" width="168" height="4" fill="{base}"/>
  <rect x="396" y="147" width="168" height="5" fill="{base}"/>
  <rect y="162" width="960" height="1" fill="{accent}" fill-opacity="0.5"/>"##
        ),
        1 => format!(
            r##"<rect width="960" height="220" fill="{base}"/>
  <rect y="168" width="960" height="52" fill="{deep}" fill-opacity="0.6"/>
  <rect x="330" y="92" width="34" height="76" fill="{mid}" fill-opacity="0.75"/>
  <rect x="374" y="64" width="28" height="104" fill="{deep}"/>
  <rect x="412" y="102" width="32" height="66" fill="{mid}" fill-opacity="0.65"/>
  <rect x="456" y="30" width="48" height="138" fill="{accent}" fill-opacity="0.88"/>
  <rect x="516" y="74" width="42" height="94" fill="{deep}"/>
  <rect x="568" y="98" width="30" height="70" fill="{mid}" fill-opacity="0.75"/>
  <rect x="608" y="118" width="24" height="50" fill="{deep}" fill-opacity="0.85"/>
  <rect y="168" width="960" height="1" fill="{accent}" fill-opacity="0.55"/>
  <rect x="456" y="174" width="48" height="34" fill="{accent}" fill-opacity="0.16"/>"##
        ),
        2 => format!(
            r##"<rect width="960" height="220" fill="{base}"/>
  <rect y="109.5" width="960" height="1" fill="{accent}" fill-opacity="0.18"/>
  <rect x="479.5" y="0" width="1" height="220" fill="{accent}" fill-opacity="0.18"/>
  <circle cx="480" cy="110" r="102" fill="none" stroke="{accent}" stroke-opacity="0.16" stroke-width="1"/>
  <circle cx="480" cy="110" r="78" fill="{deep}" stroke="{accent}" stroke-opacity="0.3" stroke-width="1.5"/>
  <circle cx="480" cy="110" r="54" fill="{mid}" stroke="{accent}" stroke-opacity="0.5" stroke-width="2"/>
  <circle cx="480" cy="110" r="30" fill="{deep}"/>
  <circle cx="480" cy="110" r="13" fill="{accent}" fill-opacity="0.92"/>"##
        ),
        3 => format!(
            r##"<rect width="960" height="220" fill="{base}"/>
  <rect y="184" width="960" height="36" fill="{deep}" fill-opacity="0.55"/>
  <path d="M 398.4 220 V 128.2 A 81.6 81.6 0 0 1 561.6 128.2 V 220 Z" fill="{deep}"/>
  <path d="M 422.2 220 V 131.6 A 57.8 57.8 0 0 1 537.8 131.6 V 220 Z" fill="{mid}"/>
  <path d="M 447.7 220 V 138.4 A 32.3 32.3 0 0 1 512.3 138.4 V 220 Z" fill="{base}"/>
  <circle cx="480" cy="136.7" r="17" fill="{accent}" fill-opacity="0.9"/>
  <rect x="240" y="184" width="480" height="1" fill="{accent}" fill-opacity="0.45"/>"##
        ),
        4 => format!(
            r##"<rect width="960" height="220" fill="{base}"/>
  <polygon points="260,220 406,0 456,0 310,220" fill="{deep}"/>
  <polygon points="348,220 494,0 536,0 390,220" fill="{mid}"/>
  <polygon points="434,220 580,0 618,0 472,220" fill="{accent}" fill-opacity="0.86"/>
  <polygon points="522,220 668,0 704,0 558,220" fill="{deep}"/>
  <rect x="180" y="188" width="600" height="1" fill="{accent}" fill-opacity="0.35"/>"##
        ),
        _ => format!(
            r##"<rect width="960" height="220" fill="{base}"/>
  <rect y="109.5" width="960" height="1" fill="{accent}" fill-opacity="0.22"/>
  <rect x="392" y="22" width="176" height="176" fill="{deep}" stroke="{accent}" stroke-opacity="0.24" stroke-width="1"/>
  <rect x="418" y="48" width="124" height="124" fill="{mid}" stroke="{accent}" stroke-opacity="0.4" stroke-width="1.5"/>
  <rect x="444" y="74" width="72" height="72" fill="{base}" stroke="{accent}" stroke-opacity="0.55" stroke-width="1.5"/>
  <rect x="464" y="94" width="32" height="32" fill="{accent}" fill-opacity="0.9"/>"##
        ),
    }
}

/// Renders strictly flat (zero gradients, zero filters, zero scripts) AetherFlow artwork
/// for demo mode requests posters, backdrops, and cast portraits.
pub fn render_demo_request_svg(size: &str, stem: &str) -> String {
    let seed = stem.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |acc, b| {
        (acc ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
    });
    let fallback_meta = DemoArtworkMeta {
        title: "McHub Requests",
        subtitle: "DEMO",
        badge: "DEMO",
        palette_idx: usize::try_from(seed % DEMO_PALETTES.len() as u64).unwrap_or(0),
        motif_variant: (seed >> 8) % 6,
        is_wide: matches!(size, "w780" | "w1280"),
        is_cast: stem.starts_with("cast_"),
    };
    let meta = demo::demo_artwork_meta(stem).unwrap_or(fallback_meta);
    let (accent, deep, mid) = DEMO_PALETTES[meta.palette_idx % DEMO_PALETTES.len()];
    let base = DEMO_SVG_BASE;
    let font = DEMO_SVG_FONT;
    let title_esc = xml_escape(meta.title);

    if meta.is_cast {
        let monogram = xml_escape(&demo_monogram(meta.title));
        return format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 240 240" width="240" height="240">
  <title>{title_esc}</title>
  <rect width="240" height="240" fill="{base}"/>
  <rect x="16" y="16" width="208" height="208" rx="12" fill="{deep}" stroke="{accent}" stroke-opacity="0.28"/>
  <circle cx="120" cy="108" r="52" fill="{mid}" stroke="{accent}" stroke-opacity="0.55" stroke-width="1.5"/>
  <text x="120" y="124" text-anchor="middle" fill="{accent}" font-family="{font}" font-size="42" font-weight="600">{monogram}</text>
  <rect x="92" y="182" width="56" height="2" fill="{accent}" fill-opacity="0.5"/>
</svg>"##
        );
    }

    if meta.is_wide || matches!(size, "w780" | "w1280") {
        let banner_motif = demo_banner_motif_svg(meta.motif_variant, accent, deep, mid);
        format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 960 220" width="960" height="220">
  <title>{title_esc}</title>
  {banner_motif}
</svg>"##
        )
    } else if matches!(size, "w92" | "w154") {
        // Thumbnail renditions (queue rows) drop the monogram, which would shrink
        // to ~8px text at 56px wide: the motif alone fills the frame, its middle
        // scaled past the frame's height and centred (the sides cropped), so no
        // band of bare base colour sits above or below it like a letterbox. The
        // nested-squares motif is redrawn in the frame's 2:3 proportions instead:
        // cropped, its rings would cross the frame as horizontal bands.
        let art = if meta.motif_variant % 6 == 5 {
            demo_thumb_rings_svg(accent, deep, mid)
        } else {
            let motif = demo_motif_svg(meta.motif_variant, accent, deep, mid);
            format!(
                r##"<g transform="translate(-150 -60) scale(2.2)">
    {motif}
  </g>"##
            )
        };
        format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 360 540" width="360" height="540">
  <title>{title_esc}</title>
  <rect width="360" height="540" fill="{base}"/>
  {art}
</svg>"##
        )
    } else {
        let motif = demo_motif_svg(meta.motif_variant, accent, deep, mid);
        let monogram = xml_escape(&demo_monogram(meta.title));
        let (w, h) = (360, 540);
        format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {w} {h}" width="{w}" height="{h}">
  <title>{title_esc}</title>
  <rect width="{w}" height="{h}" fill="{base}"/>
  <rect x="0" y="376" width="{w}" height="164" fill="{deep}" fill-opacity="0.55"/>
  <rect x="24" y="376" width="312" height="1" fill="{accent}" fill-opacity="0.24"/>
  <g transform="translate(24 38) scale(1.04)">
    {motif}
  </g>
  <text x="180" y="466" text-anchor="middle" fill="{accent}" fill-opacity="0.92" font-family="{font}" font-size="58" font-weight="600" letter-spacing="-0.02em">{monogram}</text>
  <rect x="152" y="488" width="56" height="2" fill="{accent}" fill-opacity="0.55"/>
</svg>"##
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raster_mime_allowlist_blocks_svg_and_html() {
        assert_eq!(
            normalize_allowed_raster_mime(Some("image/jpeg; charset=binary")),
            Some("image/jpeg")
        );
        assert_eq!(
            normalize_allowed_raster_mime(Some("image/png")),
            Some("image/png")
        );
        assert_eq!(
            normalize_allowed_raster_mime(Some("image/webp")),
            Some("image/webp")
        );
        assert_eq!(normalize_allowed_raster_mime(Some("image/svg+xml")), None);
        assert_eq!(normalize_allowed_raster_mime(Some("text/html")), None);
        assert_eq!(normalize_allowed_raster_mime(None), None);
    }

    #[test]
    fn magic_byte_validator_enforces_matching_raster_signatures() {
        let jpeg = [0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        let png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";
        let webp = b"RIFF\x24\x00\x00\x00WEBPVP8 ";
        let svg_masquerade = b"<svg xmlns='http://www.w3.org/2000/svg'></svg>";

        assert_eq!(
            validate_raster_magic_bytes("image/jpeg", &jpeg),
            Some("image/jpeg")
        );
        assert_eq!(
            validate_raster_magic_bytes("image/png", png),
            Some("image/png")
        );
        assert_eq!(
            validate_raster_magic_bytes("image/webp", webp),
            Some("image/webp")
        );
        // Mismatched claimed MIME vs actual bytes must fail.
        assert_eq!(validate_raster_magic_bytes("image/jpeg", png), None);
        assert_eq!(
            validate_raster_magic_bytes("image/jpeg", svg_masquerade),
            None
        );
        assert_eq!(
            validate_raster_magic_bytes("image/png", &[0x89, b'P']),
            None
        );
    }

    #[test]
    fn demo_thumbnail_posters_keep_the_motif_without_text() {
        for size in ["w92", "w154"] {
            let svg = render_demo_request_svg(size, "demo_dune2");
            assert!(svg.contains("viewBox=\"0 0 360 540\""), "{size}: 2:3 frame");
            assert!(
                !svg.contains("<text"),
                "{size}: thumbnails carry no monogram"
            );
            assert!(!svg.contains("<script"));
        }
    }

    #[test]
    fn demo_svg_artwork_is_strictly_flat_clean_and_script_free() {
        for (size, stem, expected_viewbox) in [
            ("w342", "demo_dune2", "viewBox=\"0 0 360 540\""),
            ("w342", "demo_sinners", "viewBox=\"0 0 360 540\""),
            ("w342", "demo_severance", "viewBox=\"0 0 360 540\""),
            ("w342", "demo_28years", "viewBox=\"0 0 360 540\""),
            ("w780", "demo_dune2_bd", "viewBox=\"0 0 960 220\""),
            ("w1280", "demo_severance_bd", "viewBox=\"0 0 960 220\""),
            ("w780", "demo_28years_bd", "viewBox=\"0 0 960 220\""),
            ("w1280", "demo_wildrobot_bd", "viewBox=\"0 0 960 220\""),
            ("w1280", "demo_andor_bd", "viewBox=\"0 0 960 220\""),
            ("w1280", "demo_silo_bd", "viewBox=\"0 0 960 220\""),
            ("w780", "demo_unknown_banner", "viewBox=\"0 0 960 220\""),
            ("w185", "cast_chalamet", "viewBox=\"0 0 240 240\""),
        ] {
            let svg = render_demo_request_svg(size, stem);
            assert!(svg.starts_with("<svg "), "{stem}: expected <svg root");
            assert!(
                svg.contains(expected_viewbox),
                "{stem} ({size}): expected {expected_viewbox}"
            );
            assert!(!svg.contains("linearGradient"));
            assert!(!svg.contains("radialGradient"));
            assert!(!svg.contains("<filter"));
            assert!(!svg.contains("<script"));

            // No baked-in top-left micro badges or year subtitles.
            for forbidden in [
                ">4K<",
                ">HD<",
                ">SERIES<",
                ">UPCOMING<",
                ">MOVIE<",
                ">BLOCKED<",
                ">DEMO<",
                ">CAST<",
                ">2022<",
                ">2024<",
                ">2025<",
                ">2026<",
                "font-size=\"11\"",
            ] {
                assert!(
                    !svg.contains(forbidden),
                    "{stem} ({size}) must not contain baked-in badge/year marker {forbidden}"
                );
            }

            if expected_viewbox == "viewBox=\"0 0 960 220\"" {
                // Wide banners must be pure flat geometric artwork with no inset frame or text.
                assert!(
                    !svg.contains("<text"),
                    "{stem} ({size}): wide banner must not render text"
                );
                assert!(
                    !svg.contains("rx=\"6\""),
                    "{stem} ({size}): wide banner must not include perimeter inset frame"
                );
            } else if expected_viewbox == "viewBox=\"0 0 360 540\"" {
                // 2:3 posters render only a single centered monogram <text> element.
                assert_eq!(
                    svg.matches("<text ").count(),
                    1,
                    "{stem} ({size}): poster should contain exactly one monogram <text>"
                );
                assert!(
                    svg.contains("text-anchor=\"middle\""),
                    "{stem} ({size}): poster monogram should be centered"
                );
            }
        }
    }
}
