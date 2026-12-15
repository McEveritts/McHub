//! Shared DTOs and window-normalization helpers for Live TV Electronic Program Guide (EPG).

use serde::{Deserialize, Serialize};

pub const EPG_DEFAULT_HOURS: u32 = 6;
pub const EPG_MIN_HOURS: u32 = 1;
pub const EPG_MAX_HOURS: u32 = 24;
pub const EPG_ALLOWED_BUCKETS: [u32; 3] = [6, 12, 24];

/// Validates `raw` (`1..=24`) and normalizes it onto the supported EPG window buckets (`6`, `12`, `24`).
/// Returns `None` when `raw` is outside `1..=24`.
pub fn normalize_epg_hours(raw: u32) -> Option<u32> {
    if !(EPG_MIN_HOURS..=EPG_MAX_HOURS).contains(&raw) {
        return None;
    }
    if raw <= 6 {
        Some(6)
    } else if raw <= 12 {
        Some(12)
    } else {
        Some(24)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct EpgProgram {
    pub id: String,
    pub channel_id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub episode_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overview: Option<String>,
    pub start_at: String,
    pub end_at: String,
    #[serde(default)]
    pub is_live: bool,
    #[serde(default)]
    pub is_new: bool,
    #[serde(default)]
    pub is_movie: bool,
    #[serde(default)]
    pub is_sports: bool,
    #[serde(default)]
    pub is_news: bool,
    #[serde(default)]
    pub is_kids: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub genres: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub official_rating: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct EpgChannel {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub number: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_url: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default)]
    pub programs: Vec<EpgProgram>,
}

fn normalized_words(raw: &str) -> Vec<String> {
    raw.split(|c: char| !c.is_alphanumeric())
        .filter(|part| !part.is_empty())
        .map(str::to_lowercase)
        .collect()
}

fn has_word(words: &[String], candidates: &[&str]) -> bool {
    words.iter().any(|w| candidates.contains(&w.as_str()))
}

fn has_word_pair(words: &[String], pairs: &[(&str, &str)]) -> bool {
    words
        .windows(2)
        .any(|win| pairs.iter().any(|&(a, b)| win[0] == a && win[1] == b))
}

fn has_word_triple(words: &[String], triples: &[(&str, &str, &str)]) -> bool {
    words.windows(3).any(|win| {
        triples
            .iter()
            .any(|&(a, b, c)| win[0] == a && win[1] == b && win[2] == c)
    })
}

const SPORTS_WORDS: &[&str] = &[
    "sport",
    "sports",
    "sportsnet",
    "motorsport",
    "motorsports",
    "esport",
    "esports",
    "multisport",
    "watersport",
    "watersports",
    "football",
    "basketball",
    "baseball",
    "hockey",
    "soccer",
    "futbol",
    "fútbol",
    "tennis",
    "pickleball",
    "badminton",
    "squash",
    "golf",
    "boxing",
    "mma",
    "ufc",
    "wrestling",
    "kickboxing",
    "judo",
    "karate",
    "taekwondo",
    "rugby",
    "cricket",
    "lacrosse",
    "volleyball",
    "softball",
    "handball",
    "netball",
    "athletics",
    "gymnastics",
    "swimming",
    "diving",
    "cycling",
    "rowing",
    "sailing",
    "surfing",
    "skateboarding",
    "skiing",
    "snowboarding",
    "curling",
    "bobsled",
    "luge",
    "biathlon",
    "triathlon",
    "marathon",
    "olympics",
    "nascar",
    "indycar",
    "motogp",
    "f1",
    "bowling",
    "billiards",
    "snooker",
    "darts",
    "rodeo",
    "equestrian",
    "polo",
    "archery",
    "fencing",
    "weightlifting",
    "nfl",
    "nba",
    "wnba",
    "nhl",
    "mlb",
    "mls",
    "ncaa",
    "pga",
    "lpga",
    "atp",
    "wta",
    "uefa",
    "fifa",
];

const SPORTS_PAIRS: &[(&str, &str)] = &[
    ("auto", "racing"),
    ("car", "racing"),
    ("motor", "racing"),
    ("motorcycle", "racing"),
    ("boat", "racing"),
    ("horse", "racing"),
    ("drag", "racing"),
    ("harness", "racing"),
    ("martial", "arts"),
    ("formula", "1"),
    ("formula", "one"),
    ("figure", "skating"),
    ("speed", "skating"),
    ("track", "field"),
];

const SPORTS_TRIPLES: &[(&str, &str, &str)] = &[("track", "and", "field")];

const CHANNEL_NAME_SPORTS_WORDS: &[&str] = &[
    "sport",
    "sports",
    "sportsnet",
    "motorsport",
    "motorsports",
    "esport",
    "esports",
];

const MOVIE_WORDS: &[&str] = &["movie", "movies", "film", "films", "cinema", "telefilm"];

const NEWS_WORDS: &[&str] = &["news", "newsmagazine", "newscast", "journalism"];
const NEWS_PAIRS: &[(&str, &str)] = &[("current", "affairs"), ("public", "affairs")];
const CHANNEL_NAME_NEWS_WORDS: &[&str] = &["news", "newscast"];

const KIDS_WORDS: &[&str] = &[
    "kids",
    "kid",
    "children",
    "childrens",
    "family",
    "cartoon",
    "cartoons",
    "disney",
];
const CHANNEL_NAME_KIDS_WORDS: &[&str] = &["kids", "children", "childrens", "cartoon", "cartoons"];

/// Returns `true` when an EPG genre, XMLTV category, or channel tag/group denotes sports.
pub fn epg_label_is_sports(label: &str) -> bool {
    let words = normalized_words(label);
    has_word(&words, SPORTS_WORDS)
        || has_word_pair(&words, SPORTS_PAIRS)
        || has_word_triple(&words, SPORTS_TRIPLES)
}

/// Returns `true` when an EPG genre, XMLTV category, or channel tag/group denotes movies.
pub fn epg_label_is_movie(label: &str) -> bool {
    let words = normalized_words(label);
    has_word(&words, MOVIE_WORDS)
}

/// Returns `true` when an EPG genre, XMLTV category, or channel tag/group denotes news.
pub fn epg_label_is_news(label: &str) -> bool {
    let words = normalized_words(label);
    has_word(&words, NEWS_WORDS) || has_word_pair(&words, NEWS_PAIRS)
}

/// Returns `true` when an EPG genre, XMLTV category, or channel tag/group denotes kids/family.
pub fn epg_label_is_kids(label: &str) -> bool {
    let words = normalized_words(label);
    has_word(&words, KIDS_WORDS)
}

/// Conservative channel-name fallback for tuners/playlists that omit channel tags.
pub fn epg_channel_name_is_sports(name: &str) -> bool {
    let words = normalized_words(name);
    has_word(&words, CHANNEL_NAME_SPORTS_WORDS)
}

pub fn epg_channel_name_is_movie(name: &str) -> bool {
    let words = normalized_words(name);
    has_word(&words, MOVIE_WORDS)
}

pub fn epg_channel_name_is_news(name: &str) -> bool {
    let words = normalized_words(name);
    has_word(&words, CHANNEL_NAME_NEWS_WORDS)
}

pub fn epg_channel_name_is_kids(name: &str) -> bool {
    let words = normalized_words(name);
    has_word(&words, CHANNEL_NAME_KIDS_WORDS)
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct EpgGuideResponse {
    pub window_start: String,
    pub window_end: String,
    pub generated_at: String,
    pub hours: u32,
    pub demo_mode: bool,
    #[serde(default)]
    pub channels: Vec<EpgChannel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jellyfin_error: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_epg_hours_clamps_to_allowed_buckets_and_rejects_out_of_range() {
        assert_eq!(normalize_epg_hours(0), None);
        assert_eq!(normalize_epg_hours(25), None);
        assert_eq!(normalize_epg_hours(100), None);

        assert_eq!(normalize_epg_hours(1), Some(6));
        assert_eq!(normalize_epg_hours(6), Some(6));
        assert_eq!(normalize_epg_hours(7), Some(12));
        assert_eq!(normalize_epg_hours(12), Some(12));
        assert_eq!(normalize_epg_hours(13), Some(24));
        assert_eq!(normalize_epg_hours(24), Some(24));
    }

    #[test]
    fn label_matchers_cover_m3u_groups_and_xmltv_sports_categories() {
        for label in [
            "Sports",
            "National Sports",
            "Regional Sports",
            "Sports talk",
            "Sports event",
            "Sports non-event",
            "Action sports",
            "Multi-sport event",
            "Auto racing",
            "Boat racing",
            "Hockey",
            "Mixed martial arts",
            "Table tennis",
            "Soccer",
            "Fútbol",
            "Formula 1",
            "Rowing",
            "Golf",
            "Boxing",
            "E-sports",
        ] {
            assert!(epg_label_is_sports(label), "expected sports: {label}");
        }

        for non_sport in [
            "Transport",
            "Passport",
            "Entertainment",
            "Documentaries",
            "Auto",
            "Outdoors",
            "Series",
            "House/garden",
            "Movies",
            "News & Weather",
            "Kids & Family",
            "Local TV",
        ] {
            assert!(
                !epg_label_is_sports(non_sport),
                "unexpected sports match: {non_sport}"
            );
        }

        assert!(epg_label_is_movie("Movies"));
        assert!(epg_label_is_movie("Feature Film"));
        assert!(!epg_label_is_movie("Series"));

        assert!(epg_label_is_news("News & Weather"));
        assert!(epg_label_is_news("Current affairs"));
        assert!(!epg_label_is_news("ESPNews"));
        assert!(!epg_label_is_news("Documentary"));

        assert!(epg_label_is_kids("Kids & Family"));
        assert!(epg_label_is_kids("Children's"));
        assert!(!epg_label_is_kids("Drama"));

        assert!(epg_channel_name_is_sports("NBC Sports Boston"));
        assert!(epg_channel_name_is_sports("MSG Sportsnet"));
        assert!(!epg_channel_name_is_sports("Transport TV"));
        assert!(epg_channel_name_is_news("BBC World News"));
        assert!(!epg_channel_name_is_news("ESPNews"));
        assert!(epg_channel_name_is_movie("Cinema Prime HD"));
        assert!(epg_channel_name_is_kids("Family & Kids HD"));
    }
}
