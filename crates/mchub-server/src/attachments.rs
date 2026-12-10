use std::fs;
use std::path::PathBuf;

use mchub_models::MAX_SCREENSHOT_BYTES;

use crate::{
    config::Config,
    error::{ApiError, ApiResult},
};

pub const DEMO_TV_ERROR_SENTINEL: &str = "__demo_tv_error__";

#[derive(Clone, Debug)]
pub struct SanitizedScreenshot {
    pub bytes: Vec<u8>,
    pub content_type: &'static str,
    pub extension: &'static str,
    pub width: u32,
    pub height: u32,
}

/// Validates magic bytes + container structure + dimensions (1..=8192), strips image metadata
/// (PNG text/EXIF/time chunks, JPEG APP1..15/COM segments, WebP EXIF/XMP chunks), and returns
/// clean raster bytes. Rejects SVGs, HTML, truncated files, and oversized payloads.
pub fn sanitize_screenshot(raw: &[u8]) -> ApiResult<SanitizedScreenshot> {
    if raw.len() > MAX_SCREENSHOT_BYTES {
        return Err(ApiError::PayloadTooLarge(format!(
            "Screenshot must be {} MiB or smaller",
            MAX_SCREENSHOT_BYTES / (1024 * 1024)
        )));
    }
    if raw.len() < 16 {
        return Err(ApiError::BadRequest(
            "Uploaded file is too small to be a valid image".into(),
        ));
    }

    if raw.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return sanitize_png(raw);
    }
    if raw.starts_with(&[0xFF, 0xD8]) {
        return sanitize_jpeg(raw);
    }
    if raw.len() >= 12 && &raw[0..4] == b"RIFF" && &raw[8..12] == b"WEBP" {
        return sanitize_webp(raw);
    }

    Err(ApiError::BadRequest(
        "Only PNG, JPEG, and WebP screenshot images are supported".into(),
    ))
}

pub fn save_issue_screenshot(
    config: &Config,
    issue_id: &str,
    sanitized: &SanitizedScreenshot,
) -> ApiResult<String> {
    let dir = config.issue_uploads_dir();
    fs::create_dir_all(&dir).map_err(|e| {
        ApiError::Internal(format!(
            "Failed to prepare screenshot storage directory: {e}"
        ))
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
    }

    let safe_id: String = issue_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(64)
        .collect();
    let prefix = if safe_id.is_empty() {
        "issue"
    } else {
        &safe_id
    };
    let filename = format!("{prefix}-{}.{}", uuid::Uuid::new_v4(), sanitized.extension);
    let tmp_path = dir.join(format!("{filename}.tmp"));
    let final_path = dir.join(&filename);

    fs::write(&tmp_path, &sanitized.bytes)
        .map_err(|e| ApiError::Internal(format!("Failed to write screenshot: {e}")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600)) {
            let _ = fs::remove_file(&tmp_path);
            return Err(ApiError::Internal(format!(
                "Failed to lock screenshot permissions: {e}"
            )));
        }
    }
    if let Err(e) = fs::rename(&tmp_path, &final_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(ApiError::Internal(format!(
            "Failed to finalize screenshot upload: {e}"
        )));
    }

    Ok(filename)
}

pub fn read_issue_screenshot(config: &Config, stored_name: &str) -> ApiResult<Vec<u8>> {
    if stored_name == DEMO_TV_ERROR_SENTINEL {
        return Ok(render_demo_tv_error_png());
    }
    let path = safe_stored_path(config, stored_name)?;
    fs::read(&path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            ApiError::NotFound("Screenshot file no longer exists".into())
        } else {
            ApiError::Internal(format!("Failed to read screenshot: {e}"))
        }
    })
}

pub fn delete_issue_screenshot_file(config: &Config, stored_name: &str) {
    if stored_name == DEMO_TV_ERROR_SENTINEL {
        return;
    }
    if let Ok(path) = safe_stored_path(config, stored_name) {
        let _ = fs::remove_file(path);
    }
}

fn safe_stored_path(config: &Config, stored_name: &str) -> ApiResult<PathBuf> {
    let valid = !stored_name.is_empty()
        && stored_name != "."
        && stored_name != ".."
        && !stored_name.contains('/')
        && !stored_name.contains('\\')
        && stored_name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if !valid {
        return Err(ApiError::BadRequest("Invalid screenshot reference".into()));
    }
    Ok(config.issue_uploads_dir().join(stored_name))
}

fn sanitize_png(raw: &[u8]) -> ApiResult<SanitizedScreenshot> {
    const SIG: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    let mut pos = 8usize;
    let mut out = Vec::with_capacity(raw.len());
    out.extend_from_slice(&SIG);

    let mut width = 0u32;
    let mut height = 0u32;
    let mut saw_ihdr = false;
    let mut saw_idat = false;
    let mut saw_iend = false;

    while pos + 12 <= raw.len() {
        let len = u32::from_be_bytes([raw[pos], raw[pos + 1], raw[pos + 2], raw[pos + 3]]) as usize;
        let chunk_type = &raw[pos + 4..pos + 8];
        let data_start = pos + 8;
        let Some(data_end) = data_start.checked_add(len) else {
            return Err(ApiError::BadRequest("Corrupt PNG chunk length".into()));
        };
        let Some(crc_end) = data_end.checked_add(4) else {
            return Err(ApiError::BadRequest("Truncated PNG chunk".into()));
        };
        if crc_end > raw.len() {
            return Err(ApiError::BadRequest("Truncated PNG payload".into()));
        }

        let stored_crc = u32::from_be_bytes([
            raw[data_end],
            raw[data_end + 1],
            raw[data_end + 2],
            raw[data_end + 3],
        ]);
        let computed_crc = crc32(&raw[pos + 4..data_end]);
        if stored_crc != computed_crc {
            return Err(ApiError::BadRequest("Invalid PNG chunk CRC".into()));
        }

        let data = &raw[data_start..data_end];
        if !saw_ihdr {
            if chunk_type != b"IHDR" || data.len() != 13 {
                return Err(ApiError::BadRequest("PNG missing valid IHDR header".into()));
            }
            width = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
            height = u32::from_be_bytes([data[4], data[5], data[6], data[7]]);
            validate_dimensions(width, height)?;
            saw_ihdr = true;
        }

        if chunk_type == b"IDAT" {
            saw_idat = true;
        }

        let keep = matches!(
            chunk_type,
            b"IHDR"
                | b"PLTE"
                | b"IDAT"
                | b"IEND"
                | b"tRNS"
                | b"cHRM"
                | b"gAMA"
                | b"iCCP"
                | b"sBIT"
                | b"sRGB"
                | b"pHYs"
        );
        if keep {
            out.extend_from_slice(&raw[pos..crc_end]);
        }

        pos = crc_end;
        if chunk_type == b"IEND" {
            saw_iend = true;
            break;
        }
    }

    if !saw_ihdr || !saw_idat || !saw_iend {
        return Err(ApiError::BadRequest("Incomplete PNG image data".into()));
    }

    Ok(SanitizedScreenshot {
        bytes: out,
        content_type: "image/png",
        extension: "png",
        width,
        height,
    })
}

fn sanitize_jpeg(raw: &[u8]) -> ApiResult<SanitizedScreenshot> {
    let mut out = Vec::with_capacity(raw.len());
    out.extend_from_slice(&[0xFF, 0xD8]);
    let mut pos = 2usize;

    let mut width = 0u32;
    let mut height = 0u32;
    let mut saw_sof = false;
    let mut saw_sos = false;
    let mut saw_eoi = false;

    while pos < raw.len() {
        while pos < raw.len() && raw[pos] == 0xFF {
            pos += 1;
        }
        if pos >= raw.len() {
            break;
        }
        let marker = raw[pos];
        pos += 1;

        if marker == 0x00 || (0xD0..=0xD7).contains(&marker) || marker == 0x01 {
            out.push(0xFF);
            out.push(marker);
            continue;
        }
        if marker == 0xD9 {
            out.extend_from_slice(&[0xFF, 0xD9]);
            saw_eoi = true;
            break;
        }
        if pos + 2 > raw.len() {
            return Err(ApiError::BadRequest("Truncated JPEG marker segment".into()));
        }
        let seg_len = u16::from_be_bytes([raw[pos], raw[pos + 1]]) as usize;
        if seg_len < 2 || pos + seg_len > raw.len() {
            return Err(ApiError::BadRequest("Corrupt JPEG segment length".into()));
        }
        let seg_end = pos + seg_len;
        let seg_body = &raw[pos + 2..seg_end];

        if (0xC0..=0xC3).contains(&marker) {
            if seg_body.len() < 5 {
                return Err(ApiError::BadRequest("Invalid JPEG frame header".into()));
            }
            height = u16::from_be_bytes([seg_body[1], seg_body[2]]) as u32;
            width = u16::from_be_bytes([seg_body[3], seg_body[4]]) as u32;
            validate_dimensions(width, height)?;
            saw_sof = true;
        }

        let strip = (0xE1..=0xEF).contains(&marker) || marker == 0xFE;
        if !strip {
            out.push(0xFF);
            out.push(marker);
            out.extend_from_slice(&raw[pos..seg_end]);
        }

        pos = seg_end;

        if marker == 0xDA {
            saw_sos = true;
            let ecs_start = pos;
            while pos < raw.len() {
                if raw[pos] != 0xFF {
                    pos += 1;
                    continue;
                }
                if pos + 1 >= raw.len() {
                    return Err(ApiError::BadRequest("Truncated JPEG scan stream".into()));
                }
                let next = raw[pos + 1];
                if next == 0x00 || (0xD0..=0xD7).contains(&next) {
                    pos += 2;
                    continue;
                }
                if next == 0xFF {
                    pos += 1;
                    continue;
                }
                // Found next marker at `pos`.
                break;
            }
            out.extend_from_slice(&raw[ecs_start..pos]);
        }
    }

    if !saw_sof || !saw_sos || !saw_eoi {
        return Err(ApiError::BadRequest("Incomplete JPEG image data".into()));
    }

    Ok(SanitizedScreenshot {
        bytes: out,
        content_type: "image/jpeg",
        extension: "jpg",
        width,
        height,
    })
}

fn sanitize_webp(raw: &[u8]) -> ApiResult<SanitizedScreenshot> {
    if raw.len() < 20 {
        return Err(ApiError::BadRequest("Truncated WebP image".into()));
    }
    let riff_len = u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]) as usize;
    let total_end = riff_len.saturating_add(8);
    if total_end > raw.len() || total_end < 20 {
        return Err(ApiError::BadRequest("Corrupt WebP RIFF size".into()));
    }

    let mut pos = 12usize;
    let mut width = 0u32;
    let mut height = 0u32;
    let mut saw_image = false;
    let mut chunks: Vec<([u8; 4], Vec<u8>)> = Vec::new();

    while pos + 8 <= total_end {
        let fourcc: [u8; 4] = [raw[pos], raw[pos + 1], raw[pos + 2], raw[pos + 3]];
        let chunk_len =
            u32::from_le_bytes([raw[pos + 4], raw[pos + 5], raw[pos + 6], raw[pos + 7]]) as usize;
        let data_start = pos + 8;
        let Some(data_end) = data_start.checked_add(chunk_len) else {
            return Err(ApiError::BadRequest("Corrupt WebP chunk length".into()));
        };
        if data_end > total_end {
            return Err(ApiError::BadRequest("Truncated WebP chunk".into()));
        }
        let mut data = raw[data_start..data_end].to_vec();
        let padded_end = data_end + (chunk_len % 2);
        pos = padded_end.min(total_end);

        match &fourcc {
            b"VP8X" => {
                if data.len() < 10 {
                    return Err(ApiError::BadRequest("Invalid VP8X WebP header".into()));
                }
                // Clear ICCP (0x20), EXIF (0x08), and XMP (0x04) metadata flags.
                data[0] &= !(0x20 | 0x08 | 0x04);
                let w = 1 + (data[4] as u32 | ((data[5] as u32) << 8) | ((data[6] as u32) << 16));
                let h = 1 + (data[7] as u32 | ((data[8] as u32) << 8) | ((data[9] as u32) << 16));
                validate_dimensions(w, h)?;
                width = w;
                height = h;
                chunks.push((fourcc, data));
            }
            b"VP8 " => {
                if data.len() < 10 || (data[0] & 1) != 0 || &data[3..6] != b"\x9d\x01\x2a" {
                    return Err(ApiError::BadRequest("Invalid VP8 WebP frame".into()));
                }
                let w = (u16::from_le_bytes([data[6], data[7]]) & 0x3FFF) as u32;
                let h = (u16::from_le_bytes([data[8], data[9]]) & 0x3FFF) as u32;
                validate_dimensions(w, h)?;
                if width == 0 {
                    width = w;
                    height = h;
                }
                saw_image = true;
                chunks.push((fourcc, data));
            }
            b"VP8L" => {
                if data.len() < 5 || data[0] != 0x2F {
                    return Err(ApiError::BadRequest("Invalid VP8L WebP frame".into()));
                }
                let bits = u32::from_le_bytes([data[1], data[2], data[3], data[4]]);
                let w = (bits & 0x3FFF) + 1;
                let h = ((bits >> 14) & 0x3FFF) + 1;
                validate_dimensions(w, h)?;
                if width == 0 {
                    width = w;
                    height = h;
                }
                saw_image = true;
                chunks.push((fourcc, data));
            }
            b"ALPH" | b"ANIM" => {
                chunks.push((fourcc, data));
            }
            b"ANMF" => {
                if data.len() < 16 {
                    return Err(ApiError::BadRequest("Invalid ANMF WebP frame".into()));
                }
                saw_image = true;
                chunks.push((fourcc, data));
            }
            _ => {
                // Allowlist-only sanitizer: drop all metadata and unrecognized chunks
                // (EXIF, XMP, ICCP, LIST/INFO, JUMB, lowercase variants, custom chunks).
            }
        }
    }

    if !saw_image || width == 0 || height == 0 {
        return Err(ApiError::BadRequest(
            "WebP missing valid image frame".into(),
        ));
    }

    let mut payload = Vec::with_capacity(total_end);
    payload.extend_from_slice(b"WEBP");
    for (fourcc, data) in chunks {
        payload.extend_from_slice(&fourcc);
        payload.extend_from_slice(&(data.len() as u32).to_le_bytes());
        payload.extend_from_slice(&data);
        if data.len() % 2 == 1 {
            payload.push(0);
        }
    }

    let mut out = Vec::with_capacity(8 + payload.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&payload);

    Ok(SanitizedScreenshot {
        bytes: out,
        content_type: "image/webp",
        extension: "webp",
        width,
        height,
    })
}

fn validate_dimensions(width: u32, height: u32) -> ApiResult<()> {
    if width == 0 || height == 0 || width > 8192 || height > 8192 {
        return Err(ApiError::BadRequest(
            "Screenshot dimensions must be between 1x1 and 8192x8192 pixels".into(),
        ));
    }
    Ok(())
}

/// Generates a clean minimal 320x180 RGBA PNG depicting a simulated TV tuner error card
/// for seeded demo issues without depending on external image crates.
pub fn render_demo_tv_error_png() -> Vec<u8> {
    let width: usize = 320;
    let height: usize = 180;
    let mut raw_scanlines = Vec::with_capacity(height * (1 + width * 4));
    for y in 0..height {
        raw_scanlines.push(0); // filter type None
        for x in 0..width {
            let border = x < 4 || x >= width - 4 || y < 4 || y >= height - 4;
            let bar = (74..=78).contains(&y) && (40..=280).contains(&x);
            let badge = (100..=118).contains(&y) && (110..=210).contains(&x);
            let (r, g, b) = if border {
                (229, 72, 77)
            } else if badge {
                (245, 166, 35)
            } else if bar {
                (90, 102, 120)
            } else {
                (22, 26, 34)
            };
            raw_scanlines.extend_from_slice(&[r, g, b, 255]);
        }
    }
    encode_rgba_png(width as u32, height as u32, &raw_scanlines)
}

fn encode_rgba_png(width: u32, height: u32, raw_scanlines: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);

    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]); // 8-bit RGBA
    push_png_chunk(&mut out, b"IHDR", &ihdr);

    // Uncompressed zlib stream with DEFLATE stored blocks (<= 65535 bytes each).
    let mut zlib = Vec::new();
    zlib.extend_from_slice(&[0x78, 0x01]);
    let chunks: Vec<&[u8]> = raw_scanlines.chunks(65535).collect();
    for (idx, chunk) in chunks.iter().enumerate() {
        let is_last = idx + 1 == chunks.len();
        zlib.push(if is_last { 0x01 } else { 0x00 });
        let len = chunk.len() as u16;
        zlib.extend_from_slice(&len.to_le_bytes());
        zlib.extend_from_slice(&(!len).to_le_bytes());
        zlib.extend_from_slice(chunk);
    }
    zlib.extend_from_slice(&adler32(raw_scanlines).to_be_bytes());
    push_png_chunk(&mut out, b"IDAT", &zlib);
    push_png_chunk(&mut out, b"IEND", &[]);
    out
}

fn push_png_chunk(out: &mut Vec<u8>, chunk_type: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend_from_slice(chunk_type);
    out.extend_from_slice(data);
    let crc = crc32(&out[start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in bytes {
        crc ^= b as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn adler32(bytes: &[u8]) -> u32 {
    const MOD_ADLER: u32 = 65521;
    let mut a: u32 = 1;
    let mut b: u32 = 0;
    for &byte in bytes {
        a = (a + byte as u32) % MOD_ADLER;
        b = (b + a) % MOD_ADLER;
    }
    (b << 16) | a
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn demo_png_roundtrips_through_sanitizer_and_strips_text() {
        let demo = render_demo_tv_error_png();
        let validated = sanitize_screenshot(&demo).expect("demo PNG valid");
        assert_eq!(validated.content_type, "image/png");
        assert_eq!(validated.width, 320);
        assert_eq!(validated.height, 180);

        // Inject a tEXt metadata chunk right before IEND and confirm sanitizer strips it.
        let iend_offset = demo.len() - 12;
        let mut with_text = demo[..iend_offset].to_vec();
        push_png_chunk(&mut with_text, b"tEXt", b"Comment\0secret-exif");
        with_text.extend_from_slice(&demo[iend_offset..]);

        let stripped = sanitize_screenshot(&with_text).expect("PNG with tEXt validates");
        assert!(!stripped.bytes.windows(4).any(|w| w == b"tEXt"));
        assert!(!stripped.bytes.windows(11).any(|w| w == b"secret-exif"));
    }

    #[test]
    fn jpeg_sanitizer_strips_exif_app1_and_com_segments() {
        // Construct minimal valid JPEG: SOI + APP0 + APP1(EXIF secret) + COM(comment) + SOF0(16x16) + SOS + scan + EOI
        let mut jpg = vec![0xFF, 0xD8];
        // APP0 (JFIF)
        jpg.extend_from_slice(&[0xFF, 0xE0, 0x00, 0x07, b'J', b'F', b'I', b'F', 0x00]);
        // APP1 (EXIF GPS payload to strip)
        jpg.extend_from_slice(&[0xFF, 0xE1, 0x00, 0x0C]);
        jpg.extend_from_slice(b"GPS_SECRET");
        // COM
        jpg.extend_from_slice(&[0xFF, 0xFE, 0x00, 0x06, b'n', b'o', b't', b'e']);
        // SOF0 16x16
        jpg.extend_from_slice(&[
            0xFF, 0xC0, 0x00, 0x0B, 0x08, 0x00, 0x10, 0x00, 0x10, 0x01, 0x01, 0x11, 0x00,
        ]);
        // SOS + dummy entropy bytes + EOI
        jpg.extend_from_slice(&[
            0xFF, 0xDA, 0x00, 0x06, 0x01, 0x01, 0x00, 0x3F, 0xAA, 0xBB, 0xFF, 0xD9,
        ]);

        let sanitized = sanitize_screenshot(&jpg).expect("JPEG valid");
        assert_eq!(sanitized.content_type, "image/jpeg");
        assert_eq!(sanitized.width, 16);
        assert_eq!(sanitized.height, 16);
        assert!(!sanitized.bytes.windows(10).any(|w| w == b"GPS_SECRET"));
        assert!(!sanitized.bytes.windows(2).any(|w| w == [0xFF, 0xFE]));
        assert!(sanitized.bytes.starts_with(&[0xFF, 0xD8]));
        assert!(sanitized.bytes.ends_with(&[0xFF, 0xD9]));
    }

    #[test]
    fn rejects_svg_html_and_oversized() {
        let svg = b"<svg xmlns=\"http://www.w3.org/2000/svg\"><script>alert(1)</script></svg>";
        assert!(matches!(
            sanitize_screenshot(svg),
            Err(ApiError::BadRequest(_))
        ));

        let too_big = vec![0u8; MAX_SCREENSHOT_BYTES + 1];
        assert!(matches!(
            sanitize_screenshot(&too_big),
            Err(ApiError::PayloadTooLarge(_))
        ));
    }
}
