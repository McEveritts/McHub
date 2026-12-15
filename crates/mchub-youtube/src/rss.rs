//! Channel Atom feed (`/feeds/videos.xml?channel_id=...`) parser.

use crate::egress::normalize_image_url;
use crate::error::YouTubeError;
use mchub_models::{is_valid_yt_channel_id, is_valid_yt_video_id, TubeVideoKind, TubeVideoSummary};
use quick_xml::escape::resolve_predefined_entity;
use quick_xml::events::{BytesStart, Event};
use quick_xml::{Reader, XmlVersion};
use serde::{Deserialize, Serialize};

/// Maximum feed size accepted (YouTube feeds hold 15 entries, ~40 KB).
pub const MAX_FEED_BYTES: usize = 2 * 1024 * 1024;

/// Public Atom feed URL for a channel.
pub fn channel_feed_url(channel_id: &str) -> Result<String, YouTubeError> {
    if !is_valid_yt_channel_id(channel_id) {
        return Err(YouTubeError::InvalidInput(format!(
            "invalid channel id {channel_id:?}"
        )));
    }
    Ok(format!(
        "https://www.youtube.com/feeds/videos.xml?channel_id={channel_id}"
    ))
}

/// One `<entry>` of a channel feed.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RssFeedEntry {
    pub video_id: String,
    pub channel_id: String,
    pub channel_name: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub views: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumbnail_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub kind: TubeVideoKind,
}

impl RssFeedEntry {
    /// Convert to the card DTO used across `/api/hub/tube/*`.
    pub fn to_summary(&self) -> TubeVideoSummary {
        TubeVideoSummary {
            video_id: self.video_id.clone(),
            title: self.title.clone(),
            channel_id: self.channel_id.clone(),
            channel_name: self.channel_name.clone(),
            thumbnail_url: self.thumbnail_url.clone().unwrap_or_else(|| {
                format!("https://i.ytimg.com/vi/{}/hqdefault.jpg", self.video_id)
            }),
            published_at: self.published_at.clone(),
            views: self.views,
            kind: self.kind,
            ..Default::default()
        }
    }
}

#[derive(Default)]
struct Partial {
    entry: RssFeedEntry,
    author_name: Option<String>,
    link: Option<String>,
}

fn attr(e: &BytesStart<'_>, name: &str) -> Option<String> {
    e.attributes()
        .flatten()
        .find(|a| a.key.as_ref() == name)
        .and_then(|a| {
            a.normalized_value(XmlVersion::Implicit1_0)
                .ok()
                .map(|v| v.into_owned())
        })
}

/// Parse a YouTube channel Atom feed.
pub fn parse_youtube_atom_feed(xml: &str) -> Result<Vec<RssFeedEntry>, YouTubeError> {
    if xml.len() > MAX_FEED_BYTES {
        return Err(YouTubeError::Parse("feed exceeds size limit".into()));
    }
    let mut reader = Reader::from_str(xml);
    // No per-event trimming: entity references split text into several events.
    reader.config_mut().trim_text(false);

    let mut entries = Vec::new();
    let mut feed_channel_id: Option<String> = None;
    let mut feed_author: Option<String> = None;
    let mut path: Vec<String> = Vec::new();
    let mut current: Option<Partial> = None;
    let mut text = String::new();
    let mut saw_feed = false;

    loop {
        let event = reader.read_event().map_err(|e| {
            YouTubeError::Parse(format!("feed xml at {}: {e}", reader.buffer_position()))
        })?;
        match event {
            Event::Start(e) => {
                let name = e.name().as_ref().to_string();
                if name == "feed" {
                    saw_feed = true;
                }
                if name == "entry" {
                    current = Some(Partial::default());
                }
                if let Some(cur) = current.as_mut() {
                    handle_empty_like(cur, &name, &e);
                }
                path.push(name);
                text.clear();
            }
            Event::Empty(e) => {
                let name = e.name().as_ref().to_string();
                if let Some(cur) = current.as_mut() {
                    handle_empty_like(cur, &name, &e);
                }
            }
            Event::Text(t) => text.push_str(&t.xml10_content()),
            Event::CData(t) => text.push_str(&t.xml10_content()),
            Event::GeneralRef(r) => {
                if let Ok(Some(ch)) = r.resolve_char_ref() {
                    text.push(ch);
                } else if let Some(resolved) = resolve_predefined_entity(r.as_ref()) {
                    text.push_str(resolved);
                }
            }
            Event::End(_) => {
                let Some(name) = path.pop() else { continue };
                let value = text.trim().to_string();
                let parent = path.last().map(String::as_str).unwrap_or("");
                match current.as_mut() {
                    Some(cur) => match (name.as_str(), parent) {
                        ("yt:videoId", _) => cur.entry.video_id = value,
                        ("yt:channelId", _) => cur.entry.channel_id = value,
                        ("title", "entry") => cur.entry.title = value,
                        ("name", "author") => cur.author_name = Some(value),
                        ("published", "entry") => cur.entry.published_at = Some(value),
                        ("updated", "entry") => cur.entry.updated_at = Some(value),
                        ("media:description", _) if !value.is_empty() => {
                            cur.entry.description = Some(value)
                        }
                        ("entry", _) => {
                            if let Some(done) = current.take() {
                                if let Some(entry) = finish_entry(
                                    done,
                                    feed_channel_id.as_deref(),
                                    feed_author.as_deref(),
                                ) {
                                    entries.push(entry);
                                }
                            }
                        }
                        _ => {}
                    },
                    None => match (name.as_str(), parent) {
                        ("yt:channelId", "feed") => feed_channel_id = Some(value),
                        ("name", "author") => feed_author = Some(value),
                        _ => {}
                    },
                }
                text.clear();
            }
            Event::Eof => break,
            _ => {}
        }
    }
    if !saw_feed {
        return Err(YouTubeError::Parse("document is not an Atom feed".into()));
    }
    Ok(entries)
}

fn handle_empty_like(cur: &mut Partial, name: &str, e: &BytesStart<'_>) {
    match name {
        "link" => {
            let rel = attr(e, "rel").unwrap_or_else(|| "alternate".to_string());
            if rel == "alternate" {
                cur.link = attr(e, "href");
            }
        }
        "media:thumbnail" => {
            if let Some(url) = attr(e, "url").as_deref().and_then(normalize_image_url) {
                cur.entry.thumbnail_url = Some(url);
            }
        }
        "media:statistics" => {
            cur.entry.views = attr(e, "views").and_then(|v| v.parse().ok());
        }
        _ => {}
    }
}

fn finish_entry(
    p: Partial,
    feed_channel: Option<&str>,
    feed_author: Option<&str>,
) -> Option<RssFeedEntry> {
    let mut entry = p.entry;
    if !is_valid_yt_video_id(&entry.video_id) {
        return None;
    }
    if entry.channel_id.is_empty() {
        entry.channel_id = feed_channel.unwrap_or_default().to_string();
    }
    entry.channel_name = p
        .author_name
        .or_else(|| feed_author.map(String::from))
        .unwrap_or_default();
    entry.kind = match p.link.as_deref() {
        Some(link) if link.contains("/shorts/") => TubeVideoKind::Short,
        _ => TubeVideoKind::Video,
    };
    Some(entry)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FEED: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<feed xmlns:yt="http://www.youtube.com/xml/schemas/2015" xmlns:media="http://search.yahoo.com/mrss/" xmlns="http://www.w3.org/2005/Atom">
 <link rel="self" href="http://www.youtube.com/feeds/videos.xml?channel_id=UC_x5XG1OV2P6uZZ5FSM9Ttw"/>
 <id>yt:channel:_x5XG1OV2P6uZZ5FSM9Ttw</id>
 <yt:channelId>UC_x5XG1OV2P6uZZ5FSM9Ttw</yt:channelId>
 <title>Google for Developers</title>
 <author><name>Google for Developers</name><uri>https://www.youtube.com/channel/UC_x5XG1OV2P6uZZ5FSM9Ttw</uri></author>
 <published>2007-08-23T00:34:43+00:00</published>
 <entry>
  <id>yt:video:abcdefghijk</id>
  <yt:videoId>abcdefghijk</yt:videoId>
  <yt:channelId>UC_x5XG1OV2P6uZZ5FSM9Ttw</yt:channelId>
  <title>Rust &amp; WebAssembly &#8212; deep dive</title>
  <link rel="alternate" href="https://www.youtube.com/watch?v=abcdefghijk"/>
  <author><name>Google for Developers</name><uri>https://www.youtube.com/channel/UC_x5XG1OV2P6uZZ5FSM9Ttw</uri></author>
  <published>2026-12-01T17:00:06+00:00</published>
  <updated>2026-12-02T01:02:03+00:00</updated>
  <media:group>
   <media:title>Rust &amp; WebAssembly</media:title>
   <media:content url="https://www.youtube.com/v/abcdefghijk?version=3" type="application/x-shockwave-flash" width="640" height="390"/>
   <media:thumbnail url="https://i2.ytimg.com/vi/abcdefghijk/hqdefault.jpg" width="480" height="360"/>
   <media:description>Line one
Line two</media:description>
   <media:community>
    <media:starRating count="1500" average="5.00" min="1" max="5"/>
    <media:statistics views="123456"/>
   </media:community>
  </media:group>
 </entry>
 <entry>
  <id>yt:video:SHORT123456</id>
  <yt:videoId>SHORT123456</yt:videoId>
  <yt:channelId>UC_x5XG1OV2P6uZZ5FSM9Ttw</yt:channelId>
  <title><![CDATA[A short <clip>]]></title>
  <link rel="alternate" href="https://www.youtube.com/shorts/SHORT123456"/>
  <author><name>Google for Developers</name></author>
  <published>2026-11-30T10:00:00+00:00</published>
  <media:group><media:statistics views="0"/></media:group>
 </entry>
 <entry>
  <yt:videoId>bad</yt:videoId>
  <title>Dropped</title>
 </entry>
</feed>"#;

    #[test]
    fn parses_entries_shorts_and_entities() {
        let entries = parse_youtube_atom_feed(FEED).unwrap();
        assert_eq!(entries.len(), 2);
        let first = &entries[0];
        assert_eq!(first.video_id, "abcdefghijk");
        assert_eq!(first.channel_id, "UC_x5XG1OV2P6uZZ5FSM9Ttw");
        assert_eq!(first.channel_name, "Google for Developers");
        assert_eq!(first.title, "Rust & WebAssembly \u{2014} deep dive");
        assert_eq!(
            first.published_at.as_deref(),
            Some("2026-12-01T17:00:06+00:00")
        );
        assert_eq!(first.views, Some(123_456));
        assert_eq!(first.kind, TubeVideoKind::Video);
        assert_eq!(
            first.thumbnail_url.as_deref(),
            Some("https://i.ytimg.com/vi/abcdefghijk/hqdefault.jpg")
        );
        assert!(first.description.as_deref().unwrap().contains("Line two"));

        let short = &entries[1];
        assert_eq!(short.kind, TubeVideoKind::Short);
        assert_eq!(short.title, "A short <clip>");
        assert_eq!(short.views, Some(0));
        let summary = short.to_summary();
        assert_eq!(summary.kind, TubeVideoKind::Short);
        assert!(summary.thumbnail_url.contains("SHORT123456"));
    }

    #[test]
    fn rejects_non_feeds_and_bad_ids() {
        assert!(parse_youtube_atom_feed("<html><body/></html>").is_err());
        assert!(
            parse_youtube_atom_feed("<feed><entry>").is_err()
                || parse_youtube_atom_feed("<feed><entry>").unwrap().is_empty()
        );
        assert!(channel_feed_url("UC_x5XG1OV2P6uZZ5FSM9Ttw").is_ok());
        assert!(channel_feed_url("../../etc").is_err());
    }
}
