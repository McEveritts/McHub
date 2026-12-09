#!/usr/bin/env python3
"""Generate anti-aliased PWA PNG icons matching public/icon.svg using pure Python stdlib."""

from __future__ import annotations

import math
import struct
import zlib
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
PUBLIC_DIR = ROOT / "public"
ICONS_DIR = PUBLIC_DIR / "icons"

BG_RGB = (0x58, 0x56, 0xEB)
FG_RGB = (0xFF, 0xFF, 0xFF)
DOT_RGB = (0xC7, 0xD2, 0xFE)


def clamp(v: float, lo: float, hi: float) -> float:
    return lo if v < lo else hi if v > hi else v


def dist_segment(px: float, py: float, ax: float, ay: float, bx: float, by: float) -> float:
    vx = bx - ax
    vy = by - ay
    wx = px - ax
    wy = py - ay
    vv = vx * vx + vy * vy
    if vv <= 1e-12:
        return math.hypot(wx, wy)
    t = clamp((wx * vx + wy * vy) / vv, 0.0, 1.0)
    dx = px - (ax + t * vx)
    dy = py - (ay + t * vy)
    return math.hypot(dx, dy)


def sd_rounded_rect(px: float, py: float, cx: float, cy: float, half_w: float, half_h: float, r: float) -> float:
    qx = abs(px - cx) - (half_w - r)
    qy = abs(py - cy) - (half_h - r)
    ox = max(qx, 0.0)
    oy = max(qy, 0.0)
    return math.hypot(ox, oy) + min(max(qx, qy), 0.0) - r


def blend(dst: tuple[float, float, float], src: tuple[int, int, int], alpha: float) -> tuple[float, float, float]:
    a = clamp(alpha, 0.0, 1.0)
    inv = 1.0 - a
    return (
        dst[0] * inv + src[0] * a,
        dst[1] * inv + src[1] * a,
        dst[2] * inv + src[2] * a,
    )


def render_icon(size: int, rounded: bool, safe_scale: float) -> bytes:
    """Render an RGBA PNG icon at `size`x`size` with 4x4 subpixel supersampling."""
    samples = 4
    inv_samples = 1.0 / (samples * samples)
    aa = 64.0 / (size * 1.1)

    # Geometry in 64x64 viewBox space (scaled around center (32, 32) by safe_scale)
    def map_pt(x: float, y: float) -> tuple[float, float]:
        return (32.0 + (x - 32.0) * safe_scale, 32.0 + (y - 32.0) * safe_scale)

    p0 = map_pt(16.0, 45.0)
    p1 = map_pt(16.0, 20.5)
    p2 = map_pt(32.0, 31.2)
    p3 = map_pt(48.0, 20.5)
    p4 = map_pt(48.0, 45.0)
    dot_c = map_pt(32.0, 44.0)
    stroke_r = 2.5 * safe_scale
    dot_r = 3.5 * safe_scale

    raw = bytearray()
    for py in range(size):
        raw.append(0)  # PNG filter type 0 (None)
        for px in range(size):
            acc_r = 0.0
            acc_g = 0.0
            acc_b = 0.0
            acc_a = 0.0

            for sy in range(samples):
                vy = (py + (sy + 0.5) / samples) * (64.0 / size)
                for sx in range(samples):
                    vx = (px + (sx + 0.5) / samples) * (64.0 / size)

                    if rounded:
                        d_bg = sd_rounded_rect(vx, vy, 32.0, 32.0, 32.0, 32.0, 14.0)
                        bg_alpha = clamp(0.5 - d_bg / aa, 0.0, 1.0)
                    else:
                        bg_alpha = 1.0

                    if bg_alpha <= 0.0:
                        continue

                    d_m = min(
                        dist_segment(vx, vy, p0[0], p0[1], p1[0], p1[1]),
                        dist_segment(vx, vy, p1[0], p1[1], p2[0], p2[1]),
                        dist_segment(vx, vy, p2[0], p2[1], p3[0], p3[1]),
                        dist_segment(vx, vy, p3[0], p3[1], p4[0], p4[1]),
                    ) - stroke_r
                    m_alpha = clamp(0.5 - d_m / aa, 0.0, 1.0)

                    d_dot = math.hypot(vx - dot_c[0], vy - dot_c[1]) - dot_r
                    dot_alpha = clamp(0.5 - d_dot / aa, 0.0, 1.0)

                    col = (float(BG_RGB[0]), float(BG_RGB[1]), float(BG_RGB[2]))
                    if m_alpha > 0.0:
                        col = blend(col, FG_RGB, m_alpha)
                    if dot_alpha > 0.0:
                        col = blend(col, DOT_RGB, dot_alpha)

                    acc_r += col[0] * bg_alpha
                    acc_g += col[1] * bg_alpha
                    acc_b += col[2] * bg_alpha
                    acc_a += bg_alpha

            a_norm = acc_a * inv_samples
            if a_norm > 1e-6:
                r = int(round(clamp(acc_r * inv_samples / a_norm, 0.0, 255.0)))
                g = int(round(clamp(acc_g * inv_samples / a_norm, 0.0, 255.0)))
                b = int(round(clamp(acc_b * inv_samples / a_norm, 0.0, 255.0)))
                a = int(round(clamp(a_norm * 255.0, 0.0, 255.0)))
            else:
                r = g = b = a = 0
            raw.extend((r, g, b, a))

    return encode_png(size, size, bytes(raw))


def png_chunk(chunk_type: bytes, data: bytes) -> bytes:
    header_plus_data = chunk_type + data
    crc = zlib.crc32(header_plus_data) & 0xFFFFFFFF
    return struct.pack(">I", len(data)) + header_plus_data + struct.pack(">I", crc)


def encode_png(width: int, height: int, raw_rgba_rows: bytes) -> bytes:
    ihdr = struct.pack(">IIBBBBB", width, height, 8, 6, 0, 0, 0)
    idat = zlib.compress(raw_rgba_rows, level=9)
    return b"\x89PNG\r\n\x1a\n" + png_chunk(b"IHDR", ihdr) + png_chunk(b"IDAT", idat) + png_chunk(b"IEND", b"")


def main() -> int:
    ICONS_DIR.mkdir(parents=True, exist_ok=True)
    targets = [
        (PUBLIC_DIR / "apple-touch-icon.png", 180, False, 0.92),
        (ICONS_DIR / "icon-192.png", 192, True, 1.0),
        (ICONS_DIR / "icon-512.png", 512, True, 1.0),
        (ICONS_DIR / "icon-maskable-512.png", 512, False, 0.76),
    ]
    for path, size, rounded, scale in targets:
        png = render_icon(size, rounded=rounded, safe_scale=scale)
        path.write_bytes(png)
        print(f"Wrote {path.relative_to(ROOT)} ({size}x{size}, {len(png)} bytes)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
