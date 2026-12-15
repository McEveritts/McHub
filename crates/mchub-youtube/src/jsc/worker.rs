//! QuickJS execution of the EJS solver, plus the `jsc-worker` stdio entrypoint.

use super::{verify_ejs_pins, JscInput, EJS_CORE_JS, EJS_LIB_JS, JSC_DEADLINE, JSC_MEMORY_LIMIT};
use crate::error::YouTubeError;
use rquickjs::context::EvalOptions;
use rquickjs::{CatchResultExt, CaughtError, Context, Ctx, Function, Runtime, Value as JsValue};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::{Read, Write};
use std::time::{Duration, Instant};

/// argv[1] that turns the server binary into a solver worker.
pub const JSC_WORKER_ARG: &str = "jsc-worker";
/// Native stack for the solver thread (meriyah recursion on large players).
pub(crate) const JSC_THREAD_STACK: usize = 64 * 1024 * 1024;
/// QuickJS stack limit (kept well under the native thread stack).
const JSC_JS_STACK: usize = 32 * 1024 * 1024;
const MAX_WORKER_INPUT: u64 = 32 * 1024 * 1024;

/// Glue evaluated between the lib and core bundles: exposes `lib`'s modules
/// to esbuild's `require` shim used by the core bundle.
/// Host APIs the EJS bundles expect from Deno/Node/Bun but QuickJS lacks.
/// meriyah clones AST identifiers / string literals with `structuredClone`;
/// this follows the structured-clone algorithm for the value types that can
/// occur there (plain data, Date, RegExp, Map, Set, buffers, Error) and
/// throws `DataCloneError` for functions / symbols like the real API.
const RUNTIME_POLYFILLS: &str = r#"
if (typeof globalThis.structuredClone !== "function") {
  globalThis.structuredClone = function structuredClone(value) {
    var seen = new Map();
    function fail(what) {
      var err = new Error(what + " could not be cloned.");
      err.name = "DataCloneError";
      throw err;
    }
    function clone(v) {
      var t = typeof v;
      if (t === "function" || t === "symbol") { fail(t); }
      if (v === null || t !== "object") { return v; }
      if (seen.has(v)) { return seen.get(v); }
      var out, i, keys;
      if (Array.isArray(v)) {
        out = new Array(v.length);
        seen.set(v, out);
        for (i = 0; i < v.length; i++) { if (i in v) { out[i] = clone(v[i]); } }
        return out;
      }
      if (v instanceof Date) { out = new Date(v.getTime()); seen.set(v, out); return out; }
      if (v instanceof RegExp) { out = new RegExp(v.source, v.flags); seen.set(v, out); return out; }
      if (v instanceof Map) {
        out = new Map();
        seen.set(v, out);
        v.forEach(function (val, key) { out.set(clone(key), clone(val)); });
        return out;
      }
      if (v instanceof Set) {
        out = new Set();
        seen.set(v, out);
        v.forEach(function (val) { out.add(clone(val)); });
        return out;
      }
      if (v instanceof ArrayBuffer) { out = v.slice(0); seen.set(v, out); return out; }
      if (ArrayBuffer.isView(v)) {
        out = (v instanceof DataView)
          ? new DataView(v.buffer.slice(0), v.byteOffset, v.byteLength)
          : new v.constructor(v);
        seen.set(v, out);
        return out;
      }
      if (v instanceof Error) {
        out = new Error(v.message);
        out.name = v.name;
        seen.set(v, out);
        if ("stack" in v) { out.stack = v.stack; }
        return out;
      }
      if (v instanceof Boolean || v instanceof Number || v instanceof String) {
        out = Object(v.valueOf());
        seen.set(v, out);
        return out;
      }
      out = {};
      seen.set(v, out);
      keys = Object.keys(v);
      for (i = 0; i < keys.length; i++) { out[keys[i]] = clone(v[keys[i]]); }
      return out;
    }
    return clone(value);
  };
}
"#;

const REQUIRE_SHIM: &str = r#"
Object.assign(globalThis, lib);
globalThis.require = function (name) {
  var mods = globalThis.lib;
  if (mods && Object.prototype.hasOwnProperty.call(mods, name)) { return mods[name]; }
  throw new Error("module not bundled: " + name);
};
"#;

/// Resolves the EJS entrypoint whether the bundle exposes a function or a
/// CommonJS-style namespace with `default`.
const ENTRY_SHIM: &str = r#"
globalThis.__mchub_jsc = function (input) {
  var entry = (typeof jsc === "function") ? jsc : (jsc && typeof jsc.default === "function" ? jsc.default : null);
  if (!entry) { throw new Error("EJS jsc entrypoint not found"); }
  return entry(input);
};
"#;

/// Worker stdout document.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct WorkerReply {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

fn eval_options(name: &str) -> EvalOptions {
    let mut opts = EvalOptions::default();
    opts.global = true;
    opts.strict = false;
    opts.filename = Some(name.to_string());
    opts
}

fn describe(err: CaughtError<'_>) -> String {
    let text = err.to_string();
    let text = text.trim();
    let mut short: String = text.lines().take(3).collect::<Vec<_>>().join(" | ");
    if short.len() > 600 {
        let mut end = 600;
        while !short.is_char_boundary(end) {
            end -= 1;
        }
        short.truncate(end);
    }
    if short.contains("interrupted") {
        format!("solver deadline exceeded ({short})")
    } else {
        short
    }
}

fn eval_script(ctx: &Ctx<'_>, source: &str, name: &str) -> Result<(), YouTubeError> {
    ctx.eval_with_options::<(), _>(source, eval_options(name))
        .catch(ctx)
        .map_err(|e| YouTubeError::JscFailed(format!("{name}: {}", describe(e))))
}

/// Evaluate an arbitrary script under the solver's sandbox limits and return
/// its JSON-stringified completion value (used by tests for limit checks).
#[cfg(test)]
pub(crate) fn run_script_with_limits(
    source: &str,
    deadline: Duration,
) -> Result<String, YouTubeError> {
    with_sandbox(deadline, |ctx| {
        let value: JsValue = ctx
            .eval_with_options(source, eval_options("script.js"))
            .catch(&ctx)
            .map_err(|e| YouTubeError::JscFailed(describe(e)))?;
        stringify(&ctx, value)
    })
}

fn stringify<'js>(ctx: &Ctx<'js>, value: JsValue<'js>) -> Result<String, YouTubeError> {
    let json = ctx
        .json_stringify(value)
        .catch(ctx)
        .map_err(|e| YouTubeError::JscFailed(format!("stringify result: {}", describe(e))))?;
    match json {
        Some(s) => s
            .to_string()
            .map_err(|e| YouTubeError::JscFailed(format!("result string: {e}"))),
        None => Ok("null".to_string()),
    }
}

fn with_sandbox<T>(
    deadline: Duration,
    body: impl for<'js> FnOnce(Ctx<'js>) -> Result<T, YouTubeError>,
) -> Result<T, YouTubeError> {
    let runtime =
        Runtime::new().map_err(|e| YouTubeError::JscFailed(format!("quickjs runtime: {e}")))?;
    runtime.set_memory_limit(JSC_MEMORY_LIMIT);
    runtime.set_max_stack_size(JSC_JS_STACK);
    let started = Instant::now();
    runtime.set_interrupt_handler(Some(Box::new(move || started.elapsed() > deadline)));
    let context = Context::full(&runtime)
        .map_err(|e| YouTubeError::JscFailed(format!("quickjs context: {e}")))?;
    let result = context.with(body);
    // Drop order: context before runtime.
    drop(context);
    drop(runtime);
    result
}

/// Run EJS on the *current* thread (caller guarantees a large native stack).
/// `input_json` is a serialized [`JscInput`]; returns EJS's raw JSON output.
pub fn run_ejs_blocking(input_json: &str, deadline: Duration) -> Result<String, YouTubeError> {
    with_sandbox(deadline, |ctx| {
        eval_script(&ctx, RUNTIME_POLYFILLS, "polyfills.js")?;
        eval_script(&ctx, EJS_LIB_JS, "yt.solver.lib.min.js")?;
        eval_script(&ctx, REQUIRE_SHIM, "require-shim.js")?;
        eval_script(&ctx, EJS_CORE_JS, "yt.solver.core.min.js")?;
        eval_script(&ctx, ENTRY_SHIM, "entry-shim.js")?;
        let input = ctx
            .json_parse(input_json)
            .catch(&ctx)
            .map_err(|e| YouTubeError::JscFailed(format!("input: {}", describe(e))))?;
        let entry: Function = ctx
            .globals()
            .get("__mchub_jsc")
            .catch(&ctx)
            .map_err(|e| YouTubeError::JscFailed(format!("entrypoint: {}", describe(e))))?;
        let output: JsValue = entry
            .call((input,))
            .catch(&ctx)
            .map_err(|e| YouTubeError::JscFailed(describe(e)))?;
        stringify(&ctx, output)
    })
}

/// Entry point for `<binary> jsc-worker`: reads one [`JscInput`] JSON document
/// from stdin, solves it, writes one reply JSON document to stdout.
/// Returns the process exit code.
pub fn run_jsc_worker_stdio() -> i32 {
    let reply = worker_main();
    let ok = reply.ok;
    let encoded = serde_json::to_string(&reply)
        .unwrap_or_else(|_| r#"{"ok":false,"error":"encode"}"#.to_string());
    let mut stdout = std::io::stdout().lock();
    if stdout
        .write_all(encoded.as_bytes())
        .and_then(|_| stdout.flush())
        .is_err()
    {
        return 2;
    }
    if ok {
        0
    } else {
        1
    }
}

fn worker_main() -> WorkerReply {
    let fail = |msg: String| WorkerReply {
        ok: false,
        output: None,
        error: Some(msg),
    };
    if let Err(e) = verify_ejs_pins() {
        return fail(e.to_string());
    }
    let mut input = String::new();
    if let Err(e) = std::io::stdin()
        .lock()
        .take(MAX_WORKER_INPUT + 1)
        .read_to_string(&mut input)
    {
        return fail(format!("read stdin: {e}"));
    }
    if input.len() as u64 > MAX_WORKER_INPUT {
        return fail("worker input too large".into());
    }
    // Validate the shape before handing it to JS.
    if let Err(e) = serde_json::from_str::<JscInput>(&input) {
        return fail(format!("invalid worker input: {e}"));
    }
    let handle = std::thread::Builder::new()
        .name("mchub-jsc-worker".into())
        .stack_size(JSC_THREAD_STACK)
        .spawn(move || run_ejs_blocking(&input, JSC_DEADLINE));
    let result = match handle {
        Ok(h) => h
            .join()
            .unwrap_or_else(|_| Err(YouTubeError::JscFailed("solver thread panicked".into()))),
        Err(e) => Err(YouTubeError::JscFailed(format!("spawn solver thread: {e}"))),
    };
    match result.and_then(|raw| {
        serde_json::from_str::<Value>(&raw)
            .map_err(|e| YouTubeError::JscFailed(format!("solver output: {e}")))
    }) {
        Ok(output) => WorkerReply {
            ok: true,
            output: Some(output),
            error: None,
        },
        Err(e) => fail(match e {
            YouTubeError::JscFailed(msg) => msg,
            other => other.to_string(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn on_big_stack<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        std::thread::Builder::new()
            .stack_size(JSC_THREAD_STACK)
            .spawn(f)
            .unwrap()
            .join()
            .unwrap()
    }

    #[test]
    fn ejs_bundles_load_and_expose_entrypoint() {
        let out = on_big_stack(|| {
            with_sandbox(JSC_DEADLINE, |ctx| {
                eval_script(&ctx, RUNTIME_POLYFILLS, "polyfills")?;
                eval_script(&ctx, EJS_LIB_JS, "lib")?;
                eval_script(&ctx, REQUIRE_SHIM, "shim")?;
                eval_script(&ctx, EJS_CORE_JS, "core")?;
                eval_script(&ctx, ENTRY_SHIM, "entry")?;
                let v: JsValue = ctx
                    .eval_with_options(
                        "[typeof __mchub_jsc, typeof lib.meriyah.parse, typeof lib.astring.generate]",
                        eval_options("probe.js"),
                    )
                    .catch(&ctx)
                    .map_err(|e| YouTubeError::JscFailed(describe(e)))?;
                stringify(&ctx, v)
            })
        })
        .unwrap();
        assert_eq!(out, r#"["function","function","function"]"#);
    }

    #[test]
    fn interrupt_deadline_stops_infinite_loops() {
        let started = Instant::now();
        let err = on_big_stack(|| run_script_with_limits("for(;;){}", Duration::from_millis(300)))
            .unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(
            err.to_string().contains("deadline") || err.to_string().contains("interrupt"),
            "{err}"
        );
    }

    #[test]
    fn memory_limit_is_enforced() {
        let err = on_big_stack(|| {
            run_script_with_limits(
                "var a=[]; for(var i=0;i<1e9;i++){ a.push('x'.repeat(1<<20) + i); } a.length",
                Duration::from_secs(30),
            )
        })
        .unwrap_err();
        assert!(
            err.to_string().to_ascii_lowercase().contains("memory"),
            "{err}"
        );
    }

    #[test]
    fn structured_clone_polyfill_deep_copies_and_rejects_functions() {
        let script = format!(
            "{RUNTIME_POLYFILLS}\n{}",
            r#"
            var src = { type: "Identifier", name: "a", loc: { start: { line: 1 } }, re: /x+/gi, m: new Map([["k", [1, 2]]]) };
            src.self = src;
            var c = structuredClone(src);
            var threw = "";
            try { structuredClone({ f: function () {} }); } catch (e) { threw = e.name; }
            JSON.stringify([
              c !== src, c.self === c, c.loc !== src.loc, c.loc.start.line,
              c.re instanceof RegExp && c.re.flags, c.m.get("k").length, c.m.get("k") !== src.m.get("k"), threw
            ])
            "#
        );
        let out = on_big_stack(move || run_script_with_limits(&script, JSC_DEADLINE)).unwrap();
        assert_eq!(
            out,
            r#""[true,true,true,1,\"gi\",2,true,\"DataCloneError\"]""#
        );
    }

    #[test]
    fn invalid_player_yields_error_not_panic() {
        let input = serde_json::to_string(&JscInput::Player {
            player: "function nope(){}".into(),
            requests: vec![super::super::ChallengeRequest {
                kind: super::super::ChallengeType::N,
                challenges: vec!["abc".into()],
            }],
            output_preprocessed: true,
        })
        .unwrap();
        let res = on_big_stack(move || run_ejs_blocking(&input, JSC_DEADLINE));
        match res {
            Err(YouTubeError::JscFailed(msg)) => assert!(!msg.is_empty()),
            Ok(raw) => {
                // EJS may also report per-request errors inside a result document.
                assert!(raw.contains("error"), "{raw}");
            }
            Err(other) => panic!("unexpected error {other:?}"),
        }
    }
}
