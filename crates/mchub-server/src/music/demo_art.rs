//! Cover pictures of the demo catalog: self-made SVG record covers, artist portraits and mix
//! covers. The same id always gives the same picture; every picture is below 6 KB and has one main
//! colour, which is also its tint in the demo data.

use std::fmt::Write as _;

/// Colours of one picture. `main` is the colour people remember, and the tint in the demo data.
#[derive(Clone, Copy)]
struct Palette {
    ground: &'static str,
    deep: &'static str,
    main: &'static str,
    light: &'static str,
    ink: &'static str,
}

const fn pal(
    ground: &'static str,
    deep: &'static str,
    main: &'static str,
    light: &'static str,
    ink: &'static str,
) -> Palette {
    Palette {
        ground,
        deep,
        main,
        light,
        ink,
    }
}

const DUSK: Palette = pal("#1c1b4d", "#0c0b26", "#4a3fb4", "#ff9a6b", "#ffe9d6");
const SEA: Palette = pal("#0f4149", "#07262c", "#1f8280", "#a6e3d2", "#ecfbf5");
const ROSE: Palette = pal("#f4cdc7", "#6e1a37", "#c93a5c", "#fff2ed", "#4a1026");
const SAND: Palette = pal("#f1e2c4", "#3d2a18", "#d97a24", "#f6c65c", "#2c1d10");
const VIOLET: Palette = pal("#2b1249", "#13062a", "#7d3fd4", "#e8bdff", "#f7ecff");
const FOREST: Palette = pal("#143a28", "#081e13", "#2f8052", "#cfe5a6", "#f3f8e4");
const ICE: Palette = pal("#dcebf3", "#1b3a56", "#3f8cbc", "#ffffff", "#17324b");
const BRICK: Palette = pal("#3b120b", "#1b0604", "#c8461f", "#ffb660", "#fff0dd");
const MONO: Palette = pal("#17191f", "#0a0b0e", "#6d7482", "#e6e8ec", "#f4f5f7");
const MUSTARD: Palette = pal("#f2b01e", "#3b2300", "#e39a0c", "#fff2cc", "#3a2300");
const NEON: Palette = pal("#2c0a40", "#130320", "#c4278f", "#41d9e3", "#ffe8fb");
const NAVY: Palette = pal("#0c1d40", "#050c1d", "#2866cf", "#86d5ff", "#ecf7ff");
const OLIVE: Palette = pal("#dcd8b8", "#2c3020", "#7a8045", "#f4f0dc", "#2a2d1c");
const CORAL: Palette = pal("#ff7657", "#65101f", "#f4583f", "#ffdcbd", "#fff5ea");
const PASTEL: Palette = pal("#cfd2f6", "#36337a", "#7672dd", "#ffd5e4", "#2b2862");
const PAPER: Palette = pal("#efebe3", "#1d1b18", "#9a7b4f", "#ffffff", "#1d1b18");
const CLAY: Palette = pal("#cbbfb0", "#38302a", "#a85a35", "#efe7dc", "#2b231e");

const PALETTES: [Palette; 17] = [
    DUSK, SEA, ROSE, SAND, VIOLET, FOREST, ICE, BRICK, MONO, MUSTARD, NEON, NAVY, OLIVE, CORAL,
    PASTEL, PAPER, CLAY,
];

#[derive(Clone, Copy)]
enum Layout {
    Ridges,
    Type,
    Waves,
    Horizon,
    Cassette,
    Eclipse,
    Tiles,
    City,
    Arcs,
    Crystal,
    Leaves,
    Planet,
    Road,
}

const LAYOUTS: [Layout; 13] = [
    Layout::Ridges,
    Layout::Type,
    Layout::Waves,
    Layout::Horizon,
    Layout::Cassette,
    Layout::Eclipse,
    Layout::Tiles,
    Layout::City,
    Layout::Arcs,
    Layout::Crystal,
    Layout::Leaves,
    Layout::Planet,
    Layout::Road,
];

/// Small repeatable random numbers, so an id always gives the same picture.
struct Dice(u64);

impl Dice {
    fn new(id: &str) -> Self {
        let hash = id.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |acc, b| {
            (acc ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
        });
        Self(hash | 1)
    }

    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 >> 11
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }

    fn between(&mut self, low: i32, high: i32) -> i32 {
        low + self.below((high - low + 1).max(1) as usize) as i32
    }
}

/// Mix of two `#rrggbb` colours: 0 is `a`, 100 is `b`.
fn mix(a: &str, b: &str, percent: i32) -> String {
    let part = |hex: &str, at: usize| i32::from_str_radix(&hex[at..at + 2], 16).unwrap_or(0);
    let blend = |at: usize| {
        let (from, to) = (part(a, at), part(b, at));
        (from + (to - from) * percent.clamp(0, 100) / 100).clamp(0, 255)
    };
    format!("#{:02x}{:02x}{:02x}", blend(1), blend(3), blend(5))
}

fn xml_escape(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Layout, colours and whether the title is printed. Known albums are chosen by hand so that a
/// shelf never repeats itself; any other id is chosen by its hash.
fn album_look(id: &str) -> (Layout, Palette, bool) {
    match id {
        "alb_01" => (Layout::Ridges, NAVY, true),
        "alb_02" => (Layout::Type, MONO, true),
        "alb_03" => (Layout::Waves, SEA, false),
        "alb_04" => (Layout::Horizon, DUSK, false),
        "alb_05" => (Layout::Cassette, ROSE, false),
        "alb_06" => (Layout::Eclipse, BRICK, true),
        "alb_07" => (Layout::Waves, VIOLET, false),
        "alb_08" => (Layout::Tiles, SAND, false),
        "alb_09" => (Layout::City, NEON, false),
        "alb_10" => (Layout::City, CORAL, true),
        "alb_11" => (Layout::Arcs, MUSTARD, false),
        "alb_12" => (Layout::Cassette, PASTEL, true),
        "alb_13" => (Layout::Crystal, ICE, true),
        "alb_14" => (Layout::Horizon, FOREST, false),
        "alb_15" => (Layout::Arcs, NEON, true),
        "alb_16" => (Layout::Leaves, OLIVE, true),
        "alb_17" => (Layout::Ridges, MONO, false),
        "alb_18" => (Layout::Planet, VIOLET, true),
        "alb_19" => (Layout::Crystal, NAVY, false),
        "alb_20" => (Layout::Tiles, MUSTARD, false),
        "alb_21" => (Layout::Type, PAPER, true),
        "alb_22" => (Layout::Road, ROSE, false),
        "alb_23" => (Layout::Leaves, SEA, false),
        "alb_24" => (Layout::Eclipse, CLAY, true),
        "alb_25" => (Layout::Type, DUSK, true),
        "alb_26" => (Layout::Road, NEON, true),
        _ => {
            let mut dice = Dice::new(id);
            let layout = LAYOUTS[dice.below(LAYOUTS.len())];
            (layout, PALETTES[dice.below(PALETTES.len())], false)
        }
    }
}

fn artist_look(id: &str) -> (Palette, Vec<Figure>) {
    use Hair::{Afro, Beanie, Bob, Bun, Hat, Hood, Long, Short};
    const fn one(x: i32, y: i32, scale: i32, hair: Hair, extra: Extra) -> Figure {
        Figure {
            x,
            y,
            scale,
            hair,
            extra,
        }
    }
    match id {
        "art_midnight_signal" => (
            NAVY,
            vec![
                one(268, 178, 100, Long, Extra::None),
                one(138, 170, 112, Short, Extra::Headphones),
            ],
        ),
        "art_quiet_harbor" => (SEA, vec![one(200, 172, 130, Beanie, Extra::Beard)]),
        "art_elan_noir" => (VIOLET, vec![one(200, 190, 125, Afro, Extra::None)]),
        "art_404_orchestra" => (
            SAND,
            vec![
                one(92, 176, 82, Bun, Extra::Glasses),
                one(308, 176, 82, Beanie, Extra::None),
                one(200, 166, 104, Short, Extra::Beard),
            ],
        ),
        "UCmcDemoSynthGarden00005" => (ROSE, vec![one(200, 176, 128, Long, Extra::Glasses)]),
        "art_analog_dream" => (PASTEL, vec![one(200, 176, 128, Short, Extra::Headphones)]),
        "art_kira_sato" => (CORAL, vec![one(200, 176, 130, Bob, Extra::None)]),
        "art_solaris_trio" => (
            MUSTARD,
            vec![
                one(88, 184, 84, Afro, Extra::None),
                one(312, 180, 84, Hat, Extra::None),
                one(200, 166, 106, Bun, Extra::None),
            ],
        ),
        "art_velvet_static" => (
            NEON,
            vec![
                one(134, 180, 104, Hat, Extra::None),
                one(270, 172, 108, Bob, Extra::Glasses),
            ],
        ),
        "art_cinder_line" => (BRICK, vec![one(200, 180, 130, Hood, Extra::None)]),
        "art_nordic_glass" => (ICE, vec![one(200, 184, 128, Bun, Extra::None)]),
        "art_harbor_choir" => (
            FOREST,
            vec![
                one(70, 190, 74, Long, Extra::None),
                one(330, 190, 74, Short, Extra::Beard),
                one(158, 176, 84, Beanie, Extra::None),
                one(250, 178, 84, Bob, Extra::None),
            ],
        ),
        "art_bronze_horizon" => (CLAY, vec![one(200, 192, 124, Afro, Extra::Glasses)]),
        "art_various" => (MONO, Vec::new()),
        _ => {
            let solo = [
                one(200, 176, 128, Short, Extra::None),
                one(200, 176, 128, Long, Extra::None),
                one(200, 176, 128, Bob, Extra::Glasses),
                one(200, 176, 128, Hat, Extra::Beard),
                one(200, 184, 126, Bun, Extra::Headphones),
            ];
            let mut dice = Dice::new(id);
            let figures = vec![solo[dice.below(solo.len())]];
            (PALETTES[dice.below(PALETTES.len())], figures)
        }
    }
}

/// Main colour, light colour and line motif of the mixes and moods.
fn mix_look(id: &str) -> Option<(&'static str, &'static str, usize)> {
    Some(match id {
        "favorites" | "favourites" => ("#831843", "#ff8fb1", 4),
        "heavy_rotation" => ("#2e4078", "#8fb0ff", 0),
        "new_music" => ("#4c1d95", "#ff9ad5", 3),
        "discovery" => ("#134e4a", "#ffe08a", 5),
        "chill" => ("#0c4a6e", "#9df0e4", 1),
        "focus" => ("#064e3b", "#c8f08a", 0),
        "energy" => ("#7c2d12", "#ffc24d", 2),
        "late_night" => ("#1e1b4b", "#c07bff", 5),
        "friends" => ("#701a75", "#7fe3ff", 4),
        "mood_chill" => ("#134e4a", "#9df0e4", 1),
        "mood_focus" => ("#0c4a6e", "#a5e3ff", 0),
        "mood_late_night" => ("#2e4078", "#c79bff", 5),
        "mood_workout" => ("#7c2d12", "#ffc24d", 2),
        "mood_electronic" => ("#78350f", "#ffd166", 3),
        "mood_indie" => ("#581c87", "#ff9f7a", 4),
        "mood_jazz" => ("#064e3b", "#f2c14e", 1),
        "mood_lofi" => ("#831843", "#ffc9a3", 5),
        "mood_road_trip" => ("#881337", "#ffb55e", 3),
        "mood_groove" => ("#713f12", "#ffe45e", 2),
        _ => return None,
    })
}

/// The main colour of a demo picture, for the tint in the demo data.
pub(super) fn main_color(kind: &str, id: &str) -> &'static str {
    match kind {
        "artist" => artist_look(id).0.main,
        "mix" | "mood" => mix_look(id).map_or(DUSK.main, |(main, _, _)| main),
        "station" => station_palette(id).main,
        _ => album_look(id).1.main,
    }
}

fn station_palette(id: &str) -> Palette {
    const VIVID: [Palette; 6] = [NAVY, VIOLET, BRICK, NEON, SEA, DUSK];
    VIVID[Dice::new(id).below(VIVID.len())]
}

/// Picture for an album, artist, playlist, mix, mood or station. `title` and `artist` are printed
/// on some album covers.
pub(super) fn render(kind: &str, id: &str, title: &str, artist: &str) -> String {
    let body = match kind {
        "artist" => portrait(id),
        "mix" | "mood" => mix_cover(id),
        "station" => station_cover(id),
        _ => album_cover(id, title, artist),
    };
    format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"600\" height=\"600\" \
         viewBox=\"0 0 400 400\"><title>{}</title>{body}</svg>",
        xml_escape(title)
    )
}

fn album_cover(id: &str, title: &str, artist: &str) -> String {
    let (layout, colors, printed) = album_look(id);
    let mut dice = Dice::new(id);
    // Covers carry the short title: "Frequency Atlas", not "Frequency Atlas (Deluxe Edition)".
    let title = title.split(" (").next().unwrap_or(title);
    if let Layout::Type = layout {
        return type_cover(&mut dice, colors, title, artist);
    }
    let (picture, ink) = match layout {
        Layout::Ridges | Layout::Type => (ridges(&mut dice, colors), colors.ink),
        Layout::Waves => (waves(&mut dice, colors), colors.ink),
        Layout::Horizon => (horizon(&mut dice, colors), colors.ink),
        Layout::Cassette => (cassette(&mut dice, colors), colors.deep),
        Layout::Eclipse => (eclipse(&mut dice, colors), colors.ink),
        Layout::Tiles => (tiles(&mut dice, colors), colors.ink),
        Layout::City => (city(&mut dice, colors), colors.ink),
        Layout::Arcs => (arcs(colors), colors.ink),
        Layout::Crystal => (crystal(&mut dice, colors), colors.ink),
        Layout::Leaves => (leaves(&mut dice, colors), colors.ink),
        Layout::Planet => (planet(&mut dice, colors), colors.ink),
        Layout::Road => (road(&mut dice, colors), colors.ink),
    };
    if !printed {
        return picture;
    }
    let caption = format!(
        "<g fill=\"{ink}\" font-family=\"Inter,system-ui,sans-serif\">\
         <text x=\"24\" y=\"40\" font-size=\"17\" font-weight=\"600\">{}</text>\
         <text x=\"24\" y=\"60\" font-size=\"13\" fill-opacity=\"0.8\">{}</text></g>",
        xml_escape(title),
        xml_escape(artist)
    );
    picture + &caption
}

fn backdrop(fill: &str) -> String {
    format!("<rect width=\"400\" height=\"400\" fill=\"{fill}\"/>")
}

/// Vertical fade from `top` to `bottom` over the whole picture.
fn fade(top: &str, middle: &str, bottom: &str) -> String {
    format!(
        "<linearGradient id=\"f\" x2=\"0\" y2=\"1\"><stop stop-color=\"{top}\"/>\
         <stop offset=\".6\" stop-color=\"{middle}\"/><stop offset=\"1\" stop-color=\"{bottom}\"/>\
         </linearGradient><rect width=\"400\" height=\"400\" fill=\"url(#f)\"/>"
    )
}

/// Lines of a mountain-like signal, each covering the one behind it.
fn ridges(dice: &mut Dice, c: Palette) -> String {
    let mut out = fade(c.deep, c.ground, c.main);
    for line in 0..15 {
        let base = 128 + line * 17;
        let mut path = format!("M40 {base}");
        for step in 1..=20_i32 {
            let x = 40 + step * 16;
            let from_middle = (step - 10).abs();
            let height = if from_middle < 7 {
                dice.between(6, 74 - from_middle * 9)
            } else {
                dice.between(0, 5)
            };
            let _ = write!(path, "L{x} {}", base - height);
        }
        let _ = write!(
            out,
            "<path d=\"{path}\" fill=\"{}\" stroke=\"{}\" stroke-width=\"2.4\" stroke-linejoin=\"round\"/>",
            mix(c.deep, c.main, line * 5),
            mix(c.main, c.light, 35 + line * 5)
        );
    }
    out
}

/// Big set title on a plain ground with one shape.
fn type_cover(dice: &mut Dice, c: Palette, title: &str, artist: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    for word in title.split_whitespace() {
        match lines.last_mut() {
            Some(line) if line.chars().count() + word.chars().count() < 11 => {
                line.push(' ');
                line.push_str(word);
            }
            _ => lines.push(word.to_string()),
        }
    }
    let longest = lines.iter().map(|l| l.chars().count()).max().unwrap_or(1) as i32;
    let size = (590 / longest.max(1)).clamp(34, 60);
    let mut out = backdrop(c.ground);
    let (x, y) = (dice.between(292, 316), dice.between(300, 318));
    for (radius, fill) in [(126, c.main), (88, c.light), (48, c.deep), (12, c.ground)] {
        let _ = write!(
            out,
            "<circle cx=\"{x}\" cy=\"{y}\" r=\"{radius}\" fill=\"{fill}\"/>"
        );
    }
    let _ = write!(
        out,
        "<g fill=\"{}\" font-family=\"Inter,system-ui,sans-serif\"><g font-size=\"{size}\" \
         font-weight=\"700\" letter-spacing=\"-1.5\">",
        c.ink
    );
    for (i, line) in lines.iter().enumerate() {
        let _ = write!(
            out,
            "<text x=\"22\" y=\"{}\">{}</text>",
            26 + size * 4 / 5 + i as i32 * size,
            xml_escape(line)
        );
    }
    let _ = write!(
        out,
        "</g><text x=\"24\" y=\"376\" font-size=\"15\" font-weight=\"500\">{}</text></g>",
        xml_escape(artist)
    );
    out
}

/// Layered water or cloth.
fn waves(dice: &mut Dice, c: Palette) -> String {
    let mut out = fade(&mix(c.main, c.light, 55), c.light, c.light);
    let _ = write!(
        out,
        "<circle cx=\"{}\" cy=\"104\" r=\"46\" fill=\"{}\"/>",
        dice.between(110, 290),
        c.ink
    );
    for layer in 0..7 {
        let base = 132 + layer * 40;
        let (a, b) = (dice.between(-46, 46), dice.between(-46, 46));
        let _ = write!(
            out,
            "<path d=\"M0 {base}C70 {} 130 {} 200 {base}S330 {} 400 {}V400H0Z\" fill=\"{}\"/>",
            base + a,
            base - a,
            base - b,
            base + b / 2,
            if layer < 4 {
                mix(c.light, c.main, 34 + layer * 22)
            } else {
                mix(c.main, c.deep, (layer - 3) * 28)
            }
        );
    }
    out
}

fn hills(dice: &mut Dice, base: i32, height: i32, fill: &str) -> String {
    let mut path = format!("M0 {base}");
    let mut x = 0;
    while x < 400 {
        let width = dice.between(80, 150);
        let top = base - dice.between(height / 2, height);
        let _ = write!(
            path,
            "Q{} {top} {} {}",
            x + width / 2,
            x + width,
            base - dice.between(0, height / 4)
        );
        x += width;
    }
    format!("<path d=\"{path}V400H0Z\" fill=\"{fill}\"/>")
}

/// Low sun over hills and water.
fn horizon(dice: &mut Dice, c: Palette) -> String {
    let sun = dice.between(130, 270);
    let mut out = fade(c.deep, c.main, c.light);
    let _ = write!(
        out,
        "<circle cx=\"{sun}\" cy=\"196\" r=\"58\" fill=\"{}\"/>",
        c.light
    );
    out += &hills(dice, 246, 70, &mix(c.main, c.deep, 35));
    out += &hills(dice, 262, 46, &mix(c.main, c.deep, 68));
    let _ = write!(
        out,
        "<rect y=\"262\" width=\"400\" height=\"138\" fill=\"{}\"/>",
        c.deep
    );
    for row in 0..9 {
        let half = 62 - row * 5 + dice.between(-10, 10);
        let _ = write!(
            out,
            "<rect x=\"{}\" y=\"{}\" width=\"{}\" height=\"4\" rx=\"2\" fill=\"{}\" fill-opacity=\".{}\"/>",
            sun - half + dice.between(-8, 8),
            274 + row * 13,
            half * 2,
            c.light,
            9 - row
        );
    }
    out
}

fn cassette(dice: &mut Dice, c: Palette) -> String {
    let turn = dice.between(-14, 10);
    let mut out = backdrop(c.ground);
    let _ = write!(
        out,
        "<circle cx=\"200\" cy=\"212\" r=\"168\" fill=\"{light}\"/>\
         <g transform=\"rotate({turn} 200 212)\">\
         <rect x=\"58\" y=\"120\" width=\"284\" height=\"184\" rx=\"14\" fill=\"{deep}\"/>\
         <rect x=\"76\" y=\"136\" width=\"248\" height=\"126\" rx=\"8\" fill=\"{light}\"/>\
         <path d=\"M76 166h248v14H76z\" fill=\"{main}\"/>\
         <path d=\"M76 186h248v8H76z\" fill=\"{mid}\"/>\
         <path d=\"M76 240h248v14a8 8 0 0 1-8 8H84a8 8 0 0 1-8-8z\" fill=\"{main}\"/>\
         <rect x=\"118\" y=\"186\" width=\"164\" height=\"54\" rx=\"27\" fill=\"{deep}\"/>\
         <rect x=\"172\" y=\"197\" width=\"56\" height=\"32\" rx=\"4\" fill=\"{mid}\"/>\
         <g fill=\"{light}\"><circle cx=\"146\" cy=\"213\" r=\"18\"/><circle cx=\"254\" cy=\"213\" r=\"18\"/></g>\
         <g fill=\"{deep}\"><circle cx=\"146\" cy=\"213\" r=\"8\"/><circle cx=\"254\" cy=\"213\" r=\"8\"/></g>\
         <path d=\"M116 304l12-30h144l12 30z\" fill=\"{edge}\"/></g>",
        light = c.light,
        deep = c.deep,
        main = c.main,
        mid = mix(c.main, c.light, 45),
        edge = mix(c.deep, c.main, 40),
    );
    out
}

/// Dark disc with a glowing rim and drifting sparks.
fn eclipse(dice: &mut Dice, c: Palette) -> String {
    let mut out = format!(
        "<radialGradient id=\"g\" cy=\".54\" r=\".62\"><stop offset=\".38\" stop-color=\"{}\"/>\
         <stop offset=\".52\" stop-color=\"{}\"/><stop offset=\"1\" stop-color=\"{}\"/>\
         </radialGradient><rect width=\"400\" height=\"400\" fill=\"url(#g)\"/>",
        c.light, c.main, c.ground
    );
    for _ in 0..34 {
        let _ = write!(
            out,
            "<circle cx=\"{}\" cy=\"{}\" r=\"{}\" fill=\"{}\" fill-opacity=\".{}\"/>",
            dice.between(10, 390),
            dice.between(80, 390),
            dice.between(1, 3),
            c.light,
            dice.between(3, 9)
        );
    }
    let _ = write!(
        out,
        "<circle cx=\"200\" cy=\"216\" r=\"98\" fill=\"{}\"/>\
         <circle cx=\"200\" cy=\"216\" r=\"128\" fill=\"none\" stroke=\"{}\" stroke-width=\"1.5\" stroke-opacity=\".7\"/>",
        c.deep, c.light
    );
    out
}

/// Four by four building blocks.
fn tiles(dice: &mut Dice, c: Palette) -> String {
    let colors = [c.main, c.deep, c.light, c.ground];
    let mut out = backdrop(c.ground);
    for row in 0..4 {
        for column in 0..4 {
            let (x, y) = (column * 100, row * 100);
            let back = dice.below(4);
            let front = (back + 1 + dice.below(3)) % 4;
            let shape = match dice.below(6) {
                0 => "M0 0A100 100 0 0 1 100 100H0Z",
                1 => "M100 0A100 100 0 0 0 0 100H100Z",
                2 => "M0 50A50 50 0 0 1 100 50Z",
                3 => "M50 10A40 40 0 1 0 50 90A40 40 0 1 0 50 10Z",
                4 => "M0 100L100 0V100Z",
                _ => "M0 0H100V33H0ZM0 67H100V100H0Z",
            };
            let _ = write!(
                out,
                "<g transform=\"translate({x} {y})\"><path d=\"M0 0H100V100H0Z\" fill=\"{}\"/>\
                 <path d=\"{shape}\" fill=\"{}\"/></g>",
                colors[back], colors[front]
            );
        }
    }
    out
}

/// Skyline with lit windows in front of a big sun.
fn city(dice: &mut Dice, c: Palette) -> String {
    let sun = dice.between(150, 250);
    let mut out = fade(c.ground, c.main, c.light);
    let _ = write!(
        out,
        "<circle cx=\"{sun}\" cy=\"206\" r=\"96\" fill=\"{}\"/>",
        mix(c.light, c.ink, 40)
    );
    for (layer, fill) in [(0, mix(c.main, c.deep, 45)), (1, c.deep.to_string())] {
        let mut path = String::from("M0 400");
        let mut windows = String::new();
        let mut x = 0;
        while x < 400 {
            let width = dice.between(34, 62);
            let top = dice.between(170 + layer * 60, 270 + layer * 50);
            let _ = write!(path, "V{top}H{}", x + width);
            if layer == 1 {
                for wx in (x + 8..x + width - 10).step_by(12) {
                    for wy in (top + 12..380).step_by(18) {
                        if dice.below(5) < 2 && windows.len() < 1500 {
                            let _ = write!(windows, "M{wx} {wy}h6v8h-6z");
                        }
                    }
                }
            }
            x += width;
        }
        let _ = write!(out, "<path d=\"{path}V400Z\" fill=\"{fill}\"/>");
        if !windows.is_empty() {
            let _ = write!(out, "<path d=\"{windows}\" fill=\"{}\"/>", c.light);
        }
    }
    out
}

/// Wide rainbow bands from the lower corner.
fn arcs(c: Palette) -> String {
    let mut out = backdrop(c.light);
    let bands = [
        c.deep.to_string(),
        c.main.to_string(),
        mix(c.main, c.light, 50),
        mix(c.deep, c.main, 50),
        c.ground.to_string(),
        c.light.to_string(),
        c.deep.to_string(),
    ];
    for (i, fill) in bands.iter().enumerate() {
        let _ = write!(
            out,
            "<circle cx=\"400\" cy=\"400\" r=\"{}\" fill=\"{fill}\"/>",
            352 - i * 44
        );
    }
    out.replace(
        &format!("height=\"400\" fill=\"{}\"", c.light),
        &format!("height=\"400\" fill=\"{}\"", c.ground),
    )
}

/// One cut stone with light and dark faces.
fn crystal(dice: &mut Dice, c: Palette) -> String {
    let mut out = fade(c.ground, c.ground, &mix(c.ground, c.main, 40));
    let turn = dice.between(-12, 12);
    let _ = write!(
        out,
        "<ellipse cx=\"200\" cy=\"368\" rx=\"104\" ry=\"10\" fill=\"{}\" fill-opacity=\".25\"/>\
         <g transform=\"rotate({turn} 200 220)\">",
        c.deep
    );
    let faces = [
        ("200,84 118,164 176,190", 20),
        ("200,84 176,190 238,182", 0),
        ("200,84 238,182 284,160", 60),
        ("118,164 176,190 162,284 108,262", 55),
        ("176,190 238,182 226,290 162,284", 25),
        ("238,182 284,160 296,258 226,290", 85),
        ("108,262 162,284 196,360", 80),
        ("162,284 226,290 196,360", 45),
        ("226,290 296,258 196,360", 100),
    ];
    for (points, shade) in faces {
        let fill = if shade < 50 {
            mix(c.light, c.main, shade * 2)
        } else {
            mix(c.main, c.deep, (shade - 50) * 2)
        };
        let _ = write!(out, "<polygon points=\"{points}\" fill=\"{fill}\"/>");
    }
    out + "</g>"
}

/// Large leaves in front of a round sun.
fn leaves(dice: &mut Dice, c: Palette) -> String {
    let mut out = backdrop(c.ground);
    let _ = write!(
        out,
        "<circle cx=\"{}\" cy=\"168\" r=\"88\" fill=\"{}\"/>",
        dice.between(230, 280),
        c.light
    );
    for (i, turn) in [-64, 58, -36, 34, -12, 12].into_iter().enumerate() {
        let i = i as i32;
        let fill = if i % 2 == 0 {
            mix(c.main, c.deep, 10 + i * 12)
        } else {
            mix(c.main, c.light, 28 - i * 5)
        };
        let _ = write!(
            out,
            "<g transform=\"translate({} 420) rotate({}) scale({})\">\
             <path d=\"M0 0C62-60 58-190 0-262C-58-190-62-60 0 0Z\" fill=\"{fill}\"/>\
             <path d=\"M0 0V-236M0-60L30-100M0-60L-30-100M0-112L32-154M0-112L-32-154M0-164L24-198M0-164L-24-198\" \
             stroke=\"{}\" stroke-width=\"2.5\" fill=\"none\" stroke-opacity=\".55\"/></g>",
            200 + turn,
            turn + dice.between(-6, 6),
            [1.1, 1.05, 1.0, 1.1, 0.95, 1.05][i as usize],
            c.ground
        );
    }
    out
}

/// Ringed planet and stars.
fn planet(dice: &mut Dice, c: Palette) -> String {
    let mut out = fade(c.deep, c.ground, c.main);
    for _ in 0..40 {
        let _ = write!(
            out,
            "<circle cx=\"{}\" cy=\"{}\" r=\"{}\" fill=\"{}\"/>",
            dice.between(6, 394),
            dice.between(76, 394),
            ["0.8", "1.2", "1.8"][dice.below(3)],
            c.ink
        );
    }
    let _ = write!(
        out,
        "<linearGradient id=\"p\" x2=\"1\" y2=\"1\"><stop stop-color=\"{}\"/><stop offset=\".55\" stop-color=\"{}\"/>\
         <stop offset=\"1\" stop-color=\"{}\"/></linearGradient>\
         <g transform=\"rotate(-18 200 226)\">\
         <path d=\"M44 226a156 34 0 0 1 312 0\" fill=\"none\" stroke=\"{light}\" stroke-width=\"9\" stroke-opacity=\".6\"/>\
         <circle cx=\"200\" cy=\"226\" r=\"96\" fill=\"url(#p)\"/>\
         <path d=\"M44 226a156 34 0 0 0 312 0\" fill=\"none\" stroke=\"{light}\" stroke-width=\"9\"/></g>",
        c.light,
        c.main,
        c.deep,
        light = c.light
    );
    out
}

/// Straight road to a low sun.
fn road(dice: &mut Dice, c: Palette) -> String {
    let mut out = fade(c.deep, c.main, c.light);
    let _ = write!(
        out,
        "<circle cx=\"200\" cy=\"218\" r=\"70\" fill=\"{}\"/>",
        c.light
    );
    out += &hills(dice, 244, 64, &mix(c.main, c.deep, 55));
    let _ = write!(
        out,
        "<rect y=\"240\" width=\"400\" height=\"160\" fill=\"{}\"/>\
         <path d=\"M190 240h20l150 160H40z\" fill=\"{}\"/>\
         <path d=\"M188 240h2L40 400H18zM210 240h2l170 160h-22z\" fill=\"{}\"/>",
        mix(c.deep, c.main, 22),
        c.deep,
        mix(c.main, c.light, 50)
    );
    for (y, height, half) in [(252, 10, 1), (274, 18, 2), (306, 28, 4), (350, 50, 7)] {
        let _ = write!(
            out,
            "<path d=\"M{} {y}h{}l{half} {height}h-{}z\" fill=\"{}\"/>",
            200 - half,
            half * 2,
            half * 4,
            c.light
        );
    }
    out
}

#[derive(Clone, Copy)]
enum Hair {
    Short,
    Long,
    Bob,
    Afro,
    Bun,
    Beanie,
    Hat,
    Hood,
}

#[derive(Clone, Copy)]
enum Extra {
    None,
    Headphones,
    Glasses,
    Beard,
}

/// One person in a portrait: middle of the head, size in percent, hair and one more detail.
#[derive(Clone, Copy)]
struct Figure {
    x: i32,
    y: i32,
    scale: i32,
    hair: Hair,
    extra: Extra,
}

struct Tones {
    skin: String,
    shade: String,
    hair: String,
    cloth: String,
    detail: String,
}

fn figure(f: Figure, t: &Tones) -> String {
    let (behind, front) = match f.hair {
        Hair::Short => (
            "",
            "M-47 0C-56-66-20-78 4-78C42-78 56-46 47 0C42-26 30-40 6-40C-18-40-40-28-47 0Z",
        ),
        Hair::Long => (
            "M-54-10C-62-86 62-86 54-10C58 40 72 90 62 130H-62C-72 90-58 40-54-10Z",
            "M-46 10C-48-34-22-46 4-62C22-44 48-34 46 10C58-50 36-78 0-78C-36-78-58-50-46 10Z",
        ),
        Hair::Bob => (
            "M-58 46C-68-88 68-88 58 46C50 58 40 54 36 44H-36C-40 54-50 58-58 46Z",
            "M-46-6C-48-76 48-76 46-6C20-16-20-16-46-6Z",
        ),
        Hair::Afro => (
            "M0-116C46-120 88-84 84-36C92-6 74 28 46 34H-46C-74 28-92-6-84-36C-88-84-46-120 0-116Z",
            "M-44-10C-34-40 34-40 44-10C48-62-48-62-44-10Z",
        ),
        Hair::Bun => (
            "M0-116A24 24 0 1 1 0-68A24 24 0 1 1 0-116Z",
            "M-46 2C-54-82 54-82 46 2C38-38-38-38-46 2Z",
        ),
        Hair::Beanie => (
            "",
            "M-50-18C-54-92 54-92 50-18ZM-53-34H53V-12H-53Z",
        ),
        Hair::Hat => (
            "",
            "M-46-34C-48-96-22-90 0-84C22-90 48-96 46-34ZM-84-34C-40-50 40-50 84-34C40-20-40-20-84-34Z",
        ),
        Hair::Hood => (
            "M-70 110C-92-30-62-98 0-98C62-98 92-30 70 110Z",
            "M-70 110C-92-30-62-98 0-98C62-98 92-30 70 110C36 90 54-56 0-58C-54-56-36 90-70 110Z",
        ),
    };
    let beard = matches!(f.extra, Extra::Beard).then(|| {
        format!(
            "<path d=\"M-44 4C-42 62-18 68 0 68C18 68 42 62 44 4C32 34 16 24 0 24C-16 24-32 34-44 4Z\" fill=\"{}\"/>",
            t.hair
        )
    });
    let extra = match f.extra {
        Extra::Headphones => format!(
            "<path d=\"M-54 6C-62-92 62-92 54 6\" fill=\"none\" stroke=\"{0}\" stroke-width=\"9\"/>\
             <path d=\"M-66-10h18v40h-18zM48-10h18v40h-18z\" fill=\"{0}\" stroke=\"{0}\" stroke-width=\"6\" stroke-linejoin=\"round\"/>",
            t.detail
        ),
        Extra::Glasses => format!(
            "<path d=\"M-36-10h28v20h-28zM8-10h28v20H8zM-8-4H8\" fill=\"{0}\" stroke=\"{0}\" stroke-width=\"5\" stroke-linejoin=\"round\"/>",
            t.detail
        ),
        _ => String::new(),
    };
    format!(
        "<g transform=\"translate({x} {y}) scale({scale:.2})\">\
         <path d=\"{behind}\" fill=\"{hair}\"/>\
         <path d=\"M-132 240C-134 136-84 110-30 94H30C84 110 134 136 132 240Z\" fill=\"{cloth}\"/>\
         <path d=\"M-23 30H23V92C23 112-23 112-23 92Z\" fill=\"{shade}\"/>\
         <path d=\"M-44-8C-44-76 44-76 44-8C44 36 20 58 0 58C-20 58-44 36-44-8Z\" fill=\"{skin}\"/>\
         <path d=\"M8-58C56-56 48 24 34 38C24 50 12 58 0 58C26 30 24-26 8-58Z\" fill=\"{shade}\"/>\
         {beard}<path d=\"{front}\" fill=\"{hair}\"/>{extra}</g>",
        x = f.x,
        y = f.y,
        scale = f64::from(f.scale) / 100.0,
        hair = t.hair,
        cloth = t.cloth,
        shade = t.shade,
        skin = t.skin,
        beard = beard.unwrap_or_default(),
    )
}

/// Two-tone portrait of a singer or a band; "Various Artists" is four people in four colours.
fn portrait(id: &str) -> String {
    let (c, figures) = artist_look(id);
    if figures.is_empty() {
        let mut out = String::new();
        let looks = [
            (Hair::Short, Extra::Headphones, NAVY),
            (Hair::Bob, Extra::None, CORAL),
            (Hair::Afro, Extra::Glasses, MUSTARD),
            (Hair::Hat, Extra::Beard, SEA),
        ];
        for (i, (hair, extra, colors)) in looks.into_iter().enumerate() {
            let person = Figure {
                x: 100,
                y: 96,
                scale: 62,
                hair,
                extra,
            };
            let _ = write!(
                out,
                "<svg x=\"{}\" y=\"{}\" width=\"200\" height=\"200\">\
                 <rect width=\"200\" height=\"200\" fill=\"{}\"/>{}</svg>",
                (i % 2) * 200,
                (i / 2) * 200,
                colors.main,
                figure(person, &tones(colors, 0))
            );
        }
        return out;
    }
    let mut out = fade(&mix(c.main, c.light, 30), c.main, &mix(c.main, c.deep, 45));
    let _ = write!(
        out,
        "<circle cx=\"200\" cy=\"188\" r=\"158\" fill=\"{}\"/>",
        mix(c.main, c.light, 48)
    );
    for (i, person) in figures.iter().enumerate() {
        out += &figure(*person, &tones(c, (figures.len() - 1 - i) as i32));
    }
    out
}

/// Colours of one person; people further back are a little darker.
fn tones(c: Palette, depth: i32) -> Tones {
    let back = depth * 14;
    Tones {
        skin: mix(&mix(c.light, "#ffffff", 20), c.main, back),
        shade: mix(&mix(c.light, c.main, 55), c.deep, back),
        hair: mix(c.deep, c.main, back),
        cloth: mix(c.deep, c.main, 24 + back),
        detail: mix(c.ink, c.main, 30),
    }
}

/// Soft colour fields with one line motif.
fn mix_cover(id: &str) -> String {
    const BARS: [i32; 7] = [36, 70, 52, 104, 64, 88, 40];
    let mut dice = Dice::new(id);
    let (main, light, motif) = mix_look(id).unwrap_or((DUSK.main, DUSK.light, dice.below(6)));
    let mut out = format!(
        "<radialGradient id=\"a\"><stop stop-color=\"{light}\"/><stop offset=\"1\" stop-color=\"{light}\" stop-opacity=\"0\"/></radialGradient>\
         <radialGradient id=\"b\"><stop stop-color=\"{mid}\"/><stop offset=\"1\" stop-color=\"{mid}\" stop-opacity=\"0\"/></radialGradient>\
         <rect width=\"400\" height=\"400\" fill=\"{main}\"/>\
         <circle cx=\"{}\" cy=\"{}\" r=\"260\" fill=\"url(#b)\"/>\
         <circle cx=\"{}\" cy=\"{}\" r=\"190\" fill=\"url(#a)\" fill-opacity=\".85\"/>",
        dice.between(20, 160),
        dice.between(40, 150),
        dice.between(250, 380),
        dice.between(260, 380),
        mid = mix(main, light, 40),
    );
    for i in 0..7_i32 {
        let _ = match motif {
            0 => write!(
                out,
                "<circle cx=\"200\" cy=\"200\" r=\"{}\" fill=\"none\" stroke=\"#fff\" stroke-opacity=\".{}\" stroke-width=\"3\"/>",
                40 + i * 24,
                8 - i
            ),
            1 => write!(
                out,
                "<path d=\"M0 {0}C120 {1} 260 {2} 400 {0}\" fill=\"none\" stroke=\"#fff\" stroke-opacity=\".{3}\" stroke-width=\"3\"/>",
                140 + i * 20,
                60 + i * 14,
                280 + i * 10,
                8 - i
            ),
            2 => write!(
                out,
                "<rect x=\"{}\" y=\"{}\" width=\"14\" height=\"{}\" rx=\"7\" fill=\"#fff\" fill-opacity=\".8\"/>",
                106 + i * 29,
                200 - BARS[i as usize],
                2 * BARS[i as usize]
            ),
            3 => write!(
                out,
                "<path d=\"M{} 40l120 320\" stroke=\"#fff\" stroke-opacity=\".{}\" stroke-width=\"{}\" stroke-linecap=\"round\"/>",
                50 + i * 30,
                2 + i,
                14 - i * 2
            ),
            4 => write!(
                out,
                "<ellipse cx=\"200\" cy=\"200\" rx=\"150\" ry=\"52\" transform=\"rotate({} 200 200)\" fill=\"none\" stroke=\"#fff\" stroke-opacity=\".6\" stroke-width=\"3\"/>",
                i * 26
            ),
            _ => write!(
                out,
                "<path d=\"M{0} 200a{1} {1} 0 0 1 {2} 0\" fill=\"none\" stroke=\"#fff\" stroke-opacity=\".{3}\" stroke-width=\"10\" transform=\"rotate({4} 200 200)\"/>",
                180 - i * 20,
                20 + i * 20,
                40 + i * 40,
                8 - i,
                i * 40
            ),
        };
    }
    out
}

/// Radio rings around a small mast.
fn station_cover(id: &str) -> String {
    let c = station_palette(id);
    let mut out = fade(c.deep, c.main, &mix(c.main, c.light, 60));
    for i in 0..5_i32 {
        let _ = write!(
            out,
            "<circle cx=\"200\" cy=\"176\" r=\"{}\" fill=\"none\" stroke=\"{}\" stroke-width=\"10\" stroke-opacity=\".{}\"/>",
            44 + i * 34,
            c.light,
            9 - i * 2
        );
    }
    let _ = write!(
        out,
        "<path d=\"M200 176L150 400h100z\" fill=\"{}\"/><circle cx=\"200\" cy=\"176\" r=\"20\" fill=\"{}\"/>",
        c.deep, c.ink
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_are_small_repeatable_and_use_their_main_colour() {
        for (kind, id) in [
            ("album", "alb_01"),
            ("album", "alb_09"),
            ("album", "alb_20"),
            ("album", "alb_unknown"),
            ("artist", "art_harbor_choir"),
            ("artist", "art_various"),
            ("artist", "art_unknown"),
            ("playlist", "pl_demo_collab"),
            ("station", "stn_demo_1"),
            ("mood", "mood_jazz"),
            ("mix", "favorites"),
        ] {
            let svg = render(kind, id, "A & B <Demo>", "The \"Band\"");
            assert_eq!(svg, render(kind, id, "A & B <Demo>", "The \"Band\""));
            assert!(svg.len() < 6 * 1024, "{kind}/{id}: {} bytes", svg.len());
            assert!(svg.contains("A &amp; B &lt;Demo&gt;"), "{kind}/{id}");
            if id != "art_various" {
                assert!(svg.contains(main_color(kind, id)), "{kind}/{id}");
            }
        }
    }
}
