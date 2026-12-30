#!/usr/bin/env python3
"""Post-build Trunk hook that externalizes inline <script type="module"> blocks
into content-hashed .js files (so dist/index.html complies with strict
`script-src 'self' 'wasm-unsafe-eval'` CSP without 'unsafe-inline') and emits
precompressed deterministic `.gz` (and, when brotli is available, `.br`)
sidecars for eligible static assets.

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

COMPRESSIBLE_SUFFIXES = frozenset(
    {".js", ".mjs", ".wasm", ".css", ".svg", ".html", ".json", ".webmanifest"}
)
MIN_COMPRESS_BYTES = 256
# Brotli takes longer for the app's WASM than for all other files together, so more threads would not
# make it faster.
COMPRESS_THREADS = 2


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
        short_hash = hashlib.sha256(payload).hexdigest()[:16]
        sri = base64.b64encode(hashlib.sha384(payload).digest()).decode("ascii")
        filename = f"boot-{short_hash}.js"
        (dist_dir / filename).write_bytes(payload)
        extracted += 1
        attr_str = attrs.strip()
        prefix = f" {attr_str}" if attr_str else ""
        return f'<script{prefix} src="/{filename}" integrity="sha384-{sri}"></script>'

    updated = INLINE_MODULE_RE.sub(replace_script, html)
    if "<script" in updated:
        for m in INLINE_MODULE_RE.finditer(updated):
            if not re.search(r"\bsrc\s*=", m.group(1), re.IGNORECASE) and m.group(2).strip():
                print("[finalize_dist] inline <script> still remains!", file=sys.stderr)
                return 1

    index_path.write_text(updated, encoding="utf-8")
    print(f"[finalize_dist] externalized {extracted} inline script(s) in {index_path}")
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
    """Check that files compressed side by side are the same as files compressed one at a time.

    And that a build without --release gets light .gz files only.
    """
    compress_br, _ = _resolve_brotli_compressor()
    with tempfile.TemporaryDirectory() as folder:
        dist = Path(folder)
        (dist / "player").mkdir()
        inline = "<script type='module'>" + "start();\n" * 99 + "</script>"
        (dist / "index.html").write_text(inline, encoding="utf-8")
        for number in range(1, 41):
            numbers = " ".join(str(number * i % 1009) for i in range(number**2))
            (dist / "player" / f"{number}.js").write_text(numbers, encoding="utf-8")
        (dist / "player" / "1.js.br").write_bytes(b"left from an earlier build")
        (dist / "noise.wasm").write_bytes(os.urandom(5000))  # Compressing would make it larger.
        (dist / "picture.png").write_bytes(b"\0" * 5000)

        env = {**os.environ, "TRUNK_STAGING_DIR": folder, "TRUNK_PROFILE": "release"}
        subprocess.run([sys.executable, __file__], env=env, check=True)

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
        assert b"start();" not in found[dist / "index.html"]

        subprocess.run([sys.executable, __file__], env={**env, "TRUNK_PROFILE": "debug"}, check=True)
        page = dist / "player" / "40.js"
        light = gzip.compress(page.read_bytes(), compresslevel=1, mtime=0)
        assert page.with_name("40.js.gz").read_bytes() == light != sidecars[page.with_name("40.js.gz")]
        assert not list(dist.rglob("*.br"))
    print("OK")
    return 0


if __name__ == "__main__":
    raise SystemExit(self_test() if sys.argv[1:] == ["--self-test"] else main())
