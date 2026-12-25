//! Parsers for YouTube Music plain lyrics (`WEB_REMIX`) and line-synced timed lyrics
//! (`ANDROID_MUSIC`, `timedLyricsModel.lyricsData.timedLyricsData`).

use super::common::{runs_text, runs_text_preserve_lines};
use super::{RawLyricLine, RawLyricsPage};
use serde_json::Value;

/// Parses a `WEB_REMIX` plain-lyrics browse response (`MPLYt_*`).
pub fn parse_lyrics_web(json: &Value) -> RawLyricsPage {
    let mut page = RawLyricsPage::default();
    let sections = json
        .pointer("/contents/sectionListRenderer/contents")
        .or_else(|| {
            json.pointer("/contents/singleColumnBrowseResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/contents")
        })
        .and_then(Value::as_array);

    let Some(sections) = sections else {
        return page;
    };

    for sec in sections {
        if let Some(desc) = sec.get("musicDescriptionShelfRenderer") {
            if let Some(raw_text) = runs_text_preserve_lines(desc.get("description")) {
                page.lines = raw_text
                    .replace("\r\n", "\n")
                    .split('\n')
                    .map(|line| RawLyricLine {
                        start_ms: None,
                        end_ms: None,
                        text: line.trim_end().to_string(),
                    })
                    .collect();
                page.source = runs_text(desc.get("footer"));
                page.synced = false;
                return page;
            }
        } else if sec.get("messageRenderer").is_some() {
            // "Lyrics not available" message — cleanly returns empty lines.
            return page;
        } else {
            page.stats.skipped_renderers += 1;
        }
    }

    page
}

/// Parses an `ANDROID_MUSIC` line-synced timed-lyrics browse response (`MPLYt_*`).
pub fn parse_lyrics_timed(json: &Value) -> RawLyricsPage {
    let mut page = RawLyricsPage::default();

    // Primary path observed in `probe/lyrics_timed.json`:
    // contents.elementRenderer.newElement.type.componentType.model.timedLyricsModel.lyricsData
    let lyrics_data = json
        .pointer("/contents/elementRenderer/newElement/type/componentType/model/timedLyricsModel/lyricsData")
        .or_else(|| {
            json.pointer("/contents/sectionListRenderer/contents/0/timedLyricsRenderer")
        })
        .or_else(|| find_key_recursive(json, "timedLyricsModel").and_then(|m| m.get("lyricsData")))
        .or_else(|| find_key_recursive(json, "timedLyricsRenderer"));

    let Some(data) = lyrics_data else {
        return page;
    };

    page.source = data
        .get("sourceMessage")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| runs_text(data.get("sourceMessage")));

    let Some(entries) = data.get("timedLyricsData").and_then(Value::as_array) else {
        return page;
    };

    let mut has_any_timing = false;
    for entry in entries {
        let Some(text) = entry
            .get("lyricLine")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_string())
        else {
            page.stats.degraded_rows += 1;
            continue;
        };
        let cue = entry.get("cueRange");
        let start_ms = cue.and_then(|c| parse_u64_field(c.get("startTimeMilliseconds")));
        let end_ms = cue.and_then(|c| parse_u64_field(c.get("endTimeMilliseconds")));
        if start_ms.is_some() {
            has_any_timing = true;
        }
        page.lines.push(RawLyricLine {
            start_ms,
            end_ms,
            text,
        });
    }

    page.synced = has_any_timing && !page.lines.is_empty();
    page
}

/// Auto-dispatches timed (`ANDROID_MUSIC`) vs plain (`WEB_REMIX`) lyrics responses.
pub fn parse_lyrics(json: &Value) -> RawLyricsPage {
    let timed = parse_lyrics_timed(json);
    if !timed.lines.is_empty() {
        return timed;
    }
    parse_lyrics_web(json)
}

fn parse_u64_field(val: Option<&Value>) -> Option<u64> {
    let v = val?;
    v.as_u64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
}

fn find_key_recursive<'a>(val: &'a Value, target: &str) -> Option<&'a Value> {
    match val {
        Value::Object(map) => {
            if let Some(found) = map.get(target) {
                return Some(found);
            }
            for v in map.values() {
                if let Some(found) = find_key_recursive(v, target) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(arr) => {
            for v in arr {
                if let Some(found) = find_key_recursive(v, target) {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
    }
}
