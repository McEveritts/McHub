#!/usr/bin/env python3
"""Post-build Trunk hook that:
1. Content-hashes JS bridge snippets under `snippets/` (updating imports in the
   app JS glue and `index.html`, plus SRI hashes) so bridges can be served
   `immutable` without 304 revalidation round-trips on repeat visits.
2. Safely minifies CSS and splits the Music stylesheet section into a separate
   content-hashed `mchub-music-<hash>.css` loaded lazily on Music routes/player
   activation, keeping the initial render-blocking stylesheet small.
3. Externalizes inline `<script>` blocks into content-hashed `boot-<hash>.js`
   files (strict `script-src 'self' 'wasm-unsafe-eval'` CSP).
4. Emits precompressed deterministic `.gz` (and, when brotli is available on
   release builds, `.br`) sidecars for eligible static assets.

`python3 scripts/finalize_dist.py --self-test` tests this script. It needs no build.
"""

from __future__ import annotations

import base64
import gzip
import hashlib
import os
import re
import shutil
import subprocess
import sys
import tempfile
from collections.abc import Callable
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

INLINE_MODULE_RE = re.compile(
    r"<script\b([^>]*)>(.*?)</script>",
    re.IGNORECASE | re.DOTALL,
)
LINK_TAG_RE = re.compile(r"<link\b[^>]*>", re.IGNORECASE)
HASHED_STEM_RE = re.compile(r"^(?P<prefix>.+)-(?P<hash>[0-9a-f]{16,64})$", re.IGNORECASE)
MAIN_CSS_LINK_RE = re.compile(
    r'<link\b[^>]*\brel=["\']stylesheet["\'][^>]*\bhref=["\']/(?P<name>mchub-[0-9a-f]{16,64}\.css)["\'][^>]*>',
    re.IGNORECASE,
)
MUSIC_CSS_META_RE = re.compile(
    r'\s*<meta\b[^>]*\bname=["\']mchub-music-css["\'][^>]*>',
    re.IGNORECASE,
)
CSS_TOKEN_RE = re.compile(
    r'"(?:\\.|[^"\\])*"|\'(?:\\.|[^\'\\])*\'|/\*.*?\*/',
    re.DOTALL,
)
MUSIC_CSS_SPLIT_MARKER = (
    "/* Shell bottom-stack clearance when the Music mini player is mounted */"
)

COMPRESSIBLE_SUFFIXES = frozenset(
    {".js", ".mjs", ".wasm", ".css", ".svg", ".html", ".json", ".webmanifest"}
)
MIN_COMPRESS_BYTES = 256
# Brotli takes longer for the app's WASM than for all other files together, so more threads would not
# make it faster.
COMPRESS_THREADS = 2


def _short_hash(payload: bytes) -> str:
    return hashlib.sha256(payload).hexdigest()[:16]


def _sri(payload: bytes) -> str:
    return "sha384-" + base64.b64encode(hashlib.sha384(payload).digest()).decode("ascii")


def _remove_sidecars(path: Path) -> None:
    for suffix in (".gz", ".br"):
        sidecar = path.with_name(f"{path.name}{suffix}")
        if sidecar.is_file() and not sidecar.is_symlink():
            sidecar.unlink(missing_ok=True)


def _update_link_href_and_sri(html: str, old_href: str, new_href: str, new_sri: str) -> str:
    """Updates href and integrity on <link> tags matching `old_href`."""

    def repl(match: re.Match[str]) -> str:
        tag = match.group(0)
        if f'href="{old_href}"' not in tag and f"href='{old_href}'" not in tag:
            return tag
        updated = tag.replace(f'href="{old_href}"', f'href="{new_href}"').replace(
            f"href='{old_href}'", f"href='{new_href}'"
        )
        if re.search(r'\bintegrity=["\'][^"\']*["\']', updated, re.IGNORECASE):
            updated = re.sub(
                r'\bintegrity=["\'][^"\']*["\']',
                f'integrity="{new_sri}"',
                updated,
                count=1,
                flags=re.IGNORECASE,
            )
        else:
            updated = updated[:-2] + f' integrity="{new_sri}"/>' if updated.endswith("/>") else updated[:-1] + f' integrity="{new_sri}">'
        return updated

    return LINK_TAG_RE.sub(repl, html)


def _hash_snippet_bridges(dist_dir: Path, html: str) -> tuple[str, int]:
    """Content-hashes JS bridges under `dist/snippets/` and rewrites glue/HTML references."""
    snippets_dir = dist_dir / "snippets"
    if not snippets_dir.is_dir() or snippets_dir.is_symlink():
        return html, 0

    renames: list[tuple[str, str]] = []
    for path in sorted(snippets_dir.rglob("*")):
        if path.is_symlink() or not path.is_file():
            continue
        if path.suffix.lower() not in (".js", ".mjs"):
            continue
        if HASHED_STEM_RE.match(path.stem):
            continue
        payload = path.read_bytes()
        new_name = f"{path.stem}-{_short_hash(payload)}{path.suffix}"
        new_path = path.with_name(new_name)
        old_rel = path.relative_to(dist_dir).as_posix()
        new_rel = new_path.relative_to(dist_dir).as_posix()
        _remove_sidecars(path)
        path.rename(new_path)
        renames.append((old_rel, new_rel))

    if not renames:
        return html, 0

    for old_rel, new_rel in renames:
        html = html.replace(f"/{old_rel}", f"/{new_rel}")

    # Rewrite ES module `import ... from` specifiers inside Trunk's root JS glue files without
    # altering WASM import-table object keys (which the `.wasm` binary looks up by unhashed path).
    for js_path in sorted(dist_dir.glob("*.js")):
        if js_path.is_symlink() or not js_path.is_file():
            continue
        raw_text = js_path.read_text(encoding="utf-8")
        updated_text = raw_text
        for old_rel, new_rel in renames:
            updated_text = re.sub(
                rf"(\bfrom\s*['\"](?:\./|/))({re.escape(old_rel)})(['\"])",
                rf"\g<1>{new_rel}\g<3>",
                updated_text,
            )
        if updated_text == raw_text:
            continue
        new_bytes = updated_text.encode("utf-8")
        new_sri = _sri(new_bytes)
        old_name = js_path.name
        stem_match = HASHED_STEM_RE.match(js_path.stem)
        if stem_match:
            new_name = f"{stem_match.group('prefix')}-{_short_hash(new_bytes)}{js_path.suffix}"
            new_path = js_path.with_name(new_name)
            _remove_sidecars(js_path)
            js_path.unlink()
            new_path.write_bytes(new_bytes)
        else:
            new_name = old_name
            js_path.write_bytes(new_bytes)
        html = _update_link_href_and_sri(html, f"/{old_name}", f"/{new_name}", new_sri)
        if new_name != old_name:
            html = html.replace(f"/{old_name}", f"/{new_name}")

    return html, len(renames)


def _minify_css_chunk(chunk: str) -> str:
    chunk = re.sub(r"\s+", " ", chunk)
    chunk = re.sub(r"\s*([{};,])\s*", r"\1", chunk)
    return chunk.replace(";}", "}")


def _minify_css(source: str) -> str:
    """Safely minifies CSS by removing comments and excess whitespace outside strings.

    Spaces inside quoted strings, `calc(...)`, `var(...)`, `url(...)`, and before pseudo-class
    colons (e.g. `div :first-child`) are preserved verbatim.
    """
    parts: list[tuple[bool, str]] = []
    pos = 0
    for match in CSS_TOKEN_RE.finditer(source):
        if match.start() > pos:
            parts.append((False, source[pos : match.start()]))
        token = match.group(0)
        if not token.startswith("/*"):
            parts.append((True, token))
        pos = match.end()
    if pos < len(source):
        parts.append((False, source[pos:]))

    # Merge adjacent non-string chunks (created when comments are removed) before minifying so
    # whitespace across stripped comments collapses cleanly without touching string literals.
    merged: list[tuple[bool, str]] = []
    for is_str, text in parts:
        if not is_str and merged and not merged[-1][0]:
            merged[-1] = (False, merged[-1][1] + text)
        else:
            merged.append((is_str, text))

    out = [text if is_str else _minify_css_chunk(text) for is_str, text in merged]
    return "".join(out).strip()


def _optimize_stylesheets(dist_dir: Path, html: str) -> tuple[str, bool]:
    """Minifies the main stylesheet and splits Music-only rules into a lazy stylesheet."""
    match = MAIN_CSS_LINK_RE.search(html)
    if not match:
        return html, False

    old_name = match.group("name")
    css_path = dist_dir / old_name
    if not css_path.is_file() or css_path.is_symlink():
        return html, False

    raw_css = css_path.read_text(encoding="utf-8")
    split_idx = raw_css.find(MUSIC_CSS_SPLIT_MARKER)
    already_split = bool(MUSIC_CSS_META_RE.search(html)) and any(
        p.is_file() and not p.is_symlink() for p in dist_dir.glob("mchub-music-*.css")
    )
    if split_idx != -1:
        core_raw = raw_css[:split_idx]
        music_raw = raw_css[split_idx:]
    elif already_split:
        core_raw = raw_css
        music_raw = None
    else:
        raise RuntimeError(
            f"missing Music CSS split marker {MUSIC_CSS_SPLIT_MARKER!r} in {css_path}"
        )

    core_bytes = (_minify_css(core_raw) + "\n").encode("utf-8")
    core_name = f"mchub-{_short_hash(core_bytes)}.css"
    core_path = dist_dir / core_name
    _remove_sidecars(css_path)
    if core_path != css_path:
        css_path.unlink()
    core_path.write_bytes(core_bytes)
    html = _update_link_href_and_sri(html, f"/{old_name}", f"/{core_name}", _sri(core_bytes))

    if music_raw is None:
        return html, False

    # Remove any old Music CSS meta tag / stale split files for idempotency.
    html = MUSIC_CSS_META_RE.sub("", html)
    for stale in dist_dir.glob("mchub-music-*.css"):
        if stale.is_file() and not stale.is_symlink():
            _remove_sidecars(stale)
            stale.unlink(missing_ok=True)

    music_bytes = (_minify_css(music_raw) + "\n").encode("utf-8")
    music_name = f"mchub-music-{_short_hash(music_bytes)}.css"
    music_sri = _sri(music_bytes)
    (dist_dir / music_name).write_bytes(music_bytes)

    meta_tag = (
        f'<meta name="mchub-music-css" content="/{music_name}" data-integrity="{music_sri}" />'
    )
    # Place before the first <script> so the boot script can read it synchronously on `/music*`.
    first_script = re.search(r"<script\b", html, re.IGNORECASE)
    if first_script:
        html = html[: first_script.start()] + meta_tag + "\n    " + html[first_script.start() :]
    elif "</head>" in html:
        html = html.replace("</head>", f"    {meta_tag}\n  </head>", 1)
    return html, True


def _resolve_brotli_compressor() -> tuple[Callable[[Path, bytes], bytes] | None, str]:
    try:
        import brotli  # type: ignore[import-not-found]
    except ImportError:
        brotli_bin = shutil.which("brotli")
        if brotli_bin is None:
            return None, "none"

        def _compress_cli(path: Path, _raw: bytes) -> bytes:
            return subprocess.run(
                [brotli_bin, "--best", "--stdout", "--", str(path)],
                check=True,
                stdout=subprocess.PIPE,
            ).stdout

        return _compress_cli, "cli"

    def _compress_module(_path: Path, raw: bytes) -> bytes:
        return brotli.compress(raw, quality=11)

    return _compress_module, "python"


def _write_or_remove_sidecar(sidecar: Path, compressed: bytes | None, raw_len: int) -> bool:
    if compressed is not None and len(compressed) < raw_len:
        if sidecar.is_symlink():
            sidecar.unlink()
        sidecar.write_bytes(compressed)
        return True
    if sidecar.is_file() and not sidecar.is_symlink():
        sidecar.unlink(missing_ok=True)
    return False


def _compressible_files(dist_dir: Path) -> list[Path]:
    """The files that get sidecars, the largest first."""
    files = []
    for root, dirnames, filenames in os.walk(dist_dir, followlinks=False):
        root_path = Path(root)
        dirnames[:] = sorted(
            d for d in dirnames if not d.startswith(".") and not (root_path / d).is_symlink()
        )
        for filename in sorted(filenames):
            if filename.startswith("."):
                continue
            path = root_path / filename
            if path.is_symlink() or not path.is_file():
                continue
            if path.suffix.lower() in COMPRESSIBLE_SUFFIXES:
                files.append(path)
    return sorted(files, key=lambda path: path.stat().st_size, reverse=True)


def _generate_sidecars(dist_dir: Path, quick: bool) -> tuple[int, int, str]:
    compress_br, br_backend = (None, "not wanted") if quick else _resolve_brotli_compressor()

    def compress(path: Path) -> tuple[bool, bool]:
        raw = path.read_bytes()
        gz_bytes = br_bytes = None
        if len(raw) >= MIN_COMPRESS_BYTES:
            gz_bytes = gzip.compress(raw, compresslevel=1 if quick else 9, mtime=0)
            br_bytes = compress_br(path, raw) if compress_br is not None else None
        return (
            _write_or_remove_sidecar(path.with_name(f"{path.name}.gz"), gz_bytes, len(raw)),
            _write_or_remove_sidecar(path.with_name(f"{path.name}.br"), br_bytes, len(raw)),
        )

    with ThreadPoolExecutor(COMPRESS_THREADS) as pool:
        written = list(pool.map(compress, _compressible_files(dist_dir)))
    return sum(gz for gz, _ in written), sum(br for _, br in written), br_backend


def main() -> int:
    dist_dir = Path(os.environ.get("TRUNK_STAGING_DIR") or "dist").resolve()
    index_path = dist_dir / "index.html"
    if not index_path.is_file():
        print(f"[finalize_dist] missing {index_path}", file=sys.stderr)
        return 1

    html = index_path.read_text(encoding="utf-8")
    html, bridges_hashed = _hash_snippet_bridges(dist_dir, html)
    try:
        html, music_css_split = _optimize_stylesheets(dist_dir, html)
    except RuntimeError as err:
        print(f"[finalize_dist] {err}", file=sys.stderr)
        return 1

    extracted = 0

    def replace_script(match: re.Match[str]) -> str:
        nonlocal extracted
        attrs, body = match.group(1), match.group(2)
        if re.search(r"\bsrc\s*=", attrs, re.IGNORECASE):
            return match.group(0)
        trimmed = body.strip()
        if not trimmed:
            return match.group(0)
        payload = (trimmed + "\n").encode("utf-8")
        short_hash = _short_hash(payload)
        sri = _sri(payload)
        filename = f"boot-{short_hash}.js"
        (dist_dir / filename).write_bytes(payload)
        extracted += 1
        attr_str = attrs.strip()
        prefix = f" {attr_str}" if attr_str else ""
        return f'<script{prefix} src="/{filename}" integrity="{sri}"></script>'

    updated = INLINE_MODULE_RE.sub(replace_script, html)
    if "<script" in updated:
        for m in INLINE_MODULE_RE.finditer(updated):
            if not re.search(r"\bsrc\s*=", m.group(1), re.IGNORECASE) and m.group(2).strip():
                print("[finalize_dist] inline <script> still remains!", file=sys.stderr)
                return 1

    index_path.write_text(updated, encoding="utf-8")
    extras = []
    if bridges_hashed:
        extras.append(f"hashed {bridges_hashed} bridge(s)")
    if music_css_split:
        extras.append("split music CSS")
    extra_suffix = f" ({', '.join(extras)})" if extras else ""
    print(f"[finalize_dist] externalized {extracted} inline script(s) in {index_path}{extra_suffix}")
    # Trunk says "debug" without --release. Nobody ships that bundle, so light compression will do. With
    # none at all the server would compress the large WASM file again for every page.
    quick = os.environ.get("TRUNK_PROFILE", "release") != "release"
    gz_written, br_written, br_backend = _generate_sidecars(dist_dir, quick)
    br_suffix = "" if br_backend != "none" else " (brotli unavailable)"
    print(
        f"[finalize_dist] wrote {gz_written} .gz and {br_written} .br sidecar(s) in {dist_dir}{br_suffix}"
    )
    return 0


def self_test() -> int:
    """Tests snippet hashing, CSS minification & splitting, script externalization, and sidecars."""
    # Verify CSS minification preserves strings, calc() operators, and descendant pseudo-classes.
    sample_css = (
        "/* leading comment */\n"
        ".a :first-child { content: \"a /* keep */ ; b\"; width: calc(100% - 8px); }\n"
        ".b { margin: 0; /* mid */ padding: 4px 8px; }\n"
    )
    minified = _minify_css(sample_css)
    assert "leading comment" not in minified and "mid" not in minified
    assert '.a :first-child{' in minified
    assert 'content: "a /* keep */ ; b"' in minified
    assert "calc(100% - 8px)" in minified
    assert "padding: 4px 8px}" in minified

    compress_br, _ = _resolve_brotli_compressor()
    with tempfile.TemporaryDirectory() as folder:
        dist = Path(folder)
        (dist / "player").mkdir()
        snippets_js = dist / "snippets" / "mchub-web-0123456789abcdef" / "js"
        snippets_js.mkdir(parents=True)
        bridge_src = "export function ping() { return 'pong'; }\n" * 20
        (snippets_js / "music-bridge.js").write_text(bridge_src, encoding="utf-8")
        glue_src = (
            "import { ping } from './snippets/mchub-web-0123456789abcdef/js/music-bridge.js';\n"
            "import * as import1 from \"./snippets/mchub-web-0123456789abcdef/js/music-bridge.js\";\n"
            "function __wbg_get_imports() {\n"
            "  return { './snippets/mchub-web-0123456789abcdef/js/music-bridge.js': import1 };\n"
            "}\n"
            "export default function init() { return [ping(), __wbg_get_imports()]; }\n"
        )
        (dist / "mchub-web-0123456789abcdef.js").write_text(glue_src, encoding="utf-8")
        css_src = (
            "/* core */\n.app { width: calc(100% - 4px); }\n"
            f"{MUSIC_CSS_SPLIT_MARKER}\n.mu-mini { '{' } display: flex; { '}' }\n"
        )
        (dist / "mchub-0123456789abcdef.css").write_text(css_src, encoding="utf-8")

        html_src = (
            "<!doctype html><html><head>"
            '<link rel="stylesheet" href="/mchub-0123456789abcdef.css" integrity="sha384-old"/>'
            '<link rel="modulepreload" href="/mchub-web-0123456789abcdef.js" crossorigin="anonymous" integrity="sha384-old">'
            '<link rel="modulepreload" href="/snippets/mchub-web-0123456789abcdef/js/music-bridge.js" crossorigin="anonymous" integrity="sha384-bridge">'
            "<script type='module'>import init from '/mchub-web-0123456789abcdef.js'; init();</script>"
            "</head><body></body></html>"
        )
        (dist / "index.html").write_text(html_src, encoding="utf-8")
        for number in range(1, 41):
            numbers = " ".join(str(number * i % 1009) for i in range(number**2))
            (dist / "player" / f"{number}.js").write_text(numbers, encoding="utf-8")
        (dist / "player" / "1.js.br").write_bytes(b"left from an earlier build")
        (dist / "noise.wasm").write_bytes(os.urandom(5000))  # Compressing would make it larger.
        (dist / "picture.png").write_bytes(b"\0" * 5000)

        env = {**os.environ, "TRUNK_STAGING_DIR": folder, "TRUNK_PROFILE": "release"}
        subprocess.run([sys.executable, __file__], env=env, check=True)

        # Verify bridge hashing, glue re-hashing, and Music CSS split.
        assert not (snippets_js / "music-bridge.js").exists()
        [hashed_bridge] = list(snippets_js.glob("music-bridge-*.js"))
        [hashed_glue] = list(dist.glob("mchub-web-*.js"))
        assert hashed_glue.name != "mchub-web-0123456789abcdef.js"
        glue_text = hashed_glue.read_text(encoding="utf-8")
        assert f"from './snippets/mchub-web-0123456789abcdef/js/{hashed_bridge.name}'" in glue_text
        assert f'from "./snippets/mchub-web-0123456789abcdef/js/{hashed_bridge.name}"' in glue_text
        assert "'./snippets/mchub-web-0123456789abcdef/js/music-bridge.js': import1" in glue_text
        [core_css] = [p for p in dist.glob("mchub-*.css") if not p.name.startswith("mchub-music-")]
        [music_css] = list(dist.glob("mchub-music-*.css"))
        assert ".mu-mini" not in core_css.read_text(encoding="utf-8")
        assert ".mu-mini" in music_css.read_text(encoding="utf-8")

        final_html = (dist / "index.html").read_text(encoding="utf-8")
        assert f"/{hashed_glue.name}" in final_html
        assert _sri(hashed_glue.read_bytes()) in final_html
        assert f"/{core_css.name}" in final_html
        assert _sri(core_css.read_bytes()) in final_html
        assert f'name="mchub-music-css" content="/{music_css.name}" data-integrity="{_sri(music_css.read_bytes())}"' in final_html
        assert f"/snippets/mchub-web-0123456789abcdef/js/{hashed_bridge.name}" in final_html
        [boot_js] = list(dist.glob("boot-*.js"))
        assert f"/{hashed_glue.name}" in boot_js.read_text(encoding="utf-8")

        found = {path: path.read_bytes() for path in dist.rglob("*") if path.is_file()}
        sidecars = {path: data for path, data in found.items() if path.suffix in (".gz", ".br")}
        expected = {}
        for path, raw in found.items():
            if path.suffix not in COMPRESSIBLE_SUFFIXES or len(raw) < MIN_COMPRESS_BYTES:
                continue
            alone = {".gz": gzip.compress(raw, compresslevel=9, mtime=0)}
            if compress_br is not None:
                alone[".br"] = compress_br(path, raw)
            for suffix, data in alone.items():
                if len(data) < len(raw):
                    expected[path.with_name(path.name + suffix)] = data
        assert len(expected) > 30
        assert sidecars == expected
        assert b"import init" not in found[dist / "index.html"]

        subprocess.run([sys.executable, __file__], env={**env, "TRUNK_PROFILE": "debug"}, check=True)
        page = dist / "player" / "40.js"
        light = gzip.compress(page.read_bytes(), compresslevel=1, mtime=0)
        assert page.with_name("40.js.gz").read_bytes() == light != sidecars[page.with_name("40.js.gz")]
        assert not list(dist.rglob("*.br"))

    # Verify a missing Music CSS split marker fails the build loudly instead of shipping unsplit.
    with tempfile.TemporaryDirectory() as bad_folder:
        bad_dist = Path(bad_folder)
        (bad_dist / "mchub-0123456789abcdef.css").write_text(".app { color: red; }\n", encoding="utf-8")
        (bad_dist / "index.html").write_text(
            '<!doctype html><html><head><link rel="stylesheet" href="/mchub-0123456789abcdef.css"/></head><body></body></html>',
            encoding="utf-8",
        )
        res = subprocess.run(
            [sys.executable, __file__],
            env={**os.environ, "TRUNK_STAGING_DIR": bad_folder, "TRUNK_PROFILE": "debug"},
            capture_output=True,
            text=True,
        )
        assert res.returncode != 0, "expected missing Music CSS split marker to fail"
        assert "missing Music CSS split marker" in res.stderr
    print("OK")
    return 0


if __name__ == "__main__":
    raise SystemExit(self_test() if sys.argv[1:] == ["--self-test"] else main())
