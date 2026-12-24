#!/usr/bin/env python3
"""Generate 100% synthetic MIT-safe demo assets for McHub's demo mode."""
import json
import os
import shlex
import subprocess
import sys

# Configure via environment variables; defaults use tools on PATH and write next to the repo's
# embedded copies so the output can be reviewed before replacing them.
FFMPEG = os.environ.get("FFMPEG", "ffmpeg")
FFPROBE = os.environ.get("FFPROBE", "ffprobe")
OUT_DIR = os.path.abspath(
    os.environ.get(
        "MCHUB_DEMO_ASSETS_OUT",
        os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "target", "demo-player-assets"),
    )
)
FONT_SANS = os.environ.get("DEMO_FONT", "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf")


def portable_cmd(cmd):
    """Render a command for the manifest without machine-specific absolute paths."""
    out_prefix = os.path.abspath(OUT_DIR) + os.sep
    parts = []
    for part in cmd:
        text = str(part)
        if text in (FFMPEG, FFPROBE):
            text = os.path.basename(text)
        parts.append(text.replace(out_prefix, ""))
    return shlex.join(parts)


TICKS_PER_SEC = 10_000_000

DURATION_SEC = 45.0
MAX_MP4_BYTES = 1_200_000
MAX_TRICKPLAY_BYTES = 250_000

CHAPTERS = [
    {"name": "Cold Open", "start_seconds": 0.0, "end_seconds": 3.0},
    {"name": "Intro", "start_seconds": 3.0, "end_seconds": 12.0},
    {"name": "Feature Preview", "start_seconds": 12.0, "end_seconds": 38.0},
    {"name": "Outro", "start_seconds": 38.0, "end_seconds": 45.0},
]

CUES = [
    (1.0, 3.0, "Welcome to the McHub native video player demo."),
    (3.5, 7.5, "Intro sequence — try clicking Skip Intro."),
    (8.0, 11.8, "All video, audio, and thumbnails are 100% synthetic."),
    (13.0, 17.5, "Encoded as H.264 640x360 at 24 fps with 2-second keyframes."),
    (18.5, 23.0, "Scrub the timeline to preview the 320px trickplay sheet."),
    (24.0, 28.5, "Switch between plain WebVTT, TrackEvents JSON, and styled ASS."),
    (29.5, 34.0, "Chapters mark the cold open, intro, preview, and outro."),
    (34.5, 37.8, "Audio plays a calm harmonic stereo chord at 96 kb/s AAC."),
    (38.5, 44.2, "Outro sequence — ready for next-episode navigation."),
]


def fmt_vtt(sec: float) -> str:
    ms = int(round(sec * 1000))
    h, rem = divmod(ms, 3_600_000)
    m, rem = divmod(rem, 60_000)
    s, ms = divmod(rem, 1000)
    return f"{h:02d}:{m:02d}:{s:02d}.{ms:03d}"


def fmt_ass(sec: float) -> str:
    cs = int(round(sec * 100))
    h, rem = divmod(cs, 360_000)
    m, rem = divmod(rem, 6_000)
    s, cs = divmod(rem, 100)
    return f"{h:d}:{m:02d}:{s:02d}.{cs:02d}"


def write_subtitles() -> None:
    vtt_lines = ["WEBVTT", ""]
    for idx, (s, e, text) in enumerate(CUES, 1):
        vtt_lines.append(str(idx))
        vtt_lines.append(f"{fmt_vtt(s)} --> {fmt_vtt(e)}")
        vtt_lines.append(text)
        vtt_lines.append("")
    with open(os.path.join(OUT_DIR, "demo.en.vtt"), "w", encoding="utf-8") as f:
        f.write("\n".join(vtt_lines))

    ass_lines = [
        "[Script Info]",
        "Title: McHub Demo Styled Subtitles",
        "ScriptType: v4.00+",
        "PlayResX: 640",
        "PlayResY: 360",
        "ScaledBorderAndShadow: yes",
        "WrapStyle: 0",
        "",
        "[V4+ Styles]",
        "Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding",
        "Style: Default,DejaVu Sans,22,&H00FFFFFF,&H0000FFFF,&H00181C24,&H96000000,0,0,0,0,100,100,0,0,1,1.8,1,2,24,24,20,1",
        "Style: Banner,DejaVu Sans,18,&H00FFE082,&H00FFFFFF,&H0026180A,&HB4101622,-1,0,0,0,103,100,1,0,3,4,0,8,20,20,14,1",
        "",
        "[Events]",
        "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text",
        "Dialogue: 1,0:00:00.80,0:00:03.00,Banner,Tag,0,0,0,,{\\an8\\fad(250,250)}MCHUB DEMO — STYLED ASS",
        f"Dialogue: 0,{fmt_ass(1.0)},{fmt_ass(3.0)},Default,Narrator,0,0,0,,{{\\fad(200,200)}}Welcome to the {{\\c&H0080E5FF&}}McHub{{\\c}} native video player demo.",
        f"Dialogue: 1,{fmt_ass(3.2)},{fmt_ass(11.8)},Banner,Tag,0,0,0,,{{\\pos(320,38)\\c&H0066F0FF&\\3c&H00142436&\\fad(300,300)}}CHAPTER: INTRO (00:03 – 00:12)",
        f"Dialogue: 0,{fmt_ass(3.5)},{fmt_ass(7.5)},Default,Narrator,0,0,0,,Intro sequence — try clicking {{\\b1\\c&H007CFFB2&}}Skip Intro{{\\b0\\c}}.",
        f"Dialogue: 0,{fmt_ass(8.0)},{fmt_ass(11.8)},Default,Narrator,0,0,0,,All video, audio, and thumbnails are 100% synthetic.",
        f"Dialogue: 0,{fmt_ass(13.0)},{fmt_ass(17.5)},Default,Narrator,0,0,0,,Encoded as H.264 640x360 at 24 fps with {{\\c&H00FFCC80&}}2-second keyframes{{\\c}}.",
        f"Dialogue: 0,{fmt_ass(18.5)},{fmt_ass(23.0)},Default,Narrator,0,0,0,,{{\\pos(320,318)\\fad(250,250)}}Scrub the timeline to preview the 320px trickplay sheet.",
        f"Dialogue: 0,{fmt_ass(24.0)},{fmt_ass(28.5)},Default,Narrator,0,0,0,,Switch between plain {{\\c&H00E0E0E0&}}WebVTT{{\\c}}, JSON, and {{\\c&H00FF9CE3&}}styled ASS{{\\c}}.",
        f"Dialogue: 0,{fmt_ass(29.5)},{fmt_ass(34.0)},Default,Narrator,0,0,0,,Chapters mark the cold open, intro, preview, and outro.",
        f"Dialogue: 0,{fmt_ass(34.5)},{fmt_ass(37.8)},Default,Narrator,0,0,0,,Audio plays a calm harmonic stereo chord at 96 kb/s AAC.",
        f"Dialogue: 1,{fmt_ass(38.0)},{fmt_ass(44.5)},Banner,Tag,0,0,0,,{{\\an8\\c&H00D4A5FF&\\fad(300,400)}}CHAPTER: OUTRO (00:38 – 00:45)",
        f"Dialogue: 0,{fmt_ass(38.5)},{fmt_ass(44.2)},Default,Narrator,0,0,0,,{{\\fad(250,450)}}Outro sequence — ready for next-episode navigation.",
        "",
    ]
    with open(os.path.join(OUT_DIR, "demo.styled.ass"), "w", encoding="utf-8") as f:
        f.write("\n".join(ass_lines))

    track_events = {
        "TrackEvents": [
            {
                "Id": str(idx),
                "Text": text,
                "StartPositionTicks": int(round(s * TICKS_PER_SEC)),
                "EndPositionTicks": int(round(e * TICKS_PER_SEC)),
            }
            for idx, (s, e, text) in enumerate(CUES, 1)
        ]
    }
    with open(os.path.join(OUT_DIR, "demo.en.tracks.json"), "w", encoding="utf-8") as f:
        json.dump(track_events, f, indent=2)
        f.write("\n")


def live_commands(mp4_path: str) -> dict:
    """One small fragmented file per track that the demo broadcast repeats for ever.

    24 s hold a whole number of video frames and of AAC frames, so the end meets the beginning.
    Every fragment lasts 4 s and starts with a keyframe.
    """
    cut = [FFMPEG, "-hide_banner", "-loglevel", "error", "-y", "-ss", "14", "-t", "24", "-i", mp4_path]
    bare = ["-dn", "-map_metadata", "-1", "-map_chapters", "-1", "-use_editlist", "0", "-bitexact"]
    return {
        "demo-live-video.mp4": [
            *cut, "-map", "0:v:0", *bare,
            "-c:v", "libx264", "-profile:v", "high", "-level", "3.1", "-pix_fmt", "yuv420p",
            "-preset", "veryslow", "-crf", "36", "-bf", "0",
            "-g", "96", "-keyint_min", "96", "-sc_threshold", "0",
            "-movflags", "+frag_keyframe+empty_moov+default_base_moof",
            os.path.join(OUT_DIR, "demo-live-video.mp4"),
        ],
        "demo-live-audio.mp4": [
            *cut, "-map", "0:a:0", *bare,
            "-c:a", "aac", "-b:a", "32k", "-ac", "1", "-ar", "48000",
            "-frag_duration", "4000000", "-movflags", "+empty_moov+default_base_moof",
            os.path.join(OUT_DIR, "demo-live-audio.mp4"),
        ],
    }


def main() -> None:
    os.makedirs(OUT_DIR, exist_ok=True)
    meta_path = os.path.join(OUT_DIR, "_chapters.ffmeta")
    mp4_path = os.path.join(OUT_DIR, "demo.mp4")
    tp_path = os.path.join(OUT_DIR, "demo-trickplay-320.jpg")

    meta_lines = [";FFMETADATA1", "title=McHub Demo", "comment=100% synthetic MIT-licensed player demo asset"]
    for ch in CHAPTERS:
        meta_lines.extend([
            "[CHAPTER]",
            "TIMEBASE=1/1000",
            f"START={int(round(ch['start_seconds'] * 1000))}",
            f"END={int(round(ch['end_seconds'] * 1000))}",
            f"title={ch['name']}",
        ])
    with open(meta_path, "w", encoding="utf-8") as f:
        f.write("\n".join(meta_lines) + "\n")

    # Calm animated low-frequency diagonal gradient (smooth, pleasant, compresses very efficiently).
    # Each channel is clipped: an unclipped negative red value wraps to bright red and paints a
    # jagged pink blob into the top-left corner.
    #
    # The card keeps the player's overlay zones clear: the title pills along the top edge, the
    # centred transport (a single button on desktop, a full-width row of buttons on phones, about
    # y 126-235 here), Skip intro and the control dock along the bottom. So the chapter tag and the
    # title sit above that band and the running timecode below it.
    vf = (
        "geq="
        "r='clip(36+28*sin(2*PI*(X/W*0.7+T/15))+14*cos(2*PI*(Y/H*0.5-T/22)),0,255)':"
        "g='clip(58+34*sin(2*PI*(X/W*0.5+Y/H*0.6+T/18+0.25)),0,255)':"
        "b='clip(102+48*cos(2*PI*(Y/H*0.7-X/W*0.4+T/20)),0,255)',"
        "scale=640:360:flags=bicubic,format=yuv420p,"
        "drawbox=x=0:y=0:w=iw:h=ih:color=0x14304d@0.35:t=fill:enable='between(t,3,12)',"
        "drawbox=x=0:y=0:w=iw:h=ih:color=0x2d1b46@0.38:t=fill:enable='between(t,38,45)',"
        f"drawtext=fontfile={FONT_SANS}:text='INTRO':x=(w-text_w)/2:y=44:fontsize=16:fontcolor=0xffe082:box=1:boxcolor=black@0.45:boxborderw=6:enable='between(t,3,12)',"
        f"drawtext=fontfile={FONT_SANS}:text='OUTRO':x=(w-text_w)/2:y=44:fontsize=16:fontcolor=0xd4a5ff:box=1:boxcolor=black@0.45:boxborderw=6:enable='between(t,38,45)',"
        f"drawtext=fontfile={FONT_SANS}:text='McHub Demo':x=(w-text_w)/2:y=76:fontsize=40:fontcolor=white:box=1:boxcolor=black@0.38:boxborderw=10,"
        # The expanded timecode measures 12 px wider than its glyphs, all on the left: shift it
        # 6 px and pad its box unevenly so both the digits and the box are centred.
        f"drawtext=fontfile={FONT_SANS}:text='%{{pts\\:hms}}':x=(w-text_w)/2-6:y=252:fontsize=34:fontcolor=0x80e5ff:box=1:boxcolor=black@0.38:boxborderw=10|16|10|4"
    )
    # Warm calm Cmaj7 ambient stereo pad (~96 kb/s AAC-LC)
    af = (
        "aevalsrc="
        "0.055*sin(2*PI*261.63*t)+0.04*sin(2*PI*329.63*t)*(0.75+0.25*sin(2*PI*0.11*t))+0.03*sin(2*PI*392.00*t)+0.02*sin(2*PI*493.88*t)|"
        "0.055*sin(2*PI*261.63*t)+0.04*sin(2*PI*329.63*t)*(0.75+0.25*cos(2*PI*0.11*t))+0.03*sin(2*PI*392.50*t)+0.02*sin(2*PI*493.88*t)"
        ":s=48000:d=45"
    )
    encode_cmd = [
        FFMPEG, "-hide_banner", "-loglevel", "error", "-y",
        "-f", "lavfi", "-i", "color=c=0x1b2a4a:s=160x90:r=24:d=45",
        "-f", "lavfi", "-i", af,
        "-i", meta_path,
        "-map", "0:v:0", "-map", "1:a:0", "-map_metadata", "2", "-map_chapters", "2",
        "-vf", vf,
        "-af", "afade=t=in:st=0:d=1.5,afade=t=out:st=43:d=2",
        "-c:v", "libx264", "-preset", "medium", "-profile:v", "high", "-level:v", "3.1",
        "-pix_fmt", "yuv420p", "-b:v", "80k", "-maxrate", "110k", "-bufsize", "220k",
        "-g", "48", "-keyint_min", "48", "-sc_threshold", "0",
        "-c:a", "aac", "-profile:a", "aac_low", "-ac", "2", "-ar", "48000", "-b:a", "96k",
        "-metadata:s:a:0", "language=eng", "-metadata:s:a:0", "title=Stereo",
        "-movflags", "+faststart",
        mp4_path,
    ]
    subprocess.run(encode_cmd, check=True)
    os.remove(meta_path)

    # Generate 320x180 trickplay tile sheet sampled strictly every 2 seconds (t=0,2,...,44 -> 23 frames, 5x5 grid)
    tp_cmd = [
        FFMPEG, "-hide_banner", "-loglevel", "error", "-y",
        "-i", mp4_path,
        "-vf", "select='isnan(prev_selected_t)+gte(t-prev_selected_t,2-0.001)',scale=320:180,tile=5x5",
        "-fps_mode", "vfr",
        "-frames:v", "1",
        "-q:v", "6",
        tp_path,
    ]
    subprocess.run(tp_cmd, check=True)

    # If tile JPEG somehow exceeds 250 KB, adjust quality cleanly
    q = 6
    while os.path.getsize(tp_path) > MAX_TRICKPLAY_BYTES and q < 20:
        q += 2
        tp_cmd[tp_cmd.index("-q:v") + 1] = str(q)
        subprocess.run(tp_cmd, check=True)

    write_subtitles()

    live_cmds = live_commands(mp4_path)
    for cmd in live_cmds.values():
        subprocess.run(cmd, check=True)

    mp4_size = os.path.getsize(mp4_path)
    tp_size = os.path.getsize(tp_path)
    if mp4_size > MAX_MP4_BYTES:
        raise RuntimeError(f"demo.mp4 too large: {mp4_size} > {MAX_MP4_BYTES}")
    if tp_size > MAX_TRICKPLAY_BYTES:
        raise RuntimeError(f"demo-trickplay-320.jpg too large: {tp_size} > {MAX_TRICKPLAY_BYTES}")

    # Probe exact frame count of the 2-second selection & actual duration
    probe = json.loads(
        subprocess.check_output(
            [FFPROBE, "-v", "quiet", "-print_format", "json", "-show_format", "-show_streams", "-show_chapters", mp4_path],
            text=True,
        )
    )
    actual_dur = float(probe["format"]["duration"])
    tp_probe = json.loads(
        subprocess.check_output(
            [FFPROBE, "-v", "quiet", "-print_format", "json", "-show_streams", tp_path],
            text=True,
        )
    )["streams"][0]

    file_names = [
        "demo.mp4",
        "demo.en.vtt",
        "demo.styled.ass",
        "demo.en.tracks.json",
        "demo-trickplay-320.jpg",
        *live_cmds,
    ]
    sizes = {name: os.path.getsize(os.path.join(OUT_DIR, name)) for name in file_names}

    manifest = {
        "title": "McHub Demo",
        "license": "MIT (100% synthetic generated assets)",
        "durationSeconds": round(actual_dur, 3),
        "durationTicks": int(round(actual_dur * TICKS_PER_SEC)),
        "keyframeIntervalSeconds": 2,
        "chapters": [
            {
                "Name": ch["name"],
                "StartSeconds": ch["start_seconds"],
                "EndSeconds": ch["end_seconds"],
                "StartPositionTicks": int(round(ch["start_seconds"] * TICKS_PER_SEC)),
                "EndPositionTicks": int(round(ch["end_seconds"] * TICKS_PER_SEC)),
            }
            for ch in CHAPTERS
        ],
        "suggestedMediaSegments": [
            {
                "Type": "Intro",
                "StartSeconds": 3.0,
                "EndSeconds": 12.0,
                "StartTicks": 3 * TICKS_PER_SEC,
                "EndTicks": 12 * TICKS_PER_SEC,
            },
            {
                "Type": "Outro",
                "StartSeconds": 38.0,
                "EndSeconds": 45.0,
                "StartTicks": 38 * TICKS_PER_SEC,
                "EndTicks": 45 * TICKS_PER_SEC,
            },
        ],
        "trickplay": {
            "file": "demo-trickplay-320.jpg",
            "intervalSeconds": 2,
            "intervalMs": 2000,
            "thumbnailWidth": 320,
            "thumbnailHeight": 180,
            "tileColumns": 5,
            "tileRows": 5,
            "sheetWidth": tp_probe["width"],
            "sheetHeight": tp_probe["height"],
            "thumbnailCount": 23,
            "timestampsSeconds": list(range(0, 46, 2)),
        },
        "subtitles": [
            {"language": "eng", "format": "vtt", "file": "demo.en.vtt", "cueCount": len(CUES)},
            {"language": "eng", "format": "ass", "file": "demo.styled.ass", "styles": ["Default", "Banner"], "fonts": ["DejaVu Sans"]},
            {"language": "eng", "format": "jellyfin-track-events-json", "file": "demo.en.tracks.json", "cueCount": len(CUES)},
        ],
        "fileSizesBytes": sizes,
        "ffmpegCommands": {
            "demo.mp4": portable_cmd(encode_cmd),
            "demo-trickplay-320.jpg": portable_cmd(tp_cmd),
            **{name: portable_cmd(cmd) for name, cmd in live_cmds.items()},
        },
    }
    manifest_path = os.path.join(OUT_DIR, "demo.json")
    with open(manifest_path, "w", encoding="utf-8") as f:
        json.dump(manifest, f, indent=2)
        f.write("\n")
    # Update manifest to also record its own byte size cleanly? Keep stable without self-referential size drift, or add exact two-pass length.
    sizes_with_self = dict(sizes)
    sizes_with_self["demo.json"] = os.path.getsize(manifest_path)
    manifest["fileSizesBytes"] = sizes_with_self
    with open(manifest_path, "w", encoding="utf-8") as f:
        json.dump(manifest, f, indent=2)
        f.write("\n")
    # Re-write once if digit count grew
    final_self = os.path.getsize(manifest_path)
    if final_self != manifest["fileSizesBytes"]["demo.json"]:
        manifest["fileSizesBytes"]["demo.json"] = final_self
        with open(manifest_path, "w", encoding="utf-8") as f:
            json.dump(manifest, f, indent=2)
            f.write("\n")

    print("Generated demo assets:")
    for k, v in manifest["fileSizesBytes"].items():
        print(f"  {k:26s} {v:10d} bytes ({v / 1024:.1f} KiB)")


if __name__ == "__main__":
    main()
