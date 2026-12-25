//! Link resolver mapping `music.youtube.com`, `youtube.com`, and `youtu.be` URLs
//! into canonical McHub `/music/*` paths.

use mchub_models::{
    is_valid_music_entity_id, is_valid_yt_channel_id, is_valid_yt_playlist_id,
    is_valid_yt_video_id, MusicResolveResponse,
};
use mchub_youtube::music::normalize_playlist_id;
use url::Url;

const ALLOWED_HOSTS: [&str; 5] = [
    "music.youtube.com",
    "youtube.com",
    "www.youtube.com",
    "m.youtube.com",
    "youtu.be",
];

fn parse_allowed_url(raw: &str) -> Option<Url> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 2048 {
        return None;
    }
    let candidate = if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
        trimmed.to_string()
    } else if ALLOWED_HOSTS
        .iter()
        .any(|h| trimmed.starts_with(&format!("{h}/")) || trimmed.eq_ignore_ascii_case(h))
    {
        format!("https://{trimmed}")
    } else {
        return None;
    };

    let url = Url::parse(&candidate).ok()?;
    if !matches!(url.scheme(), "https" | "http") {
        return None;
    }
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    if let Some(port) = url.port() {
        let ok_port =
            (url.scheme() == "https" && port == 443) || (url.scheme() == "http" && port == 80);
        if !ok_port {
            return None;
        }
    }
    let host = url.host_str()?.to_ascii_lowercase();
    if !ALLOWED_HOSTS.contains(&host.as_str()) {
        return None;
    }
    Some(url)
}

fn query_param(url: &Url, key: &str) -> Option<String> {
    url.query_pairs()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn is_valid_music_playlist_id(raw: &str) -> bool {
    let id = normalize_playlist_id(raw);
    if id.is_empty() || id.len() > 128 {
        return false;
    }
    is_valid_yt_playlist_id(&id)
        || ((id.starts_with("OLAK5uy_")
            || id.starts_with("RDCLAK5uy_")
            || id.starts_with("RDAM")
            || id.starts_with("RDEM")
            || id.starts_with("PL")
            || id.starts_with("LL"))
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
}

fn is_valid_music_album_id(raw: &str) -> bool {
    raw.starts_with("MPREb_") && is_valid_music_entity_id(raw)
}

/// Resolves a `music.youtube.com`, `youtu.be`, or `youtube.com` link into a canonical
/// McHub Music route (`track`, `album`, `artist`, `playlist`, `charts`, `moods`, `new`, `search`).
pub fn resolve_music_url(raw: &str) -> Option<MusicResolveResponse> {
    let url = parse_allowed_url(raw)?;
    let host = url.host_str()?.to_ascii_lowercase();
    let segments: Vec<&str> = url
        .path_segments()
        .map(|s| s.filter(|p| !p.is_empty()).collect())
        .unwrap_or_default();

    // 1. Short links: `https://youtu.be/<videoId>`
    if host == "youtu.be" {
        let vid = segments.first().copied()?;
        if is_valid_yt_video_id(vid) {
            return Some(MusicResolveResponse {
                path: format!("/music/track/yt:{vid}"),
                kind: "track".to_string(),
                id: format!("yt:{vid}"),
            });
        }
        return None;
    }

    // 2. Watch links: `/watch?v=<videoId>` (takes priority over `list=` when a specific track is linked)
    if segments.first().copied() == Some("watch") {
        if let Some(vid) = query_param(&url, "v") {
            if is_valid_yt_video_id(&vid) {
                return Some(MusicResolveResponse {
                    path: format!("/music/track/yt:{vid}"),
                    kind: "track".to_string(),
                    id: format!("yt:{vid}"),
                });
            }
        }
        if let Some(list) = query_param(&url, "list") {
            if is_valid_music_playlist_id(&list) {
                let id = normalize_playlist_id(&list);
                return Some(MusicResolveResponse {
                    path: format!("/music/playlist/{id}"),
                    kind: "playlist".to_string(),
                    id,
                });
            }
        }
        return None;
    }

    // 3. Video path aliases: `/shorts/<vid>`, `/live/<vid>`, `/embed/<vid>`
    if matches!(segments.first().copied(), Some("shorts" | "live" | "embed")) {
        if let Some(&vid) = segments.get(1) {
            if is_valid_yt_video_id(vid) {
                return Some(MusicResolveResponse {
                    path: format!("/music/track/yt:{vid}"),
                    kind: "track".to_string(),
                    id: format!("yt:{vid}"),
                });
            }
        }
        return None;
    }

    // 4. Playlist links: `/playlist?list=<playlistId>`
    if segments.first().copied() == Some("playlist") {
        let list = query_param(&url, "list")?;
        if is_valid_music_playlist_id(&list) {
            let id = normalize_playlist_id(&list);
            return Some(MusicResolveResponse {
                path: format!("/music/playlist/{id}"),
                kind: "playlist".to_string(),
                id,
            });
        }
        return None;
    }

    // 5. Channel / Artist links: `/channel/UC...`
    if segments.first().copied() == Some("channel") {
        let cid = segments.get(1).copied()?;
        if is_valid_yt_channel_id(cid) {
            return Some(MusicResolveResponse {
                path: format!("/music/artist/{cid}"),
                kind: "artist".to_string(),
                id: cid.to_string(),
            });
        }
        return None;
    }

    // 6. YouTube Music browse links: `/browse/<browseId>`
    if segments.first().copied() == Some("browse") {
        let bid = segments.get(1).copied()?;
        if is_valid_music_album_id(bid) {
            return Some(MusicResolveResponse {
                path: format!("/music/album/{bid}"),
                kind: "album".to_string(),
                id: bid.to_string(),
            });
        }
        if is_valid_yt_channel_id(bid) {
            return Some(MusicResolveResponse {
                path: format!("/music/artist/{bid}"),
                kind: "artist".to_string(),
                id: bid.to_string(),
            });
        }
        if bid.starts_with("VL") && is_valid_music_playlist_id(bid) {
            let id = normalize_playlist_id(bid);
            return Some(MusicResolveResponse {
                path: format!("/music/playlist/{id}"),
                kind: "playlist".to_string(),
                id,
            });
        }
        match bid {
            "FEmusic_charts" => {
                return Some(MusicResolveResponse {
                    path: "/music/charts".to_string(),
                    kind: "charts".to_string(),
                    id: bid.to_string(),
                });
            }
            "FEmusic_moods_and_genres" => {
                return Some(MusicResolveResponse {
                    path: "/music/moods".to_string(),
                    kind: "moods".to_string(),
                    id: bid.to_string(),
                });
            }
            "FEmusic_new_releases" | "FEmusic_new_releases_albums" => {
                return Some(MusicResolveResponse {
                    path: "/music/new".to_string(),
                    kind: "new".to_string(),
                    id: bid.to_string(),
                });
            }
            "FEmusic_home" | "FEmusic_explore" => {
                return Some(MusicResolveResponse {
                    path: "/music".to_string(),
                    kind: "home".to_string(),
                    id: bid.to_string(),
                });
            }
            _ => return None,
        }
    }

    // 7. Search links: `music.youtube.com/search?q=...`
    if segments.first().copied() == Some("search") {
        if let Some(q) = query_param(&url, "q") {
            let encoded = urlencoding::encode(&q);
            return Some(MusicResolveResponse {
                path: format!("/music/search?q={encoded}"),
                kind: "search".to_string(),
                id: q,
            });
        }
    }

    None
}

/// Returns a normalized `https://www.youtube.com/@handle` URL when `raw` points to a
/// YouTube handle/vanity path that needs an upstream `navigation/resolve_url` lookup.
pub fn extract_resolvable_channel_url(raw: &str) -> Option<String> {
    let url = parse_allowed_url(raw)?;
    let host = url.host_str()?.to_ascii_lowercase();
    if host == "youtu.be" {
        return None;
    }
    let segments: Vec<&str> = url
        .path_segments()
        .map(|s| s.filter(|p| !p.is_empty()).collect())
        .unwrap_or_default();
    let first = segments.first().copied()?;
    if first.starts_with('@') && first.len() > 1 && first.len() <= 64 {
        return Some(format!("https://www.youtube.com/{first}"));
    }
    if matches!(first, "c" | "user") {
        if let Some(&name) = segments.get(1) {
            if !name.is_empty() && name.len() <= 64 {
                return Some(format!("https://www.youtube.com/{first}/{name}"));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_music_youtube_youtu_be_and_youtube_links() {
        let r = resolve_music_url("https://music.youtube.com/watch?v=phLb_SoPBlA").unwrap();
        assert_eq!(r.path, "/music/track/yt:phLb_SoPBlA");
        assert_eq!(r.kind, "track");
        assert_eq!(r.id, "yt:phLb_SoPBlA");

        let r = resolve_music_url("https://youtu.be/phLb_SoPBlA?si=deadbeef").unwrap();
        assert_eq!(r.path, "/music/track/yt:phLb_SoPBlA");

        let r =
            resolve_music_url("https://www.youtube.com/watch?v=phLb_SoPBlA&list=RDAMVMphLb_SoPBlA")
                .unwrap();
        assert_eq!(r.path, "/music/track/yt:phLb_SoPBlA");

        let r = resolve_music_url("music.youtube.com/browse/MPREb_wCND3crJyDP").unwrap();
        assert_eq!(r.path, "/music/album/MPREb_wCND3crJyDP");
        assert_eq!(r.kind, "album");

        let r = resolve_music_url("https://music.youtube.com/channel/UCprAFmT0C6O4X0ToEXpeFTQ")
            .unwrap();
        assert_eq!(r.path, "/music/artist/UCprAFmT0C6O4X0ToEXpeFTQ");
        assert_eq!(r.kind, "artist");

        let r =
            resolve_music_url("https://www.youtube.com/channel/UCprAFmT0C6O4X0ToEXpeFTQ").unwrap();
        assert_eq!(r.path, "/music/artist/UCprAFmT0C6O4X0ToEXpeFTQ");

        let r = resolve_music_url(
            "https://music.youtube.com/playlist?list=RDCLAK5uy_llO_Q2poD5rxl31e6b5DClFPaM53sm8fI",
        )
        .unwrap();
        assert_eq!(
            r.path,
            "/music/playlist/RDCLAK5uy_llO_Q2poD5rxl31e6b5DClFPaM53sm8fI"
        );
        assert_eq!(r.kind, "playlist");

        let r = resolve_music_url(
            "https://music.youtube.com/browse/VLOLAK5uy_lONzr2WDx7bOXJWJNC1YloDy76sCBUHyw",
        )
        .unwrap();
        assert_eq!(
            r.path,
            "/music/playlist/OLAK5uy_lONzr2WDx7bOXJWJNC1YloDy76sCBUHyw"
        );

        let r = resolve_music_url("https://music.youtube.com/browse/FEmusic_charts").unwrap();
        assert_eq!(r.path, "/music/charts");

        let r = resolve_music_url("https://music.youtube.com/search?q=kendrick+lamar").unwrap();
        assert_eq!(r.path, "/music/search?q=kendrick%20lamar");
        assert_eq!(r.kind, "search");
    }

    #[test]
    fn rejects_spoofed_hosts_bad_ids_and_non_youtube_urls() {
        assert!(resolve_music_url("https://evil.example/watch?v=phLb_SoPBlA").is_none());
        assert!(
            resolve_music_url("https://music.youtube.com.evil.example/watch?v=phLb_SoPBlA")
                .is_none()
        );
        assert!(
            resolve_music_url("https://user:pass@music.youtube.com/watch?v=phLb_SoPBlA").is_none()
        );
        assert!(resolve_music_url("https://music.youtube.com:8443/watch?v=phLb_SoPBlA").is_none());
        assert!(resolve_music_url("javascript:alert(1)").is_none());
        assert!(resolve_music_url("https://music.youtube.com/watch?v=too_short").is_none());
        assert!(resolve_music_url("https://music.youtube.com/browse/../etc/passwd").is_none());
        assert!(resolve_music_url("").is_none());
    }
}
