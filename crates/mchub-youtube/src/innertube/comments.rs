//! Comments: entry-token discovery in `/next`, and thread / reply parsing for
//! both the 2024+ `commentEntityPayload` mutations and legacy `commentRenderer`.

use super::parse::{best_thumbnail, browse_id_of, find_all, find_continuation_token, text};
use crate::egress::normalize_image_url;
use mchub_models::{is_valid_yt_channel_id, TubeComment, TubeCommentsResponse};
use serde_json::Value;
use std::collections::HashMap;

/// Comments section continuation token from a `/next` response.
pub fn extract_comments_token_from_next(json: &Value) -> Option<String> {
    // Engagement panel (current layout).
    if let Some(panels) = json.get("engagementPanels").and_then(Value::as_array) {
        for panel in panels {
            let Some(section) = panel.get("engagementPanelSectionListRenderer") else {
                continue;
            };
            let id = section
                .get("panelIdentifier")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if id == "engagement-panel-comments-section" || id.contains("comment") {
                if let Some(token) = section.get("content").and_then(find_continuation_token) {
                    return Some(token);
                }
            }
        }
    }
    // Inline item section.
    for section in find_all(json, "itemSectionRenderer") {
        let id = section
            .get("sectionIdentifier")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if id.contains("comment") {
            if let Some(token) = find_continuation_token(section) {
                return Some(token);
            }
        }
    }
    None
}

/// Display count of comments (e.g. `"1.2K"`) from a `/next` response: the
/// comments engagement panel header (current layout) or the legacy
/// entry-point header. Continuation responses no longer carry it.
pub fn extract_comments_count_from_next(json: &Value) -> Option<String> {
    let clean = |t: String| {
        let t = t.trim().to_string();
        (!t.is_empty()).then_some(t)
    };
    if let Some(panels) = json.get("engagementPanels").and_then(Value::as_array) {
        for panel in panels {
            let Some(section) = panel.get("engagementPanelSectionListRenderer") else {
                continue;
            };
            let id = section
                .get("panelIdentifier")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if id != "engagement-panel-comments-section" {
                continue;
            }
            if let Some(count) = section
                .pointer("/header/engagementPanelTitleHeaderRenderer/contextualInfo")
                .and_then(text)
                .and_then(clean)
            {
                return Some(count);
            }
        }
    }
    find_all(json, "commentsEntryPointHeaderRenderer")
        .into_iter()
        .find_map(|h| h.get("commentCount").and_then(text).and_then(clean))
}

fn mutations_by_key(json: &Value) -> HashMap<String, &Value> {
    let mut map = HashMap::new();
    if let Some(mutations) = json
        .pointer("/frameworkUpdates/entityBatchUpdate/mutations")
        .and_then(Value::as_array)
    {
        for m in mutations {
            if let (Some(key), Some(payload)) =
                (m.get("entityKey").and_then(Value::as_str), m.get("payload"))
            {
                map.insert(key.to_string(), payload);
            }
        }
    }
    map
}

fn count_text(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty() && *s != "0")
        .map(String::from)
}

fn parse_entity_comment(
    view: &Value,
    mutations: &HashMap<String, &Value>,
    replies_cursor: Option<String>,
) -> Option<TubeComment> {
    let comment_key = view.get("commentKey").and_then(Value::as_str)?;
    let entity = mutations.get(comment_key)?.get("commentEntityPayload")?;
    let props = entity.get("properties")?;
    let author = entity.get("author");
    let toolbar = entity.get("toolbar");
    let toolbar_state = view
        .get("toolbarStateKey")
        .and_then(Value::as_str)
        .and_then(|k| mutations.get(k))
        .and_then(|p| p.get("engagementToolbarStateEntityPayload"));
    let reply_count = toolbar
        .and_then(|t| t.get("replyCount"))
        .and_then(|r| {
            r.as_u64()
                .or_else(|| r.as_str().and_then(super::parse::parse_count))
        })
        .unwrap_or(0);
    Some(TubeComment {
        id: props.get("commentId").and_then(Value::as_str)?.to_string(),
        author: author
            .and_then(|a| a.get("displayName"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        author_channel_id: author
            .and_then(|a| a.get("channelId"))
            .and_then(Value::as_str)
            .filter(|c| is_valid_yt_channel_id(c))
            .map(String::from),
        author_avatar_url: author
            .and_then(|a| a.get("avatarThumbnailUrl"))
            .and_then(Value::as_str)
            .and_then(normalize_image_url),
        is_channel_owner: author
            .and_then(|a| a.get("isCreator"))
            .and_then(Value::as_bool)
            .unwrap_or(false),
        is_pinned: view.get("pinnedText").is_some(),
        is_hearted: toolbar_state
            .and_then(|s| s.get("heartState"))
            .and_then(Value::as_str)
            .is_some_and(|s| s == "TOOLBAR_HEART_STATE_HEARTED"),
        text: props
            .pointer("/content/content")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        published_text: props
            .get("publishedTime")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        like_count_text: count_text(
            toolbar
                .and_then(|t| {
                    t.get("likeCountNotliked")
                        .or_else(|| t.get("likeCountA11y"))
                })
                .and_then(Value::as_str),
        ),
        reply_count: if reply_count == 0 && replies_cursor.is_some() {
            1
        } else {
            reply_count
        },
        replies_cursor,
    })
}

fn parse_legacy_comment(c: &Value, replies_cursor: Option<String>) -> Option<TubeComment> {
    let author_endpoint = c.get("authorEndpoint");
    Some(TubeComment {
        id: c.get("commentId").and_then(Value::as_str)?.to_string(),
        author: c.get("authorText").and_then(text).unwrap_or_default(),
        author_channel_id: author_endpoint
            .and_then(browse_id_of)
            .filter(|id| is_valid_yt_channel_id(id)),
        author_avatar_url: c.get("authorThumbnail").and_then(best_thumbnail),
        is_channel_owner: c.get("authorIsChannelOwner").and_then(Value::as_bool).unwrap_or(false),
        is_pinned: c.get("pinnedCommentBadge").is_some(),
        is_hearted: c
            .pointer("/actionButtons/commentActionButtonsRenderer/creatorHeart/creatorHeartRenderer/isHearted")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        text: c.get("contentText").and_then(text).unwrap_or_default(),
        published_text: c.get("publishedTimeText").and_then(text).unwrap_or_default(),
        like_count_text: count_text(c.get("voteCount").and_then(text).as_deref()),
        reply_count: c.get("replyCount").and_then(Value::as_u64).unwrap_or(0),
        replies_cursor,
    })
}

fn items_scope(json: &Value) -> Vec<&Value> {
    let mut items = Vec::new();
    for key in ["onResponseReceivedEndpoints", "onResponseReceivedActions"] {
        if let Some(actions) = json.get(key).and_then(Value::as_array) {
            for action in actions {
                let list = action
                    .pointer("/reloadContinuationItemsCommand/continuationItems")
                    .or_else(|| action.pointer("/appendContinuationItemsAction/continuationItems"));
                if let Some(list) = list.and_then(Value::as_array) {
                    items.extend(list.iter());
                }
            }
        }
    }
    items
}

/// Parse a comments page (top-level threads or a replies page).
pub fn parse_comments_response(json: &Value, video_id: &str) -> TubeCommentsResponse {
    let mutations = mutations_by_key(json);
    let items = items_scope(json);
    let mut comments = Vec::new();
    let mut total_count_text = None;
    let mut next_cursor = None;
    for item in &items {
        if let Some(header) = item.get("commentsHeaderRenderer") {
            total_count_text = header
                .get("countText")
                .and_then(text)
                .or_else(|| header.get("commentsCount").and_then(text));
            continue;
        }
        if let Some(cont) = item.get("continuationItemRenderer") {
            next_cursor =
                find_continuation_token(&serde_json::json!({ "continuationItemRenderer": cont }));
            continue;
        }
        if let Some(thread) = item.get("commentThreadRenderer") {
            let replies_cursor = thread
                .pointer("/replies/commentRepliesRenderer")
                .and_then(find_continuation_token);
            let parsed = thread
                .pointer("/commentViewModel/commentViewModel")
                .and_then(|vm| parse_entity_comment(vm, &mutations, replies_cursor.clone()))
                .or_else(|| {
                    thread
                        .pointer("/comment/commentRenderer")
                        .and_then(|c| parse_legacy_comment(c, replies_cursor.clone()))
                });
            if let Some(c) = parsed {
                comments.push(c);
            }
            continue;
        }
        // Replies pages list view models / renderers directly.
        if let Some(vm) = item.get("commentViewModel") {
            if let Some(c) = parse_entity_comment(vm, &mutations, None) {
                comments.push(c);
            }
        } else if let Some(c) = item
            .get("commentRenderer")
            .and_then(|c| parse_legacy_comment(c, None))
        {
            comments.push(c);
        }
    }
    TubeCommentsResponse {
        video_id: video_id.to_string(),
        total_count_text,
        comments,
        next_cursor,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn next_token_discovery() {
        let next = json!({"engagementPanels": [{"engagementPanelSectionListRenderer": {
            "panelIdentifier": "engagement-panel-comments-section",
            "content": {"sectionListRenderer": {"contents": [{"itemSectionRenderer": {"contents": [
                {"continuationItemRenderer": {"continuationEndpoint": {"continuationCommand": {"token": "COMMENTS_TOKEN"}}}}
            ]}}]}}
        }}]});
        assert_eq!(
            extract_comments_token_from_next(&next).as_deref(),
            Some("COMMENTS_TOKEN")
        );
        let inline = json!({"contents": {"itemSectionRenderer": {"sectionIdentifier": "comment-item-section", "contents": [
            {"continuationItemRenderer": {"continuationEndpoint": {"continuationCommand": {"token": "INLINE"}}}}
        ]}}});
        assert_eq!(
            extract_comments_token_from_next(&inline).as_deref(),
            Some("INLINE")
        );
        assert_eq!(extract_comments_token_from_next(&json!({})), None);
    }
}
