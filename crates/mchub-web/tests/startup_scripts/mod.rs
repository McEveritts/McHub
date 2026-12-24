//! Runs the service worker and its offline page in QuickJS, against a small stand-in for the
//! browser.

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
