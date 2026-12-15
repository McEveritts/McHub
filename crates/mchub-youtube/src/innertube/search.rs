//! Search and search-suggestion builders / parsers.

use super::parse::{collect_items_from, find_continuation_token};
use crate::error::YouTubeError;
use mchub_models::TubeSearchResponse;
use serde_json::{json, Value};

/// Maximum query length accepted.
pub const MAX_QUERY_CHARS: usize = 200;

/// Validate and normalise a search query.
pub fn validate_query(query: &str) -> Result<String, YouTubeError> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Err(YouTubeError::InvalidInput("search query is empty".into()));
    }
    if trimmed.chars().count() > MAX_QUERY_CHARS {
        return Err(YouTubeError::InvalidInput(format!(
            "search query longer than {MAX_QUERY_CHARS} chars"
        )));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(YouTubeError::InvalidInput(
            "search query contains control characters".into(),
        ));
    }
    Ok(trimmed.to_string())
}

/// Search filter → `params` protobuf (`None` = no filter).
pub fn search_params(filter: &str) -> Result<Option<&'static str>, YouTubeError> {
    match filter.trim().to_ascii_lowercase().as_str() {
        "" | "all" => Ok(None),
        "video" | "videos" => Ok(Some("EgIQAQ==")),
        "channel" | "channels" => Ok(Some("EgIQAg==")),
        "playlist" | "playlists" => Ok(Some("EgIQAw==")),
        "short" | "shorts" => Ok(Some("EgIQCQ==")),
        "live" => Ok(Some("EgJAAQ==")),
        other => Err(YouTubeError::InvalidInput(format!(
            "unknown search filter {other:?}"
        ))),
    }
}

/// Body for the initial search page.
pub fn build_search_body(query: &str, params: Option<&str>) -> Value {
    let mut body = json!({ "query": query });
    if let Some(p) = params {
        body["params"] = json!(p);
    }
    body
}

/// Parse a search response (initial or continuation).
///
/// Initial pages carry results under `contents` *and* an
/// `onResponseReceivedCommands` array (ad / layout commands); continuation
/// pages carry results only in the latter. Both scopes are scanned, and the
/// page chrome (`header`, `topbar`, `frameworkUpdates`) never is.
pub fn parse_search_response(json: &Value, query: &str, filter: &str) -> TubeSearchResponse {
    let primary = json
        .pointer("/contents/twoColumnSearchResultsRenderer/primaryContents")
        .or_else(|| json.get("contents"));
    let commands = json
        .get("onResponseReceivedCommands")
        .or_else(|| json.get("onResponseReceivedActions"));
    let scopes: Vec<&Value> = [primary, commands].into_iter().flatten().collect();
    TubeSearchResponse {
        query: query.to_string(),
        filter: filter.to_string(),
        items: collect_items_from(&scopes),
        next_cursor: scopes
            .iter()
            .find_map(|scope| find_continuation_token(scope)),
        filtered_out: 0,
    }
}

/// Suggestion endpoint URL.
pub fn suggestions_url(query: &str, hl: &str, gl: &str) -> String {
    format!(
        "https://suggestqueries-clients6.youtube.com/complete/search?client=youtube&ds=yt&hl={}&gl={}&q={}",
        urlencoding::encode(hl),
        urlencoding::encode(gl),
        urlencoding::encode(query)
    )
}

/// Parse suggestion responses in JSONP (`window.google.ac.h([...])`) or plain
/// JSON (`["q", ["a", "b"]]`) form.
pub fn parse_suggestions(body: &str) -> Vec<String> {
    let trimmed = body.trim();
    let json_text = match (trimmed.find('('), trimmed.rfind(')')) {
        (Some(open), Some(close)) if close > open && !trimmed.starts_with('[') => {
            &trimmed[open + 1..close]
        }
        _ => trimmed,
    };
    let Ok(value) = serde_json::from_str::<Value>(json_text) else {
        return Vec::new();
    };
    let Some(list) = value.get(1).and_then(Value::as_array) else {
        return Vec::new();
    };
    list.iter()
        .filter_map(|entry| match entry {
            Value::String(s) => Some(s.clone()),
            Value::Array(parts) => parts.first().and_then(Value::as_str).map(String::from),
            _ => None,
        })
        .filter(|s| !s.trim().is_empty() && s.chars().count() <= MAX_QUERY_CHARS)
        .take(20)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_and_filters() {
        assert_eq!(validate_query("  rust  ").unwrap(), "rust");
        assert!(validate_query("   ").is_err());
        assert!(validate_query(&"x".repeat(201)).is_err());
        assert!(validate_query("a\u{0}b").is_err());
        assert_eq!(search_params("videos").unwrap(), Some("EgIQAQ=="));
        assert_eq!(search_params("").unwrap(), None);
        assert!(search_params("movies!").is_err());
        let body = build_search_body("rust", Some("EgIQAg=="));
        assert_eq!(body["params"], "EgIQAg==");
    }

    #[test]
    fn suggestion_formats() {
        let jsonp = r#"window.google.ac.h(["rust",[["rust tutorial",0,[512]],["rust game",0,[512,433]]],{"k":1,"q":"abc"}])"#;
        assert_eq!(parse_suggestions(jsonp), vec!["rust tutorial", "rust game"]);
        let plain = r#"["rust",["rust lang","rustacean"]]"#;
        assert_eq!(parse_suggestions(plain), vec!["rust lang", "rustacean"]);
        assert!(parse_suggestions("garbage").is_empty());
        assert!(suggestions_url("a b&c", "en", "US").ends_with("q=a%20b%26c"));
    }
}
