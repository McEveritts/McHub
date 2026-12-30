//! Runs the scripts that act before or without the app (the inline one in `index.html` and the
//! service worker's offline page) in QuickJS, against a small stand-in for the browser.

use rquickjs::{CatchResultExt, Context, Runtime};

use super::{between, read_repo_file};

struct Browser(Context);

impl Browser {
    fn new(stand_in: &str) -> Self {
        let runtime = Runtime::new().expect("QuickJS runtime");
        let browser = Self(Context::full(&runtime).expect("QuickJS context"));
        browser.run(EVENTS);
        browser.run(stand_in);
        browser
    }

    /// Runs `script` and every promise callback it leaves behind.
    fn run(&self, script: &str) {
        self.0.with(|ctx| {
            ctx.eval::<(), _>(format!("{script}\n;undefined;"))
                .catch(&ctx)
                .unwrap_or_else(|e| panic!("script failed: {e}"));
            assert!(ctx.drain_jobs().is_ok(), "a promise callback failed");
        });
    }

    /// The value of `expression`, as text.
    fn read(&self, expression: &str) -> String {
        self.0.with(|ctx| {
            ctx.eval::<String, _>(format!("String({expression})"))
                .catch(&ctx)
                .unwrap_or_else(|e| panic!("`{expression}` failed: {e}"))
        })
    }
}

const EVENTS: &str = r#"
    const handlers = {};
    globalThis.addEventListener = (type, fn) => (handlers[type] ||= []).push(fn);
    globalThis.removeEventListener = (type, fn) => {
      handlers[type] = (handlers[type] || []).filter((other) => other !== fn);
    };
    const fire = (type, event) => (handlers[type] || []).slice().forEach((fn) => fn(event));
"#;

/// A page that has just run the inline script of `index.html`.
fn loading_page(saved_theme: &str, prefers_light: bool) -> Browser {
    loading_page_after(saved_theme, prefers_light, 50)
}

/// The same, with the script running `elapsed_ms` after the visit began.
fn loading_page_after(saved_theme: &str, prefers_light: bool, elapsed_ms: u32) -> Browser {
    let html = read_repo_file("index.html");
    let browser = Browser::new(&format!(
        r#"
        const node = () => ({{
          attributes: {{}}, classes: [], textContent: "",
          setAttribute(name, value) {{ this.attributes[name] = value; }},
          get classList() {{ return {{ add: (name) => this.classes.push(name) }}; }},
          addEventListener(type, fn) {{ this[type] = fn; }},
        }});
        const nodes = {{
          "mh-boot": node(), "mh-boot-title": node(), "mh-boot-hint": node(), "mh-boot-reload": node(),
        }};
        const root = node(), meta = node();
        globalThis.document = {{
          documentElement: root,
          getElementById: (id) => nodes[id] || null,
          querySelectorAll: (selector) => (selector.startsWith("meta") ? [meta] : scripts),
        }};
        const scripts = [{{ src: "/boot.js" }}, {{ href: "/app.js" }}];
        const fetched = [];
        let reloads = 0;
        globalThis.fetch = (url, options) => {{
          fetched.push(`${{url}} ${{options.cache}}`);
          return url === "/boot.js" ? Promise.resolve({{}}) : Promise.reject(new TypeError("offline"));
        }};
        globalThis.location = {{ origin: "https://hub.test", reload: () => {{ reloads += 1; }} }};
        globalThis.setTimeout = () => 1;
        globalThis.localStorage = {{
          getItem: (key) => (key === "mchub_theme" ? {saved_theme} : null),
        }};
        globalThis.performance = {{ now: () => {elapsed_ms} }};
        globalThis.matchMedia = () => ({{ matches: {prefers_light} }});
        "#
    ));
    browser.run(between(&html, "<script>", "</script>"));
    browser
}

#[test]
fn loading_screen_uses_the_theme_the_app_will_use() {
    for (saved, prefers_light, theme, colour) in [
        (r#""light""#, false, "light", "#f4f6fa"),
        (r#""dark""#, true, "dark", "#07090e"),
        ("null", true, "light", "#f4f6fa"),
        (r#""purple""#, false, "dark", "#07090e"),
    ] {
        let page = loading_page(saved, prefers_light);
        assert_eq!(page.read(r#"root.attributes["data-theme"]"#), theme);
        assert_eq!(page.read("meta.attributes.content"), colour);
    }
}

#[test]
fn loading_screen_skips_its_delay_on_a_slow_connection() {
    for (elapsed_ms, slow) in [(50, "false"), (900, "true")] {
        let page = loading_page_after("null", false, elapsed_ms);
        assert_eq!(page.read(r#""data-slow-start" in root.attributes"#), slow);
    }
    let css = super::read_mchub_css();
    assert!(css.contains("html:not([data-slow-start]) .mh-boot"));
}

#[test]
fn loading_screen_says_so_when_the_app_cannot_start() {
    let failed = r#"nodes["mh-boot"].classes.includes("mh-boot--failed")"#;

    let page = loading_page("null", false);
    page.run(r#"fire("error", { target: { tagName: "LINK", type: "" } })"#);
    page.run(r#"fire("error", { target: { tagName: "SCRIPT", type: "" } })"#);
    assert_eq!(page.read(failed), "false", "a font or helper is not fatal");
    page.run(r#"fire("error", { target: { tagName: "SCRIPT", type: "module" } })"#);
    assert_eq!(page.read(failed), "true", "the app's own module is");
    assert_eq!(
        page.read(r#"nodes["mh-boot-title"].textContent"#),
        "McHub couldn't load"
    );

    // The module loads but the WASM download or compile fails.
    for event in ["error", "unhandledrejection"] {
        let page = loading_page("null", false);
        page.run(&format!(r#"fire("{event}", {{ target: globalThis }})"#));
        assert_eq!(page.read(failed), "true", "{event}");
    }

    let page = loading_page("null", false);
    page.run(r#"fire("TrunkApplicationStarted", {}); fire("error", { target: globalThis });"#);
    assert_eq!(page.read(failed), "false", "the running app is not judged");
}

#[test]
fn loading_screen_ignores_errors_of_browser_extensions() {
    let own = "at init (https://hub.test/app.js:1:1)";
    for (event, failed) in [
        ("error: {}, filename: 'chrome-extension://a/b.js'", "false"),
        ("reason: { stack: 'f@moz-extension://a/b.js:1:1' }", "false"),
        (
            "reason: { stack: '@webkit-masked-url://hidden/:1:1' }",
            "false",
        ),
        // Firefox and Safari name no file when the WASM download is cut off.
        ("reason: { stack: '' }", "true"),
        ("reason: undefined", "true"),
        // The app's download failed inside an extension that wraps `fetch`.
        (
            &format!("reason: {{ stack: 'at chrome-extension://a/b.js:1:1 {own}' }}"),
            "true",
        ),
    ] {
        let page = loading_page("null", false);
        page.run(&format!(
            r#"fire("error", {{ target: globalThis, {event} }})"#
        ));
        assert_eq!(
            page.read(r#"nodes["mh-boot"].classes.includes("mh-boot--failed")"#),
            failed,
            "{event}"
        );
    }
}

#[test]
fn reload_after_a_failed_start_replaces_the_remembered_scripts_first() {
    let page = loading_page("null", false);
    page.run(r#"fire("error", { target: { tagName: "SCRIPT", type: "module" } })"#);
    assert_eq!(page.read("fetched.length"), "0", "nothing before the click");
    page.run(
        r#"const click = { target: nodes["mh-boot-reload"], preventDefault() { this.held = true; } };
        click.target.click(click);"#,
    );
    assert_eq!(page.read("click.held"), "true");
    assert_eq!(page.read("fetched"), "/boot.js reload,/app.js reload");
    assert_eq!(page.read("reloads"), "1", "even if one of them fails again");
}

/// Opens a page through the service worker while the network gives `network`.
fn navigate(network: &str) -> Browser {
    let browser = Browser::new(&format!(
        r#"
        globalThis.self = {{
          location: {{ origin: "https://hub.test" }},
          addEventListener: globalThis.addEventListener,
        }};
        globalThis.URL = class {{
          constructor() {{ this.origin = "https://hub.test"; this.pathname = "/issues"; }}
        }};
        globalThis.Response = class {{
          constructor(body, init) {{ Object.assign(this, init, {{ body }}); }}
        }};
        globalThis.crypto = {{ getRandomValues: (bytes) => bytes.fill(171) }};
        globalThis.fetch = () => {network};
        let shown = null;
        "#
    ));
    browser.run(&read_repo_file("public/sw.js"));
    browser.run(
        r#"fire("fetch", {
          request: { method: "GET", mode: "navigate", url: "https://hub.test/issues" },
          respondWith: (response) => response.then((r) => { shown = r; }),
        });"#,
    );
    browser
}

#[test]
fn service_worker_replaces_unreachable_pages_only() {
    for network in [
        "Promise.reject(new TypeError('offline'))",
        "Promise.resolve({ status: 502, body: 'Bad gateway' })",
        "Promise.resolve({ status: 503, body: 'Maintenance' })",
    ] {
        let page = navigate(network);
        assert_eq!(page.read("shown.status"), "503");
        let body = page.read("shown.body");
        assert!(body.contains("Can't reach the server"), "{network}");
        let nonce = between(&body, "<script nonce=\"", "\">").to_string();
        assert_eq!(nonce, "ab".repeat(16));
        assert!(
            page.read(r#"shown.headers["Content-Security-Policy"]"#)
                .contains(&format!("script-src 'nonce-{nonce}'")),
            "the page's own policy must allow its retry script"
        );
    }
    for status in [200, 304, 404] {
        let page = navigate(&format!("Promise.resolve({{ status: {status} }})"));
        assert_eq!(page.read("shown.status"), status.to_string());
        assert_eq!(page.read("shown.body"), "undefined", "passed on untouched");
    }
}

#[test]
fn offline_page_retries_with_growing_pauses_and_reloads_once_answered() {
    let worker = read_repo_file("public/sw.js");
    let page = Browser::new(
        r#"
        const answers = [null, 502, null, null, null, 200];
        const pauses = [];
        let pending = null, reloads = 0;
        globalThis.setTimeout = (fn, ms) => { pending = fn; pauses.push(ms); return 1; };
        globalThis.clearTimeout = () => {};
        globalThis.AbortSignal = {};
        globalThis.document = { addEventListener: globalThis.addEventListener, hidden: false };
        globalThis.location = { href: "/", reload: () => { reloads += 1; } };
        globalThis.fetch = () => {
          const status = answers.shift();
          return status ? Promise.resolve({ status }) : Promise.reject(new TypeError("offline"));
        };
        "#,
    );
    page.run(between(
        &worker,
        "<script nonce=\"__NONCE__\">",
        "</script>",
    ));
    for _ in 0..5 {
        assert_eq!(page.read("reloads"), "0");
        page.run("pending()");
    }
    assert_eq!(page.read("pauses"), "2000,4000,8000,16000,30000,30000");
    // The network coming back does not wait for the timer.
    page.run(r#"fire("online", {})"#);
    assert_eq!(page.read("reloads"), "1");
}

#[test]
fn boot_script_prefetches_startup_apis_and_loads_music_css_only_on_music_routes() {
    let html = read_repo_file("index.html");
    let script = between(&html, "<script>", "</script>");
    let run_at = |pathname: &str, auth_ok: bool| {
        let browser = Browser::new(&format!(
            r#"
            const node = () => ({{
              attributes: {{}}, classes: [], textContent: "", listeners: {{}}, removed: false,
              setAttribute(name, value) {{ this.attributes[name] = value; }},
              getAttribute(name) {{ return this.attributes[name] ?? null; }},
              get classList() {{ return {{ add: (name) => this.classes.push(name) }}; }},
              addEventListener(type, fn) {{ (this.listeners[type] ||= []).push(fn); }},
              remove() {{ this.removed = true; }},
            }});
            const root = node();
            const musicMeta = node();
            musicMeta.attributes.content = "/mchub-music-0123456789abcdef.css";
            musicMeta.attributes["data-integrity"] = "sha384-test";
            const appended = [];
            globalThis.window = globalThis;
            globalThis.document = {{
              documentElement: root,
              head: {{ appendChild: (el) => appended.push(el) }},
              getElementById: () => node(),
              querySelectorAll: () => [],
              querySelector: (sel) => (sel.startsWith("meta") ? musicMeta : null),
              createElement: (tag) => Object.assign(node(), {{ tag }}),
            }};
            const fetched = [];
            globalThis.fetch = (url) => {{
              fetched.push(url);
              if (url === "/api/hub/auth/me") {{
                return Promise.resolve({{ ok: {auth_ok}, status: {auth_status}, text: () => Promise.resolve("{{}}") }});
              }}
              return Promise.resolve({{ ok: true, status: 200, text: () => Promise.resolve("{{}}") }});
            }};
            globalThis.location = {{ origin: "https://hub.test", pathname: "{pathname}", reload: () => {{}} }};
            globalThis.localStorage = {{ getItem: () => null }};
            globalThis.performance = {{ now: () => 10 }};
            globalThis.matchMedia = () => ({{ matches: false }});
            "#,
            auth_status = if auth_ok { 200 } else { 401 },
        ));
        browser.run(script);
        browser
    };

    // Home when signed in: prefetches config, auth/me, and media/home; does NOT load Music CSS.
    let home = run_at("/", true);
    assert_eq!(
        home.read("fetched.join(',')"),
        "/api/hub/config,/api/hub/auth/me,/api/hub/media/home"
    );
    assert_eq!(home.read("appended.length"), "0");

    // Home when signed out: does NOT prefetch media/home.
    let signed_out = run_at("/", false);
    assert_eq!(
        signed_out.read("fetched.join(',')"),
        "/api/hub/config,/api/hub/auth/me"
    );

    // Direct /music landing: synchronously injects Music stylesheet and prefetches config + auth/me.
    let music = run_at("/music/library", true);
    assert_eq!(music.read("appended.length"), "1");
    assert_eq!(
        music.read("appended[0].href"),
        "/mchub-music-0123456789abcdef.css"
    );
    assert_eq!(music.read("appended[0].integrity"), "sha384-test");
    assert_eq!(
        music.read(r#"appended[0].attributes["data-mchub-music-css"]"#),
        "loading"
    );
    music.run("appended[0].listeners.load.forEach((fn) => fn())");
    assert_eq!(
        music.read(r#"appended[0].attributes["data-mchub-music-css"]"#),
        "loaded"
    );
    assert_eq!(
        music.read("fetched.join(',')"),
        "/api/hub/config,/api/hub/auth/me"
    );

    // Failed Music stylesheet load removes the <link> so Rust can retry later.
    let music_err = run_at("/music", true);
    assert_eq!(music_err.read("appended[0].removed"), "false");
    music_err.run("appended[0].listeners.error.forEach((fn) => fn())");
    assert_eq!(music_err.read("appended[0].removed"), "true");

    // Sign-in page: skips startup API prefetch.
    let login = run_at("/login", false);
    assert_eq!(login.read("fetched.length"), "0");
}
