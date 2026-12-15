use axum::{
    extract::{Path, Query, State},
    http::{header, HeaderMap, Method, StatusCode, Uri},
    routing::{get, post},
    Json, Router,
};
use mchub_models::{
    library_paths, HubCounts, LibraryChildrenResponse, LibraryGenresResponse, LibraryItemsResponse,
    LibrarySimilarResponse, LibrarySummary, LibraryViewsResponse, MediaHomeResponse,
    SeriesEpisodesResponse, TitleDetailResponse, UserDataStatus, MAX_SIMILAR_ITEMS, MAX_TITLE_CAST,
    MAX_TITLE_CREW,
};
use mchub_server::{build_router, config::Config, state::AppState};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;

const MOCK_API_KEY: &str = "forbidden-admin-api-key-must-never-be-sent";
const ALICE_UID: &str = "11111111111111111111111111111111";
const ALICE_TOKEN: &str = "alice-jf-session-token-aaa111";
const BOB_UID: &str = "22222222222222222222222222222222";
const BOB_TOKEN: &str = "bob-jf-session-token-bbb222";

const ID_VIEW_MOVIES: &str = "view-movies-01";
const ID_VIEW_SHOWS: &str = "view-shows-01";
const ID_VIEW_BOXSETS: &str = "view-boxsets-01";
const ID_GENRE_SCIFI: &str = "genre-scifi-01";
const ID_MOVIE_1: &str = "movie-0001";
const ID_MOVIE_NO_LOCAL_TRAILER: &str = "movie-0002";
const ID_TRAILER_LOCAL: &str = "trailer-local-0001";
const ID_SERIES_1: &str = "series-0001";
const ID_SERIES_FALLBACK: &str = "series-fallback-0002";
const ID_SEASON_0: &str = "season-0000";
const ID_SEASON_1: &str = "season-0001";
const ID_SEASON_2: &str = "season-0002";
const ID_EP_S1E1: &str = "ep-s1e1";
const ID_EP_S1E2: &str = "ep-s1e2";
const ID_EP_S2E4: &str = "ep-s2e4";
const ID_EP_MISSING: &str = "ep-missing";
const ID_EP_UNAIRED: &str = "ep-unaired";
const ID_BOXSET_1: &str = "boxset-0001";

#[derive(Default)]
struct MockRecorder {
    requests: Vec<(String, String)>, // (METHOD, path?query)
    auth_violations: Vec<String>,
    user_views_hits: usize,
    genres_hits: usize,
    local_trailers_hits: Vec<String>,
    items_queries: Vec<HashMap<String, String>>,
    mutations: Vec<(String, String)>,
}

fn verify_user_auth(
    rec: &Arc<Mutex<MockRecorder>>,
    method: &Method,
    headers: &HeaderMap,
    uri: &Uri,
) {
    let mut guard = rec.lock().unwrap();
    guard
        .requests
        .push((method.as_str().to_string(), uri.to_string()));

    let uri_str = uri.to_string();
    let lower_uri = uri_str.to_ascii_lowercase();
    if lower_uri.contains("apikey")
        || lower_uri.contains("api_key")
        || uri_str.contains(MOCK_API_KEY)
        || uri_str.contains(ALICE_TOKEN)
        || uri_str.contains(BOB_TOKEN)
    {
        guard
            .auth_violations
            .push(format!("Query leaked auth/token on {uri_str}"));
    }

    let auth = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if auth.contains(MOCK_API_KEY) {
        guard
            .auth_violations
            .push(format!("Used JELLYFIN_API_KEY on {uri_str}"));
    }
    let has_user_token = auth.starts_with("MediaBrowser ")
        && (auth.contains(ALICE_TOKEN) || auth.contains(BOB_TOKEN));
    if !has_user_token {
        guard
            .auth_violations
            .push(format!("Missing caller user token on {uri_str}: {auth}"));
    }
    if let Some(emby) = headers.get("x-emby-token").and_then(|v| v.to_str().ok()) {
        if emby.contains(MOCK_API_KEY) {
            guard.auth_violations.push(format!(
                "Sent JELLYFIN_API_KEY in X-Emby-Token on {uri_str}"
            ));
        }
    }
}

fn caller_is_bob(headers: &HeaderMap) -> bool {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.contains(BOB_TOKEN))
}

async fn spawn_mock_jellyfin() -> (String, Arc<Mutex<MockRecorder>>) {
    let rec = Arc::new(Mutex::new(MockRecorder::default()));

    let app = Router::new()
        .route(
            "/Users/AuthenticateByName",
            post(|Json(body): Json<serde_json::Value>| async move {
                let uname = body["Username"].as_str().unwrap_or("alice");
                let (uid, token) = if uname == "bob" {
                    (BOB_UID, BOB_TOKEN)
                } else {
                    (ALICE_UID, ALICE_TOKEN)
                };
                Json(serde_json::json!({
                    "AccessToken": token,
                    "User": {
                        "Id": uid,
                        "Name": uname,
                        "Policy": { "IsAdministrator": false, "IsDisabled": false }
                    }
                }))
            }),
        )
        .route(
            "/Users/Me",
            get(
                |State(r): State<Arc<Mutex<MockRecorder>>>, h: HeaderMap, u: Uri| async move {
                    verify_user_auth(&r, &Method::GET, &h, &u);
                    let (uid, uname) = if caller_is_bob(&h) {
                        (BOB_UID, "bob")
                    } else {
                        (ALICE_UID, "alice")
                    };
                    Json(serde_json::json!({
                        "Id": uid,
                        "Name": uname,
                        "Policy": { "IsAdministrator": false, "IsDisabled": false }
                    }))
                },
            ),
        )
        .route(
            "/UserViews",
            get(
                |State(r): State<Arc<Mutex<MockRecorder>>>, h: HeaderMap, u: Uri| async move {
                    verify_user_auth(&r, &Method::GET, &h, &u);
                    r.lock().unwrap().user_views_hits += 1;
                    if caller_is_bob(&h) {
                        return Json(serde_json::json!({
                            "Items": [
                                { "Id": ID_VIEW_MOVIES, "Name": "Bob Movies", "CollectionType": "movies" },
                                { "Id": "view-music-bob", "Name": "Music", "CollectionType": "music" }
                            ]
                        }));
                    }
                    Json(serde_json::json!({
                        "Items": [
                            { "Id": ID_VIEW_MOVIES, "Name": "Movies", "CollectionType": "movies" },
                            { "Id": ID_VIEW_SHOWS, "Name": "TV Shows", "CollectionType": "tvshows" },
                            { "Id": ID_VIEW_BOXSETS, "Name": "Collections", "CollectionType": "boxsets" },
                            { "Id": "view-music", "Name": "Music", "CollectionType": "music" },
                            { "Id": "view-books", "Name": "Books", "CollectionType": "books" },
                            { "Id": "view-photos", "Name": "Home Photos", "CollectionType": "photos" },
                            { "Id": "view-livetv", "Name": "Live TV", "CollectionType": "livetv" },
                            { "Id": "view-playlists", "Name": "Playlists", "CollectionType": "playlists" },
                            { "Id": "../unsafe-view", "Name": "Evil", "CollectionType": "movies" }
                        ]
                    }))
                },
            ),
        )
        .route(
            "/Genres",
            get(
                |State(r): State<Arc<Mutex<MockRecorder>>>, h: HeaderMap, u: Uri| async move {
                    verify_user_auth(&r, &Method::GET, &h, &u);
                    r.lock().unwrap().genres_hits += 1;
                    Json(serde_json::json!({
                        "Items": [
                            { "Id": "genre-thriller", "Name": "Thriller" },
                            { "Id": ID_GENRE_SCIFI, "Name": "Sci-Fi" },
                            { "Id": "bad/genre", "Name": "Unsafe Genre" },
                            { "Id": "genre-drama", "Name": "Drama" }
                        ]
                    }))
                },
            ),
        )
        .route(
            "/Items",
            get(
                |State(r): State<Arc<Mutex<MockRecorder>>>,
                 h: HeaderMap,
                 u: Uri,
                 Query(params): Query<HashMap<String, String>>| async move {
                    verify_user_auth(&r, &Method::GET, &h, &u);
                    r.lock().unwrap().items_queries.push(params.clone());

                    if params.get("ParentId").map(String::as_str) == Some(ID_BOXSET_1)
                        && params.get("Recursive").map(String::as_str) == Some("false")
                    {
                        return Json(serde_json::json!({
                            "TotalRecordCount": 2,
                            "Items": [
                                {
                                    "Id": ID_MOVIE_1,
                                    "Name": "Stellar Voyage",
                                    "Type": "Movie",
                                    "ProductionYear": 2024,
                                    "RunTimeTicks": 86_400_000_000i64,
                                    "CommunityRating": 8.7,
                                    "ImageTags": { "Primary": "tag1" },
                                    "UserData": { "IsFavorite": true, "Played": false, "PlaybackPositionTicks": 0 }
                                },
                                {
                                    "Id": ID_SERIES_1,
                                    "Name": "Orbital Station",
                                    "Type": "Series",
                                    "ProductionYear": 2023,
                                    "ImageTags": { "Primary": "tag2" },
                                    "UserData": { "IsFavorite": false, "Played": false, "UnplayedItemCount": 3 }
                                }
                            ]
                        }));
                    }

                    let start: usize = params
                        .get("StartIndex")
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(0);
                    let limit: usize = params
                        .get("Limit")
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(48);

                    let kind = params
                        .get("IncludeItemTypes")
                        .map(String::as_str)
                        .unwrap_or("Movie");
                    let items = if kind == "BoxSet" {
                        vec![serde_json::json!({
                            "Id": ID_BOXSET_1,
                            "Name": "Space Classics",
                            "Type": "BoxSet",
                            "ChildCount": 2,
                            "ImageTags": { "Primary": "b1" },
                            "UserData": { "IsFavorite": true, "Played": false }
                        })]
                    } else if start >= 2 {
                        vec![serde_json::json!({
                            "Id": ID_MOVIE_NO_LOCAL_TRAILER,
                            "Name": "Quiet Moon",
                            "Type": "Movie",
                            "ProductionYear": 2022,
                            "RunTimeTicks": 60_000_000_000i64,
                            "ImageTags": { "Primary": "m2" },
                            "UserData": { "IsFavorite": false, "Played": true }
                        })]
                    } else {
                        vec![
                            serde_json::json!({
                                "Id": ID_MOVIE_1,
                                "Name": "Stellar Voyage",
                                "Type": "Movie",
                                "ProductionYear": 2024,
                                "RunTimeTicks": 86_400_000_000i64,
                                "CommunityRating": 8.7,
                                "OfficialRating": "PG-13",
                                "Genres": ["Sci-Fi", "Drama"],
                                "Overview": "Across the nebula.",
                                "ImageTags": { "Primary": "m1" },
                                "BackdropImageTags": ["bg1"],
                                "UserData": {
                                    "IsFavorite": true,
                                    "Played": false,
                                    "PlaybackPositionTicks": 21_600_000_000i64
                                }
                            }),
                            serde_json::json!({
                                "Id": ID_SERIES_1,
                                "Name": "Orbital Station",
                                "Type": "Series",
                                "ProductionYear": 2023,
                                "ChildCount": 2,
                                "ImageTags": { "Primary": "s1" },
                                "UserData": {
                                    "IsFavorite": false,
                                    "Played": false,
                                    "UnplayedItemCount": 5
                                }
                            }),
                        ]
                    };

                    let truncated: Vec<_> = items.into_iter().take(limit).collect();
                    Json(serde_json::json!({
                        "TotalRecordCount": if kind == "BoxSet" { 1 } else { 3 },
                        "Items": truncated
                    }))
                },
            ),
        )
        .route(
            "/Items/{id}",
            get(
                |State(r): State<Arc<Mutex<MockRecorder>>>,
                 h: HeaderMap,
                 u: Uri,
                 Path(id): Path<String>| async move {
                    verify_user_auth(&r, &Method::GET, &h, &u);
                    match id.as_str() {
                        ID_MOVIE_1 => {
                            let mut people = Vec::new();
                            // First actor has unsafe ID -> must be stripped!
                            people.push(serde_json::json!({
                                "Id": "../evil-person",
                                "Name": "Unsafe Actor",
                                "Role": "Hacker",
                                "Type": "Actor"
                            }));
                            for i in 1..=15 {
                                people.push(serde_json::json!({
                                    "Id": format!("actor-{i:02}"),
                                    "Name": format!("Actor {i}"),
                                    "Role": format!("Role {i}"),
                                    "Type": "Actor"
                                }));
                            }
                            for i in 1..=8 {
                                let role_type = match i % 4 {
                                    0 => "Director",
                                    1 => "Writer",
                                    2 => "Producer",
                                    _ => "Creator",
                                };
                                people.push(serde_json::json!({
                                    "Id": format!("crew-{i:02}"),
                                    "Name": format!("Crew {i}"),
                                    "Role": role_type,
                                    "Type": role_type
                                }));
                            }
                            people.push(serde_json::json!({
                                "Id": "composer-01",
                                "Name": "Ignored Composer",
                                "Type": "Composer"
                            }));
                            (
                                StatusCode::OK,
                                Json(serde_json::json!({
                                    "Id": ID_MOVIE_1,
                                    "Name": "Stellar Voyage",
                                    "Type": "Movie",
                                    "ProductionYear": 2024,
                                    "PremiereDate": "2024-06-15T00:00:00Z",
                                    "OfficialRating": "PG-13",
                                    "CommunityRating": 8.7,
                                    "CriticRating": 94.0,
                                    "RunTimeTicks": 86_400_000_000i64,
                                    "Genres": ["Sci-Fi", "Drama"],
                                    "Studios": [{ "Name": "Orion Pictures", "Id": "studio-1" }, { "Name": "Orion Pictures" }],
                                    "Taglines": ["Beyond every chart."],
                                    "Overview": "A journey to the edge of charted space.",
                                    "ImageTags": { "Primary": "m1" },
                                    "BackdropImageTags": ["bg1"],
                                    "LocalTrailerCount": 1,
                                    "RemoteTrailers": [
                                        { "Name": "Official Trailer", "Url": "https://www.youtube.com/watch?v=safe123" },
                                        { "Name": "Insecure HTTP", "Url": "http://example.com/trailer" },
                                        { "Name": "XSS Attempt", "Url": "javascript:alert(1)" },
                                        { "Name": "Data URI", "Url": "data:text/html,<h1>hi</h1>" },
                                        { "Name": "Cred URL", "Url": "https://user:pass@evil.example/trailer" }
                                    ],
                                    "People": people,
                                    "MediaSources": [
                                        {
                                            "Id": "ms-4k",
                                            "Container": "mkv",
                                            "DefaultAudioStreamIndex": 2,
                                            "MediaStreams": [
                                                {
                                                    "Type": "Video",
                                                    "Index": 0,
                                                    "Codec": "hevc",
                                                    "Width": 3840,
                                                    "Height": 2160,
                                                    "VideoRange": "HDR",
                                                    "VideoRangeType": "DOVIWithHDR10",
                                                    "IsDefault": true
                                                },
                                                {
                                                    "Type": "Audio",
                                                    "Index": 1,
                                                    "Codec": "aac",
                                                    "Channels": 2,
                                                    "ChannelLayout": "stereo",
                                                    "IsDefault": false
                                                },
                                                {
                                                    "Type": "Audio",
                                                    "Index": 2,
                                                    "Codec": "truehd",
                                                    "Channels": 8,
                                                    "ChannelLayout": "7.1",
                                                    "IsDefault": true
                                                },
                                                {
                                                    "Type": "Subtitle",
                                                    "Index": 3,
                                                    "Language": "eng",
                                                    "LocalizedLanguage": "English"
                                                },
                                                {
                                                    "Type": "Subtitle",
                                                    "Index": 4,
                                                    "Language": "eng",
                                                    "LocalizedLanguage": "English"
                                                },
                                                {
                                                    "Type": "Subtitle",
                                                    "Index": 5,
                                                    "Language": "spa"
                                                }
                                            ]
                                        },
                                        {
                                            "Id": "ms-1080p",
                                            "Container": "mp4",
                                            "MediaStreams": []
                                        }
                                    ],
                                    "UserData": {
                                        "IsFavorite": true,
                                        "Played": false,
                                        "PlaybackPositionTicks": 21_600_000_000i64
                                    }
                                })),
                            )
                        }
                        ID_MOVIE_NO_LOCAL_TRAILER => (
                            StatusCode::OK,
                            Json(serde_json::json!({
                                "Id": ID_MOVIE_NO_LOCAL_TRAILER,
                                "Name": "Quiet Moon",
                                "Type": "Movie",
                                "ProductionYear": 2022,
                                "LocalTrailerCount": 0,
                                "UserData": { "IsFavorite": false, "Played": false, "PlaybackPositionTicks": 0 }
                            })),
                        ),
                        ID_SERIES_1 => (
                            StatusCode::OK,
                            Json(serde_json::json!({
                                "Id": ID_SERIES_1,
                                "Name": "Orbital Station",
                                "Type": "Series",
                                "ProductionYear": 2023,
                                "EndDate": "2025-05-01T00:00:00Z",
                                "OfficialRating": "TV-MA",
                                "Genres": ["Sci-Fi"],
                                "ImageTags": { "Primary": "s1" },
                                "BackdropImageTags": ["sbg1"],
                                "ChildCount": 2,
                                "UserData": { "IsFavorite": false, "Played": false, "UnplayedItemCount": 3 }
                            })),
                        ),
                        ID_SERIES_FALLBACK => (
                            StatusCode::OK,
                            Json(serde_json::json!({
                                "Id": ID_SERIES_FALLBACK,
                                "Name": "Fallback Show",
                                "Type": "Series",
                                "ProductionYear": 2021,
                                "UserData": { "IsFavorite": false, "Played": false, "UnplayedItemCount": 1 }
                            })),
                        ),
                        ID_EP_S2E4 => (
                            StatusCode::OK,
                            Json(serde_json::json!({
                                "Id": ID_EP_S2E4,
                                "Name": "Airlock",
                                "Type": "Episode",
                                "SeriesId": ID_SERIES_1,
                                "SeasonId": ID_SEASON_2,
                                "ParentId": ID_SEASON_2,
                                "ParentIndexNumber": 2,
                                "IndexNumber": 4
                            })),
                        ),
                        ID_SEASON_2 => (
                            StatusCode::OK,
                            Json(serde_json::json!({
                                "Id": ID_SEASON_2,
                                "Name": "Season 2",
                                "Type": "Season",
                                "SeriesId": ID_SERIES_1,
                                "ParentId": ID_SERIES_1,
                                "IndexNumber": 2
                            })),
                        ),
                        ID_BOXSET_1 => (
                            StatusCode::OK,
                            Json(serde_json::json!({
                                "Id": ID_BOXSET_1,
                                "Name": "Space Classics",
                                "Type": "BoxSet",
                                "ChildCount": 2,
                                "Overview": "Curated space cinema.",
                                "UserData": { "IsFavorite": true, "Played": false }
                            })),
                        ),
                        _ => (StatusCode::NOT_FOUND, Json(serde_json::json!({}))),
                    }
                },
            ),
        )
        .route(
            "/Items/{id}/LocalTrailers",
            get(
                |State(r): State<Arc<Mutex<MockRecorder>>>,
                 h: HeaderMap,
                 u: Uri,
                 Path(id): Path<String>| async move {
                    verify_user_auth(&r, &Method::GET, &h, &u);
                    r.lock().unwrap().local_trailers_hits.push(id);
                    Json(serde_json::json!([
                        { "Id": ID_TRAILER_LOCAL, "Name": "Local 4K Trailer" },
                        { "Id": "../bad-trailer", "Name": "Unsafe Trailer" }
                    ]))
                },
            ),
        )
        .route(
            "/Items/{id}/Similar",
            get(
                |State(r): State<Arc<Mutex<MockRecorder>>>,
                 h: HeaderMap,
                 u: Uri,
                 Path(_id): Path<String>| async move {
                    verify_user_auth(&r, &Method::GET, &h, &u);
                    let items: Vec<_> = (1..=15)
                        .map(|i| {
                            serde_json::json!({
                                "Id": format!("similar-{i:02}"),
                                "Name": format!("Similar Title {i}"),
                                "Type": "Movie",
                                "ProductionYear": 2020 + (i % 5),
                                "ImageTags": { "Primary": "sim" }
                            })
                        })
                        .collect();
                    Json(serde_json::json!({ "Items": items }))
                },
            ),
        )
        .route(
            "/Shows/{id}/Seasons",
            get(
                |State(r): State<Arc<Mutex<MockRecorder>>>,
                 h: HeaderMap,
                 u: Uri,
                 Path(id): Path<String>| async move {
                    verify_user_auth(&r, &Method::GET, &h, &u);
                    if id == ID_SERIES_1 || id == ID_SERIES_FALLBACK {
                        // Return Season 0 first and Season 2 before Season 1 to prove sorting!
                        return (
                            StatusCode::OK,
                            Json(serde_json::json!({
                                "Items": [
                                    {
                                        "Id": ID_SEASON_0,
                                        "Name": "Specials",
                                        "IndexNumber": 0,
                                        "RecursiveItemCount": 1,
                                        "UserData": { "Played": false, "UnplayedItemCount": 1 }
                                    },
                                    {
                                        "Id": ID_SEASON_2,
                                        "Name": "Season 2",
                                        "IndexNumber": 2,
                                        "RecursiveItemCount": 4,
                                        "ImageTags": { "Primary": "s2tag" },
                                        "UserData": { "Played": false, "UnplayedItemCount": 2 }
                                    },
                                    {
                                        "Id": ID_SEASON_1,
                                        "Name": "Season 1",
                                        "IndexNumber": 1,
                                        "RecursiveItemCount": 2,
                                        "UserData": { "Played": true, "UnplayedItemCount": 0 }
                                    }
                                ]
                            })),
                        );
                    }
                    (StatusCode::NOT_FOUND, Json(serde_json::json!({})))
                },
            ),
        )
        .route(
            "/Shows/NextUp",
            get(
                |State(r): State<Arc<Mutex<MockRecorder>>>,
                 h: HeaderMap,
                 u: Uri,
                 Query(params): Query<HashMap<String, String>>| async move {
                    verify_user_auth(&r, &Method::GET, &h, &u);
                    if params.get("seriesId").map(String::as_str) == Some(ID_SERIES_1) {
                        return Json(serde_json::json!({
                            "Items": [{
                                "Id": ID_EP_S2E4,
                                "Name": "Airlock",
                                "Type": "Episode",
                                "ParentIndexNumber": 2,
                                "IndexNumber": 4,
                                "UserData": {
                                    "PlaybackPositionTicks": 12_000_000_000i64,
                                    "Played": false
                                }
                            }]
                        }));
                    }
                    Json(serde_json::json!({ "Items": [] }))
                },
            ),
        )
        .route(
            "/Shows/{id}/Episodes",
            get(
                |State(r): State<Arc<Mutex<MockRecorder>>>,
                 h: HeaderMap,
                 u: Uri,
                 Path(id): Path<String>,
                 Query(params): Query<HashMap<String, String>>| async move {
                    verify_user_auth(&r, &Method::GET, &h, &u);
                    if id == ID_SERIES_FALLBACK {
                        return Json(serde_json::json!({
                            "Items": [
                                {
                                    "Id": ID_EP_S1E1,
                                    "Name": "Pilot",
                                    "Type": "Episode",
                                    "SeasonId": ID_SEASON_1,
                                    "ParentIndexNumber": 1,
                                    "IndexNumber": 1,
                                    "LocationType": "FileSystem",
                                    "UserData": { "Played": true, "PlaybackPositionTicks": 0 }
                                },
                                {
                                    "Id": ID_EP_S1E2,
                                    "Name": "Second Contact",
                                    "Type": "Episode",
                                    "SeasonId": ID_SEASON_1,
                                    "ParentIndexNumber": 1,
                                    "IndexNumber": 2,
                                    "LocationType": "FileSystem",
                                    "UserData": { "Played": false, "PlaybackPositionTicks": 0 }
                                }
                            ]
                        }));
                    }
                    let sid = params.get("SeasonId").map(String::as_str).unwrap_or("");
                    if sid == ID_SEASON_0 {
                        return Json(serde_json::json!({
                            "Items": [{
                                "Id": "ep-special-01",
                                "Name": "Behind the Airlock",
                                "Type": "Episode",
                                "SeasonId": ID_SEASON_0,
                                "ParentIndexNumber": 0,
                                "IndexNumber": 1,
                                "LocationType": "FileSystem",
                                "PremiereDate": "2024-01-01T00:00:00Z",
                                "RunTimeTicks": 12_000_000_000i64,
                                "UserData": { "Played": false, "PlaybackPositionTicks": 0 }
                            }]
                        }));
                    }
                    Json(serde_json::json!({
                        "Items": [
                            {
                                "Id": ID_EP_S1E1,
                                "Name": "Launch",
                                "Type": "Episode",
                                "SeasonId": sid,
                                "ParentIndexNumber": 1,
                                "IndexNumber": 1,
                                "LocationType": "FileSystem",
                                "PremiereDate": "2023-04-01T00:00:00Z",
                                "RunTimeTicks": 30_000_000_000i64,
                                "ImageTags": { "Primary": "ep1" },
                                "UserData": { "Played": true, "PlaybackPositionTicks": 0 }
                            },
                            {
                                "Id": ID_EP_MISSING,
                                "Name": "Lost Signal",
                                "Type": "Episode",
                                "SeasonId": sid,
                                "ParentIndexNumber": 1,
                                "IndexNumber": 2,
                                "LocationType": "Virtual",
                                "PremiereDate": "2023-04-08T00:00:00Z",
                                "UserData": { "Played": false, "PlaybackPositionTicks": 0 }
                            },
                            {
                                "Id": ID_EP_UNAIRED,
                                "Name": "Tomorrow's Orbit",
                                "Type": "Episode",
                                "SeasonId": sid,
                                "ParentIndexNumber": 1,
                                "IndexNumber": 3,
                                "LocationType": "Virtual",
                                "PremiereDate": "2099-05-01T00:00:00Z",
                                "IsUnaired": true,
                                "UserData": { "Played": false, "PlaybackPositionTicks": 0 }
                            }
                        ]
                    }))
                },
            ),
        )
        .route(
            "/UserFavoriteItems/{id}",
            post(
                |State(r): State<Arc<Mutex<MockRecorder>>>,
                 h: HeaderMap,
                 u: Uri,
                 Path(id): Path<String>| async move {
                    verify_user_auth(&r, &Method::POST, &h, &u);
                    r.lock()
                        .unwrap()
                        .mutations
                        .push(("POST_FAV".into(), id));
                    Json(serde_json::json!({
                        "IsFavorite": true,
                        "Played": false,
                        "PlaybackPositionTicks": 0
                    }))
                },
            )
            .delete(
                |State(r): State<Arc<Mutex<MockRecorder>>>,
                 h: HeaderMap,
                 u: Uri,
                 Path(id): Path<String>| async move {
                    verify_user_auth(&r, &Method::DELETE, &h, &u);
                    r.lock()
                        .unwrap()
                        .mutations
                        .push(("DELETE_FAV".into(), id));
                    Json(serde_json::json!({
                        "IsFavorite": false,
                        "Played": false,
                        "PlaybackPositionTicks": 0
                    }))
                },
            ),
        )
        .route(
            "/UserPlayedItems/{id}",
            post(
                |State(r): State<Arc<Mutex<MockRecorder>>>,
                 h: HeaderMap,
                 u: Uri,
                 Path(id): Path<String>| async move {
                    verify_user_auth(&r, &Method::POST, &h, &u);
                    r.lock()
                        .unwrap()
                        .mutations
                        .push(("POST_PLAYED".into(), id));
                    Json(serde_json::json!({
                        "IsFavorite": true,
                        "Played": true,
                        "PlaybackPositionTicks": 0,
                        "UnplayedItemCount": 0
                    }))
                },
            )
            .delete(
                |State(r): State<Arc<Mutex<MockRecorder>>>,
                 h: HeaderMap,
                 u: Uri,
                 Path(id): Path<String>| async move {
                    verify_user_auth(&r, &Method::DELETE, &h, &u);
                    r.lock()
                        .unwrap()
                        .mutations
                        .push(("DELETE_PLAYED".into(), id));
                    Json(serde_json::json!({
                        "IsFavorite": true,
                        "Played": false,
                        "PlaybackPositionTicks": 0
                    }))
                },
            ),
        )
        .with_state(Arc::clone(&rec));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{addr}"), rec)
}

struct TestHub {
    origin: String,
    state: Arc<AppState>,
    _temp: tempfile::TempDir,
}

impl TestHub {
    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.origin)
    }
}

async fn spawn_hub(demo_mode: bool, jf_url: Option<String>) -> TestHub {
    let temp = tempfile::tempdir().unwrap();
    let data_dir = temp.path().join("data");
    let dist_dir = temp.path().join("dist");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&dist_dir).unwrap();
    std::fs::write(dist_dir.join("index.html"), "<!doctype html>").unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let origin = format!("http://{addr}");
    let mut cfg = Config::default_for_tests(addr, data_dir, dist_dir);
    cfg.public_origin = Some(origin.clone());
    cfg.session_secret = Some("0123456789abcdef0123456789abcdef".to_string());
    cfg.demo_mode = demo_mode;
    cfg.jellyfin_url = jf_url;
    // Deliberately set an API key to verify library handlers NEVER use it!
    cfg.jellyfin_api_key = Some(MOCK_API_KEY.to_string());

    let state = AppState::new(cfg).unwrap();
    let router = build_router(Arc::clone(&state));
    tokio::spawn(async move {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    TestHub {
        origin,
        state,
        _temp: temp,
    }
}

fn dummy_home_response() -> MediaHomeResponse {
    MediaHomeResponse {
        jellyfin_online: true,
        jellyfin_server_name: Some("MockFin".to_string()),
        jellyfin_version: Some("10.12.4".to_string()),
        jellyfin_error: None,
        counts: HubCounts::default(),
        library: LibrarySummary::default(),
        continue_watching: Vec::new(),
        up_next: Vec::new(),
        recent_movies: Vec::new(),
        recent_shows: Vec::new(),
        live_channels: Vec::new(),
        upcoming_drops: Vec::new(),
    }
}

async fn login_cookie(hub: &TestHub, client: &reqwest::Client, user: &str, pw: &str) -> String {
    let resp = client
        .post(hub.url("/api/hub/auth/login"))
        .header(header::ORIGIN, &hub.origin)
        .json(&serde_json::json!({ "username": user, "password": pw }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "login failed for {user}");
    resp.headers()
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string()
}

#[tokio::test]
async fn library_views_filters_unsupported_types_and_caches_per_user() {
    let (jf_url, rec) = spawn_mock_jellyfin().await;
    // Set demo_mode=true alongside jellyfin_url=Some(...) to also verify is_demo_mode checks jellyfin_url!
    let hub = spawn_hub(true, Some(jf_url)).await;
    let client = reqwest::Client::new();

    let alice_cookie = login_cookie(&hub, &client, "alice", "pass").await;
    let bob_cookie = login_cookie(&hub, &client, "bob", "pass").await;

    // Unauthenticated rejected
    let unauth = client
        .get(hub.url(library_paths::views()))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    // Alice first fetch hits Jellyfin and filters strictly to movies/tvshows/boxsets with safe IDs
    let resp = client
        .get(hub.url(library_paths::views()))
        .header(header::COOKIE, &alice_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: LibraryViewsResponse = resp.json().await.unwrap();
    let types: Vec<&str> = body
        .views
        .iter()
        .map(|v| v.collection_type.as_str())
        .collect();
    assert_eq!(types, vec!["movies", "tvshows", "boxsets"]);
    assert_eq!(rec.lock().unwrap().user_views_hits, 1);

    // Second call for Alice is served from per-user cache
    let resp2 = client
        .get(hub.url(library_paths::views()))
        .header(header::COOKIE, &alice_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(resp2.status(), StatusCode::OK);
    assert_eq!(rec.lock().unwrap().user_views_hits, 1);

    // Bob does NOT get Alice's cache
    let bob_resp = client
        .get(hub.url(library_paths::views()))
        .header(header::COOKIE, &bob_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(bob_resp.status(), StatusCode::OK);
    let bob_body: LibraryViewsResponse = bob_resp.json().await.unwrap();
    assert_eq!(bob_body.views.len(), 1);
    assert_eq!(bob_body.views[0].name, "Bob Movies");
    assert_eq!(rec.lock().unwrap().user_views_hits, 2);

    assert!(rec.lock().unwrap().auth_violations.is_empty());
}

#[tokio::test]
async fn library_items_and_genres_query_mapping_pagination_and_validation() {
    let (jf_url, rec) = spawn_mock_jellyfin().await;
    let hub = spawn_hub(false, Some(jf_url)).await;
    let client = reqwest::Client::new();
    let cookie = login_cookie(&hub, &client, "alice", "pass").await;

    // 1. Movies browse with sort/order/filter/view/genre/limit > 100 (clamped to 100)
    let resp = client
        .get(hub.url(&format!(
            "{}?kind=movies&view={ID_VIEW_MOVIES}&genre={ID_GENRE_SCIFI}&sort=rating&order=desc&filter=unplayed&start_index=0&limit=500",
            library_paths::items()
        )))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let page1: LibraryItemsResponse = resp.json().await.unwrap();
    assert_eq!(page1.total_count, 3);
    assert_eq!(page1.start_index, 0);
    assert_eq!(page1.limit, 100);
    assert!(page1.has_more);
    assert_eq!(page1.items.len(), 2);
    assert_eq!(page1.items[0].id, ID_MOVIE_1);
    assert_eq!(page1.items[0].runtime_minutes, Some(144));
    assert_eq!(page1.items[0].played_percentage, Some(25.0));

    {
        let guard = rec.lock().unwrap();
        let q = guard.items_queries.last().unwrap();
        assert_eq!(q.get("IncludeItemTypes").map(String::as_str), Some("Movie"));
        assert_eq!(q.get("SortBy").map(String::as_str), Some("CommunityRating"));
        assert_eq!(q.get("SortOrder").map(String::as_str), Some("Descending"));
        assert_eq!(q.get("Filters").map(String::as_str), Some("IsUnplayed"));
        assert_eq!(q.get("ParentId").map(String::as_str), Some(ID_VIEW_MOVIES));
        assert_eq!(q.get("GenreIds").map(String::as_str), Some(ID_GENRE_SCIFI));
        assert_eq!(q.get("Limit").map(String::as_str), Some("100"));
    }

    // 2. Final page has_more == false
    let resp_last = client
        .get(hub.url(&format!(
            "{}?kind=movies&start_index=2&limit=2",
            library_paths::items()
        )))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(resp_last.status(), StatusCode::OK);
    let last_page: LibraryItemsResponse = resp_last.json().await.unwrap();
    assert!(!last_page.has_more);
    assert_eq!(last_page.items.len(), 1);

    // 3. Favorites combines IsFavorite cleanly with other filters and avoids duplicate IsFavorite
    let fav_resp = client
        .get(hub.url(&format!(
            "{}?kind=favorites&filter=unplayed&sort=added",
            library_paths::items()
        )))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(fav_resp.status(), StatusCode::OK);
    {
        let guard = rec.lock().unwrap();
        let q = guard.items_queries.last().unwrap();
        assert_eq!(
            q.get("IncludeItemTypes").map(String::as_str),
            Some("Movie,Series,BoxSet")
        );
        assert_eq!(
            q.get("Filters").map(String::as_str),
            Some("IsFavorite,IsUnplayed")
        );
        assert_eq!(q.get("SortBy").map(String::as_str), Some("DateCreated"));
        // Default order for `added` is Descending
        assert_eq!(q.get("SortOrder").map(String::as_str), Some("Descending"));
    }

    let fav_dedup = client
        .get(hub.url(&format!(
            "{}?kind=favorites&filter=favorites",
            library_paths::items()
        )))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(fav_dedup.status(), StatusCode::OK);
    assert_eq!(
        rec.lock()
            .unwrap()
            .items_queries
            .last()
            .unwrap()
            .get("Filters")
            .map(String::as_str),
        Some("IsFavorite")
    );

    // 4. Collections
    let col_resp = client
        .get(hub.url(&format!("{}?kind=collections", library_paths::items())))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(col_resp.status(), StatusCode::OK);
    let cols: LibraryItemsResponse = col_resp.json().await.unwrap();
    assert_eq!(cols.items.len(), 1);
    assert!(cols.items[0].is_collection);
    assert_eq!(cols.items[0].child_count, Some(2));

    // 5. Genres endpoint + caching + unsafe genre filtering
    let g_resp = client
        .get(hub.url(&format!(
            "{}?kind=movies&view={ID_VIEW_MOVIES}",
            library_paths::genres()
        )))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(g_resp.status(), StatusCode::OK);
    let genres: LibraryGenresResponse = g_resp.json().await.unwrap();
    let names: Vec<&str> = genres.genres.iter().map(|g| g.name.as_str()).collect();
    assert_eq!(names, vec!["Drama", "Sci-Fi", "Thriller"]);
    assert_eq!(rec.lock().unwrap().genres_hits, 1);

    let g_resp2 = client
        .get(hub.url(&format!(
            "{}?kind=movies&view={ID_VIEW_MOVIES}",
            library_paths::genres()
        )))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(g_resp2.status(), StatusCode::OK);
    assert_eq!(rec.lock().unwrap().genres_hits, 1);

    // 6. Invalid IDs & query params rejected with 400
    for bad_path in [
        format!("{}?view=..%2Fetc", library_paths::items()),
        format!("{}?genre=bad%20id", library_paths::items()),
        format!("{}?kind=music", library_paths::items()),
        format!("{}?sort=drop_table", library_paths::items()),
        format!("{}?order=sideways", library_paths::items()),
        format!("{}?filter=invalid", library_paths::items()),
        format!("{}?view=bad$id", library_paths::genres()),
        library_paths::item_detail("bad$id"),
        library_paths::item_episodes("bad$id", None),
        library_paths::item_episodes(ID_SERIES_1, Some("bad$season")),
        library_paths::item_children("bad$id"),
        library_paths::item_similar("bad$id"),
    ] {
        let r = client
            .get(hub.url(&bad_path))
            .header(header::COOKIE, &cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(
            r.status(),
            StatusCode::BAD_REQUEST,
            "expected 400 for {bad_path}"
        );
    }

    assert!(rec.lock().unwrap().auth_violations.is_empty());
}

#[tokio::test]
async fn library_title_detail_episodes_children_and_similar() {
    let (jf_url, rec) = spawn_mock_jellyfin().await;
    let hub = spawn_hub(false, Some(jf_url)).await;
    let client = reqwest::Client::new();
    let cookie = login_cookie(&hub, &client, "alice", "pass").await;

    // 1. Rich movie detail: cast cap, safe person_id, media_specs, local+sanitized remote trailers
    let movie: TitleDetailResponse = client
        .get(hub.url(&library_paths::item_detail(ID_MOVIE_1)))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    assert_eq!(movie.id, ID_MOVIE_1);
    assert_eq!(movie.item_type, "Movie");
    assert_eq!(movie.play_item_id.as_deref(), Some(ID_MOVIE_1));
    assert_eq!(movie.play_label.as_deref(), Some("Resume"));
    assert_eq!(movie.play_resume_ticks, 21_600_000_000);
    assert_eq!(movie.studios, vec!["Orion Pictures"]);
    assert_eq!(movie.tagline.as_deref(), Some("Beyond every chart."));

    // Cast capped at MAX_TITLE_CAST (12); first actor had unsafe person_id -> stripped to None
    assert_eq!(movie.cast.len(), MAX_TITLE_CAST);
    assert_eq!(movie.cast[0].name, "Unsafe Actor");
    assert_eq!(movie.cast[0].id, None);
    assert_eq!(movie.cast[0].image_url, None);
    assert_eq!(movie.cast[1].id.as_deref(), Some("actor-01"));
    assert_eq!(
        movie.cast[1].image_url.as_deref(),
        Some("/api/hub/media/image/actor-01?kind=primary")
    );

    // Crew capped at MAX_TITLE_CREW (6); Composer skipped
    assert_eq!(movie.crew.len(), MAX_TITLE_CREW);
    assert!(movie.crew.iter().all(|c| c.kind != "Composer"));

    // Media specs
    let specs = movie.media_specs.expect("movie should have media_specs");
    assert_eq!(specs.resolution.as_deref(), Some("4K"));
    assert_eq!(specs.hdr.as_deref(), Some("Dolby Vision"));
    assert_eq!(specs.video_codec.as_deref(), Some("HEVC"));
    assert_eq!(specs.audio_codec.as_deref(), Some("TrueHD"));
    assert_eq!(specs.audio_channels.as_deref(), Some("7.1"));
    assert_eq!(specs.subtitle_languages, vec!["English", "Spanish"]);
    assert_eq!(specs.container.as_deref(), Some("MKV"));
    assert_eq!(specs.version_count, 2);

    // Trailers: 1 safe local trailer + 1 safe https remote trailer (unsafe local & non-https remotes dropped!)
    assert_eq!(movie.trailers.len(), 2);
    assert_eq!(
        movie.trailers[0].local_item_id.as_deref(),
        Some(ID_TRAILER_LOCAL)
    );
    assert_eq!(movie.trailers[0].remote_url, None);
    assert_eq!(movie.trailers[1].local_item_id, None);
    assert_eq!(
        movie.trailers[1].remote_url.as_deref(),
        Some("https://www.youtube.com/watch?v=safe123")
    );
    assert_eq!(rec.lock().unwrap().local_trailers_hits, vec![ID_MOVIE_1]);

    // Movie with LocalTrailerCount=0 MUST NOT call /LocalTrailers
    let movie2: TitleDetailResponse = client
        .get(hub.url(&library_paths::item_detail(ID_MOVIE_NO_LOCAL_TRAILER)))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(movie2.play_label.as_deref(), Some("Play"));
    assert_eq!(movie2.play_resume_ticks, 0);
    assert_eq!(rec.lock().unwrap().local_trailers_hits, vec![ID_MOVIE_1]);

    // 2. Series detail: Specials ordered LAST, NextUp play target
    let series: TitleDetailResponse = client
        .get(hub.url(&library_paths::item_detail(ID_SERIES_1)))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(series.end_year, Some(2025));
    let season_nums: Vec<u32> = series.seasons.iter().map(|s| s.season_number).collect();
    assert_eq!(season_nums, vec![1, 2, 0]);
    assert_eq!(series.play_item_id.as_deref(), Some(ID_EP_S2E4));
    assert_eq!(series.play_label.as_deref(), Some("Resume S2E4"));
    assert_eq!(series.play_resume_ticks, 12_000_000_000);

    // 3. Series fallback when NextUp is empty -> first unplayed regular episode
    let series_fb: TitleDetailResponse = client
        .get(hub.url(&library_paths::item_detail(ID_SERIES_FALLBACK)))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(series_fb.play_item_id.as_deref(), Some(ID_EP_S1E2));
    assert_eq!(series_fb.play_label.as_deref(), Some("Play S1E2"));

    // 4. Episode -> Series resolution
    let from_ep: TitleDetailResponse = client
        .get(hub.url(&library_paths::item_detail(ID_EP_S2E4)))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(from_ep.id, ID_SERIES_1);
    assert_eq!(from_ep.item_type, "Series");
    assert_eq!(from_ep.resolved_season_id.as_deref(), Some(ID_SEASON_2));
    assert_eq!(from_ep.resolved_episode_id.as_deref(), Some(ID_EP_S2E4));

    // 5. Season -> Series resolution
    let from_season: TitleDetailResponse = client
        .get(hub.url(&library_paths::item_detail(ID_SEASON_2)))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(from_season.id, ID_SERIES_1);
    assert_eq!(from_season.resolved_season_id.as_deref(), Some(ID_SEASON_2));
    assert_eq!(from_season.resolved_episode_id, None);

    // 6. BoxSet detail has play_item_id = None
    let boxset: TitleDetailResponse = client
        .get(hub.url(&library_paths::item_detail(ID_BOXSET_1)))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(boxset.item_type, "BoxSet");
    assert_eq!(boxset.play_item_id, None);
    assert_eq!(boxset.child_count, Some(2));

    // 7. Episodes endpoint: Specials last, default picks Season 1, Virtual=missing, future=unaired
    let eps_default: SeriesEpisodesResponse = client
        .get(hub.url(&library_paths::item_episodes(ID_SERIES_1, None)))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let s_nums: Vec<u32> = eps_default
        .seasons
        .iter()
        .map(|s| s.season_number)
        .collect();
    assert_eq!(s_nums, vec![1, 2, 0]);
    assert_eq!(eps_default.active_season_id.as_deref(), Some(ID_SEASON_1));
    assert_eq!(eps_default.episodes.len(), 3);
    assert!(!eps_default.episodes[0].is_missing);
    assert!(!eps_default.episodes[0].is_unaired);
    assert!(eps_default.episodes[1].is_missing);
    assert!(!eps_default.episodes[1].is_unaired);
    assert!(eps_default.episodes[2].is_missing);
    assert!(eps_default.episodes[2].is_unaired);

    // Explicit ?season=ID_SEASON_0 selects Specials
    let eps_specials: SeriesEpisodesResponse = client
        .get(hub.url(&library_paths::item_episodes(
            ID_SERIES_1,
            Some(ID_SEASON_0),
        )))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(eps_specials.active_season_id.as_deref(), Some(ID_SEASON_0));
    assert_eq!(eps_specials.episodes.len(), 1);
    assert_eq!(eps_specials.episodes[0].title, "Behind the Airlock");

    // 8. Children
    let children: LibraryChildrenResponse = client
        .get(hub.url(&library_paths::item_children(ID_BOXSET_1)))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(children.parent_id, ID_BOXSET_1);
    assert_eq!(children.total_count, 2);
    assert_eq!(children.items.len(), 2);

    // 9. Similar (capped at MAX_SIMILAR_ITEMS = 12)
    let similar: LibrarySimilarResponse = client
        .get(hub.url(&library_paths::item_similar(ID_MOVIE_1)))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(similar.item_id, ID_MOVIE_1);
    assert_eq!(similar.items.len(), MAX_SIMILAR_ITEMS);

    assert!(rec.lock().unwrap().auth_violations.is_empty());
}

#[tokio::test]
async fn library_favorite_and_played_mutations_enforce_csrf_and_invalidate_home_cache() {
    let (jf_url, rec) = spawn_mock_jellyfin().await;
    let hub = spawn_hub(false, Some(jf_url)).await;
    let client = reqwest::Client::new();
    let cookie = login_cookie(&hub, &client, "alice", "pass").await;

    // 1. Missing Origin/Referer -> 403 CSRF rejected
    let no_origin = client
        .put(hub.url(&library_paths::item_favorite(ID_MOVIE_1)))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(no_origin.status(), StatusCode::FORBIDDEN);

    // 2. Cross-origin Origin -> 403 CSRF rejected
    let bad_origin = client
        .delete(hub.url(&library_paths::item_played(ID_MOVIE_1)))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, "https://evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(bad_origin.status(), StatusCode::FORBIDDEN);
    assert!(rec.lock().unwrap().mutations.is_empty());

    // 3. Invalid ID rejected with 400
    let bad_id = client
        .put(hub.url(&library_paths::item_favorite("bad$id")))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, &hub.origin)
        .send()
        .await
        .unwrap();
    assert_eq!(bad_id.status(), StatusCode::BAD_REQUEST);

    // Seed media_home_cache for Alice and Bob to prove per-user invalidation
    hub.state
        .media_home_cache
        .set(ALICE_UID, dummy_home_response());
    hub.state
        .media_home_cache
        .set(BOB_UID, dummy_home_response());
    assert!(hub.state.media_home_cache.get_fresh(ALICE_UID).is_some());

    // 4. PUT favorite with {} JSON body (matches web client)
    let fav_put: UserDataStatus = client
        .put(hub.url(&library_paths::item_favorite(ID_MOVIE_1)))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, &hub.origin)
        .json(&serde_json::json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(fav_put.is_favorite);
    assert!(hub.state.media_home_cache.get_fresh(ALICE_UID).is_none());
    assert!(hub.state.media_home_cache.get_fresh(BOB_UID).is_some());

    // 5. DELETE favorite
    hub.state
        .media_home_cache
        .set(ALICE_UID, dummy_home_response());
    let fav_del: UserDataStatus = client
        .delete(hub.url(&library_paths::item_favorite(ID_MOVIE_1)))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, &hub.origin)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!fav_del.is_favorite);
    assert!(hub.state.media_home_cache.get_fresh(ALICE_UID).is_none());

    // 6. PUT played (empty body)
    hub.state
        .media_home_cache
        .set(ALICE_UID, dummy_home_response());
    let played_put: UserDataStatus = client
        .put(hub.url(&library_paths::item_played(ID_MOVIE_1)))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, &hub.origin)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(played_put.played);
    assert!(hub.state.media_home_cache.get_fresh(ALICE_UID).is_none());

    // 7. DELETE played
    hub.state
        .media_home_cache
        .set(ALICE_UID, dummy_home_response());
    let played_del: UserDataStatus = client
        .delete(hub.url(&library_paths::item_played(ID_MOVIE_1)))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, &hub.origin)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!played_del.played);
    assert!(hub.state.media_home_cache.get_fresh(ALICE_UID).is_none());

    let mutations = rec.lock().unwrap().mutations.clone();
    assert_eq!(
        mutations,
        vec![
            ("POST_FAV".into(), ID_MOVIE_1.into()),
            ("DELETE_FAV".into(), ID_MOVIE_1.into()),
            ("POST_PLAYED".into(), ID_MOVIE_1.into()),
            ("DELETE_PLAYED".into(), ID_MOVIE_1.into()),
        ]
    );
    assert!(rec.lock().unwrap().auth_violations.is_empty());
}

#[tokio::test]
async fn demo_mode_full_parity_and_per_user_overlay_isolation() {
    let hub = spawn_hub(true, None).await;
    let client = reqwest::Client::new();

    let alex_cookie = login_cookie(&hub, &client, "alex", "demo").await;
    let sam_cookie = login_cookie(&hub, &client, "sam", "demo").await;

    // 1. Views
    let views: LibraryViewsResponse = client
        .get(hub.url(library_paths::views()))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(views.views.len(), 3);
    assert_eq!(views.views[0].collection_type, "movies");
    assert_eq!(views.views[1].collection_type, "tvshows");
    assert_eq!(views.views[2].collection_type, "boxsets");

    // 2. Genres
    let genres: LibraryGenresResponse = client
        .get(hub.url(&format!("{}?kind=movies", library_paths::genres())))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(genres.genres.iter().any(|g| g.id == "demo-genre-scifi"));

    // 3. Browse movies (sorted by rating desc, filtered by genre, paginated)
    let movies: LibraryItemsResponse = client
        .get(hub.url(&format!(
            "{}?kind=movies&genre=demo-genre-scifi&sort=rating&order=desc&limit=2",
            library_paths::items()
        )))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(movies.items.len(), 2);
    assert!(movies.total_count >= 3);
    assert!(movies.has_more);
    assert_eq!(movies.items[0].id, "demo-movie-interstellar");

    // 4. Collections + children
    let cols: LibraryItemsResponse = client
        .get(hub.url(&format!("{}?kind=collections", library_paths::items())))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(cols.items.iter().any(|c| c.id == "demo-collection-scifi"));

    let children: LibraryChildrenResponse = client
        .get(hub.url(&library_paths::item_children("demo-collection-scifi")))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(children.items.iter().any(|i| i.id == "demo-movie-dune2"));

    // 5. Movie detail + trailers + media specs + similar
    let dune: TitleDetailResponse = client
        .get(hub.url(&library_paths::item_detail("demo-movie-dune2")))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(dune.play_item_id.as_deref(), Some("demo-movie-dune2"));
    assert!(dune.media_specs.is_some());
    assert!(dune.trailers.iter().any(|t| t.local_item_id.is_some()));
    assert!(dune.trailers.iter().any(|t| t.remote_url.is_some()));

    let similar: LibrarySimilarResponse = client
        .get(hub.url(&library_paths::item_similar("demo-movie-dune2")))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!similar.items.is_empty());
    assert!(similar.items.iter().all(|i| i.id != "demo-movie-dune2"));

    // 6. Series detail & episodes (Season 0 Specials ordered LAST) + episode resolution
    let sev: TitleDetailResponse = client
        .get(hub.url(&library_paths::item_detail("demo-ep-severance-s2e4")))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(sev.id, "demo-show-severance");
    assert_eq!(
        sev.resolved_season_id.as_deref(),
        Some("demo-season-severance-2")
    );
    assert_eq!(
        sev.resolved_episode_id.as_deref(),
        Some("demo-ep-severance-s2e4")
    );
    assert_eq!(sev.play_item_id.as_deref(), Some("demo-ep-severance-s2e4"));
    assert_eq!(sev.play_label.as_deref(), Some("Resume S2E4"));
    let sev_season_nums: Vec<u32> = sev.seasons.iter().map(|s| s.season_number).collect();
    assert_eq!(sev_season_nums, vec![2, 0]);

    let sev_eps: SeriesEpisodesResponse = client
        .get(hub.url(&library_paths::item_episodes(
            "demo-show-severance",
            Some("demo-season-severance-0"),
        )))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        sev_eps.active_season_id.as_deref(),
        Some("demo-season-severance-0")
    );
    assert_eq!(sev_eps.episodes.len(), 1);
    assert!(sev_eps.episodes[0].is_missing);

    // 7. Per-user favorite/played overlay mutations for Alex do NOT leak to Sam
    let put_fav: UserDataStatus = client
        .put(hub.url(&library_paths::item_favorite("demo-movie-wildrobot")))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &hub.origin)
        .json(&serde_json::json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(put_fav.is_favorite);

    let put_played: UserDataStatus = client
        .put(hub.url(&library_paths::item_played("demo-movie-wildrobot")))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &hub.origin)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(put_played.played);

    // Alex sees Wild Robot as favorite & played in items, detail, children, and similar
    let alex_favs: LibraryItemsResponse = client
        .get(hub.url(&format!("{}?kind=favorites", library_paths::items())))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(alex_favs
        .items
        .iter()
        .any(|i| i.id == "demo-movie-wildrobot" && i.is_favorite && i.played));

    let alex_detail: TitleDetailResponse = client
        .get(hub.url(&library_paths::item_detail("demo-movie-wildrobot")))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(alex_detail.user_data.is_favorite);
    assert!(alex_detail.user_data.played);

    let alex_children: LibraryChildrenResponse = client
        .get(hub.url(&library_paths::item_children("demo-collection-adventure")))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(alex_children
        .items
        .iter()
        .any(|i| i.id == "demo-movie-wildrobot" && i.is_favorite && i.played));

    // Sam does NOT see Alex's mutations!
    let sam_detail: TitleDetailResponse = client
        .get(hub.url(&library_paths::item_detail("demo-movie-wildrobot")))
        .header(header::COOKIE, &sam_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!sam_detail.user_data.is_favorite);
    assert!(!sam_detail.user_data.played);

    // Alex marks Severance Season 2 watched -> episodes and play_item_id update for Alex only
    let season_played: UserDataStatus = client
        .put(hub.url(&library_paths::item_played("demo-season-severance-2")))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &hub.origin)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(season_played.played);
    assert_eq!(season_played.unplayed_count, Some(0));

    let alex_sev_eps: SeriesEpisodesResponse = client
        .get(hub.url(&library_paths::item_episodes("demo-show-severance", None)))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(alex_sev_eps.episodes.iter().all(|e| e.user_data.played));

    let sam_sev_eps: SeriesEpisodesResponse = client
        .get(hub.url(&library_paths::item_episodes("demo-show-severance", None)))
        .header(header::COOKIE, &sam_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(sam_sev_eps.episodes.iter().any(|e| !e.user_data.played));
}
