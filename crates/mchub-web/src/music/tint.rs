//! Safe `#rrggbb` tint sanitization, same-origin artwork tint extraction, and the contrast-checked
//! flat palette of Now Playing: the cover's own colour as a dark surface with white text, the same
//! in the app's dark and light theme.

/// 8-bit sRGB triplet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Rgb {
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    /// Formats as lowercase `#rrggbb`.
    pub fn to_hex(self) -> String {
        format!("#{:02x}{:02x}{:02x}", self.r, self.g, self.b)
    }
}

/// Flat palette bound to the `--mu-np-*` CSS custom properties.
///
/// Every text colour is at least `4.5:1` on the surfaces it is used on (the unit test sweeps all
/// hues); white text is at least `7:1`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NowPlayingPalette {
    /// Background of the whole page (`--mu-np-bg`).
    pub bg: String,
    /// One step lighter: menus, badges, hovered rows (`--mu-np-surface`).
    pub surface: String,
    /// Two steps lighter: the active tab, pressed controls (`--mu-np-surface-hover`).
    pub surface_hover: String,
    /// Hairlines (`--mu-np-border`).
    pub border: String,
    /// Titles, active icons, the filled part of sliders (`--mu-np-fg`).
    pub fg: String,
    /// Artists, times, inactive icons (`--mu-np-fg-muted`).
    pub fg_muted: String,
    /// Lyric lines that are not being sung; for use on `bg` only (`--mu-np-dim`).
    pub dim: String,
    /// Links and marks in a light tone of the cover's colour (`--mu-np-accent`).
    pub accent: String,
    /// Text and icons on `accent` (`--mu-np-accent-fg`).
    pub accent_fg: String,
}

/// Validates and normalizes a `#rrggbb` hex tint string so it can safely bind to
/// `style:--mu-tint=...` without CSS injection.
pub fn sanitize_hex_tint(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let hex = trimmed.strip_prefix('#')?;
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(format!("#{}", hex.to_ascii_lowercase()))
}

/// Parses a validated `#rrggbb` hex string into [`Rgb`].
pub fn parse_hex_rgb(raw: &str) -> Option<Rgb> {
    let clean = sanitize_hex_tint(raw)?;
    let r = u8::from_str_radix(&clean[1..3], 16).ok()?;
    let g = u8::from_str_radix(&clean[3..5], 16).ok()?;
    let b = u8::from_str_radix(&clean[5..7], 16).ok()?;
    Some(Rgb::new(r, g, b))
}

/// Linearizes one 8-bit sRGB channel per WCAG 2.1.
fn srgb_to_linear(channel: u8) -> f64 {
    let c = f64::from(channel) / 255.0;
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

/// Computes WCAG 2.1 relative luminance in `0.0..=1.0`.
pub fn relative_luminance(rgb: Rgb) -> f64 {
    0.2126 * srgb_to_linear(rgb.r) + 0.7152 * srgb_to_linear(rgb.g) + 0.0722 * srgb_to_linear(rgb.b)
}

/// Computes WCAG 2.1 contrast ratio in `1.0..=21.0`.
pub fn contrast_ratio(a: Rgb, b: Rgb) -> f64 {
    let la = relative_luminance(a);
    let lb = relative_luminance(b);
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

/// True when `fg` on `bg` meets WCAG 2.1 AA for normal body text (`>= 4.5:1`).
pub fn passes_wcag_aa(fg: Rgb, bg: Rgb) -> bool {
    contrast_ratio(fg, bg) >= 4.5
}

/// Converts sRGB to HSL (`h` in `[0, 360)`, `s` in `[0, 1]`, `l` in `[0, 1]`).
pub fn rgb_to_hsl(rgb: Rgb) -> (f64, f64, f64) {
    let r = f64::from(rgb.r) / 255.0;
    let g = f64::from(rgb.g) / 255.0;
    let b = f64::from(rgb.b) / 255.0;

    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let delta = max - min;
    let l = (max + min) * 0.5;

    if delta <= 1e-6 {
        return (0.0, 0.0, l);
    }

    let s = if l > 0.5 {
        delta / (2.0 - max - min)
    } else {
        delta / (max + min)
    };

    let mut h = if (max - r).abs() <= 1e-6 {
        (g - b) / delta + if g < b { 6.0 } else { 0.0 }
    } else if (max - g).abs() <= 1e-6 {
        (b - r) / delta + 2.0
    } else {
        (r - g) / delta + 4.0
    };
    h *= 60.0;
    if h >= 360.0 {
        h -= 360.0;
    }
    (h.clamp(0.0, 360.0), s.clamp(0.0, 1.0), l.clamp(0.0, 1.0))
}

fn hue_to_rgb(p: f64, q: f64, mut t: f64) -> f64 {
    if t < 0.0 {
        t += 1.0;
    }
    if t > 1.0 {
        t -= 1.0;
    }
    if t < 1.0 / 6.0 {
        return p + (q - p) * 6.0 * t;
    }
    if t < 0.5 {
        return q;
    }
    if t < 2.0 / 3.0 {
        return p + (q - p) * (2.0 / 3.0 - t) * 6.0;
    }
    p
}

/// Converts HSL (`h` degrees, `s` and `l` in `[0, 1]`) to 8-bit sRGB.
pub fn hsl_to_rgb(h: f64, s: f64, l: f64) -> Rgb {
    let h_norm = ((h % 360.0) + 360.0) % 360.0 / 360.0;
    let s = s.clamp(0.0, 1.0);
    let l = l.clamp(0.0, 1.0);
    if s <= 1e-6 {
        let v = (l * 255.0).round().clamp(0.0, 255.0) as u8;
        return Rgb::new(v, v, v);
    }
    let q = if l < 0.5 {
        l * (1.0 + s)
    } else {
        l + s - l * s
    };
    let p = 2.0 * l - q;
    let r = (hue_to_rgb(p, q, h_norm + 1.0 / 3.0) * 255.0)
        .round()
        .clamp(0.0, 255.0) as u8;
    let g = (hue_to_rgb(p, q, h_norm) * 255.0).round().clamp(0.0, 255.0) as u8;
    let b = (hue_to_rgb(p, q, h_norm - 1.0 / 3.0) * 255.0)
        .round()
        .clamp(0.0, 255.0) as u8;
    Rgb::new(r, g, b)
}

/// Hue of a colour in OKLCH, or `None` for greys.
fn oklch_hue(rgb: Rgb) -> Option<f64> {
    let (r, g, b) = (
        srgb_to_linear(rgb.r),
        srgb_to_linear(rgb.g),
        srgb_to_linear(rgb.b),
    );
    let l = (0.412_221_47 * r + 0.536_332_54 * g + 0.051_445_99 * b).cbrt();
    let m = (0.211_903_5 * r + 0.680_699_55 * g + 0.107_396_96 * b).cbrt();
    let s = (0.088_302_46 * r + 0.281_718_84 * g + 0.629_978_7 * b).cbrt();
    let a = 1.977_998_5 * l - 2.428_592_2 * m + 0.450_593_7 * s;
    let b = 0.025_904_04 * l + 0.782_771_77 * m - 0.808_675_77 * s;
    (a.hypot(b) >= 0.03).then(|| b.atan2(a).to_degrees().rem_euclid(360.0))
}

fn oklch_to_rgb(lightness: f64, chroma: f64, hue: f64) -> Rgb {
    let (sin, cos) = hue.to_radians().sin_cos();
    let (a, b) = (chroma * cos, chroma * sin);
    let l = (lightness + 0.396_337_78 * a + 0.215_803_76 * b).powi(3);
    let m = (lightness - 0.105_561_35 * a - 0.063_854_17 * b).powi(3);
    let s = (lightness - 0.089_484_18 * a - 1.291_485_5 * b).powi(3);
    let channel = |v: f64| {
        let v = v.clamp(0.0, 1.0);
        let c = if v <= 0.003_130_8 {
            v * 12.92
        } else {
            1.055 * v.powf(1.0 / 2.4) - 0.055
        };
        (c * 255.0).round().clamp(0.0, 255.0) as u8
    };
    Rgb::new(
        channel(4.076_741_7 * l - 3.307_711_6 * m + 0.230_969_93 * s),
        channel(-1.268_438 * l + 2.609_757_4 * m - 0.341_319_4 * s),
        channel(-0.004_196_09 * l - 0.703_418_6 * m + 1.707_614_7 * s),
    )
}

/// Flat colour for a tile with white text (moods, mixes). Only the hue comes from `tint`, so every
/// tile looks equally light and equally strong in both themes; a grey or missing tint takes its hue
/// from the name.
pub fn tile_color(tint: Option<&str>, name: &str) -> String {
    let hue = tint
        .and_then(parse_hex_rgb)
        .and_then(oklch_hue)
        .unwrap_or_else(|| {
            let sum = name
                .trim()
                .to_lowercase()
                .bytes()
                .fold(7u32, |acc, b| acc.wrapping_mul(31).wrapping_add(b.into()));
            f64::from(sum % 24) * 15.0
        });
    tile_color_for_hue(hue)
}

/// Hues of the fixed tiles in Search: blue, red and green lie in the gaps that the first
/// categories leave on the colour wheel.
pub const CHARTS_TILE_HUE: f64 = 226.0;
pub const NEW_TILE_HUE: f64 = 4.0;
pub const RADIO_TILE_HUE: f64 = 141.0;

/// Colour for the tile at `place` in a grid. The golden angle keeps the hues of neighbours far
/// apart, beside as well as below each other.
pub fn tile_color_for_place(place: usize) -> String {
    tile_color_for_hue((285.0 + (place % 360) as f64 * 137.5) % 360.0)
}

/// [`tile_color`] for a fixed OKLCH hue in degrees.
pub fn tile_color_for_hue(hue: f64) -> String {
    oklch_to_rgb(0.47, 0.095, hue).to_hex()
}

const HUE_BUCKETS: usize = 24;

/// Finds the main colour of a cover in a small RGBA pixel buffer.
///
/// The pixels are sorted by hue and the strongest hue wins; averaging over the whole picture
/// instead turns every cover with two colours grey. Transparent pixels are ignored, and a cover
/// without colour returns its mean grey.
pub fn dominant_rgb_from_rgba(rgba: &[u8]) -> Option<Rgb> {
    // Per hue: weight, then the weighted red, green and blue sums.
    let mut buckets = [[0.0f64; 4]; HUE_BUCKETS];
    let mut plain = [0.0f64; 3];
    let mut chroma_sum = 0.0f64;
    let mut opaque = 0usize;

    for px in rgba.as_chunks::<4>().0 {
        if px[3] < 128 {
            continue;
        }
        let rgb = Rgb::new(px[0], px[1], px[2]);
        let channels = [f64::from(rgb.r), f64::from(rgb.g), f64::from(rgb.b)];
        opaque += 1;
        for (sum, v) in plain.iter_mut().zip(channels) {
            *sum += v;
        }
        let chroma = f64::from(chroma(rgb)) / 255.0;
        chroma_sum += chroma;
        // Squared, so a small strong colour beats a large pale area.
        let weight = chroma * chroma;
        let (hue, _, _) = rgb_to_hsl(rgb);
        let slot = &mut buckets[(hue / 360.0 * HUE_BUCKETS as f64) as usize % HUE_BUCKETS];
        slot[0] += weight;
        for (sum, v) in slot[1..].iter_mut().zip(channels) {
            *sum += v * weight;
        }
    }

    if opaque == 0 {
        return None;
    }
    let n = opaque as f64;
    let to_rgb = |sums: [f64; 3], div: f64| {
        let [r, g, b] = sums.map(|v| (v / div).round().clamp(0.0, 255.0) as u8);
        Rgb::new(r, g, b)
    };
    if chroma_sum / n < 0.02 {
        return Some(to_rgb(plain, n));
    }
    // A hue on the edge of two buckets counts fully: each bucket is judged with its neighbours.
    let around = |i: usize| {
        let mut sum = [0.0f64; 4];
        for k in [i + HUE_BUCKETS - 1, i, i + 1] {
            for (s, v) in sum.iter_mut().zip(buckets[k % HUE_BUCKETS]) {
                *s += v;
            }
        }
        sum
    };
    let best = (0..HUE_BUCKETS)
        .map(around)
        .max_by(|a, b| a[0].total_cmp(&b[0]))?;
    Some(to_rgb([best[1], best[2], best[3]], best[0].max(1e-9)))
}

/// Distance between the strongest and the weakest channel: `0` for every grey.
fn chroma(rgb: Rgb) -> u8 {
    rgb.r.max(rgb.g).max(rgb.b) - rgb.r.min(rgb.g).min(rgb.b)
}

/// Returns `true` only when `src` is a same-origin URL safe to draw onto a canvas without
/// tainting (`/`-relative path or exact match against `page_origin`).
pub fn is_same_origin_image_url(src: &str, page_origin: Option<&str>) -> bool {
    let trimmed = src.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.starts_with('/') && !trimmed.starts_with("//") {
        return true;
    }
    if let Some(origin) = page_origin.map(str::trim).filter(|o| !o.is_empty()) {
        let origin_clean = origin.trim_end_matches('/');
        if let Some(rest) = trimmed.strip_prefix(origin_clean) {
            return rest.is_empty()
                || rest.starts_with('/')
                || rest.starts_with('?')
                || rest.starts_with('#');
        }
    }
    false
}

/// Samples a loaded same-origin `<img>` via the 16×16 canvas bridge and returns a sanitized
/// `#rrggbb` tint string when available.
#[cfg(target_arch = "wasm32")]
pub fn extract_same_origin_tint(img: &web_sys::HtmlImageElement) -> Option<String> {
    if !img.complete() || img.natural_width() == 0 || img.natural_height() == 0 {
        return None;
    }
    let page_origin = web_sys::window().and_then(|w| w.location().origin().ok());
    let src = img.current_src();
    let candidate = if src.is_empty() { img.src() } else { src };
    if !is_same_origin_image_url(&candidate, page_origin.as_deref()) {
        return None;
    }
    dominant_rgb_from_rgba(&crate::music::bridge::image_pixels(img)).map(Rgb::to_hex)
}

#[cfg(not(target_arch = "wasm32"))]
pub fn extract_same_origin_tint(_img: &web_sys::HtmlImageElement) -> Option<String> {
    None
}

/// Relative luminance of the three surfaces and the hairline. Fixed values instead of a fixed HSL
/// lightness, because yellow and blue of the same lightness are far apart in brightness.
const BG_LUMINANCE: f64 = 0.036;
const SURFACE_LUMINANCE: f64 = 0.054;
const SURFACE_HOVER_LUMINANCE: f64 = 0.078;
const BORDER_LUMINANCE: f64 = 0.105;

/// Colour used when a song has no cover or its cover is black and white.
const NEUTRAL_HUE: f64 = 226.0;
const NEUTRAL_SATURATION: f64 = 0.34;

/// The colour of this hue and saturation whose relative luminance is closest to `target`.
fn at_luminance(hue: f64, sat: f64, target: f64) -> Rgb {
    let (mut lo, mut hi) = (0.0f64, 1.0f64);
    for _ in 0..24 {
        let mid = (lo + hi) * 0.5;
        if relative_luminance(hsl_to_rgb(hue, sat, mid)) < target {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    hsl_to_rgb(hue, sat, (lo + hi) * 0.5)
}

/// The darkest tone of this hue and saturation that is at least `ratio:1` on `surface`.
fn at_contrast(hue: f64, sat: f64, ratio: f64, surface: Rgb) -> Rgb {
    at_luminance(
        hue,
        sat,
        (relative_luminance(surface) + 0.05) * ratio - 0.05,
    )
}

/// Derives the palette of Now Playing from the cover's main colour.
pub fn derive_surface_palette(raw_tint: Option<&str>) -> NowPlayingPalette {
    let (hue, sat) = match raw_tint.and_then(parse_hex_rgb) {
        Some(rgb) if chroma(rgb) >= 10 => {
            let (hue, sat, _) = rgb_to_hsl(rgb);
            // Pale covers get some colour, loud ones are calmed down.
            (hue, (sat * 0.9).clamp(0.34, 0.62))
        }
        _ => (NEUTRAL_HUE, NEUTRAL_SATURATION),
    };

    let bg = at_luminance(hue, sat, BG_LUMINANCE);
    let surface = at_luminance(hue, sat * 0.92, SURFACE_LUMINANCE);
    let surface_hover = at_luminance(hue, sat * 0.85, SURFACE_HOVER_LUMINANCE);
    // A little above 4.5:1, because the 8-bit channels round.
    let fg_muted = at_contrast(hue, sat * 0.55, 4.8, surface_hover);
    let dim = at_contrast(hue, sat * 0.4, 4.7, bg);
    let accent = at_contrast(hue, 0.85, 6.0, surface_hover);

    NowPlayingPalette {
        bg: bg.to_hex(),
        surface: surface.to_hex(),
        surface_hover: surface_hover.to_hex(),
        border: at_luminance(hue, sat * 0.8, BORDER_LUMINANCE).to_hex(),
        fg: Rgb::new(255, 255, 255).to_hex(),
        fg_muted: fg_muted.to_hex(),
        dim: dim.to_hex(),
        accent: accent.to_hex(),
        accent_fg: bg.to_hex(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiles_are_equally_light_and_never_grey() {
        let white = Rgb::new(255, 255, 255);
        for tint in [
            Some("#f87171"),
            Some("#facc15"),
            Some("#14b8a6"),
            Some("#1b2436"),
            Some("#808080"),
            Some("not a colour"),
            None,
        ] {
            let tile = parse_hex_rgb(&tile_color(tint, "Late Night")).unwrap();
            let contrast = contrast_ratio(white, tile);
            assert!((6.0..8.6).contains(&contrast), "{tint:?} {contrast}");
            let (_, saturation, _) = rgb_to_hsl(tile);
            assert!(saturation > 0.2, "{tint:?} {saturation}");
        }
        // The hue is kept, and a missing one depends on the name.
        let red = parse_hex_rgb(&tile_color(Some("#f87171"), "")).unwrap();
        assert!(red.r > red.g && red.r > red.b);
        assert_ne!(tile_color(None, "Chill"), tile_color(None, "Focus"));
    }

    #[test]
    fn accepts_valid_six_digit_hex_and_rejects_junk() {
        assert_eq!(sanitize_hex_tint("#2B4C7E"), Some("#2b4c7e".to_string()));
        assert_eq!(sanitize_hex_tint(" #1a2b3c "), Some("#1a2b3c".to_string()));
        assert_eq!(sanitize_hex_tint("#fff"), None);
        assert_eq!(sanitize_hex_tint("rgb(0,0,0)"), None);
        assert_eq!(sanitize_hex_tint("#123456; background: red"), None);
    }

    #[test]
    fn wcag_contrast_matches_known_reference_pairs() {
        let black = Rgb::new(0, 0, 0);
        let white = Rgb::new(255, 255, 255);
        assert!((contrast_ratio(black, white) - 21.0).abs() < 0.01);
        assert!((contrast_ratio(white, white) - 1.0).abs() < 0.001);
        assert!(passes_wcag_aa(black, white));
        assert!(!passes_wcag_aa(Rgb::new(150, 150, 150), white));
    }

    #[test]
    fn rgb_hsl_roundtrips_within_one_channel_step() {
        for rgb in [
            Rgb::new(0, 0, 0),
            Rgb::new(255, 255, 255),
            Rgb::new(255, 0, 0),
            Rgb::new(0, 255, 0),
            Rgb::new(0, 0, 255),
            Rgb::new(46, 64, 120),
            Rgb::new(196, 132, 252),
            Rgb::new(251, 191, 36),
        ] {
            let (h, s, l) = rgb_to_hsl(rgb);
            let back = hsl_to_rgb(h, s, l);
            assert!((i16::from(rgb.r) - i16::from(back.r)).abs() <= 1);
            assert!((i16::from(rgb.g) - i16::from(back.g)).abs() <= 1);
            assert!((i16::from(rgb.b) - i16::from(back.b)).abs() <= 1);
        }
    }

    /// One 16x16 picture made of runs of equal pixels.
    fn picture(runs: &[(usize, [u8; 4])]) -> Vec<u8> {
        runs.iter()
            .flat_map(|(n, px)| std::iter::repeat_n(*px, *n))
            .flatten()
            .collect()
    }

    #[test]
    fn main_colour_of_a_cover_is_its_strongest_hue() {
        // A black frame and transparent pixels do not count.
        let teal = picture(&[
            (128, [5, 5, 5, 255]),
            (64, [255, 0, 0, 0]),
            (64, [20, 184, 166, 255]),
        ]);
        assert_eq!(dominant_rgb_from_rgba(&teal), Some(Rgb::new(20, 184, 166)));

        // Two opposite colours: one of them wins, not their grey mean.
        let two = picture(&[(140, [220, 60, 40, 255]), (116, [40, 200, 220, 255])]);
        assert_eq!(dominant_rgb_from_rgba(&two), Some(Rgb::new(220, 60, 40)));

        // A little gold on a black and silver cover.
        let gold = picture(&[
            (180, [8, 9, 10, 255]),
            (56, [150, 156, 164, 255]),
            (20, [220, 170, 60, 255]),
        ]);
        let (hue, sat, _) = rgb_to_hsl(dominant_rgb_from_rgba(&gold).expect("gold"));
        assert!((35.0..50.0).contains(&hue) && sat > 0.5, "{hue} {sat}");

        // Red lies on both ends of the hue circle.
        let red = picture(&[(128, [200, 20, 30, 255]), (128, [200, 30, 20, 255])]);
        let red = dominant_rgb_from_rgba(&red).expect("red");
        assert_eq!((red.r, red.g, red.b), (200, 25, 25));

        // Black and white stays grey, and nothing at all has no colour.
        let grey = picture(&[(128, [0, 0, 0, 255]), (128, [200, 200, 200, 255])]);
        assert_eq!(dominant_rgb_from_rgba(&grey), Some(Rgb::new(100, 100, 100)));
        assert_eq!(dominant_rgb_from_rgba(&[0u8; 1024]), None);
    }

    #[test]
    fn same_origin_guard_accepts_relative_and_matching_origin_only() {
        assert!(is_same_origin_image_url(
            "/api/hub/music/demo-art/album/alb_01",
            Some("http://127.0.0.1:8466")
        ));
        assert!(is_same_origin_image_url(
            "http://127.0.0.1:8466/api/hub/tube/img?u=abc",
            Some("http://127.0.0.1:8466")
        ));
        assert!(!is_same_origin_image_url(
            "//evil.example/img.png",
            Some("http://127.0.0.1:8466")
        ));
        assert!(!is_same_origin_image_url(
            "https://lh3.googleusercontent.com/cover.jpg",
            Some("http://127.0.0.1:8466")
        ));
        assert!(!is_same_origin_image_url(
            "http://127.0.0.1:8466.evil.com/img.png",
            Some("http://127.0.0.1:8466")
        ));
        assert!(!is_same_origin_image_url("", Some("http://127.0.0.1:8466")));
    }

    #[test]
    fn palettes_are_coloured_and_readable_for_every_cover() {
        let mut inputs: Vec<Option<String>> = vec![
            None,
            Some("#000000".to_string()),
            Some("#ffffff".to_string()),
            Some("#808080".to_string()),
            Some("#0b0d0e".to_string()),
        ];
        for hue in (0..360).step_by(5) {
            for (s, l) in [
                (1.0, 0.5),
                (0.15, 0.25),
                (0.12, 0.8),
                (0.65, 0.5),
                (0.95, 0.78),
                (0.6, 0.12),
            ] {
                inputs.push(Some(hsl_to_rgb(f64::from(hue), s, l).to_hex()));
            }
        }

        for input in &inputs {
            let pal = derive_surface_palette(input.as_deref());
            let rgb = |hex: &str| parse_hex_rgb(hex).expect("valid hex");
            let (bg, surface, hover) = (rgb(&pal.bg), rgb(&pal.surface), rgb(&pal.surface_hover));
            let _ = rgb(&pal.border);

            // The page is dark and clearly not grey, in the hue of the cover.
            assert!(chroma(bg) >= 24, "{input:?} gives a grey page {}", pal.bg);
            if let Some(tint) = input.as_deref().map(rgb).filter(|t| chroma(*t) >= 24) {
                let off = (rgb_to_hsl(tint).0 - rgb_to_hsl(bg).0).abs();
                assert!(off.min(360.0 - off) < 8.0, "{input:?} gives {}", pal.bg);
            }

            for (name, text, on, min) in [
                ("fg on bg", &pal.fg, bg, 7.0),
                ("fg on surface", &pal.fg, surface, 7.0),
                ("fg on surface_hover", &pal.fg, hover, 7.0),
                ("fg_muted on bg", &pal.fg_muted, bg, 4.5),
                ("fg_muted on surface", &pal.fg_muted, surface, 4.5),
                ("fg_muted on surface_hover", &pal.fg_muted, hover, 4.5),
                ("dim on bg", &pal.dim, bg, 4.5),
                ("accent on bg", &pal.accent, bg, 4.5),
                ("accent on surface", &pal.accent, surface, 4.5),
                ("accent on surface_hover", &pal.accent, hover, 4.5),
                ("accent_fg on accent", &pal.accent_fg, rgb(&pal.accent), 4.5),
                ("bg on fg", &pal.bg, rgb(&pal.fg), 4.5),
            ] {
                let ratio = contrast_ratio(rgb(text), on);
                assert!(
                    ratio >= min,
                    "{name} is {ratio:.2}:1 for {input:?}: {pal:?}"
                );
            }
            // The line being sung stands out from the others.
            assert!(contrast_ratio(rgb(&pal.fg), rgb(&pal.dim)) >= 2.4);
        }
    }
}
