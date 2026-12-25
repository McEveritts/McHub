//! Parser for YouTube Music song credits (`MPTC<videoId>`).
//!
//! Credits arrive inside `onResponseReceivedActions[*].openPopupAction.popup.dismissableDialogRenderer`,
//! NOT in `contents`.

use super::common::{
    endpoint_video_type, endpoint_watch_video_id, extract_thumbnails, parse_runs_meta,
    parse_video_type_str, parse_year, runs_text, runs_text_preserve_lines, split_plain_artists,
};
use super::{RawCreditSection, RawCreditsPage, RawTrack};
use serde_json::Value;

/// Parses a YouTube Music track credits browse response (`MPTC<videoId>`).
pub fn parse_credits(json: &Value) -> RawCreditsPage {
    let mut page = RawCreditsPage::default();

    let actions = json
        .get("onResponseReceivedActions")
        .or_else(|| json.get("actions"))
        .and_then(Value::as_array);
    let Some(actions) = actions else {
        return page;
    };

    let dialog = actions
        .iter()
        .find_map(|action| action.pointer("/openPopupAction/popup/dismissableDialogRenderer"));
    let Some(dialog) = dialog else {
        page.stats.skipped_renderers += actions.len();
        return page;
    };

    if let Some(sections) = dialog.get("sections").and_then(Value::as_array) {
        for sec in sections {
            let Some(dd) = sec.get("dismissableDialogContentSectionRenderer") else {
                page.stats.skipped_renderers += 1;
                continue;
            };
            let Some(role) = runs_text(dd.get("title")) else {
                page.stats.degraded_rows += 1;
                continue;
            };
            let Some(raw_sub) = runs_text_preserve_lines(dd.get("subtitle")) else {
                page.stats.degraded_rows += 1;
                continue;
            };
            let lower_role = role.to_ascii_lowercase();
            if lower_role.contains("provided by")
                || lower_role.contains("record label")
                || lower_role == "label"
            {
                let label_text = raw_sub
                    .lines()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(" · ");
                if !label_text.is_empty() {
                    page.label = Some(label_text);
                }
                continue;
            }
            let names: Vec<String> = raw_sub
                .replace("\r\n", "\n")
                .split('\n')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect();
            if names.is_empty() {
                page.stats.degraded_rows += 1;
                continue;
            }
            page.sections.push(RawCreditSection { role, names });
        }
    }

    // Parse optional track metadata header inside `dismissableDialogRenderer.metadata`.
    if let Some(meta) = dialog.pointer("/metadata/musicMultiRowListItemRenderer") {
        page.track_meta = parse_credits_track_meta(meta);
    }

    page
}

fn parse_credits_track_meta(meta: &Value) -> Option<RawTrack> {
    let title = runs_text(meta.get("title"))?;
    let title_ep = meta.pointer("/title/runs/0/navigationEndpoint");
    let video_id = endpoint_watch_video_id(title_ep)?.to_string();
    let video_type = endpoint_video_type(title_ep)
        .map(parse_video_type_str)
        .unwrap_or_default();

    let sub_meta = parse_runs_meta(meta.get("subtitle"));
    let mut artists = sub_meta.artists;
    if artists.is_empty() {
        if let Some(p) = sub_meta.plain_segments.first() {
            artists = split_plain_artists(p);
        }
    }
    let year = runs_text(meta.get("secondTitle")).and_then(|s| parse_year(&s));
    let thumbnails = extract_thumbnails(meta.get("thumbnail"));

    Some(RawTrack {
        video_id,
        video_type,
        title,
        artists,
        album: None,
        duration_ms: None,
        explicit: false,
        track_no: None,
        year,
        plays_text: None,
        thumbnails,
        credits_browse_id: None,
        radio_playlist_id: None,
        unavailable: false,
    })
}
