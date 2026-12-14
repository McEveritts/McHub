//! Demo Mode fixtures and bounded per-user favorite/played overlay for Native Library.
//!
//! Reuses `crate::jellyfin::demo_catalog` and `crate::player::demo` episode IDs so every
//! playable movie and episode opens seamlessly in `/watch/{id}` under `MCHUB_DEMO_MODE=true`.

use crate::auth::AuthUser;
use crate::error::{ApiError, ApiResult};
use crate::jellyfin;
use crate::library::jf::{
    build_jellyfin_url, format_duration_short, format_episode_play_label,
    sanitize_remote_trailer_url,
};
use crate::library::{DemoItemOverride, LibraryItemsParams};
use crate::state::AppState;
use mchub_models::{
    library_paths, EpisodeEntry, LibraryChildrenResponse, LibraryFilter, LibraryGenre,
    LibraryGenresResponse, LibraryItem, LibraryItemsResponse, LibraryKind, LibraryOrder,
    LibrarySimilarResponse, LibrarySort, LibraryView, LibraryViewsResponse, MediaItem, MediaKind,
    PersonCredit, SeasonEntry, SeriesEpisodesResponse, TitleDetailResponse, TitleMediaSpecs,
    TitleTrailer, UserDataStatus, MAX_SIMILAR_ITEMS, MAX_TITLE_CAST, MAX_TITLE_CREW,
};
use std::collections::{BTreeMap, HashMap, HashSet};

const TICKS_PER_MINUTE: i64 = 600_000_000;

const DEMO_VIEW_MOVIES: &str = "demo-view-movies";
const DEMO_VIEW_TVSHOWS: &str = "demo-view-tvshows";
const DEMO_VIEW_BOXSETS: &str = "demo-view-boxsets";

struct GenreDef {
    id: &'static str,
    name: &'static str,
}

const DEMO_GENRES: &[GenreDef] = &[
    GenreDef {
        id: "demo-genre-action",
        name: "Action",
    },
    GenreDef {
        id: "demo-genre-adventure",
        name: "Adventure",
    },
    GenreDef {
        id: "demo-genre-animation",
        name: "Animation",
    },
    GenreDef {
        id: "demo-genre-drama",
        name: "Drama",
    },
    GenreDef {
        id: "demo-genre-family",
        name: "Family",
    },
    GenreDef {
        id: "demo-genre-history",
        name: "History",
    },
    GenreDef {
        id: "demo-genre-mystery",
        name: "Mystery",
    },
    GenreDef {
        id: "demo-genre-scifi",
        name: "Sci-Fi",
    },
    GenreDef {
        id: "demo-genre-thriller",
        name: "Thriller",
    },
];

struct DemoPersonSpec {
    id: &'static str,
    name: &'static str,
    role: Option<&'static str>,
    kind: &'static str,
}

struct DemoTrailerSpec {
    name: &'static str,
    local_item_id: Option<&'static str>,
    remote_url: Option<&'static str>,
}

struct DemoSpecsFixture {
    resolution: &'static str,
    hdr: Option<&'static str>,
    video_codec: &'static str,
    audio_codec: &'static str,
    audio_channels: &'static str,
    subtitle_languages: &'static [&'static str],
    container: &'static str,
    version_count: usize,
}

struct DemoTitleMeta {
    id: &'static str,
    added_rank: u32,
    premiere_date: &'static str,
    end_year: Option<u32>,
    official_rating: &'static str,
    critic_rating: f32,
    tagline: &'static str,
    genres: &'static [&'static str],
    studios: &'static [&'static str],
    default_favorite: bool,
    default_played: bool,
    default_resume_pct: Option<f32>,
    cast: &'static [DemoPersonSpec],
    crew: &'static [DemoPersonSpec],
    specs: Option<DemoSpecsFixture>,
    trailers: &'static [DemoTrailerSpec],
}

struct DemoCollectionSpec {
    id: &'static str,
    title: &'static str,
    year: u32,
    added_rank: u32,
    premiere_date: &'static str,
    community_rating: f32,
    tagline: &'static str,
    overview: &'static str,
    poster_source_id: &'static str,
    genres: &'static [&'static str],
    studios: &'static [&'static str],
    default_favorite: bool,
    member_ids: &'static [&'static str],
}

struct DemoSeasonSpec {
    id: &'static str,
    series_id: &'static str,
    season_number: u32,
    name: &'static str,
}

struct DemoEpisodeFixture {
    id: &'static str,
    series_id: &'static str,
    season_id: &'static str,
    season_number: u32,
    episode_number: u32,
    title: &'static str,
    premiere_date: &'static str,
    runtime_minutes: u32,
    community_rating: f32,
    overview: &'static str,
    default_played: bool,
    default_played_pct: Option<f32>,
    is_missing: bool,
    is_unaired: bool,
}

const SPECS_4K_DV: DemoSpecsFixture = DemoSpecsFixture {
    resolution: "4K",
    hdr: Some("Dolby Vision"),
    video_codec: "HEVC",
    audio_codec: "TrueHD",
    audio_channels: "7.1",
    subtitle_languages: &["English", "Spanish", "French"],
    container: "MKV",
    version_count: 2,
};

const SPECS_4K_HDR10: DemoSpecsFixture = DemoSpecsFixture {
    resolution: "4K",
    hdr: Some("HDR10"),
    video_codec: "HEVC",
    audio_codec: "EAC3",
    audio_channels: "5.1",
    subtitle_languages: &["English", "Spanish"],
    container: "MKV",
    version_count: 1,
};

const SPECS_1080P_SDR: DemoSpecsFixture = DemoSpecsFixture {
    resolution: "1080p",
    hdr: None,
    video_codec: "H.264",
    audio_codec: "AAC",
    audio_channels: "5.1",
    subtitle_languages: &["English", "French", "German"],
    container: "MP4",
    version_count: 1,
};

const DEMO_TITLE_META: &[DemoTitleMeta] = &[
    DemoTitleMeta {
        id: "demo-movie-dune2",
        added_rank: 60,
        premiere_date: "2024-03-01",
        end_year: None,
        official_rating: "PG-13",
        critic_rating: 92.0,
        tagline: "Long live the fighters.",
        genres: &[
            "demo-genre-scifi",
            "demo-genre-adventure",
            "demo-genre-drama",
        ],
        studios: &["Legendary Pictures", "Warner Bros."],
        default_favorite: true,
        default_played: false,
        default_resume_pct: None,
        cast: &[
            DemoPersonSpec {
                id: "demo-person-tchalamet",
                name: "Timothee Chalamet",
                role: Some("Paul Atreides"),
                kind: "Actor",
            },
            DemoPersonSpec {
                id: "demo-person-zendaya",
                name: "Zendaya",
                role: Some("Chani"),
                kind: "Actor",
            },
            DemoPersonSpec {
                id: "demo-person-rferguson",
                name: "Rebecca Ferguson",
                role: Some("Lady Jessica"),
                kind: "Actor",
            },
            DemoPersonSpec {
                id: "demo-person-jbardem",
                name: "Javier Bardem",
                role: Some("Stilgar"),
                kind: "Actor",
            },
        ],
        crew: &[
            DemoPersonSpec {
                id: "demo-person-dvilleneuve",
                name: "Denis Villeneuve",
                role: Some("Director"),
                kind: "Director",
            },
            DemoPersonSpec {
                id: "demo-person-jspaihts",
                name: "Jon Spaihts",
                role: Some("Screenplay"),
                kind: "Writer",
            },
        ],
        specs: Some(SPECS_4K_DV),
        trailers: &[
            DemoTrailerSpec {
                name: "Local Theatrical Preview",
                local_item_id: Some("demo-movie-dune2"),
                remote_url: None,
            },
            DemoTrailerSpec {
                name: "Official Trailer",
                local_item_id: None,
                remote_url: Some("https://www.youtube.com/watch?v=Way9Dexny3w"),
            },
        ],
    },
    DemoTitleMeta {
        id: "demo-movie-arrival",
        added_rank: 50,
        premiere_date: "2016-11-11",
        end_year: None,
        official_rating: "PG-13",
        critic_rating: 94.0,
        tagline: "Why are they here?",
        genres: &["demo-genre-scifi", "demo-genre-drama", "demo-genre-mystery"],
        studios: &["Paramount Pictures", "FilmNation"],
        default_favorite: true,
        default_played: true,
        default_resume_pct: None,
        cast: &[
            DemoPersonSpec {
                id: "demo-person-aadams",
                name: "Amy Adams",
                role: Some("Louise Banks"),
                kind: "Actor",
            },
            DemoPersonSpec {
                id: "demo-person-jrenner",
                name: "Jeremy Renner",
                role: Some("Ian Donnelly"),
                kind: "Actor",
            },
            DemoPersonSpec {
                id: "demo-person-fwhitaker",
                name: "Forest Whitaker",
                role: Some("Colonel Weber"),
                kind: "Actor",
            },
        ],
        crew: &[
            DemoPersonSpec {
                id: "demo-person-dvilleneuve",
                name: "Denis Villeneuve",
                role: Some("Director"),
                kind: "Director",
            },
            DemoPersonSpec {
                id: "demo-person-eheisserer",
                name: "Eric Heisserer",
                role: Some("Writer"),
                kind: "Writer",
            },
        ],
        specs: Some(SPECS_4K_HDR10),
        trailers: &[DemoTrailerSpec {
            name: "Official Trailer",
            local_item_id: None,
            remote_url: Some("https://www.youtube.com/watch?v=tFMo3UJ4B4g"),
        }],
    },
    DemoTitleMeta {
        id: "demo-movie-wildrobot",
        added_rank: 55,
        premiere_date: "2024-09-27",
        end_year: None,
        official_rating: "PG",
        critic_rating: 97.0,
        tagline: "Discover your true nature.",
        genres: &[
            "demo-genre-animation",
            "demo-genre-family",
            "demo-genre-adventure",
        ],
        studios: &["DreamWorks Animation"],
        default_favorite: false,
        default_played: false,
        default_resume_pct: None,
        cast: &[
            DemoPersonSpec {
                id: "demo-person-lnyongo",
                name: "Lupita Nyong'o",
                role: Some("Roz (voice)"),
                kind: "Actor",
            },
            DemoPersonSpec {
                id: "demo-person-ppascal",
                name: "Pedro Pascal",
                role: Some("Fink (voice)"),
                kind: "Actor",
            },
            DemoPersonSpec {
                id: "demo-person-kconnor",
                name: "Kit Connor",
                role: Some("Brightbill (voice)"),
                kind: "Actor",
            },
        ],
        crew: &[DemoPersonSpec {
            id: "demo-person-csanders",
            name: "Chris Sanders",
            role: Some("Director"),
            kind: "Director",
        }],
        specs: Some(SPECS_4K_HDR10),
        trailers: &[DemoTrailerSpec {
            name: "Official Trailer",
            local_item_id: None,
            remote_url: Some("https://www.youtube.com/watch?v=67vbA5ZJdKQ"),
        }],
    },
    DemoTitleMeta {
        id: "demo-movie-interstellar",
        added_rank: 45,
        premiere_date: "2014-11-07",
        end_year: None,
        official_rating: "PG-13",
        critic_rating: 73.0,
        tagline: "Mankind was born on Earth. It was never meant to die here.",
        genres: &[
            "demo-genre-scifi",
            "demo-genre-adventure",
            "demo-genre-drama",
        ],
        studios: &["Syncopy", "Paramount Pictures"],
        default_favorite: false,
        default_played: true,
        default_resume_pct: None,
        cast: &[
            DemoPersonSpec {
                id: "demo-person-mmcconaughey",
                name: "Matthew McConaughey",
                role: Some("Joseph Cooper"),
                kind: "Actor",
            },
            DemoPersonSpec {
                id: "demo-person-ahathaway",
                name: "Anne Hathaway",
                role: Some("Amelia Brand"),
                kind: "Actor",
            },
            DemoPersonSpec {
                id: "demo-person-jchastain",
                name: "Jessica Chastain",
                role: Some("Murph"),
                kind: "Actor",
            },
        ],
        crew: &[
            DemoPersonSpec {
                id: "demo-person-cnolan",
                name: "Christopher Nolan",
                role: Some("Director"),
                kind: "Director",
            },
            DemoPersonSpec {
                id: "demo-person-jnolan",
                name: "Jonathan Nolan",
                role: Some("Writer"),
                kind: "Writer",
            },
        ],
        specs: Some(SPECS_4K_HDR10),
        trailers: &[DemoTrailerSpec {
            name: "Official Trailer",
            local_item_id: None,
            remote_url: Some("https://www.youtube.com/watch?v=zSWdZVtXT7E"),
        }],
    },
    DemoTitleMeta {
        id: "demo-movie-conclave",
        added_rank: 52,
        premiere_date: "2024-10-25",
        end_year: None,
        official_rating: "PG",
        critic_rating: 93.0,
        tagline: "What happens behind these walls will change everything.",
        genres: &[
            "demo-genre-drama",
            "demo-genre-thriller",
            "demo-genre-mystery",
        ],
        studios: &["Focus Features", "FilmNation"],
        default_favorite: false,
        default_played: false,
        default_resume_pct: Some(30.0),
        cast: &[
            DemoPersonSpec {
                id: "demo-person-rfiennes",
                name: "Ralph Fiennes",
                role: Some("Cardinal Lawrence"),
                kind: "Actor",
            },
            DemoPersonSpec {
                id: "demo-person-stucci",
                name: "Stanley Tucci",
                role: Some("Cardinal Bellini"),
                kind: "Actor",
            },
            DemoPersonSpec {
                id: "demo-person-jlithgow",
                name: "John Lithgow",
                role: Some("Cardinal Tremblay"),
                kind: "Actor",
            },
        ],
        crew: &[
            DemoPersonSpec {
                id: "demo-person-eberger",
                name: "Edward Berger",
                role: Some("Director"),
                kind: "Director",
            },
            DemoPersonSpec {
                id: "demo-person-pstraughan",
                name: "Peter Straughan",
                role: Some("Writer"),
                kind: "Writer",
            },
        ],
        specs: Some(SPECS_1080P_SDR),
        trailers: &[DemoTrailerSpec {
            name: "Official Trailer",
            local_item_id: None,
            remote_url: Some("https://www.youtube.com/watch?v=JX9jasdi3ic"),
        }],
    },
    DemoTitleMeta {
        id: "demo-movie-blade2049",
        added_rank: 40,
        premiere_date: "2017-10-06",
        end_year: None,
        official_rating: "R",
        critic_rating: 88.0,
        tagline: "More human than human.",
        genres: &[
            "demo-genre-scifi",
            "demo-genre-mystery",
            "demo-genre-thriller",
        ],
        studios: &["Alcon Entertainment", "Columbia Pictures"],
        default_favorite: false,
        default_played: false,
        default_resume_pct: None,
        cast: &[
            DemoPersonSpec {
                id: "demo-person-rgosling",
                name: "Ryan Gosling",
                role: Some("Officer K"),
                kind: "Actor",
            },
            DemoPersonSpec {
                id: "demo-person-hford",
                name: "Harrison Ford",
                role: Some("Rick Deckard"),
                kind: "Actor",
            },
            DemoPersonSpec {
                id: "demo-person-adearmas",
                name: "Ana de Armas",
                role: Some("Joi"),
                kind: "Actor",
            },
        ],
        crew: &[DemoPersonSpec {
            id: "demo-person-dvilleneuve",
            name: "Denis Villeneuve",
            role: Some("Director"),
            kind: "Director",
        }],
        specs: Some(SPECS_4K_DV),
        trailers: &[DemoTrailerSpec {
            name: "Official Trailer",
            local_item_id: None,
            remote_url: Some("https://www.youtube.com/watch?v=gCcx85zbxz4"),
        }],
    },
    // Shows
    DemoTitleMeta {
        id: "demo-show-severance",
        added_rank: 65,
        premiere_date: "2022-02-18",
        end_year: None,
        official_rating: "TV-MA",
        critic_rating: 97.0,
        tagline: "There's more to work than life.",
        genres: &[
            "demo-genre-scifi",
            "demo-genre-thriller",
            "demo-genre-drama",
        ],
        studios: &["Fifth Season", "Red Hour Productions"],
        default_favorite: true,
        default_played: false,
        default_resume_pct: None,
        cast: &[
            DemoPersonSpec {
                id: "demo-person-ascott",
                name: "Adam Scott",
                role: Some("Mark Scout"),
                kind: "Actor",
            },
            DemoPersonSpec {
                id: "demo-person-blower",
                name: "Britt Lower",
                role: Some("Helly R."),
                kind: "Actor",
            },
            DemoPersonSpec {
                id: "demo-person-ztillman",
                name: "Tramell Tillman",
                role: Some("Seth Milchick"),
                kind: "Actor",
            },
            DemoPersonSpec {
                id: "demo-person-jturturro",
                name: "John Turturro",
                role: Some("Irving Bailiff"),
                kind: "Actor",
            },
        ],
        crew: &[
            DemoPersonSpec {
                id: "demo-person-derickson",
                name: "Dan Erickson",
                role: Some("Creator"),
                kind: "Creator",
            },
            DemoPersonSpec {
                id: "demo-person-bstiller",
                name: "Ben Stiller",
                role: Some("Director"),
                kind: "Director",
            },
        ],
        specs: None,
        trailers: &[DemoTrailerSpec {
            name: "Season 2 Trailer",
            local_item_id: None,
            remote_url: Some("https://www.youtube.com/watch?v=_UXKlYvLGJY"),
        }],
    },
    DemoTitleMeta {
        id: "demo-show-silo",
        added_rank: 58,
        premiere_date: "2023-05-05",
        end_year: None,
        official_rating: "TV-MA",
        critic_rating: 88.0,
        tagline: "The truth will surface.",
        genres: &["demo-genre-scifi", "demo-genre-mystery", "demo-genre-drama"],
        studios: &["AMC Studios"],
        default_favorite: false,
        default_played: false,
        default_resume_pct: None,
        cast: &[
            DemoPersonSpec {
                id: "demo-person-rferguson",
                name: "Rebecca Ferguson",
                role: Some("Juliette Nichols"),
                kind: "Actor",
            },
            DemoPersonSpec {
                id: "demo-person-trobbins",
                name: "Tim Robbins",
                role: Some("Bernard Holland"),
                kind: "Actor",
            },
        ],
        crew: &[DemoPersonSpec {
            id: "demo-person-gyost",
            name: "Graham Yost",
            role: Some("Creator"),
            kind: "Creator",
        }],
        specs: None,
        trailers: &[],
    },
    DemoTitleMeta {
        id: "demo-show-andor",
        added_rank: 62,
        premiere_date: "2022-09-21",
        end_year: Some(2025),
        official_rating: "TV-14",
        critic_rating: 96.0,
        tagline: "The rebellion begins.",
        genres: &["demo-genre-scifi", "demo-genre-action", "demo-genre-drama"],
        studios: &["Lucasfilm"],
        default_favorite: false,
        default_played: false,
        default_resume_pct: None,
        cast: &[
            DemoPersonSpec {
                id: "demo-person-dluna",
                name: "Diego Luna",
                role: Some("Cassian Andor"),
                kind: "Actor",
            },
            DemoPersonSpec {
                id: "demo-person-sskarsgard",
                name: "Stellan Skarsgard",
                role: Some("Luthen Rael"),
                kind: "Actor",
            },
        ],
        crew: &[DemoPersonSpec {
            id: "demo-person-tgilroy",
            name: "Tony Gilroy",
            role: Some("Creator"),
            kind: "Creator",
        }],
        specs: None,
        trailers: &[],
    },
    DemoTitleMeta {
        id: "demo-show-shogun",
        added_rank: 54,
        premiere_date: "2024-02-27",
        end_year: None,
        official_rating: "TV-MA",
        critic_rating: 99.0,
        tagline: "An epic saga of war, passion, and power.",
        genres: &[
            "demo-genre-drama",
            "demo-genre-history",
            "demo-genre-adventure",
        ],
        studios: &["FX Productions"],
        default_favorite: true,
        default_played: false,
        default_resume_pct: None,
        cast: &[
            DemoPersonSpec {
                id: "demo-person-hsanada",
                name: "Hiroyuki Sanada",
                role: Some("Lord Yoshii Toranaga"),
                kind: "Actor",
            },
            DemoPersonSpec {
                id: "demo-person-asawai",
                name: "Anna Sawai",
                role: Some("Toda Mariko"),
                kind: "Actor",
            },
        ],
        crew: &[
            DemoPersonSpec {
                id: "demo-person-rkondo",
                name: "Rachel Kondo",
                role: Some("Creator"),
                kind: "Creator",
            },
            DemoPersonSpec {
                id: "demo-person-jmarks",
                name: "Justin Marks",
                role: Some("Creator"),
                kind: "Creator",
            },
        ],
        specs: None,
        trailers: &[],
    },
    DemoTitleMeta {
        id: "demo-show-slowhorses",
        added_rank: 48,
        premiere_date: "2022-04-01",
        end_year: None,
        official_rating: "TV-MA",
        critic_rating: 98.0,
        tagline: "MI5's finest rejects.",
        genres: &[
            "demo-genre-thriller",
            "demo-genre-drama",
            "demo-genre-mystery",
        ],
        studios: &["See-Saw Films"],
        default_favorite: false,
        default_played: false,
        default_resume_pct: None,
        cast: &[
            DemoPersonSpec {
                id: "demo-person-goldman",
                name: "Gary Oldman",
                role: Some("Jackson Lamb"),
                kind: "Actor",
            },
            DemoPersonSpec {
                id: "demo-person-jlowden",
                name: "Jack Lowden",
                role: Some("River Cartwright"),
                kind: "Actor",
            },
        ],
        crew: &[DemoPersonSpec {
            id: "demo-person-wsmith",
            name: "Will Smith",
            role: Some("Creator"),
            kind: "Creator",
        }],
        specs: None,
        trailers: &[],
    },
    DemoTitleMeta {
        id: "demo-show-fallout",
        added_rank: 46,
        premiere_date: "2024-04-10",
        end_year: None,
        official_rating: "TV-MA",
        critic_rating: 94.0,
        tagline: "The end of the world is just the beginning.",
        genres: &[
            "demo-genre-scifi",
            "demo-genre-action",
            "demo-genre-adventure",
        ],
        studios: &["Kilter Films", "Amazon MGM Studios"],
        default_favorite: false,
        default_played: false,
        default_resume_pct: None,
        cast: &[
            DemoPersonSpec {
                id: "demo-person-epurnell",
                name: "Ella Purnell",
                role: Some("Lucy MacLean"),
                kind: "Actor",
            },
            DemoPersonSpec {
                id: "demo-person-wgoggins",
                name: "Walton Goggins",
                role: Some("The Ghoul"),
                kind: "Actor",
            },
        ],
        crew: &[DemoPersonSpec {
            id: "demo-person-grobertson",
            name: "Geneva Robertson-Dworet",
            role: Some("Creator"),
            kind: "Creator",
        }],
        specs: None,
        trailers: &[],
    },
];

const DEMO_COLLECTIONS: &[DemoCollectionSpec] = &[
    DemoCollectionSpec {
        id: "demo-collection-scifi",
        title: "Sci-Fi Showcase",
        year: 2024,
        added_rank: 70,
        premiere_date: "2024-03-01",
        community_rating: 8.5,
        tagline: "Worlds beyond the horizon.",
        overview: "Acclaimed science-fiction films and prestige series exploring memory, language, survival, and deep space.",
        poster_source_id: "demo-movie-dune2",
        genres: &["demo-genre-scifi", "demo-genre-adventure"],
        studios: &["McHub Curated"],
        default_favorite: true,
        member_ids: &[
            "demo-movie-dune2",
            "demo-movie-arrival",
            "demo-movie-interstellar",
            "demo-movie-blade2049",
            "demo-show-severance",
            "demo-show-silo",
        ],
    },
    DemoCollectionSpec {
        id: "demo-collection-prestige",
        title: "Prestige Drama",
        year: 2024,
        added_rank: 66,
        premiere_date: "2024-10-25",
        community_rating: 8.4,
        tagline: "High stakes, razor-sharp storytelling.",
        overview: "Critically lauded dramas and suspense thrillers driven by powerhouse ensembles and intricate plotting.",
        poster_source_id: "demo-show-shogun",
        genres: &["demo-genre-drama", "demo-genre-thriller"],
        studios: &["McHub Curated"],
        default_favorite: false,
        member_ids: &[
            "demo-movie-conclave",
            "demo-show-shogun",
            "demo-show-severance",
            "demo-show-slowhorses",
        ],
    },
    DemoCollectionSpec {
        id: "demo-collection-adventure",
        title: "Epic Journeys",
        year: 2024,
        added_rank: 61,
        premiere_date: "2024-09-27",
        community_rating: 8.4,
        tagline: "Unforgettable voyages across wild frontiers.",
        overview: "Adventure-forward stories ranging from heartfelt animation to sprawling wasteland and galactic rebellions.",
        poster_source_id: "demo-movie-wildrobot",
        genres: &["demo-genre-adventure", "demo-genre-action", "demo-genre-family"],
        studios: &["McHub Curated"],
        default_favorite: false,
        member_ids: &[
            "demo-movie-wildrobot",
            "demo-show-andor",
            "demo-show-fallout",
        ],
    },
];

// Intentionally place Season 0 before Season 2 in fixture order to exercise Specials-last sorting.
const DEMO_SEASONS: &[DemoSeasonSpec] = &[
    DemoSeasonSpec {
        id: "demo-season-severance-0",
        series_id: "demo-show-severance",
        season_number: 0,
        name: "Specials",
    },
    DemoSeasonSpec {
        id: "demo-season-severance-2",
        series_id: "demo-show-severance",
        season_number: 2,
        name: "Season 2",
    },
    DemoSeasonSpec {
        id: "demo-season-silo-2",
        series_id: "demo-show-silo",
        season_number: 2,
        name: "Season 2",
    },
    DemoSeasonSpec {
        id: "demo-season-shogun-1",
        series_id: "demo-show-shogun",
        season_number: 1,
        name: "Season 1",
    },
    DemoSeasonSpec {
        id: "demo-season-andor-2",
        series_id: "demo-show-andor",
        season_number: 2,
        name: "Season 2",
    },
    DemoSeasonSpec {
        id: "demo-season-slowhorses-4",
        series_id: "demo-show-slowhorses",
        season_number: 4,
        name: "Season 4",
    },
    DemoSeasonSpec {
        id: "demo-season-fallout-1",
        series_id: "demo-show-fallout",
        season_number: 1,
        name: "Season 1",
    },
];

const DEMO_EPISODES: &[DemoEpisodeFixture] = &[
    // Severance Season 2 (matches player/demo.rs playable episode IDs)
    DemoEpisodeFixture {
        id: "demo-ep-severance-s2e3",
        series_id: "demo-show-severance",
        season_id: "demo-season-severance-2",
        season_number: 2,
        episode_number: 3,
        title: "Who Is Alive?",
        premiere_date: "2025-01-31",
        runtime_minutes: 52,
        community_rating: 8.9,
        overview: "Mark and Devon weigh a risky attempt to recover answers about Gemma while the team tests Lumon's new corridors.",
        default_played: true,
        default_played_pct: Some(100.0),
        is_missing: false,
        is_unaired: false,
    },
    DemoEpisodeFixture {
        id: "demo-ep-severance-s2e4",
        series_id: "demo-show-severance",
        season_id: "demo-season-severance-2",
        season_number: 2,
        episode_number: 4,
        title: "Woe's Hollow",
        premiere_date: "2025-02-07",
        runtime_minutes: 54,
        community_rating: 9.2,
        overview: "The Macrodata Refinement team embarks on an outdoor team-building retreat that exposes deeper fractures inside Lumon.",
        default_played: false,
        default_played_pct: Some(68.0),
        is_missing: false,
        is_unaired: false,
    },
    DemoEpisodeFixture {
        id: "demo-ep-severance-s2e5",
        series_id: "demo-show-severance",
        season_id: "demo-season-severance-2",
        season_number: 2,
        episode_number: 5,
        title: "Trojan's Horse",
        premiere_date: "2025-02-14",
        runtime_minutes: 49,
        community_rating: 8.7,
        overview: "Following the retreat, tensions simmer across the severed floor as Milchick faces his first performance review.",
        default_played: false,
        default_played_pct: None,
        is_missing: false,
        is_unaired: false,
    },
    // Severance Season 0 Specials (exercises Specials-last ordering & missing/upcoming flags)
    DemoEpisodeFixture {
        id: "demo-ep-severance-s0e1",
        series_id: "demo-show-severance",
        season_id: "demo-season-severance-0",
        season_number: 0,
        episode_number: 1,
        title: "Inside Lumon: Orientation Archive",
        premiere_date: "2025-03-21",
        runtime_minutes: 18,
        community_rating: 8.1,
        overview: "Bonus behind-the-scenes special exploring Lumon's architectural design (not stored on local media volume).",
        default_played: false,
        default_played_pct: None,
        is_missing: true,
        is_unaired: false,
    },
    // Silo Season 2
    DemoEpisodeFixture {
        id: "demo-ep-silo-s2e5",
        series_id: "demo-show-silo",
        season_id: "demo-season-silo-2",
        season_number: 2,
        episode_number: 5,
        title: "Descent",
        premiere_date: "2024-12-13",
        runtime_minutes: 47,
        community_rating: 8.3,
        overview: "Sims discovers Bernard's true priorities while Juliette searches flooded decks for replacement gear.",
        default_played: true,
        default_played_pct: Some(100.0),
        is_missing: false,
        is_unaired: false,
    },
    DemoEpisodeFixture {
        id: "demo-ep-silo-s2e6",
        series_id: "demo-show-silo",
        season_id: "demo-season-silo-2",
        season_number: 2,
        episode_number: 6,
        title: "Barricades",
        premiere_date: "2024-12-20",
        runtime_minutes: 49,
        community_rating: 8.4,
        overview: "Tensions escalate between Mechanical and Judicial while Juliette navigates an unfamiliar neighboring silo.",
        default_played: false,
        default_played_pct: Some(41.0),
        is_missing: false,
        is_unaired: false,
    },
    DemoEpisodeFixture {
        id: "demo-ep-silo-s2e7",
        series_id: "demo-show-silo",
        season_id: "demo-season-silo-2",
        season_number: 2,
        episode_number: 7,
        title: "The Dive",
        premiere_date: "2024-12-27",
        runtime_minutes: 51,
        community_rating: 8.6,
        overview: "Power is cut to the lower levels as Juliette makes a dangerous dive to restore the pump.",
        default_played: false,
        default_played_pct: None,
        is_missing: false,
        is_unaired: false,
    },
    // Shogun Season 1
    DemoEpisodeFixture {
        id: "demo-ep-shogun-s1e7",
        series_id: "demo-show-shogun",
        season_id: "demo-season-shogun-1",
        season_number: 1,
        episode_number: 7,
        title: "A Stick of Time",
        premiere_date: "2024-04-02",
        runtime_minutes: 58,
        community_rating: 8.8,
        overview: "A surprise meeting with Saeki forces Toranaga to reconsider his alliance before the regents march.",
        default_played: true,
        default_played_pct: Some(100.0),
        is_missing: false,
        is_unaired: false,
    },
    DemoEpisodeFixture {
        id: "demo-ep-shogun-s1e8",
        series_id: "demo-show-shogun",
        season_id: "demo-season-shogun-1",
        season_number: 1,
        episode_number: 8,
        title: "The Abyss of Life",
        premiere_date: "2024-04-09",
        runtime_minutes: 61,
        community_rating: 9.0,
        overview: "Toranaga withdraws to Edo as political alliances shift across Osaka and Anjin faces a test of loyalty.",
        default_played: false,
        default_played_pct: Some(82.0),
        is_missing: false,
        is_unaired: false,
    },
    DemoEpisodeFixture {
        id: "demo-ep-shogun-s1e9",
        series_id: "demo-show-shogun",
        season_id: "demo-season-shogun-1",
        season_number: 1,
        episode_number: 9,
        title: "Crimson Sky",
        premiere_date: "2024-04-16",
        runtime_minutes: 60,
        community_rating: 9.4,
        overview: "Mariko arrives in Osaka under impossible orders that will test every vow she has kept.",
        default_played: false,
        default_played_pct: None,
        is_missing: false,
        is_unaired: false,
    },
    // Andor Season 2
    DemoEpisodeFixture {
        id: "demo-ep-andor-s2e1",
        series_id: "demo-show-andor",
        season_id: "demo-season-andor-2",
        season_number: 2,
        episode_number: 1,
        title: "One Year Later",
        premiere_date: "2025-04-22",
        runtime_minutes: 46,
        community_rating: 8.6,
        overview: "Cassian carries out a clandestine test-flight extraction as Imperial plans tighten across the sector.",
        default_played: false,
        default_played_pct: None,
        is_missing: false,
        is_unaired: false,
    },
    DemoEpisodeFixture {
        id: "demo-ep-andor-s2e2",
        series_id: "demo-show-andor",
        season_id: "demo-season-andor-2",
        season_number: 2,
        episode_number: 2,
        title: "Sagrona Teema",
        premiere_date: "2025-04-22",
        runtime_minutes: 45,
        community_rating: 8.7,
        overview: "Complications strand the mission while Mon Mothma hosts watchful dignitaries on Chandrila.",
        default_played: false,
        default_played_pct: None,
        is_missing: false,
        is_unaired: false,
    },
    // Slow Horses Season 4
    DemoEpisodeFixture {
        id: "demo-ep-slowhorses-s4e1",
        series_id: "demo-show-slowhorses",
        season_id: "demo-season-slowhorses-4",
        season_number: 4,
        episode_number: 1,
        title: "Identity Theft",
        premiere_date: "2024-09-04",
        runtime_minutes: 45,
        community_rating: 8.4,
        overview: "A bombing in central London pulls Slough House back into Regent's Park's least favorite investigation.",
        default_played: true,
        default_played_pct: Some(100.0),
        is_missing: false,
        is_unaired: false,
    },
    DemoEpisodeFixture {
        id: "demo-ep-slowhorses-s4e2",
        series_id: "demo-show-slowhorses",
        season_id: "demo-season-slowhorses-4",
        season_number: 4,
        episode_number: 2,
        title: "A Stranger Comes to Town",
        premiere_date: "2024-09-11",
        runtime_minutes: 44,
        community_rating: 8.5,
        overview: "River chases a quiet lead abroad while Lamb delivers uncomfortable truths to Diana Taverner.",
        default_played: false,
        default_played_pct: None,
        is_missing: false,
        is_unaired: false,
    },
    // Fallout Season 1
    DemoEpisodeFixture {
        id: "demo-ep-fallout-s1e1",
        series_id: "demo-show-fallout",
        season_id: "demo-season-fallout-1",
        season_number: 1,
        episode_number: 1,
        title: "The End",
        premiere_date: "2024-04-10",
        runtime_minutes: 74,
        community_rating: 8.6,
        overview: "Life in Vault 33 is upended, setting Lucy on a course toward the sunlit ruin above.",
        default_played: true,
        default_played_pct: Some(100.0),
        is_missing: false,
        is_unaired: false,
    },
    DemoEpisodeFixture {
        id: "demo-ep-fallout-s1e2",
        series_id: "demo-show-fallout",
        season_id: "demo-season-fallout-1",
        season_number: 1,
        episode_number: 2,
        title: "The Target",
        premiere_date: "2024-04-10",
        runtime_minutes: 65,
        community_rating: 8.5,
        overview: "A lone researcher flees into the wasteland, intersecting the paths of Lucy, Maximus, and the Ghoul.",
        default_played: false,
        default_played_pct: None,
        is_missing: false,
        is_unaired: false,
    },
];

// ---------------------------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------------------------

fn genre_name(genre_id: &str) -> Option<&'static str> {
    DEMO_GENRES
        .iter()
        .find(|g| g.id == genre_id)
        .map(|g| g.name)
}

fn find_title_meta(id: &str) -> Option<&'static DemoTitleMeta> {
    DEMO_TITLE_META.iter().find(|m| m.id == id)
}

fn find_collection(id: &str) -> Option<&'static DemoCollectionSpec> {
    DEMO_COLLECTIONS.iter().find(|c| c.id == id)
}

fn find_season(id: &str) -> Option<&'static DemoSeasonSpec> {
    DEMO_SEASONS.iter().find(|s| s.id == id)
}

fn find_episode(id: &str) -> Option<&'static DemoEpisodeFixture> {
    DEMO_EPISODES.iter().find(|e| e.id == id)
}

fn ticks_from_pct(runtime_ticks: i64, pct: Option<f32>) -> i64 {
    match pct {
        Some(p) if p > 0.0 && p < 99.0 => {
            ((f64::from(p) / 100.0) * runtime_ticks as f64).round() as i64
        }
        _ => 0,
    }
}

fn episode_user_data(
    ep: &DemoEpisodeFixture,
    overrides: &HashMap<String, DemoItemOverride>,
) -> UserDataStatus {
    let runtime_ticks = i64::from(ep.runtime_minutes) * TICKS_PER_MINUTE;
    let default_resume = if ep.default_played {
        0
    } else {
        ticks_from_pct(runtime_ticks, ep.default_played_pct)
    };
    let default_pct = if ep.default_played {
        None
    } else {
        ep.default_played_pct.filter(|&p| p > 0.0 && p < 99.0)
    };

    let ov = overrides.get(ep.id);
    let is_favorite = ov.and_then(|o| o.is_favorite).unwrap_or(false);
    let played = ov.and_then(|o| o.played).unwrap_or(ep.default_played);
    let resume_position_ticks = ov
        .and_then(|o| o.resume_position_ticks)
        .unwrap_or(default_resume);
    let played_percentage = ov.and_then(|o| o.played_percentage).unwrap_or(default_pct);

    UserDataStatus {
        is_favorite,
        played,
        resume_position_ticks,
        played_percentage,
        unplayed_count: None,
    }
}

fn build_series_seasons(
    series_id: &str,
    overrides: &HashMap<String, DemoItemOverride>,
) -> Vec<SeasonEntry> {
    let mut keyed: Vec<((bool, u32, String), SeasonEntry)> = DEMO_SEASONS
        .iter()
        .filter(|s| s.series_id == series_id)
        .map(|s| {
            let eps: Vec<&DemoEpisodeFixture> = DEMO_EPISODES
                .iter()
                .filter(|e| e.season_id == s.id)
                .collect();
            let playable_eps: Vec<&DemoEpisodeFixture> = eps
                .iter()
                .copied()
                .filter(|e| !e.is_missing && !e.is_unaired)
                .collect();
            let unplayed = playable_eps
                .iter()
                .filter(|e| !episode_user_data(e, overrides).played)
                .count() as u32;
            let played = !playable_eps.is_empty() && unplayed == 0;
            let entry = SeasonEntry {
                id: s.id.to_string(),
                name: s.name.to_string(),
                season_number: s.season_number,
                episode_count: Some(eps.len() as u32),
                unplayed_count: Some(unplayed),
                played,
                image_url: Some(library_paths::image(series_id, "primary")),
            };
            (
                (
                    s.season_number == 0,
                    s.season_number,
                    s.name.to_ascii_lowercase(),
                ),
                entry,
            )
        })
        .collect();
    keyed.sort_by(|(ka, _), (kb, _)| ka.cmp(kb));
    keyed.into_iter().map(|(_, entry)| entry).collect()
}

fn series_user_data(
    series_id: &str,
    meta: &DemoTitleMeta,
    overrides: &HashMap<String, DemoItemOverride>,
) -> UserDataStatus {
    let regular_playable: Vec<&DemoEpisodeFixture> = DEMO_EPISODES
        .iter()
        .filter(|e| {
            e.series_id == series_id && e.season_number > 0 && !e.is_missing && !e.is_unaired
        })
        .collect();
    let unplayed = regular_playable
        .iter()
        .filter(|e| !episode_user_data(e, overrides).played)
        .count() as u32;
    let resumable_ep = regular_playable.iter().find_map(|e| {
        let ud = episode_user_data(e, overrides);
        (!ud.played && ud.resume_position_ticks > 0).then_some(ud)
    });

    let ov = overrides.get(series_id);
    let is_favorite = ov
        .and_then(|o| o.is_favorite)
        .unwrap_or(meta.default_favorite);
    let played = if !regular_playable.is_empty() {
        unplayed == 0
    } else {
        ov.and_then(|o| o.played).unwrap_or(meta.default_played)
    };

    UserDataStatus {
        is_favorite,
        played,
        resume_position_ticks: resumable_ep.as_ref().map_or(0, |u| u.resume_position_ticks),
        played_percentage: resumable_ep.and_then(|u| u.played_percentage),
        unplayed_count: Some(unplayed),
    }
}

fn movie_user_data(
    item: &MediaItem,
    meta: &DemoTitleMeta,
    overrides: &HashMap<String, DemoItemOverride>,
) -> UserDataStatus {
    let runtime_ticks = item
        .runtime_minutes
        .map(|m| i64::from(m) * TICKS_PER_MINUTE)
        .unwrap_or(0);
    let default_resume = if meta.default_played {
        0
    } else {
        ticks_from_pct(runtime_ticks, meta.default_resume_pct)
    };
    let default_pct = if meta.default_played {
        None
    } else {
        meta.default_resume_pct
    };

    let ov = overrides.get(&item.id);
    let is_favorite = ov
        .and_then(|o| o.is_favorite)
        .unwrap_or(meta.default_favorite);
    let played = ov.and_then(|o| o.played).unwrap_or(meta.default_played);
    let resume_position_ticks = ov
        .and_then(|o| o.resume_position_ticks)
        .unwrap_or(default_resume);
    let played_percentage = ov.and_then(|o| o.played_percentage).unwrap_or(default_pct);

    UserDataStatus {
        is_favorite,
        played,
        resume_position_ticks,
        played_percentage,
        unplayed_count: None,
    }
}

fn collection_user_data(
    col: &DemoCollectionSpec,
    overrides: &HashMap<String, DemoItemOverride>,
) -> UserDataStatus {
    let ov = overrides.get(col.id);
    UserDataStatus {
        is_favorite: ov
            .and_then(|o| o.is_favorite)
            .unwrap_or(col.default_favorite),
        played: ov.and_then(|o| o.played).unwrap_or(false),
        resume_position_ticks: 0,
        played_percentage: None,
        unplayed_count: None,
    }
}

fn resolve_demo_series_play_target(
    series_id: &str,
    overrides: &HashMap<String, DemoItemOverride>,
) -> (Option<String>, Option<String>, i64) {
    let playable: Vec<&DemoEpisodeFixture> = DEMO_EPISODES
        .iter()
        .filter(|e| e.series_id == series_id && !e.is_missing && !e.is_unaired)
        .collect();

    // Priority: resumable regular -> first unplayed regular -> first unplayed any -> first regular -> first any.
    let chosen = playable
        .iter()
        .copied()
        .find(|e| {
            let ud = episode_user_data(e, overrides);
            e.season_number > 0 && !ud.played && ud.resume_position_ticks > 0
        })
        .or_else(|| {
            playable
                .iter()
                .copied()
                .find(|e| e.season_number > 0 && !episode_user_data(e, overrides).played)
        })
        .or_else(|| {
            playable
                .iter()
                .copied()
                .find(|e| !episode_user_data(e, overrides).played)
        })
        .or_else(|| playable.iter().copied().find(|e| e.season_number > 0))
        .or_else(|| playable.first().copied());

    match chosen {
        Some(ep) => {
            let ud = episode_user_data(ep, overrides);
            let resume = if ud.played {
                0
            } else {
                ud.resume_position_ticks
            };
            let label =
                format_episode_play_label(Some(ep.season_number), Some(ep.episode_number), resume);
            (Some(ep.id.to_string()), Some(label), resume)
        }
        None => (None, None, 0),
    }
}

struct DemoBrowseRecord {
    item: LibraryItem,
    view_id: &'static str,
    genre_ids: &'static [&'static str],
    added_rank: u32,
    premiere_date: &'static str,
}

fn build_all_browse_records(
    state: &AppState,
    overrides: &HashMap<String, DemoItemOverride>,
) -> Vec<DemoBrowseRecord> {
    let public_jf = state.config.effective_jellyfin_public_url();
    let catalog = jellyfin::demo_catalog(public_jf);
    let mut records = Vec::new();

    for movie in catalog.recent_movies {
        let Some(meta) = find_title_meta(&movie.id) else {
            continue;
        };
        let ud = movie_user_data(&movie, meta, overrides);
        let runtime_ticks = movie
            .runtime_minutes
            .map(|m| i64::from(m) * TICKS_PER_MINUTE);
        let genres: Vec<String> = meta
            .genres
            .iter()
            .filter_map(|gid| genre_name(gid).map(str::to_string))
            .collect();
        let subtitle = match (movie.year, movie.runtime_minutes) {
            (Some(y), Some(m)) => Some(format!("{y} · {}", format_duration_short(m))),
            (Some(y), None) => Some(y.to_string()),
            _ => movie.subtitle.clone(),
        };
        records.push(DemoBrowseRecord {
            item: LibraryItem {
                id: movie.id.clone(),
                title: movie.title,
                kind: MediaKind::Movie,
                item_type: "Movie".to_string(),
                is_collection: false,
                subtitle,
                year: movie.year,
                runtime_minutes: movie.runtime_minutes,
                runtime_ticks,
                community_rating: movie.community_rating,
                official_rating: Some(meta.official_rating.to_string()),
                genres,
                overview: movie.overview,
                image_url: Some(library_paths::image(&movie.id, "primary")),
                backdrop_url: Some(library_paths::image(&movie.id, "backdrop")),
                is_favorite: ud.is_favorite,
                played: ud.played,
                played_percentage: ud.played_percentage,
                resume_position_ticks: ud.resume_position_ticks,
                unplayed_count: None,
                child_count: None,
                jellyfin_url: build_jellyfin_url(public_jf, &movie.id),
            },
            view_id: DEMO_VIEW_MOVIES,
            genre_ids: meta.genres,
            added_rank: meta.added_rank,
            premiere_date: meta.premiere_date,
        });
    }

    for show in catalog.recent_shows {
        let Some(meta) = find_title_meta(&show.id) else {
            continue;
        };
        let ud = series_user_data(&show.id, meta, overrides);
        let runtime_ticks = show
            .runtime_minutes
            .map(|m| i64::from(m) * TICKS_PER_MINUTE);
        let genres: Vec<String> = meta
            .genres
            .iter()
            .filter_map(|gid| genre_name(gid).map(str::to_string))
            .collect();
        let season_count = DEMO_SEASONS
            .iter()
            .filter(|s| s.series_id == show.id && s.season_number > 0)
            .count() as u32;
        records.push(DemoBrowseRecord {
            item: LibraryItem {
                id: show.id.clone(),
                title: show.title,
                kind: MediaKind::Series,
                item_type: "Series".to_string(),
                is_collection: false,
                subtitle: show.subtitle,
                year: show.year,
                runtime_minutes: show.runtime_minutes,
                runtime_ticks,
                community_rating: show.community_rating,
                official_rating: Some(meta.official_rating.to_string()),
                genres,
                overview: show.overview,
                image_url: Some(library_paths::image(&show.id, "primary")),
                backdrop_url: Some(library_paths::image(&show.id, "backdrop")),
                is_favorite: ud.is_favorite,
                played: ud.played,
                played_percentage: ud.played_percentage,
                resume_position_ticks: ud.resume_position_ticks,
                unplayed_count: ud.unplayed_count,
                child_count: Some(season_count.max(1)),
                jellyfin_url: build_jellyfin_url(public_jf, &show.id),
            },
            view_id: DEMO_VIEW_TVSHOWS,
            genre_ids: meta.genres,
            added_rank: meta.added_rank,
            premiere_date: meta.premiere_date,
        });
    }

    for col in DEMO_COLLECTIONS {
        let ud = collection_user_data(col, overrides);
        let genres: Vec<String> = col
            .genres
            .iter()
            .filter_map(|gid| genre_name(gid).map(str::to_string))
            .collect();
        let count = col.member_ids.len() as u32;
        records.push(DemoBrowseRecord {
            item: LibraryItem {
                id: col.id.to_string(),
                title: col.title.to_string(),
                kind: MediaKind::General,
                item_type: "BoxSet".to_string(),
                is_collection: true,
                subtitle: Some(if count == 1 {
                    "1 title".to_string()
                } else {
                    format!("{count} titles")
                }),
                year: Some(col.year),
                runtime_minutes: None,
                runtime_ticks: None,
                community_rating: Some(col.community_rating),
                official_rating: None,
                genres,
                overview: Some(col.overview.to_string()),
                image_url: Some(library_paths::image(col.poster_source_id, "primary")),
                backdrop_url: Some(library_paths::image(col.poster_source_id, "backdrop")),
                is_favorite: ud.is_favorite,
                played: ud.played,
                played_percentage: None,
                resume_position_ticks: 0,
                unplayed_count: None,
                child_count: Some(count),
                jellyfin_url: build_jellyfin_url(public_jf, col.id),
            },
            view_id: DEMO_VIEW_BOXSETS,
            genre_ids: col.genres,
            added_rank: col.added_rank,
            premiere_date: col.premiere_date,
        });
    }

    records
}

fn record_matches_kind(rec: &DemoBrowseRecord, kind: LibraryKind) -> bool {
    match kind {
        LibraryKind::Movies => rec.item.item_type == "Movie",
        LibraryKind::Shows => rec.item.item_type == "Series",
        LibraryKind::Collections => rec.item.item_type == "BoxSet",
        LibraryKind::Favorites => rec.item.is_favorite,
    }
}

fn map_demo_people(specs: &[DemoPersonSpec], max: usize) -> Vec<PersonCredit> {
    specs
        .iter()
        .take(max)
        .map(|p| PersonCredit {
            id: Some(p.id.to_string()),
            name: p.name.to_string(),
            role: p.role.map(str::to_string),
            kind: p.kind.to_string(),
            // Demo image proxy serves catalog items only; leave None so UI renders initials cleanly.
            image_url: None,
        })
        .collect()
}

fn map_demo_specs(spec: &DemoSpecsFixture) -> TitleMediaSpecs {
    TitleMediaSpecs {
        resolution: Some(spec.resolution.to_string()),
        hdr: spec.hdr.map(str::to_string),
        video_codec: Some(spec.video_codec.to_string()),
        audio_codec: Some(spec.audio_codec.to_string()),
        audio_channels: Some(spec.audio_channels.to_string()),
        subtitle_languages: spec
            .subtitle_languages
            .iter()
            .map(|s| (*s).to_string())
            .collect(),
        container: Some(spec.container.to_string()),
        version_count: spec.version_count,
    }
}

fn map_demo_trailers(trailers: &[DemoTrailerSpec]) -> Vec<TitleTrailer> {
    trailers
        .iter()
        .filter_map(|t| {
            if let Some(local_id) = t.local_item_id {
                Some(TitleTrailer {
                    name: t.name.to_string(),
                    local_item_id: Some(local_id.to_string()),
                    remote_url: None,
                })
            } else if let Some(raw_url) = t.remote_url {
                let safe = sanitize_remote_trailer_url(raw_url)?;
                Some(TitleTrailer {
                    name: t.name.to_string(),
                    local_item_id: None,
                    remote_url: Some(safe),
                })
            } else {
                None
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Public Demo Mode endpoint drivers
// ---------------------------------------------------------------------------------------------

pub fn views() -> LibraryViewsResponse {
    LibraryViewsResponse {
        views: vec![
            LibraryView {
                id: DEMO_VIEW_MOVIES.to_string(),
                name: "Movies".to_string(),
                collection_type: "movies".to_string(),
            },
            LibraryView {
                id: DEMO_VIEW_TVSHOWS.to_string(),
                name: "TV Shows".to_string(),
                collection_type: "tvshows".to_string(),
            },
            LibraryView {
                id: DEMO_VIEW_BOXSETS.to_string(),
                name: "Collections".to_string(),
                collection_type: "boxsets".to_string(),
            },
        ],
    }
}

pub fn genres(
    state: &AppState,
    auth: &AuthUser,
    kind: LibraryKind,
    view: Option<&str>,
) -> LibraryGenresResponse {
    let overrides = state.library.demo_user_overrides(&auth.session.user.id);
    let records = build_all_browse_records(state, &overrides);
    let mut present: BTreeMap<&'static str, &'static str> = BTreeMap::new();

    for rec in &records {
        let kind_ok = match kind {
            LibraryKind::Favorites => true,
            _ => record_matches_kind(rec, kind),
        };
        if !kind_ok {
            continue;
        }
        if let Some(view_id) = view {
            if rec.view_id != view_id {
                continue;
            }
        }
        for &gid in rec.genre_ids {
            if let Some(name) = genre_name(gid) {
                present.insert(name, gid);
            }
        }
    }

    let genres = present
        .into_iter()
        .map(|(name, id)| LibraryGenre {
            id: id.to_string(),
            name: name.to_string(),
        })
        .collect();
    LibraryGenresResponse { genres }
}

pub fn items(
    state: &AppState,
    auth: &AuthUser,
    params: &LibraryItemsParams,
) -> LibraryItemsResponse {
    let overrides = state.library.demo_user_overrides(&auth.session.user.id);
    let mut records: Vec<DemoBrowseRecord> = build_all_browse_records(state, &overrides)
        .into_iter()
        .filter(|rec| record_matches_kind(rec, params.kind))
        .filter(|rec| match params.view.as_deref() {
            Some(view_id) => rec.view_id == view_id,
            None => true,
        })
        .filter(|rec| match params.genre.as_deref() {
            Some(genre_id) => rec.genre_ids.contains(&genre_id),
            None => true,
        })
        .filter(|rec| match params.filter {
            LibraryFilter::All => true,
            LibraryFilter::Unplayed => !rec.item.played,
            LibraryFilter::Played => rec.item.played,
            LibraryFilter::Resumable => !rec.item.played && rec.item.resume_position_ticks > 0,
            LibraryFilter::Favorites => rec.item.is_favorite,
        })
        .collect();

    records.sort_by(|a, b| {
        let primary = match params.sort {
            LibrarySort::Name => a
                .item
                .title
                .to_ascii_lowercase()
                .cmp(&b.item.title.to_ascii_lowercase()),
            LibrarySort::Added => a.added_rank.cmp(&b.added_rank),
            LibrarySort::Released => a
                .premiere_date
                .cmp(b.premiere_date)
                .then_with(|| a.item.year.cmp(&b.item.year)),
            LibrarySort::Rating => a
                .item
                .community_rating
                .unwrap_or(0.0)
                .total_cmp(&b.item.community_rating.unwrap_or(0.0)),
            LibrarySort::Runtime => a
                .item
                .runtime_ticks
                .unwrap_or(0)
                .cmp(&b.item.runtime_ticks.unwrap_or(0)),
        };
        let ordered = match params.order {
            LibraryOrder::Asc => primary,
            LibraryOrder::Desc => primary.reverse(),
        };
        ordered
            .then_with(|| {
                a.item
                    .title
                    .to_ascii_lowercase()
                    .cmp(&b.item.title.to_ascii_lowercase())
            })
            .then_with(|| a.item.id.cmp(&b.item.id))
    });

    let total_count = records.len();
    let page: Vec<LibraryItem> = records
        .into_iter()
        .skip(params.start_index)
        .take(params.limit)
        .map(|rec| rec.item)
        .collect();
    let has_more = !page.is_empty() && params.start_index.saturating_add(page.len()) < total_count;

    LibraryItemsResponse {
        items: page,
        total_count,
        start_index: params.start_index,
        limit: params.limit,
        has_more,
    }
}

pub fn item_detail(
    state: &AppState,
    auth: &AuthUser,
    requested_id: &str,
) -> ApiResult<TitleDetailResponse> {
    let overrides = state.library.demo_user_overrides(&auth.session.user.id);
    let public_jf = state.config.effective_jellyfin_public_url();
    let catalog = jellyfin::demo_catalog(public_jf);

    // Resolve Episode or Season to its parent Series.
    let (target_id, resolved_season_id, resolved_episode_id) =
        if let Some(ep) = find_episode(requested_id) {
            (
                ep.series_id,
                Some(ep.season_id.to_string()),
                Some(ep.id.to_string()),
            )
        } else if let Some(season) = find_season(requested_id) {
            (season.series_id, Some(season.id.to_string()), None)
        } else {
            (requested_id, None, None)
        };

    // Collection detail
    if let Some(col) = find_collection(target_id) {
        let ud = collection_user_data(col, &overrides);
        let genres: Vec<String> = col
            .genres
            .iter()
            .filter_map(|gid| genre_name(gid).map(str::to_string))
            .collect();
        return Ok(TitleDetailResponse {
            id: col.id.to_string(),
            title: col.title.to_string(),
            kind: MediaKind::General,
            item_type: "BoxSet".to_string(),
            year: Some(col.year),
            end_year: None,
            premiere_date: Some(col.premiere_date.to_string()),
            official_rating: None,
            community_rating: Some(col.community_rating),
            critic_rating: None,
            runtime_ticks: None,
            runtime_minutes: None,
            genres,
            studios: col.studios.iter().map(|s| (*s).to_string()).collect(),
            tagline: Some(col.tagline.to_string()),
            overview: Some(col.overview.to_string()),
            image_url: Some(library_paths::image(col.poster_source_id, "primary")),
            backdrop_url: Some(library_paths::image(col.poster_source_id, "backdrop")),
            jellyfin_url: build_jellyfin_url(public_jf, col.id),
            user_data: ud,
            play_item_id: None,
            play_label: None,
            play_resume_ticks: 0,
            resolved_season_id: None,
            resolved_episode_id: None,
            cast: Vec::new(),
            crew: Vec::new(),
            media_specs: None,
            trailers: Vec::new(),
            seasons: Vec::new(),
            child_count: Some(col.member_ids.len() as u32),
        });
    }

    // Movie detail
    if let Some(movie) = catalog.recent_movies.iter().find(|m| m.id == target_id) {
        let meta = find_title_meta(&movie.id)
            .ok_or_else(|| ApiError::NotFound("Demo title not found".into()))?;
        let ud = movie_user_data(movie, meta, &overrides);
        let runtime_ticks = movie
            .runtime_minutes
            .map(|m| i64::from(m) * TICKS_PER_MINUTE);
        let genres: Vec<String> = meta
            .genres
            .iter()
            .filter_map(|gid| genre_name(gid).map(str::to_string))
            .collect();
        let play_resume_ticks = if ud.played {
            0
        } else {
            ud.resume_position_ticks
        };
        let play_label = if play_resume_ticks > 0 {
            "Resume".to_string()
        } else {
            "Play".to_string()
        };
        return Ok(TitleDetailResponse {
            id: movie.id.clone(),
            title: movie.title.clone(),
            kind: MediaKind::Movie,
            item_type: "Movie".to_string(),
            year: movie.year,
            end_year: meta.end_year,
            premiere_date: Some(meta.premiere_date.to_string()),
            official_rating: Some(meta.official_rating.to_string()),
            community_rating: movie.community_rating,
            critic_rating: Some(meta.critic_rating),
            runtime_ticks,
            runtime_minutes: movie.runtime_minutes,
            genres,
            studios: meta.studios.iter().map(|s| (*s).to_string()).collect(),
            tagline: Some(meta.tagline.to_string()),
            overview: movie.overview.clone(),
            image_url: Some(library_paths::image(&movie.id, "primary")),
            backdrop_url: Some(library_paths::image(&movie.id, "backdrop")),
            jellyfin_url: build_jellyfin_url(public_jf, &movie.id),
            user_data: ud,
            play_item_id: Some(movie.id.clone()),
            play_label: Some(play_label),
            play_resume_ticks,
            resolved_season_id: None,
            resolved_episode_id: None,
            cast: map_demo_people(meta.cast, MAX_TITLE_CAST),
            crew: map_demo_people(meta.crew, MAX_TITLE_CREW),
            media_specs: meta.specs.as_ref().map(map_demo_specs),
            trailers: map_demo_trailers(meta.trailers),
            seasons: Vec::new(),
            child_count: None,
        });
    }

    // Series detail
    if let Some(show) = catalog.recent_shows.iter().find(|s| s.id == target_id) {
        let meta = find_title_meta(&show.id)
            .ok_or_else(|| ApiError::NotFound("Demo title not found".into()))?;
        let ud = series_user_data(&show.id, meta, &overrides);
        let seasons = build_series_seasons(&show.id, &overrides);
        let (play_item_id, play_label, play_resume_ticks) =
            resolve_demo_series_play_target(&show.id, &overrides);
        let runtime_ticks = show
            .runtime_minutes
            .map(|m| i64::from(m) * TICKS_PER_MINUTE);
        let genres: Vec<String> = meta
            .genres
            .iter()
            .filter_map(|gid| genre_name(gid).map(str::to_string))
            .collect();
        let regular_seasons_count = seasons.iter().filter(|s| s.season_number > 0).count() as u32;

        return Ok(TitleDetailResponse {
            id: show.id.clone(),
            title: show.title.clone(),
            kind: MediaKind::Series,
            item_type: "Series".to_string(),
            year: show.year,
            end_year: meta.end_year,
            premiere_date: Some(meta.premiere_date.to_string()),
            official_rating: Some(meta.official_rating.to_string()),
            community_rating: show.community_rating,
            critic_rating: Some(meta.critic_rating),
            runtime_ticks,
            runtime_minutes: show.runtime_minutes,
            genres,
            studios: meta.studios.iter().map(|s| (*s).to_string()).collect(),
            tagline: Some(meta.tagline.to_string()),
            overview: show.overview.clone(),
            image_url: Some(library_paths::image(&show.id, "primary")),
            backdrop_url: Some(library_paths::image(&show.id, "backdrop")),
            jellyfin_url: build_jellyfin_url(public_jf, &show.id),
            user_data: ud,
            play_item_id,
            play_label,
            play_resume_ticks,
            resolved_season_id,
            resolved_episode_id,
            cast: map_demo_people(meta.cast, MAX_TITLE_CAST),
            crew: map_demo_people(meta.crew, MAX_TITLE_CREW),
            media_specs: meta.specs.as_ref().map(map_demo_specs),
            trailers: map_demo_trailers(meta.trailers),
            seasons,
            child_count: Some(regular_seasons_count.max(1)),
        });
    }

    Err(ApiError::NotFound("Demo title not found".into()))
}

pub fn series_episodes(
    state: &AppState,
    auth: &AuthUser,
    series_id: &str,
    requested_season: Option<&str>,
) -> ApiResult<SeriesEpisodesResponse> {
    let catalog = jellyfin::demo_catalog(state.config.effective_jellyfin_public_url());
    if !catalog.recent_shows.iter().any(|s| s.id == series_id) {
        return Err(ApiError::NotFound("Demo series not found".into()));
    }

    let overrides = state.library.demo_user_overrides(&auth.session.user.id);
    let seasons = build_series_seasons(series_id, &overrides);
    let active_season_id = requested_season
        .and_then(|req_sid| {
            seasons
                .iter()
                .find(|s| s.id == req_sid)
                .map(|s| s.id.clone())
        })
        .or_else(|| {
            seasons
                .iter()
                .find(|s| s.season_number > 0)
                .map(|s| s.id.clone())
        })
        .or_else(|| seasons.first().map(|s| s.id.clone()));

    let episodes = if let Some(ref sid) = active_season_id {
        DEMO_EPISODES
            .iter()
            .filter(|e| e.series_id == series_id && e.season_id == sid.as_str())
            .map(|e| {
                let runtime_ticks = i64::from(e.runtime_minutes) * TICKS_PER_MINUTE;
                let image_id = if crate::player::demo::find_demo_episode_media_item(e.id).is_some()
                {
                    e.id
                } else {
                    e.series_id
                };
                EpisodeEntry {
                    id: e.id.to_string(),
                    title: e.title.to_string(),
                    season_id: Some(e.season_id.to_string()),
                    season_number: Some(e.season_number),
                    episode_number: Some(e.episode_number),
                    overview: Some(e.overview.to_string()),
                    premiere_date: Some(e.premiere_date.to_string()),
                    runtime_ticks: Some(runtime_ticks),
                    runtime_minutes: Some(e.runtime_minutes),
                    community_rating: Some(e.community_rating),
                    image_url: Some(library_paths::image(image_id, "primary")),
                    user_data: episode_user_data(e, &overrides),
                    is_missing: e.is_missing,
                    is_unaired: e.is_unaired,
                }
            })
            .collect()
    } else {
        Vec::new()
    };

    Ok(SeriesEpisodesResponse {
        series_id: series_id.to_string(),
        seasons,
        active_season_id,
        episodes,
    })
}

pub fn item_children(
    state: &AppState,
    auth: &AuthUser,
    parent_id: &str,
) -> ApiResult<LibraryChildrenResponse> {
    let col = find_collection(parent_id)
        .ok_or_else(|| ApiError::NotFound("Demo collection not found".into()))?;
    let overrides = state.library.demo_user_overrides(&auth.session.user.id);
    let records = build_all_browse_records(state, &overrides);
    let by_id: HashMap<&str, &LibraryItem> = records
        .iter()
        .map(|r| (r.item.id.as_str(), &r.item))
        .collect();

    let items: Vec<LibraryItem> = col
        .member_ids
        .iter()
        .filter_map(|mid| by_id.get(*mid).copied().cloned())
        .collect();
    let total_count = items.len();

    Ok(LibraryChildrenResponse {
        parent_id: parent_id.to_string(),
        items,
        total_count,
    })
}

pub fn item_similar(
    state: &AppState,
    auth: &AuthUser,
    item_id: &str,
) -> ApiResult<LibrarySimilarResponse> {
    let overrides = state.library.demo_user_overrides(&auth.session.user.id);
    let records = build_all_browse_records(state, &overrides);

    // Resolve episode/season IDs to parent series for similarity matching.
    let target_id = find_episode(item_id)
        .map(|e| e.series_id)
        .or_else(|| find_season(item_id).map(|s| s.series_id))
        .unwrap_or(item_id);

    let target = records
        .iter()
        .find(|r| r.item.id == target_id)
        .ok_or_else(|| ApiError::NotFound("Demo title not found".into()))?;
    let target_genres: HashSet<&str> = target.genre_ids.iter().copied().collect();
    let target_type = target.item.item_type.as_str();

    let mut scored: Vec<(usize, bool, f32, LibraryItem)> = records
        .iter()
        .filter(|r| r.item.id != target_id && r.item.item_type != "BoxSet")
        .filter_map(|r| {
            let shared = r
                .genre_ids
                .iter()
                .filter(|g| target_genres.contains(**g))
                .count();
            (shared > 0).then(|| {
                (
                    shared,
                    r.item.item_type == target_type,
                    r.item.community_rating.unwrap_or(0.0),
                    r.item.clone(),
                )
            })
        })
        .collect();

    scored.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| b.2.total_cmp(&a.2))
            .then_with(|| a.3.title.cmp(&b.3.title))
    });

    let items = scored
        .into_iter()
        .take(MAX_SIMILAR_ITEMS)
        .map(|(_, _, _, item)| item)
        .collect();

    Ok(LibrarySimilarResponse {
        item_id: item_id.to_string(),
        items,
    })
}

fn demo_item_exists(state: &AppState, item_id: &str) -> bool {
    if find_collection(item_id).is_some()
        || find_season(item_id).is_some()
        || find_episode(item_id).is_some()
    {
        return true;
    }
    let catalog = jellyfin::demo_catalog(state.config.effective_jellyfin_public_url());
    catalog.recent_movies.iter().any(|m| m.id == item_id)
        || catalog.recent_shows.iter().any(|s| s.id == item_id)
}

fn current_demo_user_data(
    state: &AppState,
    user_id: &str,
    item_id: &str,
) -> ApiResult<UserDataStatus> {
    let overrides = state.library.demo_user_overrides(user_id);
    if let Some(ep) = find_episode(item_id) {
        return Ok(episode_user_data(ep, &overrides));
    }
    if let Some(season) = find_season(item_id) {
        let seasons = build_series_seasons(season.series_id, &overrides);
        let entry = seasons
            .into_iter()
            .find(|s| s.id == season.id)
            .ok_or_else(|| ApiError::NotFound("Demo season not found".into()))?;
        let is_favorite = overrides
            .get(season.id)
            .and_then(|o| o.is_favorite)
            .unwrap_or(false);
        return Ok(UserDataStatus {
            is_favorite,
            played: entry.played,
            resume_position_ticks: 0,
            played_percentage: None,
            unplayed_count: entry.unplayed_count,
        });
    }
    if let Some(col) = find_collection(item_id) {
        return Ok(collection_user_data(col, &overrides));
    }
    let catalog = jellyfin::demo_catalog(state.config.effective_jellyfin_public_url());
    if let Some(movie) = catalog.recent_movies.iter().find(|m| m.id == item_id) {
        let meta = find_title_meta(&movie.id)
            .ok_or_else(|| ApiError::NotFound("Demo title not found".into()))?;
        return Ok(movie_user_data(movie, meta, &overrides));
    }
    if let Some(show) = catalog.recent_shows.iter().find(|s| s.id == item_id) {
        let meta = find_title_meta(&show.id)
            .ok_or_else(|| ApiError::NotFound("Demo title not found".into()))?;
        return Ok(series_user_data(&show.id, meta, &overrides));
    }
    Err(ApiError::NotFound("Demo media item not found".into()))
}

pub fn set_favorite(
    state: &AppState,
    auth: &AuthUser,
    item_id: &str,
    is_favorite: bool,
) -> ApiResult<UserDataStatus> {
    if !demo_item_exists(state, item_id) {
        return Err(ApiError::NotFound("Demo media item not found".into()));
    }
    state
        .library
        .demo_set_favorite(&auth.session.user.id, item_id, is_favorite);
    current_demo_user_data(state, &auth.session.user.id, item_id)
}

pub fn set_played(
    state: &AppState,
    auth: &AuthUser,
    item_id: &str,
    played: bool,
) -> ApiResult<UserDataStatus> {
    if !demo_item_exists(state, item_id) {
        return Err(ApiError::NotFound("Demo media item not found".into()));
    }

    let mut targets = vec![item_id.to_string()];
    if let Some(season) = find_season(item_id) {
        for ep in DEMO_EPISODES
            .iter()
            .filter(|e| e.season_id == season.id && !e.is_missing && !e.is_unaired)
        {
            targets.push(ep.id.to_string());
        }
    } else {
        let catalog = jellyfin::demo_catalog(state.config.effective_jellyfin_public_url());
        if catalog.recent_shows.iter().any(|s| s.id == item_id) {
            for ep in DEMO_EPISODES.iter().filter(|e| {
                e.series_id == item_id && e.season_number > 0 && !e.is_missing && !e.is_unaired
            }) {
                targets.push(ep.id.to_string());
            }
        }
    }

    state
        .library
        .demo_set_played(&auth.session.user.id, &targets, played);
    current_demo_user_data(state, &auth.session.user.id, item_id)
}
