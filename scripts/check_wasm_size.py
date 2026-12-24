#!/usr/bin/env python3
"""Print the size of the web app's WASM and fail when it passes the limit.

Run it after `trunk build --release`:

    python3 scripts/check_wasm_size.py              # checks ./dist
    python3 scripts/check_wasm_size.py --self-test  # tests this script, no build needed

The limits live in scripts/wasm-size-limits.json. Only the app's own WASM is
measured: the player libraries under dist/player/ load on demand.

Exit codes: 0 within the limits, 1 over a limit, 2 could not measure.
"""

from __future__ import annotations

import argparse
import contextlib
import io
import json
import sys
import tempfile
import unittest
from pathlib import Path

LIMITS_PATH = Path(__file__).resolve().parent / "wasm-size-limits.json"
LIMITS_NAME = "scripts/wasm-size-limits.json"


class MeasureError(Exception):
    """The sizes or the limits could not be read."""


def load_limits(path: Path) -> dict[str, int]:
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError) as err:
        raise MeasureError(f"cannot read the limits in {path}: {err}") from err
    limits = {}
    for key in ("raw_bytes", "brotli_bytes"):
        value = data.get(key) if isinstance(data, dict) else None
        if type(value) is not int or value <= 0:
            raise MeasureError(f'{path} needs "{key}" as a whole number of bytes above zero')
        limits[key] = value
    return limits


def measure(dist: Path) -> tuple[str, dict[str, int]]:
    found = sorted(dist.glob("*_bg.wasm"))
    if len(found) != 1:
        names = ", ".join(path.name for path in found) or "none"
        raise MeasureError(
            f"expected one app WASM file in {dist}, found {names}. Run `trunk build --release` first."
        )
    wasm = found[0]
    brotli = wasm.with_name(f"{wasm.name}.br")
    if not brotli.is_file():
        raise MeasureError(
            f"{brotli.name} is missing, so the Brotli size is unknown. "
            "Install `brotli` on this machine and run `trunk build --release` again."
        )
    return wasm.name, {"raw_bytes": wasm.stat().st_size, "brotli_bytes": brotli.stat().st_size}


def megabytes(size: int) -> str:
    return f"{size / 1_000_000:.2f} MB"


def check(dist: Path, limits_path: Path) -> int:
    limits = load_limits(limits_path)
    name, sizes = measure(dist)

    print(f"Web app WASM size ({name})")
    for key, label in (("raw_bytes", "Raw"), ("brotli_bytes", "Brotli")):
        size, limit = sizes[key], limits[key]
        print(
            f"  {label:<7}{megabytes(size):>9} ({size:,} bytes), "
            f"{size / limit:.1%} of the {megabytes(limit)} limit"
        )

    over = [key for key in limits if sizes[key] > limits[key]]
    if not over:
        return 0

    print("\nFAILED: the web app's WASM is over its size limit.")
    for key in over:
        print(f'  "{key}" is {sizes[key]:,}, which is {sizes[key] - limits[key]:,} over {limits[key]:,}.')
    print(
        "\nIf you did not expect this, look for a new dependency or a large generated type.\n"
        "If the growth is on purpose, raise the limit in the same merge request:\n"
        f"  1. In {LIMITS_NAME}, set each value named above higher than the new size,\n"
        "     with some room for the next changes.\n"
        "  2. Say in the merge request what the extra size is for."
    )
    return 1


class SelfTest(unittest.TestCase):
    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dist = Path(tmp.name) / "dist"
        self.dist.mkdir()
        self.limits = Path(tmp.name) / "limits.json"
        self.limits.write_text('{"raw_bytes": 1000, "brotli_bytes": 300}', encoding="utf-8")

    def write_app(self, raw: int, brotli: int | None, name: str = "mchub-web-0123abcd_bg.wasm") -> None:
        (self.dist / name).write_bytes(b"\0" * raw)
        if brotli is not None:
            (self.dist / f"{name}.br").write_bytes(b"\0" * brotli)

    def run_check(self) -> tuple[int, str]:
        output = io.StringIO()
        with contextlib.redirect_stdout(output), contextlib.redirect_stderr(output):
            code = main([str(self.dist), "--limits", str(self.limits)])
        return code, output.getvalue()

    def test_passes_at_the_limit_and_prints_both_sizes(self) -> None:
        self.write_app(1000, 300)
        code, output = self.run_check()
        self.assertEqual(code, 0, output)
        self.assertIn("(1,000 bytes)", output)
        self.assertIn("(300 bytes)", output)

    def test_fails_one_byte_over_the_raw_limit(self) -> None:
        self.write_app(1001, 300)
        code, output = self.run_check()
        self.assertEqual(code, 1, output)
        self.assertIn('"raw_bytes" is 1,001, which is 1 over 1,000', output)
        self.assertNotIn('"brotli_bytes" is', output)
        self.assertIn(LIMITS_NAME, output)

    def test_fails_one_byte_over_the_brotli_limit(self) -> None:
        self.write_app(1000, 301)
        code, output = self.run_check()
        self.assertEqual(code, 1, output)
        self.assertIn('"brotli_bytes" is 301, which is 1 over 300', output)
        self.assertNotIn('"raw_bytes" is', output)

    def test_ignores_player_libraries(self) -> None:
        self.write_app(1000, 300)
        vendor = self.dist / "player" / "vendor"
        vendor.mkdir(parents=True)
        (vendor / "libbitsub_bg.wasm").write_bytes(b"\0" * 5000)
        self.assertEqual(self.run_check()[0], 0)

    def test_missing_build_is_not_a_pass(self) -> None:
        self.assertEqual(self.run_check()[0], 2)

    def test_two_app_files_are_not_a_pass(self) -> None:
        self.write_app(10, 3)
        self.write_app(10, 3, name="mchub-web-4567cdef_bg.wasm")
        self.assertEqual(self.run_check()[0], 2)

    def test_missing_brotli_file_is_not_a_pass(self) -> None:
        self.write_app(10, None)
        code, output = self.run_check()
        self.assertEqual(code, 2, output)
        self.assertIn("Install `brotli`", output)

    def test_bad_limits_are_not_a_pass(self) -> None:
        self.write_app(10, 3)
        for text in ("", "[]", '{"raw_bytes": 1000}', '{"raw_bytes": "1000", "brotli_bytes": 300}'):
            with self.subTest(text=text):
                self.limits.write_text(text, encoding="utf-8")
                self.assertEqual(self.run_check()[0], 2)

    def test_committed_limits_are_valid(self) -> None:
        load_limits(LIMITS_PATH)


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description="Check the size of the web app's WASM.")
    parser.add_argument("dist", nargs="?", type=Path, default=Path("dist"), help="build output folder")
    parser.add_argument("--limits", type=Path, default=LIMITS_PATH, help="limits file")
    parser.add_argument("--self-test", action="store_true", help="test this script and exit")
    args = parser.parse_args(argv)
    if args.self_test:
        suite = unittest.defaultTestLoader.loadTestsFromTestCase(SelfTest)
        return 0 if unittest.TextTestRunner().run(suite).wasSuccessful() else 1
    try:
        return check(args.dist, args.limits)
    except MeasureError as err:
        print(f"WASM size check could not run: {err}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
