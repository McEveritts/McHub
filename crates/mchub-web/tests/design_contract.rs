use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

// QuickJS is a native-only dev dependency.
#[cfg(not(target_arch = "wasm32"))]
mod music_bridge;
#[cfg(not(target_arch = "wasm32"))]
mod startup_scripts;

fn web_manifest_dir() -> PathBuf {
    // The mchub-design crate runs this file too.
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../mchub-web")
}

fn repo_root() -> PathBuf {
    web_manifest_dir()
        .join("../..")
        .canonicalize()
        .expect("resolve repository root")
}

fn read_mchub_css() -> String {
    let path = repo_root().join("styles/mchub.css");
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()))
}

fn read_repo_file(rel: &str) -> String {
    let path = repo_root().join(rel);
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()))
}

/// The text between the first `start` in `source` and the `end` that follows it.
fn between<'a>(source: &'a str, start: &str, end: &str) -> &'a str {
    source
        .split_once(start)
        .and_then(|(_, rest)| rest.split_once(end))
        .unwrap_or_else(|| panic!("expected text between `{start}` and `{end}`"))
        .0
}

fn strip_css_comments(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                if bytes[i] == b'\n' {
                    out.push('\n');
                }
                i += 1;
            }
            if i + 1 < bytes.len() {
                i += 2;
            } else {
                i = bytes.len();
            }
        } else {
            let ch = input[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

#[derive(Debug)]
struct CssRule {
    selector: String,
    declarations: Vec<(String, String)>,
}

fn parse_declarations(body: &str) -> Vec<(String, String)> {
    let mut decls = Vec::new();
    let mut cur = String::new();
    let mut in_sq = false;
    let mut in_dq = false;
    let mut paren_depth = 0usize;

    for ch in body.chars() {
        match ch {
            '\'' if !in_dq => {
                in_sq = !in_sq;
                cur.push(ch);
            }
            '"' if !in_sq => {
                in_dq = !in_dq;
                cur.push(ch);
            }
            '(' if !in_sq && !in_dq => {
                paren_depth += 1;
                cur.push(ch);
            }
            ')' if !in_sq && !in_dq => {
                paren_depth = paren_depth.saturating_sub(1);
                cur.push(ch);
            }
            ';' if !in_sq && !in_dq && paren_depth == 0 => {
                if let Some((prop, val)) = cur.split_once(':') {
                    let p = prop.trim().to_string();
                    let v = val.trim().to_string();
                    if !p.is_empty() {
                        decls.push((p, v));
                    }
                }
                cur.clear();
            }
            _ => cur.push(ch),
        }
    }
    if let Some((prop, val)) = cur.split_once(':') {
        let p = prop.trim().to_string();
        let v = val.trim().to_string();
        if !p.is_empty() {
            decls.push((p, v));
        }
    }
    decls
}

fn parse_css_rules(css_no_comments: &str, out: &mut Vec<CssRule>) {
    let chars: Vec<char> = css_no_comments.chars().collect();
    let mut i = 0usize;
    let mut sel_start = 0usize;
    let mut in_sq = false;
    let mut in_dq = false;

    while i < chars.len() {
        let ch = chars[i];
        match ch {
            '\'' if !in_dq => in_sq = !in_sq,
            '"' if !in_sq => in_dq = !in_dq,
            '{' if !in_sq && !in_dq => {
                let selector: String = chars[sel_start..i].iter().collect();
                let selector = selector.trim().to_string();
                let body_start = i + 1;
                let mut depth = 1usize;
                i += 1;
                let mut b_sq = false;
                let mut b_dq = false;
                while i < chars.len() && depth > 0 {
                    match chars[i] {
                        '\'' if !b_dq => b_sq = !b_sq,
                        '"' if !b_sq => b_dq = !b_dq,
                        '{' if !b_sq && !b_dq => depth += 1,
                        '}' if !b_sq && !b_dq => depth -= 1,
                        _ => {}
                    }
                    i += 1;
                }
                let body_end = if depth == 0 { i - 1 } else { i };
                let body: String = chars[body_start..body_end].iter().collect();

                if selector.starts_with('@') {
                    // Recurse into @media / @supports / @layer / @container blocks, skip @keyframes / @font-face declarations
                    let lower_sel = selector.to_ascii_lowercase();
                    if lower_sel.starts_with("@media")
                        || lower_sel.starts_with("@supports")
                        || lower_sel.starts_with("@layer")
                        || lower_sel.starts_with("@container")
                    {
                        parse_css_rules(&body, out);
                    }
                } else if !selector.is_empty() {
                    out.push(CssRule {
                        selector,
                        declarations: parse_declarations(&body),
                    });
                }
                sel_start = i;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
}

fn selector_has_token(selector_list: &str, target: &str) -> bool {
    selector_list.split(',').map(str::trim).any(|s| s == target)
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries = fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("failed to read directory {}: {e}", dir.display()));
    for entry in entries {
        let entry = entry.expect("read_dir entry");
        let path = entry.path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

#[test]
fn dark_and_light_tokens_have_exact_parity() {
    let css = strip_css_comments(&read_mchub_css());
    let mut rules = Vec::new();
    parse_css_rules(&css, &mut rules);

    let mut dark_tokens = BTreeSet::new();
    let mut light_tokens = BTreeSet::new();

    for rule in &rules {
        if selector_has_token(&rule.selector, ":root") {
            for (prop, _) in &rule.declarations {
                if prop.starts_with("--af-") {
                    dark_tokens.insert(prop.clone());
                }
            }
        }
        let normalized_sel = rule.selector.replace(' ', "");
        if selector_has_token(&normalized_sel, "html[data-theme=\"light\"]")
            || selector_has_token(&normalized_sel, "html[data-theme='light']")
        {
            for (prop, _) in &rule.declarations {
                if prop.starts_with("--af-") {
                    light_tokens.insert(prop.clone());
                }
            }
        }
    }

    assert!(
        !dark_tokens.is_empty(),
        "expected :root to declare --af-* CSS custom properties"
    );
    assert!(
        !light_tokens.is_empty(),
        "expected html[data-theme=\"light\"] to declare --af-* CSS custom properties"
    );

    let missing_in_light: Vec<&String> = dark_tokens.difference(&light_tokens).collect();
    let missing_in_dark: Vec<&String> = light_tokens.difference(&dark_tokens).collect();
    assert!(
        missing_in_light.is_empty() && missing_in_dark.is_empty(),
        "dark/light --af-* token parity mismatch:\n  missing in light: {missing_in_light:?}\n  missing in dark: {missing_in_dark:?}"
    );
}

#[test]
fn css_forbids_gradients_glass_and_text_shadows() {
    let css = strip_css_comments(&read_mchub_css()).to_ascii_lowercase();
    let forbidden = [
        "linear-gradient(",
        "radial-gradient(",
        "conic-gradient(",
        "backdrop-filter",
        "text-shadow",
        "drop-shadow(",
    ];
    for needle in forbidden {
        assert!(
            !css.contains(needle),
            "styles/mchub.css must not contain `{needle}` (AetherFlow UI v2 flat surface contract)"
        );
    }
}

#[test]
fn css_allows_box_shadow_only_on_overlays() {
    let css = strip_css_comments(&read_mchub_css());
    let mut rules = Vec::new();
    parse_css_rules(&css, &mut rules);

    for rule in &rules {
        for (prop, val) in &rule.declarations {
            if prop.eq_ignore_ascii_case("box-shadow") {
                let normalized = val.trim();
                assert!(
                    normalized == "none" || normalized == "var(--af-v2-shadow-popover)",
                    "forbidden `box-shadow: {normalized}` in `{}` (only `none` or `var(--af-v2-shadow-popover)` allowed)",
                    rule.selector
                );
            }
        }
    }
}

#[test]
fn css_enforces_v2_radius_scale() {
    let css = strip_css_comments(&read_mchub_css());
    let mut rules = Vec::new();
    parse_css_rules(&css, &mut rules);

    let allowed = [
        "0",
        "0px",
        "4px",
        "6px",
        "8px",
        "12px",
        "50%",
        "var(--af-radius-sm)",
        "var(--af-radius-md)",
        "var(--af-radius-lg)",
        "var(--af-radius-control)",
    ];

    for rule in &rules {
        for (prop, val) in &rule.declarations {
            let p = prop.to_ascii_lowercase();
            if p == "border-radius"
                || p == "border-top-left-radius"
                || p == "border-top-right-radius"
                || p == "border-bottom-left-radius"
                || p == "border-bottom-right-radius"
            {
                for token in val.split_whitespace() {
                    if token == "/" {
                        continue;
                    }
                    assert!(
                        allowed.contains(&token),
                        "forbidden `{p}` token `{token}` in `{}` (allowed: {allowed:?})",
                        rule.selector
                    );
                }
            }
        }
    }
}

#[test]
fn css_forbids_layout_antipatterns() {
    let css = strip_css_comments(&read_mchub_css());
    let mut rules = Vec::new();
    parse_css_rules(&css, &mut rules);

    for rule in &rules {
        // 1. Forbid `.light` selector anywhere
        for part in rule.selector.split(',') {
            let bytes = part.as_bytes();
            let mut idx = 0usize;
            while let Some(pos) = part[idx..].find(".light") {
                let abs = idx + pos + ".light".len();
                let next = bytes.get(abs).copied();
                let is_boundary = next.is_none_or(|b| {
                    matches!(
                        b,
                        b' ' | b'\t'
                            | b'\n'
                            | b','
                            | b':'
                            | b'{'
                            | b'['
                            | b'.'
                            | b'+'
                            | b'>'
                            | b'~'
                    )
                });
                assert!(
                    !is_boundary,
                    "forbidden `.light` selector in `{}`; use `html[data-theme=\"light\"]`",
                    rule.selector
                );
                idx = abs;
            }
        }

        // 2. Forbid `overflow-x: hidden` on `html` or `body`
        let targets_root_scroll = selector_has_token(&rule.selector, "html")
            || selector_has_token(&rule.selector, "body");
        if targets_root_scroll {
            for (prop, val) in &rule.declarations {
                if prop.eq_ignore_ascii_case("overflow-x")
                    && val.trim().eq_ignore_ascii_case("hidden")
                {
                    panic!(
                        "forbidden `overflow-x: hidden` on `{}` (breaks sticky headers)",
                        rule.selector
                    );
                }
            }
        }

        // 3. Forbid font-weight 700/bold, display !important, and sub-12px font-size
        for (prop, val) in &rule.declarations {
            let p = prop.to_ascii_lowercase();
            let v = val.trim().to_ascii_lowercase();

            if p == "font-weight" {
                let clean = v.trim_end_matches("!important").trim();
                assert!(
                    clean != "700" && clean != "bold",
                    "forbidden `font-weight: {val}` in `{}` (max UI v2 weight is 600)",
                    rule.selector
                );
            }

            if p == "display" {
                assert!(
                    !v.contains("!important"),
                    "forbidden `!important` on `display` in `{}`",
                    rule.selector
                );
            }

            if p == "font-size" {
                // Root font size is 15px (`html { font-size: var(--af-ts-base); }`),
                // so any `rem`/`em` value below 0.8 computes below the 12px floor.
                const ROOT_FONT_PX: f32 = 15.0;
                let clean = v.trim_end_matches("!important").trim();
                if let Some(num_str) = clean.strip_suffix("px") {
                    if let Ok(px) = num_str.trim().parse::<f32>() {
                        assert!(
                            px >= 12.0,
                            "forbidden sub-12px `font-size: {val}` in `{}`",
                            rule.selector
                        );
                    }
                } else if let Some(num_str) = clean.strip_suffix("rem") {
                    if let Ok(rem) = num_str.trim().parse::<f32>() {
                        let px = rem * ROOT_FONT_PX;
                        assert!(
                            px >= 12.0,
                            "forbidden sub-12px `font-size: {val}` ({px:.2}px at {ROOT_FONT_PX}px root) in `{}`",
                            rule.selector
                        );
                    }
                } else if let Some(num_str) = clean.strip_suffix("em") {
                    if let Ok(em) = num_str.trim().parse::<f32>() {
                        let px = em * ROOT_FONT_PX;
                        assert!(
                            px >= 12.0,
                            "forbidden sub-12px `font-size: {val}` ({px:.2}px at {ROOT_FONT_PX}px root) in `{}`",
                            rule.selector
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn rust_templates_forbid_inline_style_attributes() {
    let src_dir = web_manifest_dir().join("src");
    let mut files = Vec::new();
    collect_rs_files(&src_dir, &mut files);
    assert!(
        !files.is_empty(),
        "expected Rust files under {}",
        src_dir.display()
    );

    for file in files {
        let content = fs::read_to_string(&file)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", file.display()));
        for (idx, line) in content.lines().enumerate() {
            let code_part = line.split("//").next().unwrap_or("");
            assert!(
                !code_part.contains("style=\""),
                "forbidden inline `style=\"...\"` attribute in {}:{} (strict CSP forbids inline style attributes; use CSS classes or single-property `style:...=`)",
                file.display(),
                idx + 1
            );
        }
    }
}

#[test]
fn rust_templates_forbid_iframes() {
    let src_dir = web_manifest_dir().join("src");
    let mut files = Vec::new();
    collect_rs_files(&src_dir, &mut files);
    assert!(
        !files.is_empty(),
        "expected Rust files under {}",
        src_dir.display()
    );

    for file in files {
        let content = fs::read_to_string(&file)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", file.display()));
        for (idx, line) in content.lines().enumerate() {
            let code_part = line.split("//").next().unwrap_or("");
            assert!(
                !code_part.to_ascii_lowercase().contains("<iframe"),
                "forbidden `<iframe>` element in {}:{} (strict CSP enforces `frame-src 'none'`; render native Leptos UI or external links instead)",
                file.display(),
                idx + 1
            );
        }
    }
}

#[test]
fn rust_templates_forbid_inner_html() {
    let src_dir = web_manifest_dir().join("src");
    let mut files = Vec::new();
    collect_rs_files(&src_dir, &mut files);
    assert!(
        !files.is_empty(),
        "expected Rust files under {}",
        src_dir.display()
    );

    for file in files {
        let content = fs::read_to_string(&file)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", file.display()));
        for (idx, line) in content.lines().enumerate() {
            let code_part = line.split("//").next().unwrap_or("");
            assert!(
                !code_part.contains("inner_html"),
                "forbidden `inner_html` in {}:{} (render untrusted text exclusively via Leptos text nodes)",
                file.display(),
                idx + 1
            );
        }
    }
}

#[test]
fn self_hosted_fonts_and_licenses_exist() {
    let root = repo_root();
    let required = [
        "public/fonts/Inter-latin.woff2",
        "public/fonts/Inter-latin-ext.woff2",
        "public/fonts/LICENSE-Inter.txt",
        "public/LICENSE-Lucide.txt",
    ];
    for rel in required {
        let path = root.join(rel);
        let meta = fs::metadata(&path).unwrap_or_else(|e| {
            panic!("required asset `{rel}` missing at {}: {e}", path.display())
        });
        assert!(meta.is_file(), "`{rel}` must be a file");
        assert!(meta.len() > 0, "`{rel}` must not be empty");
    }
}

#[test]
fn pwa_manifest_icons_and_sw_exist() {
    let root = repo_root();

    let manifest_raw = fs::read_to_string(root.join("public/manifest.webmanifest"))
        .expect("read public/manifest.webmanifest");
    let manifest: serde_json::Value = serde_json::from_str(&manifest_raw)
        .expect("public/manifest.webmanifest must be valid JSON");
    assert_eq!(manifest["display"], "standalone");
    assert!(
        manifest["name"].as_str().is_some_and(|s| !s.is_empty()),
        "manifest name must be non-empty"
    );
    assert!(
        manifest["short_name"]
            .as_str()
            .is_some_and(|s| !s.is_empty()),
        "manifest short_name must be non-empty"
    );
    let icon_srcs: Vec<&str> = manifest["icons"]
        .as_array()
        .expect("manifest icons must be array")
        .iter()
        .filter_map(|i| i["src"].as_str())
        .collect();
    for expected in [
        "/icons/icon-192.png",
        "/icons/icon-512.png",
        "/icons/icon-maskable-512.png",
    ] {
        assert!(
            icon_srcs.contains(&expected),
            "manifest missing icon `{expected}`"
        );
    }

    const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
    for png in [
        "public/apple-touch-icon.png",
        "public/icons/icon-192.png",
        "public/icons/icon-512.png",
        "public/icons/icon-maskable-512.png",
    ] {
        let bytes =
            fs::read(root.join(png)).unwrap_or_else(|e| panic!("failed to read `{png}`: {e}"));
        assert!(bytes.len() > 8, "`{png}` must not be empty");
        assert_eq!(
            &bytes[..8],
            PNG_MAGIC,
            "`{png}` must start with PNG magic bytes"
        );
    }

    for script in ["public/sw.js", "public/pwa-register.js"] {
        let meta =
            fs::metadata(root.join(script)).unwrap_or_else(|e| panic!("missing `{script}`: {e}"));
        assert!(
            meta.is_file() && meta.len() > 0,
            "`{script}` must be non-empty"
        );
    }

    let html = fs::read_to_string(root.join("index.html")).expect("read index.html");
    for needle in [
        "/manifest.webmanifest",
        "/apple-touch-icon.png",
        "/pwa-register.js",
    ] {
        assert!(
            html.contains(needle),
            "index.html missing PWA reference `{needle}`"
        );
    }
}

#[test]
fn css_supports_foldables_comfort_text_and_dl_reset() {
    let raw_css = read_mchub_css();
    let css = strip_css_comments(&raw_css);

    for needle in [
        "horizontal-viewport-segments: 2",
        "vertical-viewport-segments: 2",
        "data-text-size=\"large\"",
        "--af-ts-base",
        "100dvh",
    ] {
        assert!(
            css.contains(needle),
            "styles/mchub.css missing required foldable/comfort rule `{needle}`"
        );
    }

    let mut rules = Vec::new();
    parse_css_rules(&css, &mut rules);
    let has_dl_dd_reset = rules.iter().any(|rule| {
        let targets_dl = selector_has_token(&rule.selector, "dl");
        let targets_dd = selector_has_token(&rule.selector, "dd");
        let resets_margin = rule
            .declarations
            .iter()
            .any(|(p, v)| p.eq_ignore_ascii_case("margin") && v.trim() == "0");
        targets_dl && targets_dd && resets_margin
    });
    assert!(
        has_dl_dd_reset,
        "styles/mchub.css must include a `dl, dd {{ margin: 0; }}` reset"
    );

    let html = fs::read_to_string(repo_root().join("index.html")).expect("read index.html");
    assert!(
        html.contains("interactive-widget=resizes-content"),
        "index.html viewport meta must include `interactive-widget=resizes-content`"
    );
}

/// Every distinct `prefix*` class token in `source`, matched on CSS identifier boundaries.
fn class_tokens_with_prefix(source: &str, prefix: &str) -> BTreeSet<String> {
    let is_ident_byte = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'_';
    let bytes = source.as_bytes();
    let mut tokens = BTreeSet::new();
    let mut from = 0usize;
    while let Some(pos) = source[from..].find(prefix) {
        let start = from + pos;
        let mut end = start + prefix.len();
        while end < bytes.len() && is_ident_byte(bytes[end]) {
            end += 1;
        }
        if start == 0 || !is_ident_byte(bytes[start - 1]) {
            tokens.insert(source[start..end].to_string());
        }
        from = end;
    }
    tokens
}

#[test]
fn home_and_discuss_search_classes_stay_disjoint() {
    // Home's library search (`pages/home.rs`) and the Discuss chat-search panel
    // (`pages/discuss.rs`) share the `mh-search-*` namespace. When the panel reused
    // `.mh-search-bar` and `.mh-search-results`, its later flex-toolbar rules won the cascade
    // on Home: results collapsed into one narrow column at the far edge and the search field
    // was centred against that column.
    let pages = web_manifest_dir().join("src/pages");
    let read = |name: &str| {
        let path = pages.join(name);
        fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()))
    };
    let home = class_tokens_with_prefix(&read("home.rs"), "mh-search");
    let discuss = class_tokens_with_prefix(&read("discuss.rs"), "mh-search");
    for (page, tokens) in [("home.rs", &home), ("discuss.rs", &discuss)] {
        assert!(
            !tokens.is_empty(),
            "expected `mh-search-*` classes in pages/{page}; update this contract if search moved"
        );
    }

    let shared: Vec<&String> = home.intersection(&discuss).collect();
    assert!(
        shared.is_empty(),
        "Home library search and Discuss chat search must not share classes, or one page's \
         rules restyle the other: {shared:?}"
    );
}

/// `source` without `//` line and `/* */` block comments; string and template literals
/// are kept intact (a `//` inside `"https://…"` is not a comment).
fn strip_js_comments(source: &str) -> String {
    let chars: Vec<char> = source.chars().collect();
    let mut out = String::with_capacity(source.len());
    let mut i = 0usize;
    let mut quote: Option<char> = None;
    while i < chars.len() {
        let ch = chars[i];
        if let Some(q) = quote {
            out.push(ch);
            if ch == '\\' && i + 1 < chars.len() {
                out.push(chars[i + 1]);
                i += 2;
                continue;
            }
            if ch == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        match ch {
            '"' | '\'' | '`' => {
                quote = Some(ch);
                out.push(ch);
                i += 1;
            }
            // Outside strings a backslash only appears in regex literals (`/\//g`):
            // keep the escaped character so `\//` is never read as a comment.
            '\\' => {
                out.push(ch);
                if let Some(next) = chars.get(i + 1) {
                    out.push(*next);
                }
                i += 2;
            }
            '/' if chars.get(i + 1) == Some(&'/') => {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
            }
            '/' if chars.get(i + 1) == Some(&'*') => {
                i += 2;
                while i < chars.len() && !(chars[i] == '*' && chars.get(i + 1) == Some(&'/')) {
                    if chars[i] == '\n' {
                        out.push('\n');
                    }
                    i += 1;
                }
                i = (i + 2).min(chars.len());
            }
            _ => {
                out.push(ch);
                i += 1;
            }
        }
    }
    out
}

#[test]
fn strip_js_comments_keeps_strings_and_drops_comments() {
    let src = "const u = \"https://a/b\"; // eval(x)\n/* innerHTML */ let t = `//x`;\nconst r = s.replace(/\\//g, \"_\"); keep();";
    let stripped = strip_js_comments(src);
    assert!(stripped.contains("\"https://a/b\""));
    assert!(stripped.contains("`//x`"));
    assert!(
        stripped.contains("keep();"),
        "regex `/\\//g` must not start a comment"
    );
    assert!(!stripped.contains("eval("));
    assert!(!stripped.contains("innerHTML"));
}

#[test]
fn vendored_shaka_player_and_license_exist() {
    let root = repo_root();
    for rel in [
        "public/player/vendor/shaka-player-5.3.8/shaka-player.compiled.js",
        "public/player/vendor/shaka-player-5.3.8/LICENSE",
    ] {
        let path = root.join(rel);
        let meta = fs::metadata(&path).unwrap_or_else(|e| {
            panic!(
                "required vendored asset `{rel}` missing at {}: {e}",
                path.display()
            )
        });
        assert!(meta.is_file(), "`{rel}` must be a file");
        assert!(meta.len() > 0, "`{rel}` must not be empty");
    }
}

#[test]
fn tube_bridge_js_is_strict_csp_safe() {
    let path = web_manifest_dir().join("js/youtube-bridge.js");
    let raw = fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
    assert!(
        !raw.trim().is_empty(),
        "crates/mchub-web/js/youtube-bridge.js must not be empty"
    );
    let code = strip_js_comments(&raw);
    for needle in [
        // Strict CSP: no `unsafe-eval`.
        "eval(",
        "new Function",
        // Strict CSP: no inline style writes (`style-src` without `unsafe-inline`).
        "setAttribute(\"style\"",
        "setAttribute('style'",
        ".cssText",
        // Untrusted text is never parsed as HTML.
        "innerHTML",
        // Shaka must keep its native TextTrack displayer so captions survive iOS
        // fullscreen and Picture-in-Picture.
        "setVideoContainer(",
    ] {
        assert!(
            !code.contains(needle),
            "crates/mchub-web/js/youtube-bridge.js must not contain `{needle}`"
        );
    }
}

#[test]
fn music_bridge_js_is_strict_csp_safe() {
    let path = web_manifest_dir().join("js/music-bridge.js");
    let raw = fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
    assert!(
        !raw.trim().is_empty(),
        "crates/mchub-web/js/music-bridge.js must not be empty"
    );
    let code = strip_js_comments(&raw);
    for needle in [
        "eval(",
        "new Function",
        "setAttribute(\"style\"",
        "setAttribute('style'",
        ".cssText",
        "innerHTML",
    ] {
        assert!(
            !code.contains(needle),
            "crates/mchub-web/js/music-bridge.js must not contain `{needle}`"
        );
    }
}

#[test]
fn tube_bridge_separates_the_ranges_of_a_stream() {
    // Chromium answers requests for one address one after the other, so the bridge adds the range
    // to stream addresses. It recognises them by the path the server gives them.
    let read = |rel: &str| {
        let path = repo_root().join(rel);
        fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()))
    };
    let server = read("crates/mchub-server/src/tube/proxy.rs");
    assert!(server.contains("const STREAM_ROUTE_PREFIX: &str = \"/api/hub/tube/s\";"));
    let bridge = strip_js_comments(&read("crates/mchub-web/js/youtube-bridge.js"));
    assert!(bridge.contains("const STREAM_PATH = \"/api/hub/tube/s/\";"));
    let filter = bridge
        .split_once("registerRequestFilter(")
        .expect("a request filter")
        .1;
    let separates = filter.find("separateRanges(request)").expect("used");
    let remembers = filter.find("preloadUris.add(").expect("preloads");
    assert!(
        separates < remembers,
        "failures of a preload are reported with the final address"
    );
}

#[test]
fn service_worker_bypasses_api_requests() {
    // Range requests for proxied YouTube / Jellyfin media must reach the network untouched:
    // a service worker that answers them breaks Safari's byte-range playback.
    let path = repo_root().join("public/sw.js");
    let raw = fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
    let code = strip_js_comments(&raw);
    let Some(pos) = code
        .find("startsWith(\"/api/\")")
        .or_else(|| code.find("startsWith('/api/')"))
    else {
        panic!("public/sw.js must check `pathname.startsWith(\"/api/\")` in its fetch handler");
    };
    let window: String = code[pos..].chars().take(160).collect();
    let returns_early = window
        .split_once('{')
        .map(|(_, body)| body.trim_start().starts_with("return"))
        .unwrap_or(false)
        || window.contains(") return");
    assert!(
        returns_early,
        "public/sw.js must `return` (fall through to the network) for `/api/` requests, found: {window:?}"
    );
    assert!(
        code.contains("addEventListener(\"fetch\"") || code.contains("addEventListener('fetch'"),
        "public/sw.js must register its `/api/` bypass in a fetch handler"
    );
}

#[test]
fn light_tube_player_frame_mirrors_all_theme_tokens() {
    use std::collections::BTreeMap;

    fn collapse_ws(s: &str) -> String {
        s.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    fn selector_list_has(selector_list: &str, target: &str) -> bool {
        selector_list
            .split(',')
            .map(collapse_ws)
            .any(|s| s == target)
    }

    let css = strip_css_comments(&read_mchub_css());
    let mut rules = Vec::new();
    parse_css_rules(&css, &mut rules);

    let mut dark = BTreeMap::new();
    let mut light = BTreeMap::new();
    let mut explicit_frame = BTreeMap::new();
    let mut explicit_stage = BTreeMap::new();
    let mut prehydration_frame = BTreeMap::new();
    let mut prehydration_stage = BTreeMap::new();
    let mut has_dark_switch_restore = false;
    let mut dark_sheet_scrim = None;
    let mut light_sheet_scrim = None;
    let mut prehydration_sheet_scrim = None;
    let mut prehydration_backdrop_scrim = None;

    for rule in &rules {
        if selector_list_has(&rule.selector, ":root") {
            for (prop, val) in &rule.declarations {
                if prop.starts_with("--af-") {
                    dark.insert(prop.clone(), val.clone());
                } else if prop == "--mh-tube-sheet-scrim" {
                    dark_sheet_scrim = Some(val.clone());
                }
            }
        }
        if selector_list_has(&rule.selector, r#"html[data-theme="light"]"#) {
            for (prop, val) in &rule.declarations {
                if prop.starts_with("--af-") {
                    light.insert(prop.clone(), val.clone());
                } else if prop == "--mh-tube-sheet-scrim" {
                    light_sheet_scrim = Some(val.clone());
                }
            }
        }
        if selector_list_has(
            &rule.selector,
            r#"html:not([data-theme="dark"]):not([data-theme="light"])"#,
        ) {
            for (prop, val) in &rule.declarations {
                if prop == "--mh-tube-sheet-scrim" {
                    prehydration_sheet_scrim = Some(val.clone());
                } else if prop == "--af-backdrop-scrim" {
                    prehydration_backdrop_scrim = Some(val.clone());
                }
            }
        }
        for (target, map) in [
            (
                r#"html[data-theme="light"] .mh-tube-player-frame"#,
                &mut explicit_frame,
            ),
            (
                r#"html[data-theme="light"] .mh-tube-stage"#,
                &mut explicit_stage,
            ),
            (
                r#"html:not([data-theme="dark"]):not([data-theme="light"]) .mh-tube-player-frame"#,
                &mut prehydration_frame,
            ),
            (
                r#"html:not([data-theme="dark"]):not([data-theme="light"]) .mh-tube-stage"#,
                &mut prehydration_stage,
            ),
        ] {
            if selector_list_has(&rule.selector, target) {
                for (prop, val) in &rule.declarations {
                    if prop.starts_with("--af-") {
                        map.insert(prop.clone(), val.clone());
                    }
                }
            }
        }
        let norm_full = collapse_ws(&rule.selector);
        if norm_full
            == r#"html[data-theme="light"] :is(.mh-tube-player-frame, .mh-tube-stage) .mh-switch:not(.mh-switch--on)"#
            && rule
                .declarations
                .iter()
                .any(|(p, v)| p == "background-color" && v == "#343e52")
        {
            has_dark_switch_restore = true;
        }
    }

    for (label, map) in [
        (
            "html[data-theme=\"light\"] .mh-tube-player-frame",
            &explicit_frame,
        ),
        ("html[data-theme=\"light\"] .mh-tube-stage", &explicit_stage),
        (
            "prefers-color-scheme: light .mh-tube-player-frame",
            &prehydration_frame,
        ),
        (
            "prefers-color-scheme: light .mh-tube-stage",
            &prehydration_stage,
        ),
    ] {
        let mut missing = Vec::new();
        let mut mismatched = Vec::new();
        for (prop, dark_val) in &dark {
            if light.get(prop) != Some(dark_val) {
                match map.get(prop) {
                    None => missing.push(prop.clone()),
                    Some(frame_val) if frame_val != dark_val => {
                        mismatched.push((prop.clone(), frame_val.clone(), dark_val.clone()));
                    }
                    Some(_) => {}
                }
            }
        }
        assert!(
            missing.is_empty() && mismatched.is_empty(),
            "{label} must mirror every theme-differing --af-* token to its exact :root dark value:\n  missing: {missing:?}\n  mismatched: {mismatched:?}"
        );
    }

    assert!(
        has_dark_switch_restore,
        "light-theme player frame must restore the dark off-state .mh-switch track (#343e52)"
    );
    assert!(
        dark_sheet_scrim.is_some(),
        ":root must declare --mh-tube-sheet-scrim"
    );
    assert!(
        light_sheet_scrim.is_some(),
        "html[data-theme=\"light\"] must declare --mh-tube-sheet-scrim"
    );
    assert!(
        prehydration_sheet_scrim.is_some(),
        "prefers-color-scheme: light must declare --mh-tube-sheet-scrim"
    );
    assert_eq!(
        dark_sheet_scrim.as_deref(),
        dark.get("--af-backdrop-scrim").map(String::as_str),
        ":root --mh-tube-sheet-scrim must match :root --af-backdrop-scrim"
    );
    assert_eq!(
        light_sheet_scrim.as_deref(),
        light.get("--af-backdrop-scrim").map(String::as_str),
        "html[data-theme=\"light\"] --mh-tube-sheet-scrim must match light --af-backdrop-scrim"
    );
    assert_eq!(
        prehydration_sheet_scrim.as_deref(),
        prehydration_backdrop_scrim.as_deref(),
        "prefers-color-scheme: light --mh-tube-sheet-scrim must match --af-backdrop-scrim"
    );
}

/// Every `prefix*` CSS class name referenced via `class="..."` or `class:foo=` in `source`.
fn html_class_tokens_with_prefix(source: &str, prefix: &str) -> BTreeSet<String> {
    let is_ident_byte = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'_';
    let bytes = source.as_bytes();
    let mut tokens = BTreeSet::new();

    // Scan `class="..."` attributes (ignoring `id="..."`, `title_id="..."`, etc.).
    let mut i = 0usize;
    while let Some(pos) = source[i..].find("class=") {
        let attr_start = i + pos;
        let preceded_by_ident = attr_start > 0 && is_ident_byte(bytes[attr_start - 1]);
        let after_eq = attr_start + "class=".len();
        if !preceded_by_ident && after_eq < bytes.len() && bytes[after_eq] == b'"' {
            let mut end = after_eq + 1;
            while end < bytes.len() && bytes[end] != b'"' {
                if bytes[end] == b'\\' && end + 1 < bytes.len() {
                    end += 2;
                    continue;
                }
                end += 1;
            }
            for tok in source[after_eq + 1..end].split_whitespace() {
                if tok.starts_with(prefix) && tok.bytes().all(is_ident_byte) {
                    tokens.insert(tok.to_string());
                }
            }
            i = (end + 1).min(bytes.len());
        } else {
            i = after_eq;
        }
    }

    // Also scan Leptos conditional `class:foo-bar=` attributes.
    let mut j = 0usize;
    while let Some(pos) = source[j..].find("class:") {
        let attr_start = j + pos;
        let preceded_by_ident = attr_start > 0 && is_ident_byte(bytes[attr_start - 1]);
        let name_start = attr_start + "class:".len();
        let mut name_end = name_start;
        while name_end < bytes.len() && is_ident_byte(bytes[name_end]) {
            name_end += 1;
        }
        if !preceded_by_ident && name_end < bytes.len() && bytes[name_end] == b'=' {
            let tok = &source[name_start..name_end];
            if tok.starts_with(prefix) {
                tokens.insert(tok.to_string());
            }
        }
        j = name_end.max(name_start);
    }

    tokens
}

#[test]
fn tube_subscriptions_classes_exist_in_css() {
    let css = strip_css_comments(&read_mchub_css());
    let pages = web_manifest_dir().join("src/pages");
    let mut used = BTreeSet::new();
    for file in [
        "tube_import.rs",
        "tube_subscriptions.rs",
        "tube_views.rs",
        "tube.rs",
    ] {
        let src =
            fs::read_to_string(pages.join(file)).unwrap_or_else(|e| panic!("read {file}: {e}"));
        used.extend(html_class_tokens_with_prefix(&src, "mh-tube-"));
    }
    assert!(
        !used.is_empty(),
        "expected `mh-tube-*` classes in Tube pages"
    );
    let missing: Vec<&String> = used
        .iter()
        .filter(|cls| !css.contains(&format!(".{cls}")))
        .collect();
    assert!(
        missing.is_empty(),
        "Tube pages reference `mh-tube-*` classes missing from styles/mchub.css: {missing:?}"
    );
}

#[test]
fn loading_screen_is_static_styled_and_csp_safe() {
    let html = read_repo_file("index.html");
    let screen = between(&html, "<div id=\"mh-boot\"", "</body>");
    assert!(
        screen.contains("role=\"status\"") && screen.contains("Loading McHub"),
        "the loading screen must be in the HTML itself and announced to screen readers"
    );

    // Strict CSP: no inline styles and no inline handlers. The inline script is moved into a
    // file by scripts/finalize_dist.py.
    for needle in ["<style", " style=", " onclick=", " onload=", " onerror="] {
        assert!(!html.contains(needle), "index.html must not use `{needle}`");
    }

    let css = strip_css_comments(&read_mchub_css());
    let mut classes = html_class_tokens_with_prefix(&html, "mh-");
    classes.extend(html_class_tokens_with_prefix(&html, "af-"));
    classes.extend(class_tokens_with_prefix(&html, "mh-boot--"));
    for class in classes {
        assert!(css.contains(&format!(".{class}")), "no rule for `.{class}`");
    }

    let startup = read_repo_file("crates/mchub-web/src/startup.rs");
    assert!(
        startup.contains("STATIC_SCREEN_ID: &str = \"mh-boot\""),
        "the app must remove the loading screen it replaces"
    );
}

/// `trunk build --release` makes the bundle we ship, so it has to compile the `wasm-release` profile.
/// An attribute in index.html would win over Trunk.toml.
#[test]
fn release_bundles_use_the_release_profile() {
    let config = read_repo_file("Trunk.toml");
    assert!(
        config
            .lines()
            .any(|line| line.trim() == "cargo_profile = \"wasm-release\""),
        "Trunk.toml must keep `cargo_profile = \"wasm-release\"`"
    );
    let html = read_repo_file("index.html");
    let link = between(&html, "<link data-trunk rel=\"rust\"", ">");
    for attribute in ["data-cargo-profile=", "data-cargo-profile-release="] {
        assert!(
            !link.contains(attribute),
            "index.html must not set `{attribute}`"
        );
    }
}

#[test]
fn crash_hook_is_installed_before_the_app_mounts() {
    let main = read_repo_file("crates/mchub-web/src/main.rs");
    let hook = main.find("crash::install_hook()").expect("crash hook");
    let mount = main.find("mount_to_body(").expect("mount call");
    assert!(hook < mount, "a crash while mounting must be covered too");

    // A panic inside the hook would leave the dead page it exists to replace.
    let crash = read_repo_file("crates/mchub-web/src/crash.rs");
    for needle in [
        ".unwrap()",
        ".expect(",
        "panic!(",
        "assert!(",
        "unreachable!(",
        "leptos::",
        "[0]",
    ] {
        assert!(!crash.contains(needle), "crash.rs must not use `{needle}`");
    }
}
