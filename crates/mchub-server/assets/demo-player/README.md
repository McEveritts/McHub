# Demo Player Assets

All files in this directory are **100% synthetic, MIT-licensed** assets generated for McHub's
`MCHUB_DEMO_MODE=true` native video player playback (embedded into `mchub-server` via
`include_bytes!`). No copyrighted video, audio, artwork, or third-party subtitle text is included.

## Files

| File | Description |
| --- | --- |
| `demo.mp4` | 45 s synthetic test clip (640×360 H.264 High@3.1, 24 fps, 2 s GOP, stereo 48 kHz AAC, `+faststart`, embedded chapter metadata) |
| `demo-trickplay-320.jpg` | 5×5 JPEG sprite sheet of 320×180 seek-bar preview tiles sampled every 2 s (23 thumbnails) |
| `demo.en.tracks.json` | 9 synthetic English subtitle cues in Jellyfin `TrackEvents` JSON format |
| `demo.en.vtt` | Matching synthetic English WebVTT subtitle track (native track fallback) |
| `demo.styled.ass` | Synthetic styled Advanced SubStation Alpha (ASS) track (`Default` and `Banner` styles referencing `DejaVu Sans`) |
| `demo-live-video.mp4`, `demo-live-audio.mp4` | 24 s of the clip as one fragmented MP4 per track (4 s fragments, 360p H.264 and 32 kb/s mono AAC). The YouTube demo broadcast repeats them for ever |
| `demo.json` | Generation manifest documenting duration, chapters, suggested segments, trickplay geometry, and file sizes |

## Provenance & Regeneration

Generated programmatically using FFmpeg procedural filter graphs (`color`, `geq`, `drawbox`,
`drawtext`, and `aevalsrc` harmonic chord synthesis) by
[`scripts/gen_demo_player_assets.py`](../../../../scripts/gen_demo_player_assets.py).
