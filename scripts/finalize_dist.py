#!/usr/bin/env python3
"""Post-build Trunk hook that externalizes inline <script type="module"> blocks
into content-hashed .js files so dist/index.html complies with strict
`script-src 'self' 'wasm-unsafe-eval'` CSP without 'unsafe-inline'.
"""

from __future__ import annotations

import base64
import hashlib
import os
import re
import sys
from pathlib import Path

INLINE_MODULE_RE = re.compile(
    r"<script\b([^>]*)>(.*?)</script>",
    re.IGNORECASE | re.DOTALL,
)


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
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
