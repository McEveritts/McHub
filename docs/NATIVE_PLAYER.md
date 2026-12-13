# Native player (`/watch/{item_id}`)

McHub plays movies, episodes, and live TV in its own Leptos player instead of sending people to
jellyfin-web. The browser talks only to McHub. McHub negotiates with Jellyfin, holds the Jellyfin
token server-side, and proxies every byte of media through opaque, per-user stream handles.

This document is the contract between the server, the playback engine, the player UI, and the
McHub integrations. Shared types live in `crates/mchub-models/src/player.rs`. If code and this
document disagree, fix one of them in the same change.

- [1. Scope](#1-scope)
- [2. Architecture](#2-architecture)
- [3. Security model](#3-security-model)
- [4. Server API](#4-server-api)
- [5. Jellyfin 12.4 facts](#5-jellyfin-124-facts)
- [6. DeviceProfile construction](#6-deviceprofile-construction)
- [7. Frontend engine](#7-frontend-engine)
- [8. Player UI](#8-player-ui)
- [9. Integrations](#9-integrations)
- [10. Demo mode](#10-demo-mode)
- [11. Vendored libraries and licensing](#11-vendored-libraries-and-licensing)
- [12. Verification](#12-verification)
- [13. Parity matrix](#13-parity-matrix)
- [14. File ownership](#14-file-ownership)

---

## 1. Scope

**In scope** (parity with jellyfin-web's video player for local playback):

- Movies, episodes, and live TV channels. Series and seasons resolve to the episode to play.
- Direct Play, Direct Stream (remux), and HLS transcoding, with negotiation driven by a real
  browser capability probe.
- A resume prompt, autoplay-blocked prompt, seek bar with buffered ranges, chapter markers,
  trickplay thumbnails, and media-segment markers.
- Skip intro, outro, recap, preview, and commercial, configurable per segment type as Ask, Skip,
  or Ignore.
- Up Next card with countdown and next-episode autoplay. Previous and next episode, an episodes
  panel, and a chapters panel.
- Audio track switching, in place when the browser can, otherwise by renegotiating.
- Subtitles:
  - Text subtitles drawn by a McHub overlay, with appearance settings.
  - ASS/SSA via jassub, using embedded font attachments.
  - PGS/VobSub via libbitsub, with burn-in as the fallback.
  - A secondary text subtitle and a subtitle timing offset.
- Quality: Auto (bitrate test) or a fixed cap. Versions (media sources) picker. Playback speed.
  Aspect modes: auto, cover, and fill.
- Fullscreen, Picture-in-Picture, AirPlay picker (Safari), Media Session, and screen wake lock.
- Keyboard shortcuts, touch gestures, an auto-hiding on-screen display, and a playback info
  (stats) panel.
- Error recovery: transcode fallback ladder, expired-handle reconnect, and a "Report a problem"
  hook.
- Live TV: current and next programme, channel up/down, channel guide panel.
- Jellyfin session reporting (`/Sessions/Playing`, `/Progress`, `/Ping`, `/Stopped`), so resume
  points, "Continue watching", and admin dashboards stay correct.
- McHub integrations:
  - A watch-party chat panel inside the player.
  - Playback-accurate issue reports through `/api/hub/issues/playback-context`.
  - In-app Watch entry points across Home.

**Out of scope** (documented, not built): SyncPlay, casting and remote control of other Jellyfin
sessions, music/audiobook/book/photo players, downloads and offline playback, Live TV DVR seeking
and recordings management, lyrics, and the Jellyfin "cinema mode" intros/trailers before features.

---

## 2. Architecture

```
Browser (McHub origin only)                         McHub server                         Jellyfin
┌──────────────────────────────┐   GET  /api/hub/media/{id}/player      ┌──────────────┐   /Items/{id}?userId=…
│ pages/watch.rs               │ ─────────────────────────────────────▶ │ player/mod.rs│ ─ /MediaSegments, /Shows/…
│  └ player::ui (OSD)          │   POST /api/hub/media/{id}/playback    │  registry    │   POST /Items/{id}/PlaybackInfo
│      reads PlayerController  │ ─────────────────────────────────────▶ │  profile     │   (JSON body, DeviceProfile)
│  └ player engine             │   GET  …/stream/{handle}/direct        │  hls rewrite │   /Videos/{id}/stream?Static=true
│      <video> + hls.js        │ ◀═════ Range-aware byte proxy ════════ │  range proxy │   /videos/{id}/master.m3u8 …
│      jassub / libbitsub      │   GET  …/stream/{handle}/hls/*         │              │   /Videos/{id}/{msid}/Subtitles/…
│      text-cue overlay        │ ◀═════ sanitized playlists/segments ═══ │              │   /Videos/{id}/Trickplay/…
│                              │   POST …/playback/{handle}/events      │              │   /Sessions/Playing[/Progress|/Ping|/Stopped]
│                              │ ─────────────────────────────────────▶ │  reaper      │   DELETE /Videos/ActiveEncodings
└──────────────────────────────┘                                        └──────────────┘   POST /LiveStreams/Close
```

- **Stream handle.** A random 128-bit hex id bound to the McHub session token hash, the user id,
  the item id, and the negotiated upstream (PlaySessionId, MediaSourceId, LiveStreamId, direct
  URL or HLS base). It is created by `POST …/playback` and expires 300 s after its last use
  (`PLAYER_HANDLE_IDLE_TIMEOUT_SECS`). Each user may hold at most 6 handles
  (`MAX_PLAYER_HANDLES_PER_USER`); when a seventh is created, the oldest is stopped.
- **`PlayerController`** (`crates/mchub-web/src/player/controller.rs`) is the only interface
  between the engine and the UI:
  - The engine writes its signals and implements its commands.
  - The UI reads its signals and calls its commands.
  - Only the engine touches `<video>`, hls.js, jassub, libbitsub, or the JS bridge.

---

## 3. Security model

1. **The Jellyfin token never reaches the browser.** The server sends it only as the
   `Authorization: MediaBrowser … Token="…"` header (`jellyfin::build_auth_header`).
   - Every upstream URL McHub builds or forwards must have `ApiKey`, `api_key`, and any
     `X-Emby-*`/`X-MediaBrowser-*` query keys removed (case-insensitive).
   - Playlists are rewritten so no such parameter survives.
   - `#EXT-X-IMAGE-STREAM-INF` lines are dropped: Jellyfin 12.4 appends `ApiKey=<token>` to the
     trickplay `tiles.m3u8` URI even on header-authenticated requests.
2. **Handles are capabilities, not identities.** Every stream, subtitle, attachment, events, and
   stats request:
   - re-authenticates the McHub session (cookie);
   - checks that the handle belongs to the same session token hash and user;
   - checks that the `{item_id}` in the path matches the handle.

   A mismatch returns 404 `handle_expired`, never 403, so handle existence doesn't leak.
   - **Cancellation and idle disconnect.** Each handle carries a cancellation watch signal fired on
     explicit stop, idle reaping, eviction, session revocation, or user ban/deletion (not on
     same-item `replaces_handle`, so an outgoing switch can finish draining). Proxied stream bodies
     pump through a spawned task with a bounded channel and a 60 s downstream idle timeout on send,
     holding the concurrency permit only while active.
   - **Revocation tombstones.** Draining a session or user records a bounded timestamped +
     sequenced tombstone (10 min TTL, capped at 8,192 entries per map). `POST …/playback` records
     a start stamp before calling Jellyfin and atomically refuses handle insertion with 401 (after
     releasing any opened `LiveStreamId`s) if a matching tombstone supersedes it. Sessions created
     after a user tombstone are unaffected.
3. **No open proxy.**
   - Upstream URLs are always `{configured Jellyfin base}` plus a path built by McHub, or plus a
     Jellyfin-returned relative path that passed validation:
     - starts with `/`;
     - no scheme, no `//`, no `\`, no `..`, no `%25` (blocks double encoding);
     - characters limited to `[A-Za-z0-9._~/%-]`.
   - Jellyfin-supplied URLs are additionally pinned to their expected shape:
     - `TranscodingUrl` must match `/videos/<id>/(master|main|live).m3u8` (3 segments, `videos`
       ASCII case-insensitive, `<id>` in `[A-Za-z0-9-]{1,64}`; `base_path` is never `/`).
     - Subtitle `DeliveryUrl` values must match `/videos/<id>/<msid>/subtitles/<index>/…`
       matching the item, media source, and track index (otherwise stored as `None`, causing bitmap
       tracks to fall back to burn-in).
     - Font attachment `DeliveryUrl` values must match `/videos/<id>/<msid>/attachments/<index>`
       (otherwise McHub constructs the path itself).
   - Absolute URIs in playlists fail the request (502 `bad_gateway`) instead of being followed.
   - The HLS path and variant-query allowlist is in [§4.6](#46-hls-proxy). Remote
     (`IsRemote`/`Protocol=Http`) media sources are still fetched only through Jellyfin's `/Videos`
     endpoints.
4. **Header hygiene.**
   - Forward only the request headers `Range`, `If-Range`, `If-None-Match`,
     `If-Modified-Since`, and `Accept`. Omit `Range` and `If-Range` for HLS playlist requests so
     upstream does not reply with HTTP 206.
   - Return only the response headers `Content-Type`, `Content-Length`, `Content-Range`,
     `Accept-Ranges`, `ETag`, `Last-Modified`, plus McHub's own `Cache-Control`,
     `Cross-Origin-Resource-Policy: same-origin`, and `X-Content-Type-Options: nosniff`.
   - Never forward `Set-Cookie` or `Location` (the media client doesn't follow redirects).
5. **CSRF.** Every `POST` checks `Origin`/`Referer` with
   `auth::verify_csrf_origin_for_peer`. `POST …/playback` caps JSON bodies at 32 KiB. The events
   endpoint accepts a JSON body with any `Content-Type`, because `sendBeacon` sends `text/plain`,
   capped at 4 KiB. Oversized bodies return the JSON `ApiErrorResponse` shape with HTTP 413
   `payload_too_large`.
6. **Abuse limits.** These are per user unless stated otherwise:
   - `GET …/player`: 60/min.
   - `POST …/playback`: 30/min.
   - Events: 240/min.
   - Stats: 30/min.
   - `bitrate-test`: 6/min.
   - At most 16 concurrent upstream media requests per user and 256 in total; over that,
     return 429 `rate_limited`.
   - Best-effort Jellyfin teardown calls (`Stopped`, `/LiveStreams/Close`,
     `DELETE /Videos/ActiveEncodings`, `/Sessions/Logout`) enforce a 5 s per-request timeout and
     run in batches with bounded concurrency (8).
   - Size caps:

     | Resource | Cap |
     | --- | --- |
     | Playlists | 4 MiB |
     | Subtitles | 20 MiB |
     | Attachments | 50 MiB |
     | Trickplay sheets and chapter images | 8 MiB |
     | Playback start bodies | 32 KiB |
     | Event bodies | 4 KiB |
7. **CSP.**
   - `media-src 'self' blob:` is added to `build_strict_csp` (needed for MSE `blob:` URLs).
   - `worker-src 'self'` stays: hls.js uses `workerPath` and jassub uses `workerUrl`, so there
     are no `blob:` workers.
   - `script-src` keeps `'wasm-unsafe-eval'`, which jassub and libbitsub workers need.
   - Fonts are fetched over `connect-src 'self'`.
   - No `unsafe-inline`, no `unsafe-eval`, no third-party origins.
8. **Secrets in memory.** The registry keeps the decrypted Jellyfin token for a handle's lifetime
   so the idle reaper can report `Stopped`. Its `Debug` impl must redact it, and it is never
   logged or serialized.
9. **Untrusted text.** Subtitle cue text, titles, and overviews are rendered as text nodes only,
   never `inner_html`. ASS override tags and HTML-ish markup (`<i>`, `<b>`, `<font>`) are
   stripped to plain text by the engine.

---

## 4. Server API

All routes require a McHub session. All routes are nested under `/api/hub` and live in a new
`crates/mchub-server/src/player/` module, merged into the existing media router. Path builders
live in `mchub_models::player_paths`; the server's route tests must assert they match.

| Method | Path | Request → Response |
| --- | --- | --- |
| GET | `/media/{item_id}/player` | → `PlayerItemResponse` |
| POST | `/media/{item_id}/playback` | `PlaybackStartRequest` → `PlaybackSession` |
| POST | `/media/{item_id}/playback/{handle}/events` | `PlaybackEventRequest` → `PlaybackEventResponse` |
| GET | `/media/{item_id}/playback/{handle}/stats` | → `PlaybackServerStats` |
| GET, HEAD | `/media/{item_id}/stream/{handle}/direct` | Range-aware bytes |
| GET | `/media/{item_id}/stream/{handle}/hls/{*path}` | Playlists and segments |
| GET | `/media/{item_id}/subtitles/{handle}/{index}/stream.{ext}` | `js`, `vtt`, `ass`, `ssa`, `sup`, `sub` |
| GET | `/media/{item_id}/attachments/{handle}/{index}` | Font bytes |
| GET | `/media/{item_id}/trickplay/{width}/{index}.jpg` | Tile sheet (`?msid=` optional) |
| GET | `/media/{item_id}/chapters/{index}/image` | Chapter image |
| GET | `/media/bitrate-test?size=` | Incompressible bytes, at most 10 MiB |
| GET | `/media/image/{item_id}?kind=` | Existing proxy; adds `kind=primary\|backdrop\|thumb\|logo` |

`{item_id}` must pass `is_safe_media_id`. Jellyfin item ids are 32 hex characters; demo ids are
`demo-…`. `{handle}` must be 32 lowercase hex characters. Because Axum 0.8 (`matchit 0.8`) requires
bare whole-segment parameters, the `stream.{ext}` and `{index}.jpg` routes bind `{file}` and enforce
the literal `stream.` prefix and `.jpg` suffix in the handlers while keeping the exact wire URLs
from `player_paths`.

**Error codes.** Responses use the existing `ApiErrorResponse { error, code }` shape. Add a
`Coded` variant to `ApiError`, or an equivalent, so the player gets these specific codes:

| Status | `code` | When | Engine mapping |
| --- | --- | --- | --- |
| 404 | `not_playable` | Item missing, folder, or not video/live | `NotFound` |
| 403 | `not_allowed` | Jellyfin `ErrorCode=NotAllowed`, parental control | `NotAllowed` |
| 422 | `no_compatible_stream` | `ErrorCode=NoCompatibleStream` or no usable source | `NoCompatibleStream` |
| 429 | `rate_limited` | Jellyfin `RateLimitExceeded`, per-user route limits, or media concurrency caps | `Stream` (recoverable) |
| 404 | `handle_expired` | Unknown, expired, or foreign handle | Silent reconnect once, then `Stream` |
| 404 | `not_found` | Upstream 404, missing track/attachment, or disallowed HLS subpath/variant | `Stream` |
| 413 | `payload_too_large` | Event body (> 4 KiB), playback start body (> 32 KiB), or upstream media resource over its size cap | `Stream` |
| 502/503 | `bad_gateway` / `service_unavailable` | Jellyfin down, `PlaybackInfo` HTTP 400, or invalid upstream data | `Network` (recoverable) |

### 4.1 `GET /media/{item_id}/player`

Builds `PlayerItemResponse` from Jellyfin 12.4 endpoints (no `/Users/{id}/Items` routes):

- **Item:** `GET /Items/{id}?userId={uid}&fields=Chapters,Trickplay,MediaSources,MediaStreams,Overview,ParentId,Path`.
- **Series:** resolve to `GET /Shows/NextUp?seriesId={id}&userId={uid}&limit=1`. If that is
  empty, use the first episode from `/Shows/{id}/Episodes?limit=500` (required fetch so 5xx/network
  errors return 502 `bad_gateway` rather than 404 `not_playable`).
- **Season:** resolve to the first unplayed episode from `/Shows/{seriesId}/Episodes?seasonId={id}&limit=500`
  (or the first episode), also via the required-fetch helper.
- Set `resolved_from` to the requested id when either resolution happens.
- **Not playable:** any other type that isn't `Movie`, `Episode`, `Video`, `MusicVideo`, or
  `TvChannel` returns 404 `not_playable`.
- **`prefs`:** from `GET /Users/Me` `Configuration`:
  - `AudioLanguagePreference`
  - `SubtitleLanguagePreference`
  - `SubtitleMode`
  - `PlayDefaultAudioTrack`
  - `RememberAudioSelections`
  - `RememberSubtitleSelections`
  - `EnableNextEpisodeAutoPlay`
- **`chapters`:**
  - Source: `Chapters[]`, capped at `MAX_PLAYER_CHAPTERS`.
  - `image_url = player_paths::chapter_image(id, index)` only when `ImageTag` is present.
- **`trickplay`:**
  - Source: choose the `Trickplay` map key deterministically: `item.id`, then the default media
    source id, then the lexicographically smallest safe media source key.
  - Pick width 320 if present, else the smallest width.
  - Map the fields: `Width`, `Height`, `TileWidth`, `TileHeight`, `ThumbnailCount`, `Interval`
    (ms).
  - `sheet_url_template = player_paths::trickplay_template(id, width)`, appending `?msid={key}`
    when the chosen key differs from `item.id`.
- **`segments`:** from `GET /MediaSegments/{id}`.
  - If Jellyfin returns none (stock 12.4 has no providers), synthesize them from chapter names
    as a fallback:
    - `Intro`/`Opening`/`OP` → `Intro`
    - `Recap`/`Previously` → `Recap`
    - `Credits`/`End Credits`/`Outro`/`ED` → `Outro`
    - `Preview`/`Next Time` → `Preview`
  - Matching is case-insensitive and whole-name. A synthesized segment spans from its chapter's
    start to the next chapter's start, or to the runtime.
- **`versions`:** `MediaSources[]` (`Id`, `Name`), only when there are two or more.
- **Episodes:**
  - `episodes`: `GET /Shows/{seriesId}/Episodes?userId={uid}&fields=Overview&enableUserData=true`,
    in aired order. When the current episode falls past the first page (or at its boundary with
    additional episodes remaining), paginate forward and window around the current episode,
    returning at most `MAX_PLAYER_EPISODES` entries.
  - `previous`/`next`: the neighbours of the current episode in that window.
  - The next episode never wraps across specials (season 0) unless the current episode is a
    special.
- **Live TV (`TvChannel`):**
  - `live` comes from `GET /LiveTv/Channels/{id}?userId=` `CurrentProgram`, plus the next
    programme from `GET /LiveTv/Programs?channelIds={id}&userId=&limit=4&sortBy=StartDate&sortOrder=Ascending&minEndDate=now`,
    comparing RFC 3339 timestamps as parsed instants (falling back to lexical order if unparseable).
  - `episodes` holds the channel guide: paginate `GET /LiveTv/Channels?userId=&startIndex=…&limit=500&sortBy=SortName&addCurrentProgram=true`,
    sort all fetched channels numerically by channel number, compute wrapping `previous`/`next`
    across the full sorted list, then window to at most `MAX_PLAYER_EPISODES` entries around the
    current channel. Each `PlayerQueueEntry` has the channel id, `"{number} · {name}"` as title,
    and the current programme title as subtitle.
  - `previous`/`next` are the adjacent channels, wrapping around.
- **Images:** `image_url`/`backdrop_url` use `player_paths::image(id, "primary"|"backdrop")`.
  Episodes fall back to the series image.

### 4.2 `POST /media/{item_id}/playback`

1. CSRF check, 32 KiB body limit, and rate limit. Negotiation, handle insertion, and cleanup run
   inside a spawned task so a client disconnect cannot abort live-stream or replacement teardown.
2. Build the DeviceProfile from `capabilities` ([§6](#6-deviceprofile-construction)).
3. `POST /Items/{id}/PlaybackInfo` with a JSON `PlaybackInfoDto` body (12.x deprecates the query
   parameters):
   - `UserId`, `StartTimeTicks`, `MediaSourceId` (for non-live items, defaulted to the primary media
     source id whenever `AudioStreamIndex` or `SubtitleStreamIndex` is provided, because Jellyfin
     12.4 ignores explicit track indices in `PlaybackInfoDto` without `MediaSourceId`),
     `AudioStreamIndex`, `SubtitleStreamIndex`
   - `MaxStreamingBitrate` (request value, default 120 Mbps), `MaxAudioChannels`, `DeviceProfile`
   - `EnableDirectPlay`, `EnableDirectStream`, `AllowVideoStreamCopy`, `AllowAudioStreamCopy`:
     request values, each defaulting to true.
   - `EnableTranscoding: true`
   - `AutoOpenLiveStream`: true for `TvChannel`.
   - `AlwaysBurnInSubtitleWhenTranscoding`: computed `burn_in` (`burn_in_subtitles &&
     subtitle_stream_index != Some(-1)`). When true, external `SubtitleProfiles` entries are also
     omitted so Jellyfin encodes the selected subtitle even when the client supports external
     bitmap rendering.
4. Upstream HTTP 400 logs a warning and maps to 502 `bad_gateway` (only 404 maps to `not_playable`).
   Map `ErrorCode` to the codes above. Pick the requested media source, else the first. If any
   failure occurs after Jellyfin returns HTTP 200 (including `ErrorCode`, unknown/empty media
   source id, RNG failure, missing/invalid `TranscodingUrl`, `no_compatible_stream`, or revocation
   tombstone refusal), McHub best-effort closes every distinct non-empty `LiveStreamId` present in
   the response via `POST /LiveStreams/Close`.
5. Choose the play method:

   | Media source | `play_method` | Stream | Upstream |
   | --- | --- | --- | --- |
   | `SupportsDirectPlay` | `direct_play` | `Progressive { url: stream_direct, mime_type }` | `/Videos/{id}/stream.{Container}?Static=true&mediaSourceId=&deviceId=&Tag={ETag}[&LiveStreamId=]` |
   | `SupportsDirectStream` | `direct_stream` | Same as above | Same as above |
   | `SupportsTranscoding` and `TranscodingSubProtocol == "hls"` | `transcode` | `Hls { url: stream_hls_master }` | `TranscodingUrl`: path dir = HLS base, query minus auth = master query |
   | Otherwise | — | 422 `no_compatible_stream` | — |

   - `mime_type` comes from the container:
     - `mp4`/`m4v` → `video/mp4`
     - `webm` → `video/webm`
     - `mkv` → `video/x-matroska`
     - `mov` → `video/quicktime`
     - `ts` → `video/mp2t`
   - The `TranscodingUrl` path is lowercase, like `/videos/<dashed-uuid>/master.m3u8?…`.
6. Map tracks from `MediaStreams` of the chosen source:
   - **Audio tracks:** `Index`, `DisplayTitle`, `Title`, `Language`, `Codec`, `Channels`,
     `ChannelLayout`, `BitRate`, `IsDefault`.
   - **Subtitle tracks:** set `renderer` from the codec and `capabilities.subtitles`:

     | Codec | Renderer |
     | --- | --- |
     | `subrip`, `srt`, `webvtt`, `vtt`, `mov_text`, `ttml`, `text`, … | `text` |
     | `ass`, `ssa` | `ass` if supported, else `text` (fetched as `.js`) |
     | `pgssub` (`pgs`) | `bitmap` if supported, else `burn_in` |
     | `dvdsub` (`vobsub`) | `bitmap` if supported, else `burn_in` |
     | `dvbsub` | `bitmap` if supported, else `burn_in` |
     | Anything else | `burn_in` |

     - `delivery` comes from `DeliveryMethod`. Whenever `delivery == encode`, `renderer` is forced
       to `burn_in` with `events_url`, `vtt_url`, and `source_url` all `None`, regardless of
       `burn_in_subtitles`.
     - `events_url` (`.js`) is set for `text`/`ass`.
     - `source_url` is set: `.ass` for ASS, and for bitmap the extension of Jellyfin's
       `DeliveryUrl` (`sup`, or `sub` for VobSub `.mks`).
     - `vtt_url` is set for `text` and `ass` tracks (the iOS native-fullscreen `<track>`;
       Jellyfin converts ASS/SSA to plain WebVTT cues).
     - The server stores a track's upstream `DeliveryUrl` (auth stripped) only when it passes the
       structural path constraints in [§3.3](#3-security-model).
   - **Selection:**
     - `selected_audio_index`: the request value, else `DefaultAudioStreamIndex`.
     - `selected_subtitle_index`: the request value (`-1` means none), else
       `DefaultSubtitleStreamIndex` (`-1` → `None`).
   - **`fonts`:** `attachment(id, handle, index)` for each `MediaAttachments` entry whose
     MIME type is a font (`font/*`, `application/x-truetype-font`,
     `application/vnd.ms-opentype`, `application/font-*`) or whose file name ends in
     `.ttf`/`.otf`/`.woff`/`.woff2`.
   - **`can_seek`:** `!is_live`.
   - **`transcoding_offset_ticks`:** always 0. Jellyfin's HLS VOD playlists span the full
     runtime.
   - **`transcode_reasons`:** taken from `TranscodeReasons` in the `TranscodingUrl` query.
7. If `replaces_handle` names one of this session's handles (removed atomically alongside insertion):
   - if `old.item_id != item_id` (switching items, e.g. next episode), cancel the old handle and
     treat it as a normal stop (report `Stopped` so resume/played state is saved, falling back to
     `/LiveStreams/Close` only on failure);
   - if `old.item_id == item_id` (stream switch), `DELETE /Videos/ActiveEncodings?deviceId=&playSessionId={old}`,
     **always** release `old.live_stream_id` with `POST /LiveStreams/Close?liveStreamId={old}` when
     present (even when Jellyfin returns the same shared `LiveStreamId`), and drop it without
     reporting `Stopped` or firing its cancellation signal.
8. Register the new handle (refusing with 401 when superseded by a revocation tombstone). Then
   evict, cancel, and stop the oldest *other* handle if the user now has more than 6 (the newly
   inserted handle is never chosen as the eviction victim).

### 4.3 `POST …/playback/{handle}/events`

The body is `PlaybackEventRequest` (capped at 4 KiB; oversized payloads return JSON 413
`payload_too_large`). Every event refreshes the handle's idle timer. `ping` uses a touch-only lookup
and does not mutate stored playback state. For all other events, field presence is inspected before
deserialization so omitted `position_ticks` or `is_paused` keep the handle's stored values; outgoing
`Playing`/`Progress` payloads are populated from the updated handle.

| `kind` | Jellyfin call |
| --- | --- |
| `start` | `POST /Sessions/Playing` `PlaybackStartInfo` |
| `progress`, `pause`, `unpause`, `seek`, `volume_change`, `audio_track_change`, `subtitle_track_change`, `rate_change` | `POST /Sessions/Playing/Progress` `PlaybackProgressInfo` |
| `ping` | `POST /Sessions/Playing/Ping?playSessionId=` (query only; a body returns 400) |
| `stop` | `POST /Sessions/Playing/Stopped` `PlaybackStopInfo { Failed }` (which releases one shared live-stream consumer reference and kills the transcode in 12.4), calling `POST /LiveStreams/Close?liveStreamId=` **only** as a fallback if `Stopped` fails (transport error or non-2xx); cancels and drops the handle. A 500 answer is retried once after 250 ms (see §5), and so is a proxy's 502/503; a timeout or transport error is not, because the upstream outcome is unknown. Live handles retry a 502/503 too: the request most likely never reached Jellyfin, and the `Close` fallback would release the same consumer reference without clearing Now Playing or stopping the encode (if a proxy error ever hides a `Stopped` that did land, the stream is released more than once, which can end a tuner stream another viewer shares; that takes a proxy failing after forwarding the request). The report runs on a detached task that the handler awaits, so a client disconnecting mid-request can't cancel it after the handle has left the registry. |

- **Report ordering per device:** all of a login's handles share one Jellyfin device id, so one
  Jellyfin session, and `Stopped` clears that session's Now Playing whatever item it names. The
  registry keeps a lock per device id: a stop holds it shared (including its retry), and
  `start` and the progress-type events take it exclusively before calling Jellyfin. The next
  item's `start` therefore lands after a stop that's still in flight, such as one waiting for
  Jellyfin to kill the previous transcode. Each side waits at most 6 s, then reports anyway, so
  a stop whose `Stopped` and retry together take longer can still clear the next item's Now
  Playing until that item's next progress report. The `Close` fallback runs after the lock is
  released, since it doesn't touch Now Playing. Pings don't take the lock.
- **`PlaybackStartInfo`/`PlaybackProgressInfo` fields:**
  - `ItemId`, `MediaSourceId`, `PlaySessionId`, `LiveStreamId`
  - `PlayMethod`: `DirectPlay`, `DirectStream`, or `Transcode`
  - `PositionTicks`, `IsPaused`, `IsMuted`, `VolumeLevel`
  - `AudioStreamIndex`, `SubtitleStreamIndex`
  - `CanSeek`, `RepeatMode: "RepeatNone"`, `PlaybackOrder: "Default"`
- 12.4 has no `PlaybackRate` or `EventName` field; don't send them.
- `stop` on an unknown handle returns `200 {ok:true, handle_alive:false}`, so it is idempotent.
- Any other event on an unknown handle returns 404 `handle_expired`.
- **Reaper:** every 30 s the background pruner drains and cancels handles idle longer than 300 s
  synchronously, then spawns bounded-concurrency (8) upstream `Stopped` teardown with a 5 s
  per-request timeout so the pruner loop cannot stall.
- **Logout and revocation:** logout, session revocation, revoke-others, admin ban, account
  deletion, failed Jellyfin revalidation, auth-load ban/decrypt failures, and WebSocket keepalive
  revocation drain and cancel handles synchronously (recording tombstones) and spawn a single
  background teardown task that completes `Stopped` calls *before* calling Jellyfin's
  `/Sessions/Logout`.

### 4.4 `GET …/playback/{handle}/stats`

`GET /Sessions?deviceId={device}`. Pick the session whose `PlayState.PlaySessionId`, or failing
that `NowPlayingItem.Id`, matches the handle, and map:

- `PlayState.PlayMethod` → `play_method`
- `TranscodingInfo` → `PlayerTranscodingInfo`

The client polls this every 5 s, and only while the stats panel is open.

### 4.5 Direct stream proxy

- Supports `GET` and `HEAD`, streaming with no total timeout.
- Forwards `Range`/`If-Range`/`If-None-Match`/`If-Modified-Since` and passes through
  200/206/304/416 with the allowed headers ([§3](#3-security-model)).
- `Content-Type` must be `video/*`, `audio/*`, or `application/octet-stream`; anything else is
  replaced with the container's MIME type.
- Sets `Cache-Control: private, no-store`.
- Dropping the client connection, revoking/stopping the handle, or stalling downstream reads past
  the 60 s idle timeout aborts the upstream pump and releases the concurrency permit.

### 4.6 HLS proxy

The master is served from `…/stream/{handle}/hls/master.m3u8`, so the relative URIs Jellyfin
emits resolve under the same base.

**`{*path}` allowlist** (everything else returns 404):

- `master.m3u8`: upstream is `{hls_base}master.m3u8?{stored master query}`. The client query is
  ignored.
- `main.m3u8`, `live.m3u8`.
- `hls1/{name}/{seg}.{ext}` with `name` matching `[A-Za-z0-9_-]{1,64}`, `seg` matching
  `-?[0-9]{1,7}`, and `ext` one of `mp4`, `m4s`, `ts`, `aac`, `mp3`, `vtt`.
- `hls/{dir}/{file}.{ext}` with `dir` matching `[A-Za-z0-9_-]{1,64}`, `file` matching
  `[A-Za-z0-9_-]{1,128}`, and `ext` one of `mp4`, `m4s`, `ts`, `aac`. These are live segments,
  which come with no query string.

**Query handling and variant allowlist.** Every non-master request enforces the 4 KiB query cap and
character allowlist `[A-Za-z0-9._~%&=,+-]`:

- Serving `master.m3u8` records each rewritten non-`#` variant line whose path is `main.m3u8` or
  `live.m3u8` on the handle (replacing any previously stored set) as a canonical sorted multiset of
  percent-decoded `(lowercased_key, value)` pairs excluding auth keys and pinned keys.
- `main.m3u8` and `live.m3u8`: after stripping auth and pinned keys, the canonical client query
  must match a recorded variant for that exact playlist filename; otherwise (or before `master.m3u8`
  has been fetched) return 404 `not_found`.
- `hls1/…` VOD segments: `runtimeTicks` and `actualSegmentLengthTicks` may each appear at most once
  with values matching `-?[0-9]{1,19}`; the canonical remainder must match a recorded variant, else
  return 404 `not_found`.
- `hls/<dir>/<file>` live segments: any client query is ignored and no query string is forwarded
  upstream.
- Pinned identifiers: client `DeviceId`, `PlaySessionId`, `MediaSourceId`, and `LiveStreamId` are
  always stripped and replaced with the handle's authoritative `DeviceId`, `PlaySessionId`,
  `MediaSourceId`, and (only when set on the handle) `LiveStreamId`.

**Playlist rewriting** (any response whose `Content-Type` contains `mpegurl`, or any `.m3u8`
path; `Range` and `If-Range` are not forwarded upstream for playlist paths):

- Drop `#EXT-X-IMAGE-STREAM-INF`, `#EXT-X-I-FRAME-STREAM-INF`, `#EXT-X-CONTENT-STEERING`, and
  `#EXT-X-DATERANGE`.
- Reject `#EXT-X-KEY`/`#EXT-X-SESSION-KEY` with `METHOD` other than `NONE`.
- For every URI line and every quoted URI-bearing attribute (any attribute whose ASCII name ends in
  `URI`, such as `URI`, `SERVER-URI`, and `X-ASSET-URI`, plus `X-ASSET-LIST`), parsed using
  byte-safe UTF-8 boundaries:
  - the URI must be relative, with no leading `/`, no scheme, no `..`, and no `%25`;
  - strip the auth query keys.
- Output `application/vnd.apple.mpegurl` with `Cache-Control: no-store`.
- Segments stream through with the upstream `Content-Type` (forced to `video/mp4`,
  `video/mp2t`, `audio/aac`, `audio/mpeg`, or `text/vtt` by extension) and
  `Cache-Control: private, no-store`.

### 4.7 Subtitles, attachments, trickplay, chapters, bitrate test

- **Subtitles:**
  - `stream.js`, `stream.vtt`, and `stream.ass`/`stream.ssa` map to
    `/Videos/{id}/{msid}/Subtitles/{index}/0/Stream.{js|vtt|ass|ssa}`.
  - Bitmap (`sup`/`sub`) passes through the stored `DeliveryUrl`, with Range support; libbitsub
    uses range requests.
  - `Content-Type`:
    - `js` → `application/json`
    - `vtt` → `text/vtt; charset=utf-8`
    - `ass`/`ssa` → `text/plain; charset=utf-8`
    - bitmap → `application/octet-stream`
  - The index must be a subtitle stream on the handle's media source.
- **Attachments:** `/Videos/{id}/{msid}/Attachments/{index}`. Only indexes listed as fonts on the
  handle's source are allowed.
- **Trickplay:** `/Videos/{id}/Trickplay/{width}/{index}.jpg?mediaSourceId=`. `msid` validation
  uses the same safe-segment rule as media source ids (`[A-Za-z0-9._-]`, 1–128 chars, no `..`).
  `width` must be at most 1920 and `index` at most 9999. Returns `image/jpeg` with
  `Cache-Control: private, max-age=3600`. No handle is needed; the session is enough.
- **Chapter image:** `/Items/{id}/Images/Chapter/{index}`.
- **Bitrate test:**
  - `size` is clamped to 64 KiB–10 MiB.
  - The body is deterministic pseudo-random bytes (incompressible) with `Content-Length`.
  - Headers: `Content-Type: application/octet-stream`, `Cache-Control: no-store`, and no
    compression.
  - It measures client ↔ McHub, which is the hop every stream goes through.

### 4.8 Upstream HTTP client

Use a dedicated `media_http` reqwest client:

- no total timeout
- connect timeout 10 s, read timeout 120 s
- no redirects, no automatic decompression
- `User-Agent: McHub/<version>`

### 4.9 Static assets

- The static fallback must serve the following MIME types:
  - `.mjs`/`.js` → `text/javascript` (`sw.js` retains `application/javascript; charset=utf-8`)
  - `.wasm` → `application/wasm`
  - `.woff2` → `font/woff2`
- `/player/vendor/**` paths contain the library version, so serve them with
  `Cache-Control: public, max-age=31536000, immutable`.

---

## 5. Jellyfin 12.4 facts

Recorded against a real 12.4 server. Fixtures are in `~/.cache/mchub-jellyfin/fixtures/`; copy
them into the repo **only** after redacting tokens.

- **Auth:** only `Authorization: MediaBrowser …` or `?ApiKey=` work. `X-Emby-Token` returns 401.
  Jellyfin-generated URLs use PascalCase `ApiKey`.
- **`PlaybackInfo`:** JSON body only. `TranscodingUrl` is lowercase
  `/videos/<dashed-uuid>/master.m3u8?…&PlaySessionId=…&TranscodeReasons=…&ApiKey=…`, with
  `TranscodingSubProtocol=hls` and `TranscodingContainer=mp4`.
  - With only an HLS transcoding profile, MKV sources return `SupportsDirectPlay=false` and
    `SupportsDirectStream=false`.
- **VOD playlists:** `master.m3u8` references relative `main.m3u8?…`, which is
  `#EXT-X-PLAYLIST-TYPE:VOD`.
  - Init segment: `#EXT-X-MAP:URI="hls1/main/-1.mp4?…"`.
  - Media segments: `hls1/main/<n>.mp4?…&runtimeTicks=…&actualSegmentLengthTicks=…`.
  - The master also carries `#EXT-X-IMAGE-STREAM-INF` with a token, which must be dropped.
  - Segments are fMP4.
- **Live playlists and ref-counting:** `master.m3u8` → `live.m3u8` (`EVENT`). Segments are bare
  relative `hls/<hash>/<hash><n>.mp4` with no query. Jellyfin shares one live stream per channel
  with a consumer count: each `PlaybackInfo` with `AutoOpenLiveStream=true` returns the same
  `LiveStreamId` and increments the count. `POST /Sessions/Playing/Stopped` with `LiveStreamId`
  already decrements one reference; calling `POST /LiveStreams/Close` afterwards decrements a
  second one (killing other viewers' stream), so `/LiveStreams/Close` (204) is only used when
  replacing a stream without `Stopped`, cleaning up a failed `PlaybackInfo`, or falling back after
  a failed `Stopped`.
- **Text subtitles:** `DeliveryMethod=External`, with `DeliveryUrl`
  `/Videos/<dashed>/<msid>/Subtitles/<i>/0/Stream.<vtt|ass>?ApiKey=`.
  - `Stream.js`, `Stream.vtt`, and `Stream.ass` all return 200.
  - Embedded PGS without a bitmap profile returns `DeliveryMethod=Encode`.
- **Font attachment:** `DeliveryUrl=/Videos/<dashed>/<msid>/Attachments/<i>` (no `ApiKey`).
  `/FallbackFont/Fonts` returns `[]`.
- **Direct stream:** `/Videos/{id}/stream?static=true` returns 206 for ranges and 200 for `HEAD`.
- **Trickplay:** `/Videos/{id}/Trickplay/320/0.jpg` is a 10×10 grid of 320×180 tiles at a 10 s
  interval.
- **Sessions:**
  - `/Sessions/Playing`, `/Progress`, and `/Stopped` return 204.
  - `Ping` needs the `playSessionId` query parameter; a body returns 400.
  - `Stopped` kills the transcode. `DELETE /Videos/ActiveEncodings` is idempotent (204).
  - `Stopped` can fail with 500 ("Broken pipe") when it writes `q` to an ffmpeg process that
    is exiting on its own, for example a remux that finishes as the stop arrives. The transcoding
    job is already detached by then, but the session update is skipped, so Now Playing stays set
    until Jellyfin's idle check. A second `Stopped` finds no job and completes normally.
- **Resume points:** default `MinResumeDurationSeconds=300`, `MinResumePct=5`,
  `MaxResumePct=90`. Items under 5 minutes are marked played instead of getting a resume point.
- **Media segments:** `/MediaSegments/{id}` exists but returns 0 items without plugins, hence
  the chapter-name fallback.
- **Library, Remote Control & Remote Subtitles:** verified Jellyfin 12.4 endpoints for `/UserViews`,
  `/Items`, `/Genres`, `/Shows/{id}/{Seasons,Episodes}`, `/User{Favorite,Played}Items/{id}`,
  `/Sessions?controllableByUserId=`, `/Sessions/{sid}/Playing*`, and
  `/Items/{id}/RemoteSearch/Subtitles/*` are documented in `docs/LIBRARY.md`.
- **Chrome for Testing 159** decodes:
  - H.264 (including High 10), AV1, VP8/VP9, AAC/HE-AAC, Opus, FLAC-in-MP4, and MP3.
  - Not HEVC, AC-3/E-AC-3, DTS, or ALAC.

  `canPlayType('application/vnd.apple.mpegurl')` returns `"maybe"` on desktop Chrome, so never
  treat that as "use native HLS" when MSE exists ([§7.2](#72-stream-attachment)).

Test environment (`~/.cache/mchub-jellyfin/`):

- **Control and access:** `start.sh` and `stop.sh` control the server; `env.sh` exports the
  URLs and the `mchub-admin`/`alice` credentials.
- **Chrome for Testing:** `chrome/chrome-linux64/chrome`.
- **E2E helpers:** `e2e/e2e_lib.py`.

| Item | Id | Exercises |
| --- | --- | --- |
| Direct Play (2024) | `b778646b861175bb94a71cdc9bb5561f` | DirectPlay MP4, sidecar SRT + forced SRT, chapters, trickplay |
| Multi Track (2023) | `6e4539940daa81ec54abaabedf1762e3` | MKV → HLS, 2 audio (AAC, AC-3 5.1), SRT + styled ASS + ASS jpn, font attachment |
| HEVC Ten (2022) | `1e1dcfbe0a6b4fd1b210983c106e8aac` | HEVC Main10 + E-AC-3 → full transcode |
| Bitmap Subs (2021) | `b985489cad794a85033ad235a364fd39` | PGS (libbitsub, or burn-in) |
| Long Seek (2020) | `0949a5c933470870ba5b2d9ea2eee11b` | 600 s DirectPlay, resume persistence |
| Test Show S01E01–E03, S02E01 | `e1faba91c481fd6a58784288432eaa34`, `7ca3dfb17c1303f05f07458d0f0a488d`, `b89481f76b99d91e7f484f2105cfb192`, `60ef25dfef85f268c38ae85e264febc0` | Episodes, next/previous, chapter-based Intro (0:05–0:15) and Credits segments |
| Test Show (series) / Season 1 | `d30b49957ead3acd7aafb38c6764cec9` / `d11ab68814169f404fe456cce76f18c3` | Series/season resolution |
| Live CH 101 / CH 102 | `d0b7f598db35a8b3d3202e62d7367412` / `3bc409365c0b0dabb3809edbe1a5919a` | Live HLS, guide, zapping, LiveStreams/Close |

---

## 6. DeviceProfile construction

The server builds the profile in Rust from `ClientMediaCapabilities`
(`crates/mchub-server/src/player/profile.rs`). Write it from the Jellyfin DeviceProfile schema
and from observed jellyfin-web behaviour. **Do not copy jellyfin-web code; it is GPL-2.0.**
`ResponseProfiles` must not be sent (removed in 12.x).

- **Top level:**
  - `Name: "McHub Web"`
  - `MaxStreamingBitrate` and `MaxStaticBitrate`: the request cap, default 120 Mbps
- **`DirectPlayProfiles`:**
  - `mp4,m4v`: video `h264` (+`hevc` if `video.hevc`, +`av1`, +`vp9`); audio `aac`
    (+`mp3` if `mp3_in_mp4`, +`ac3`/`eac3`, +`flac` if `flac_in_mp4`, +`opus` if `opus_in_mp4`,
    +`alac`).
  - `webm`: `vp8,vp9,av1` with `opus,vorbis`.
  - `mkv`, `mov`, and `ts`: only when the matching `containers.*` flag is set, with the
    supported video/audio sets.
- **`TranscodingProfiles`:**
  - First: `{ Container: "mp4", Type: "Video", Protocol: "hls", Context: "Streaming", MinSegments: 1, MaxAudioChannels, VideoCodec: h264[,hevc][,av1 if hls.*], AudioCodec: aac[,mp3][,ac3,eac3 if hls.*][,opus][,flac] }`.
  - Then a `ts` HLS profile (`h264`/`aac,mp3`), but only when `hls.mse_ts || native_hls`.
- **`CodecProfiles`:**
  - **h264:**
    - `VideoProfile EqualsAny high|main|baseline|constrained baseline[|high 10]`
    - `VideoLevel LessThanEqual h264_max_level`
    - `VideoRangeType EqualsAny SDR`
    - `IsAnamorphic NotEquals true` unless `anamorphic`
    - `IsInterlaced NotEquals true`
  - **hevc:**
    - `VideoProfile EqualsAny main[|main 10]`
    - `VideoLevel LessThanEqual hevc_max_level`
    - `VideoRangeType EqualsAny SDR[|HDR10][|HDR10Plus][|HLG][|DOVI…]`, as supported
  - **av1:** the same pattern, using `av1_*`.
  - **vp9:** range types.
  - **HDR range types** come from the per-codec `hevc_hdr`, `av1_hdr`, and `vp9_hdr`
    (`CodecHdrSupport`), so AV1 or VP9 HDR support never advertises HEVC HDR10. A codec without
    its own entry gets SDR only. Older clients that send none of the per-codec fields fall back
    to the top-level HDR flags for every codec.
  - **`max_video_width`:** `Width LessThanEqual` on all video codecs.
  - **Audio:** `AudioChannels LessThanEqual max_audio_channels` (VideoAudio).
  - **Secondary audio:** when `!secondary_audio`, add a VideoAudio
    `IsSecondaryAudio Equals false`. Selecting a non-default audio track then
    remuxes/transcodes, because the browser can't switch in place.
- **`SubtitleProfiles`** (omitted when burning in):
  - `vtt`, `subrip`, `srt`, `ass`, `ssa` External (always declared regardless of `subtitles.ass`,
    because Jellyfin's StreamBuilder cannot convert ASS/SSA to VTT and would otherwise force
    burn-in, whereas McHub's text renderer reads plain-text cues from `Stream.js`).
  - `pgssub` External when `subtitles.pgs`.
  - `dvdsub` and `vobsub` External with `Container: "mks"` when `subtitles.vobsub`.
  - `dvbsub` External when `subtitles.dvb`.
  - Everything else falls back to Encode (burn-in) automatically.

Unit-test the profile builder against the capability fixtures:

- Chrome (H.264/AV1/VP9, no HEVC/AC-3).
- Safari (HEVC, native HLS, AC-3/E-AC-3, secondary audio).
- Firefox (no HEVC; MKV is off).

---

## 7. Frontend engine

Files: `crates/mchub-web/src/player/{controller.rs, engine.rs, session.rs, capabilities.rs, bridge.rs, subtitles.rs, prefs.rs, media_session.rs, preview.rs}` and `crates/mchub-web/js/player-bridge.js`.

### 7.1 Capability probe (`capabilities.rs`)

Fill `ClientMediaCapabilities` once per session, caching it in memory and in
`sessionStorage["mchub_player_caps_v1"]` (keyed by `navigator.userAgent`) with in-flight promise
deduplication so capability probing runs concurrently with `GET /player`. Use:

- `HTMLMediaElement.canPlayType`, for progressive.
- `MediaSource.isTypeSupported` / `ManagedMediaSource.isTypeSupported`, for MSE/HLS.
- `navigator.mediaCapabilities.decodingInfo` where available, for HDR/Dolby Vision. Don't await
  it longer than 300 ms.
- UA-CH or UA, for the browser family and iOS/Android.

Rules:

- `native_hls` is true only on Safari/iOS (WebKit), never on Chromium.
- `containers.mkv` is true only on Chromium and only if `canPlayType('video/x-matroska')` is
  non-empty.
- `secondary_audio` is true only if `HTMLMediaElement.audioTracks` exists (Safari).
- `max_audio_channels` is 6 when E-AC-3/AC-3 is supported or on desktop, otherwise 2.
- `subtitles.ass` requires `WebAssembly`, `Worker`, and
  `HTMLCanvasElement.prototype.transferControlToOffscreen` (used by jassub 2.5.38).
- Dolby Vision `decodingInfo` entries are only queried when `canPlayType` recognizes the codec
  string on that browser, avoiding spurious MIME-parser warnings.
- HDR is probed per codec with `decodingInfo` (`transferFunction` `pq` for HDR10 and HDR10+,
  `hlg` for HLG) for HEVC Main 10, AV1, and VP9 Profile 2 (`vp09.02.41.10`), and reported as
  `hevc_hdr`, `av1_hdr`, and `vp9_hdr`.
- Codec strings cover the variants browsers tell apart: `hvc1` and `hev1`, `fLaC`/`flac`,
  `Opus`/`opus`, the DTS fourCCs (`dtsc`, `dtse`, `dtsh`, `dtsl`, `dtsx`), and `mp4a.6B` for MP3
  in HLS. H.264 levels fall back to Main and Baseline probes, but Baseline alone never claims
  level 4.0.

### 7.2 Stream attachment

- **`Progressive`:** set `video.src` to the McHub URL (cookies flow automatically). On
  `loadedmetadata`, seek to `start_position_ticks`. `preload` is `metadata` while an initial resume
  seek is pending (switching to `auto` once seeked) and `auto` for progressive streams starting from
  0 so the first frame loads even while paused without wasting initial byte-0 prefetch on resume.
- **`Hls`, using hls.js:** hls.js is used when `Hls.isSupported()` (MSE or ManagedMediaSource)
  and the browser isn't iOS Safari. The module is preloaded speculatively for live TV and during
  `AwaitingStart` when MSE is available. Config:
  - `workerPath: '/player/vendor/hls.js-1.7.5/hls.worker.js'`
  - `enableWorker: true`
  - `startPosition`: the start in seconds
  - `startFragPrefetch: true`, `progressive: true` (with `fetchSetup` + `xhrSetup` credentials)
  - `maxBufferLength`: 30 s VOD (20 s live), `maxMaxBufferLength`: 60 s VOD (30 s live),
    `backBufferLength`: 60 s VOD (15 s live), `maxBufferHole: 0.5`
  - `abrEwmaDefaultEstimate`: seeded from measured/configured bitrate (5 Mbps fallback),
    `testBandwidth: false`
  - `manifestLoadingTimeOut: 20000`, `fragLoadingTimeOut: 60000` (transcodes start slowly)
  - `lowLatencyMode: false`
- **`Hls`, natively:** used on iOS or when MSE is missing. Set `video.src`, then seek after
  `loadedmetadata`.
- `ManagedMediaSource` on iOS 17.1+ requires `video.disableRemotePlayback = true` unless AirPlay
  is wanted. Prefer native HLS on iOS so AirPlay keeps working.

### 7.3 Lifecycle reporting (`session.rs`)

- **`start`** is sent on the first `playing` event of each handle.
- **`progress`** is sent every `PLAYER_PROGRESS_INTERVAL_SECS` (10 s) while playing.
- **`ping`** is sent every `PLAYER_PAUSED_PING_INTERVAL_SECS` (30 s) while paused, so Jellyfin
  keeps the transcode and McHub's idle reaper keeps the handle. This includes a session that
  hasn't started yet, such as a paused stream switch or an autoplay-blocked start.
- **Immediate events:**
  - `pause`/`unpause`
  - `seek`, on `seeked`
  - `volume_change`, debounced 500 ms
  - `audio_track_change`/`subtitle_track_change`
  - `rate_change`
- **`stop`** is sent with the media position on each of these:
  - `close()` (page unmount), `play_item` to another item, and reaching the end;
  - fatal errors, with `failed: true`;
  - `pagehide`, through `navigator.sendBeacon` (`Blob` with `application/json`). If
    `sendBeacon` returns false, fall back to `fetch(…, {keepalive:true})`.
- **Service worker and unload:** Chrome drops keepalive requests that a page controlled by
  `public/sw.js` sends while it unloads, because they pass through the worker's fetch event.
  Two measures cover this:
  - The worker registers a Static Routing API rule (`/api/*` → network, Chromium 123+), so API
    traffic never reaches its fetch handler.
  - The bridge also posts the stop payload to the controlling worker (`mchub-player-stop`). The
    worker relays it under `waitUntil` and accepts it only when all of these hold:
    - it comes from a same-origin window client on a `/watch/` page;
    - the URL is `/api/hub/media/{id}/playback/{handle}/events` (`{id}` is 1–64 characters of
      `[A-Za-z0-9_-]`, `{handle}` is 32 hex digits) with no query string;
    - the body is JSON of at most 4 KiB (UTF-8 bytes) whose `kind` is `stop`.

  A duplicate stop is a no-op on the server.
- **Position:** always the media timeline: `video.currentTime + transcoding_offset`, in ticks.
  Before the start position is applied, the pending start position is reported instead.
- **Orphan stops:** when a newer operation supersedes a freshly negotiated handle, the engine
  stops that handle without `position_ticks`, so it can't overwrite the saved resume point.
- **Back/forward cache and Media Session Stop:** a page restored from the back/forward cache
  (`pageshow` with `persisted`) or stopped from the Media Session moves the stopped session to
  `AwaitingStart` at its position. Play then negotiates a fresh handle.
- **Expired handles:** on 404 `handle_expired` from events or media requests, renegotiate once
  with `reason: Reconnect`, `start_position_ticks = current position`, and the same tracks and
  version. Only one reconnect runs until playback resumes, so a handle that expires again
  straight away can't loop. hls.js puts the HTTP status text, not the body, in
  `response.text`, so the bridge reads the API error code from the XHR body
  (`responseText`, or a small `ArrayBuffer`).

### 7.4 Stream switching

All stream switches renegotiate with `replaces_handle = current handle` and the current position:

- quality, version, and burn-in subtitle changes;
- audio changes that can't be done in place;
- error fallback.

While a switch is in progress:

- set `switching = true`;
- keep the last frame visible (attach the new source after the response);
- restore the play/pause state, volume, rate, and secondary subtitle. A paused player (not
  waiting to play, video paused, status `Paused`) stays paused after a switch or fallback.

`retry()` after an error keeps the audio, primary and secondary subtitle, burn-in, and version
selections.

Audio in place applies only when `play_method != transcode`, `video.audioTracks` exists, and the
track maps by order within the file. The mapping must also check out: the file has at least two
audio tracks and the browser lists exactly as many, and at each position a known language
(canonicalised, so `en` matches `eng`) and a non-empty label agree with the session's track
(title or display title). Any mismatch renegotiates instead of enabling a possibly wrong track.

**Remembering selections across episodes.** When `remember_audio_selections`/
`remember_subtitle_selections` is set, `play_next`/`play_item` within the same series score the
new session's tracks against the previous selection:

- language and codec match: +3
- title match: +2
- forced/SDH flags match: +1

If the best match differs from the server default (score ≥ 2 so unrelated subtitle tracks matching
only forced/SDH flags do not override the default), renegotiate *before* attaching media.

**Additional controller signals.** Beyond the frozen skeleton surface, `PlayerController` exposes
`stats_open: RwSignal<bool>` (paired with `set_stats_open(bool)` to start/stop the 5 s §4.4 server
stats poll), `autoplay_blocked: RwSignal<bool>` (distinguishes an autoplay-rejected `AwaitingStart`
from a resume prompt), and `estimated_auto_bitrate: RwSignal<Option<u64>>` (the measured Auto cap).

**Live edge.** `behind_live: RwSignal<bool>` is true while a live stream is paused or more than
10 s behind the live edge. `go_live()` jumps to hls.js's `liveSyncPosition`, or to
`seekable.end − 3 s` without hls.js, and resumes playback. hls.js keeps its sync position about
three target durations behind the newest segment, which came to about 10 s behind the edge in
testing against Jellyfin 12.4. `seek_to` stays a no-op on live streams.

### 7.5 Error fallback ladder

Each step renegotiates with `reason: error_fallback` at the current position:

1. DirectPlay fails (`MEDIA_ERR_SRC_NOT_SUPPORTED`/`DECODE`, or no first frame within 15 s while
   playback is wanted; a paused load doesn't arm the timer): retry with
   `enable_direct_play: false`.
2. DirectStream fails: retry with `enable_direct_stream: false`.
3. The HLS transcode fails with a codec/decode error (hls.js `bufferAddCodecError`,
   `manifestIncompatibleCodecsError`, or `MEDIA_ERR_DECODE` after `recoverMediaError()` and
   `swapAudioCodec()`): retry with `allow_video_stream_copy: false` and
   `allow_audio_stream_copy: false`.
4. Otherwise, set `status = Error` with a plain-language `PlayerError`; `recoverable` is true for
   network errors.

hls.js network errors:

- 401, 403, 404, 429, and 504 fail at once with a mapped error. A 404 whose code is
  `handle_expired` reconnects instead ([§7.3](#73-lifecycle-reporting-sessionrs)).
- The manifest gets one 20 s attempt in hls.js (`manifestLoadPolicy` with no timeout or error
  retries), so the engine owns every manifest retry. Playlist and fragment loads keep hls.js's
  own retry policies and reach the engine only once those are spent.
- Other errors retry with backoff (1 s, 2 s, 4 s): `startLoad()` for fragment and level errors,
  and `loadSource(url)` for manifest errors (`manifestLoadError`, `manifestLoadTimeOut`,
  `manifestParsingError`), because `startLoad()` does nothing before any level exists. A
  `manifestLoadTimeOut` is retried once only: a slow live tuner gets a second 20 s window, and
  a hung server doesn't keep the spinner up for over a minute.
- A 21 s load watchdog (1 s past the 20 s manifest attempt) covers the first load and each
  manifest retry, for loads that hang without an error. It clears on `MANIFEST_PARSED`,
  `FRAG_LOADED`, or `playing`. `startLoad()` retries don't arm it: their loads carry hls.js's
  own timeouts, and a paused live stream with a full forward buffer, or a fragment a busy
  transcoder is still producing, can legitimately load nothing for longer. The retry and
  renegotiation budgets reset on fragments or `playing`.
- When the retries or the watchdog run out, the player renegotiates once (`reason: Reconnect`)
  at the current position, then moves to step 4.

`MEDIA_ERR_ABORTED` is ignored, because it only means the load was replaced. If the hls.js
module fails to import, a browser with native HLS (Safari) plays the stream natively instead.
Elsewhere the player shows a recoverable network error and imports the module again on the next
attempt.

Buffering: if `Buffering` lasts more than 20 s on HLS, nudge with `recoverMediaError()`. If it
lasts more than 45 s, raise a recoverable error.

### 7.6 Subtitles (`subtitles.rs`)

- **Text:**
  - Fetch `events_url` (`{"TrackEvents":[{"Id","Text","StartPositionTicks","EndPositionTicks"}]}`)
    once per track and cache it per handle and index.
  - Normalise the text: `\N`/`\n` become newlines; ASS `{…}` override blocks and HTML-like tags
    are stripped.
  - Drive `active_cues`/`secondary_cues` using an invariant `[valid_from, valid_until)` window and
    an event-driven boundary `Timeout` scheduled for the next cue edge at
    `position - subtitle_offset_secs` (with an O(1) bounds check on `timeupdate` and immediate
    re-arm on seek/rate/offset/visibility changes).
- **ASS:** jassub 2.5.38 with `canvas: ass_canvas`. Options:
  - `subUrl: source_url`, `fonts: session.fonts` plus the bundled `default.woff2`,
    `availableFonts: { "liberation sans": default.woff2 }`, `defaultFont: "liberation sans"`, and
    `queryFonts: false` (under `connect-src 'self'`).
  - `workerUrl` (`/player/vendor/jassub-2.5.38/jassub-worker.js`) plus `wasmUrl`,
    `modernWasmUrl`, `wasmWorkerUrl`, and `modernWasmWorkerUrl` under
    `/player/vendor/jassub-2.5.38/wasm/`.
  - `timeOffset`: `-subtitle_offset_secs` (positive `subtitle_offset_secs` delays subtitles, while
    jassub adds `timeOffset` to `mediaTime`).

  Because jassub 2.5.38 calls `transferControlToOffscreen()` once per element and removes the
  canvas in `destroy()`, `player-bridge.js` inserts a clean clone in the same DOM slot on teardown
  so subsequent ASS tracks attach cleanly. If jassub fails to initialise, the engine falls back to
  text cues from `events_url` when present. The engine sizes and positions the canvas over the
  video's content box using CSSOM (`style.setProperty`) and calls `resize()` when the video size or
  aspect mode changes.
- **Bitmap:** libbitsub `PgsRenderer`/`VobSubRenderer`/`DvbRenderer` with `bitmap_canvas`,
  `source_url`, `offscreenRender: false`, and `timeOffset: -subtitle_offset_secs`. For VobSub
  tracks served from a `.sub` URL whose first 4 bytes are the Matroska/EBML header
  (`1A 45 DF A3`), the bridge fetches the bytes into `subContent` with `fileName: "subtitle.mks"`
  so `VobSubRenderer` does not request a missing sibling `.idx`. On dispose, the bridge swaps in a
  fresh clone to clear any prior GPU context lock. If initialisation or loading fails, the engine
  renegotiates once per track with `burn_in_subtitles: true`.
- **Burn-in:** renegotiate with `subtitle_stream_index` and `burn_in_subtitles: true`. Selecting
  another track, or Off, while burned in renegotiates without burn-in.
- **iOS:** native fullscreen hides DOM overlays. For a text or ASS track (including ASS that
  fell back to text cues), add `<track kind="subtitles" src=vtt_url>` to the video and enable
  it only while
  `webkitDisplayingFullscreen`.
- **Secondary subtitle:** text renderer only, and never the same index as the primary.

### 7.7 Quality

- **Auto** uses a non-blocking streaming bitrate test cached in memory and `sessionStorage` for
  30 min:
  1. Launch a single `ReadableStream` fetch of `bitrate_test(2 MiB)` in parallel with `GET /player`,
     aborting early once `>= 256 KiB` has arrived and either `250 ms` has elapsed or measured
     `bps × 0.8 >= 120 Mbps`.
  2. `POST /playback` waits at most 80 ms for an in-flight probe so startup is never blocked; if the
     probe is still running it falls back to constrained `navigator.connection.downlink` or the
     server default while caching the completed probe in the background for subsequent plays.
  3. Use the measured bits/s × 0.8 as `max_streaming_bitrate`, clamped to 420 kbps–120 Mbps.
- **`MaxBitrate(n)`** uses `n` directly.
- A quality change renegotiates with `reason: quality_change`.

### 7.8 Platform integrations

- **Media Session** (bridge):
  - metadata: title, series or year, season, and artwork from `image_url`;
  - action handlers: play, pause, seekbackward/forward (skip lengths), seekto, previoustrack,
    nexttrack, stop;
  - `setPositionState` on every timeline change, throttled to 1 Hz.
- **Wake lock:** `navigator.wakeLock.request('screen')` while playing. Release it on pause or
  close, and re-request it on `visibilitychange` back to visible. A request that resolves after
  the lock stopped being wanted is released at once.
- **Fullscreen:**
  - `root.requestFullscreen()`, or `video.webkitEnterFullscreen()` on iOS;
  - `fullscreen` stays in sync from `fullscreenchange`/`webkitbeginfullscreen`/
    `webkitendfullscreen`;
  - lock landscape on mobile when supported;
  - `close()` leaves DOM fullscreen, WebKit video fullscreen, and Picture-in-Picture, and
    unlocks the orientation.
- **PiP:** `video.requestPictureInPicture()`; `pip` stays in sync from `enterpictureinpicture`/
  `leavepictureinpicture`.
- **AirPlay:** available when `WebKitPlaybackTargetAvailabilityEvent` fires;
  `webkitShowPlaybackTargetPicker()`.

### 7.9 Preferences (`prefs.rs`)

- `PlayerLocalPrefs` lives in `localStorage["mchub_player_prefs_v1"]`. Parse failures fall back
  to defaults.
- Writes are debounced 300 ms.
- Volume and mute are applied on attach.

### 7.10 Preview backend

`preview.rs` is kept as a **demo-only** backend. When `PublicConfig.demo_mode` is true and the
requested id starts with `preview-`, every command routes to `preview::*`; otherwise they route
to the real engine. It is the UI gallery for reviews and screenshots:

| Id | Shows |
| --- | --- |
| `preview-ep-2` | Resume prompt |
| `preview-movie` | Movie |
| `preview-live` | Live TV |
| `preview-error` | Error |

### 7.11 In-player navigation

`play_item` and channel zapping do the following, in order:

1. stop the old handle;
2. call `crate::AppContext::replace_path("/watch/{id}")`, which replaces history without
   remounting the page;
3. open the new item.

`requested_item_id` is written synchronously, so `pages/watch.rs` doesn't reopen.

**Start position from the URL.** `/watch/{id}?t=<secs>` starts at that time.
`?start=resume` starts at the saved resume point without the resume prompt (Continue Watching
links use it). `t` wins when both are present. A plain `/watch/{id}` with a saved position shows
the resume prompt. When the route stops naming an item, the page closes the player.

---

## 8. Player UI

Files: `crates/mchub-web/src/player/ui/{mod.rs, controls.rs, seek_bar.rs, menus.rs, panels.rs, overlays.rs, subtitles.rs, keyboard.rs, state.rs, format.rs}`, `crates/mchub-web/src/pages/watch.rs`, the immersive route and the `navigate_back_from_watch` helper in `shell.rs` (backed by `AppContext::can_history_back_from_watch`), player icons in `icons.rs`, and the **Native player** block in `styles/mchub.css`.

**Layout.**

- `/watch/*` is immersive (`Route::is_immersive`). It shows no sidebar, header, mobile nav,
  announcement banners, offline strip, or skip link.
- The player fills the dynamic viewport (`100dvh`) on a black stage. It stays dark in both themes:
  the OSD, menus, sheets, cards, and the shortcuts dialog use the player's own `--mhp-*` tokens
  over solid translucent scrims, never gradients or `backdrop-filter`.
- **Wide and compact.** One breakpoint is shared by the CSS and Rust (`is_compact_viewport`). The
  layout is *wide* at 960 px wide or more and taller than 520 px, and *compact* otherwise.
  - **Wide:** Episodes, Chapters, Channels, and Chat dock on the right as non-modal
    `role="complementary"` panels, 380 px wide. The video, subtitle canvases, and controls shrink
    to the remaining width instead of being covered. Shortcuts keep working and the OSD isn't
    pinned. Menus are popovers; CC and Audio anchor above their buttons, clamped to the stage
    and clear of a docked panel.
  - The dock is an inline-size container (`mhp-dock`), about 58 px narrower than the window and
    380 px narrower again beside a docked panel. Its thresholds keep the elapsed time and the
    always-visible end-time readout legible alongside the controls, so as it narrows, controls step
    aside in this order:
    1. AirPlay, and `"Playback will end at hh:mm"` shortens to `"Ends at hh:mm"`;
    2. the volume slider;
    3. previous/next (VOD);
    4. Chapters (while the Chapters panel is docked, its toggle stays and Picture in Picture
       steps aside instead, so the toggle can close the panel; keyboard focus then waits for the
       widening dock to show the toggle again);
    5. skip back/forward and dock dividers;
    6. the speed pill;
    7. previous/next channel (Live TV), `"Ends at"` shortens to `"Ends"`, and the `/ total` half of
       the duration readout steps aside.

    Each stays reachable from the keyboard, the Episodes/Channels panel, the seek bar, or
    Settings. In every layout the right-hand buttons keep their size and, as a last resort, the
    time readout truncates, so the two button groups never overlap or leave the dock.
  - **Compact:** Chat keeps the video visible. In portrait a 16:9 video sits above the chat; in
    landscape the chat docks beside the video (`min(380px, 44vw)`). Episodes, Chapters, Channels,
    and menus are modal sheets: bottom sheets with a drag-down grip in portrait (capped at 560 px
    wide and centred from 600 px wide up, while Chat stays full-width docked), and full-height
    right sheets in short landscape.
- Safe-area insets are respected.

**OSD.**

- It auto-hides after 3 s of inactivity while playing or buffering (buffering shows only the
  spinner). It stays visible while paused, while a menu, a compact modal sheet (Episodes,
  Chapters, Channels), or the shortcuts overlay is open, while scrubbing or seeking, and while a
  pointer is pressed on the controls. Docked panels (wide panels and Chat) don't pin it. The
  cursor hides with it.
- Only keyboard focus (`:focus-visible`) inside the controls pins it; mouse clicks don't. Tab
  reveals hidden controls.
- A tap on a paused frame hides the OSD so the frame can be viewed clean.
- On desktop the centre play button hides while playing; the dock's play button stays.

- **Top bar:** split into two compact flat scrim islands so the upper centre of the video frame
  stays unobstructed:
  - Left island: Back (`history.back()` when the previous entry is in-app, otherwise `/`; never
    leaves the app) plus title and subtitle (`Series · S01E02`, with full text in `title`). The
    document title follows the item.
  - Right island: borderless ghost actions for Chat (watch-party panel) and Report a problem.
- **Centre:**
  - Big play/pause (tap targets of at least 44 px).
  - Buffering spinner.
  - Feedback chips ("−10 s", "+30 s", "Live TV can't seek").
  - A status stack with "Switching stream…" and a network pill (`role="status"`) shown while
    buffered playback continues: "You're offline" after 1.5 s offline, or "Reconnecting…" after
    3 s without the app WebSocket.
- **Bottom:**
  - Seek bar:
    - GPU-composited (`transform`) track, buffered ranges, integrated segment bands inside the
      track, chapter ticks, borderless circular thumb, and hover preview fill + hover tick;
    - a persistent hover/scrub tooltip with the trickplay thumbnail (sprite cropped by CSSOM
      `background-position`), the time, and the chapter name. It also shows briefly for keyboard
      seeks;
    - `role="slider"` with `aria-valuetext`. `←`/`→` step by the skip lengths (Shift for the
      larger step), PageUp/PageDown by 60 s, and Home/End jump to the ends.
  - Times and always-visible end time:
    - elapsed plus a 2-state toggle cycling total (`12:14 / 42:30`) and remaining
      (`12:14 / −30:16`);
    - a dedicated always-visible wall-clock finish readout (`"Playback will end at hh:mm"` on wide
      docks, `"Ends at hh:mm"` on mid-width/docked/mobile portrait, omitted on Live TV) driven by a
      cached `Intl.DateTimeFormat` and minute-aligned timer while paused, accounting for playback
      rate with accent-tinted clock + co-located speed pill when rate ≠ 1×.
  - Controls row: play/pause, skip back/forward (labelled with the skip lengths),
    previous/next, and volume (button plus slider; the slider is hidden on touch). Live TV shows
    the LIVE badge and programme progress instead. While `behind_live`, the badge becomes a
    "Go live" button (`aria-label="Jump to live"`).
  - Right side: subtitles (CC), audio (with two or more tracks), episodes (channels on Live TV,
    with a TV icon), chapters, settings, PiP, AirPlay (only when available; it steps aside first
    when the dock is narrower than 760 px, or 1040 px in the wide layout), and fullscreen. CC
    looks "indicated" while a subtitle or an offset is active, and Settings while one of its own
    options (quality, speed, aspect, repeat, skip segments, skip lengths) isn't at its default.
    In a phone-width dock (under 400 px), a live channel with captions and several audio tracks
    drops the mute button (`M` and the device's volume keys still work) so the badge and every
    `>= 44 px` control fit.
- **Subtitles (CC) menu:** Off and each track. Tags show Forced, SDH, and the renderer only when the
  title doesn't already say so; burned-in tracks get an amber Burn-in tag. Below the list:
  - **Style** (subtitle appearance): size, color, background, outline (forced on when there's no
    background), position, and font, with a preview over light and dark samples. Cues are drawn
    with `-webkit-text-stroke` and `paint-order`, scaled to the cue size, never `text-shadow`.
  - **Subtitle offset**, shown while a subtitle is active and disabled for burned-in tracks:
    ±0.1 s, ±0.5 s, ±1 s, and ±5 s steps up to ±30 s (the same limit as `G`/`H`), and Reset.
  - **Secondary subtitle** (text tracks only).
- **Audio menu:** the audio tracks.
- **Settings menu:**
  - Quality: Auto (with the current bitrate) and the presets no taller than the source, labelled
    resolution first, with the source tier marked "Original".
  - Speed (`PLAYER_PLAYBACK_RATES`).
  - Aspect ratio.
  - Version (when there are two or more).
  - Skip segments: Ask, Skip, or Ignore for each segment type.
  - Skip lengths: back 5/10/15/30 s and forward 10/15/30/60 s, stored in the player prefs. The
    skip buttons, arrow keys, seek slider, double-tap seek, and shortcuts dialog follow them.
  - Autoplay next (episodes with a next item only).
  - Repeat this video (session only, not on live; it suppresses Up Next).
  - Picture-in-picture (mobile) and AirPlay (whenever it's available).
  - Playback info (stats panel).
  - Keyboard shortcuts (hidden on touch-only devices).
- **Overlays:**
  - **Resume prompt** (`AwaitingStart`): backdrop, title, "Resume from 12:14" (primary,
    focused), and "Start over". The watched and remaining times always add up to the runtime.
    When the browser blocks autoplay, a card with one Play button replaces it.
  - **Skip button:** "Skip intro" / "Skip recap" / "Skip preview" / "Skip ad", bottom-right,
    focusable; `Enter` activates. During the credits, the Up Next card replaces it.
  - **Up Next card:** thumbnail, "Up next · S1 E3", title, a countdown ("Paused · N s left" while
    paused), "Play now", and "Cancel". It is width-capped on short landscape and collapses to a
    compact single-row bar above the dock in portrait Chat. With autoplay off it shows no
    countdown.
  - **End card:** "Play now" (focused) for the next item, "Watch again", and "Back"; with no
    next item, "Watch again" (focused) and "Back". Cancelling Up Next only stops its countdown,
    so the end card still offers the next item.
  - **Error card:** the item title, the detail, Try again (when recoverable, focused), Report a
    problem, and Back (primary and focused when the error isn't recoverable). Report is hidden
    while the browser is offline. A recoverable error's card then says "You're offline" and
    retries once the connection returns; any other error keeps its own message.
  - **Stats panel** (top-left, monospace values, scrollable). It is hidden behind the resume,
    end, and error cards, and polls the server only while visible. On compact layouts it stays
    clear of transport controls (hiding the centre row in compact landscape so the dock's play
    button takes over, and capping its height above the centre row in portrait). Subtitles,
    Skip and Up Next paint above it, so a cue stays readable and the countdown buttons stay
    usable over the panel. It shows:
    - engine and play method;
    - container and video/audio codecs;
    - resolution and decoded size;
    - bitrate;
    - transcode reasons, humanized with `api::humanize_transcode_reason`;
    - hardware acceleration and transcode progress;
    - dropped/total frames, buffer ahead, and bandwidth estimate.
- **Panels:**
  - Episodes, grouped by season, with progress bars. The current row shows live progress and a
    "Watching" or "Paused" badge. Selecting it doesn't reload the item; on compact it closes the
    sheet.
  - Chapters, with thumbnails when available.
  - Channels, for live TV, with the same current-row behaviour.
  - Chat (`player::integrations::WatchPartyPanel`), embedded under a single header.
- **Text cue overlay:**
  - Rendered from `active_cues` (primary) and `secondary_cues` (above the primary, and smaller at
    every size). The appearance is read once per render through a memo.
  - The cue size scales with the player (container query units, never below 12 px).
  - Positioned bottom, raised, or top. It rises above the OSD when the OSD is visible, and above
    the skip button or Up Next card.
  - `white-space: pre-line`, text nodes only.
- **Keyboard.** Shortcuts are ignored while typing (including IME composition) and act only while
  Playing, Paused, or Buffering. Outside a text field, Esc, `?`, and Tab work in every state;
  inside one, Esc still closes an open panel. Held keys repeat only for arrow seeks and volume;
  a held Esc steps back only once. `?` closes an open menu or compact sheet before showing the
  shortcuts, and focus returns to that menu's or sheet's button afterwards. A focused button keeps its own Enter and Space. `Ctrl`/`Cmd+K` (global search)
  is off on `/watch`.

  | Key | Action |
  | --- | --- |
  | `Space`/`K` | Play/pause |
  | `J`/`←` | Back by the skip-back length (`Shift+←`: the larger step) |
  | `L`/`→` | Forward by the skip-forward length (`Shift+→`: the larger step) |
  | `↑`/`↓` | Volume ±5 % |
  | `M` | Mute |
  | `F` | Fullscreen |
  | `C` | Cycle subtitles |
  | `A` | Cycle audio ("Only one audio track" when there's nothing to cycle) |
  | `G` / `H` | Subtitle offset −0.1 s / +0.1 s |
  | `P` | PiP |
  | `N` / `Shift+P` | Next / previous episode or channel (`Shift+P` past the first 5 s of an episode or movie restarts it instead) |
  | `S` | Skip segment |
  | `0`–`9` | Seek to 0–90 % |
  | `Home`/`End` | Start / end (on Live TV, `End` goes live when behind) |
  | `PageUp`/`PageDown` | Next / previous chapter |
  | `,`/`.` | Frame step while paused |
  | `<`/`>` | Speed down/up |
  | `I` | Stats |
  | `?` | Shortcuts help |
  | `Esc` | Close the shortcuts help, then step back one menu level, then close the panel, then playback info, then return focus from the controls to the video, then exit fullscreen |

  The larger step is the skip length doubled, at least 30 s and at most 300 s.

- **Touch:**
  - A single tap toggles the OSD. Taps in the centre third respond at once.
  - A double tap on the left or right third seeks by the skip lengths, with ripple feedback. On
    touch it never toggles fullscreen.
  - A tap that closes a menu or sheet doesn't also toggle playback.
  - A tap on Skip or Up Next while the controls are hidden acts on it at once, and the controls
    appear only after it, so the card doesn't slide away under the finger. For 400 ms the
    controls that appear and the video ignore taps, so a quick second tap doesn't hit a control
    that just appeared.
  - Cancelling Up Next puts Skip credits in its place. Skip credits ignores taps and clicks for
    half a second, so a double tap or click on Cancel doesn't skip the credits.
  - In the compact layout, the top and bottom bars show icons only (`>= 44 px` tap targets),
    Picture-in-picture moves into Settings, and the volume slider and keycap hints are hidden. In
    compact portrait (without Chat), skip back/forward and previous/next flank the centred
    play/pause button. In short landscape (`<= 520 px` tall), the centre transport row hides and
    play/pause, skip back/forward, and the time readout move into a compact two-row dock (leaving
    previous/next to the Episodes/Channels sheet). On the narrowest phones (dock under 720 px)
    the speed pill steps aside, then (under 660 px) the elapsed half of an "Ends at" readout;
    when Chat is open beside the video, lower-priority dock controls hide so every `>= 44 px`
    target fits. In portrait Chat, the centre transport row
    likewise hides and play/pause moves into the two-row dock so the 16:9 video stays unobstructed.
    With Chat open in portrait (phone or tablet) or on a short landscape, the elapsed time and the
    chosen readout (total, remaining, or "Ends at"; tap to cycle) sit either side of the seek bar
    in its own row, and the speed shows in Settings.
  - Home poster play badges are always visible on touch devices.
- **Mouse:**
  - Clicking the empty stage toggles play/pause after 190 ms, so a double click toggles fullscreen
    instead.
  - It counts only when the first click also lands on the empty stage. Fullscreen doesn't toggle
    when the first click opened the player, hit a button that went away, or closed a menu.
  - A slower double click lets the first click's play/pause through, then undoes it.
  - Hover styles apply only on hover-capable devices.
- **Accessibility:**
  - Every control has an accessible name. Each menu is a `role="dialog"` holding `role="menu"`
    lists with `menuitemradio` and `aria-checked`, and its trigger has `aria-haspopup="dialog"`.
    `→` opens a submenu row. A list of choices (tracks, quality, speed) is one Tab stop that
    the arrow keys move within, and the Style and skip-length radio groups use roving
    `tabindex`.
  - An `aria-live="polite"` region announces track, speed, quality, fullscreen, and PiP changes.
  - Focus is trapped in menus and modal sheets, but not in docked panels. Closing with the
    keyboard returns focus to the trigger; closing with the pointer focuses the stage. Cards
    focus their primary action. While an item loads, the faded dock and centre row leave the Tab
    order. When a focused control goes away, focus moves to the player so the keyboard shortcuts
    keep working and the OSD can auto-hide again. That happens when:
    - its card closes;
    - Playback info opens or closes;
    - Skip, Up Next or Go live leaves;
    - loading or buffering hides the centre transport or the dock.
  - Activating Go live from the keyboard, or starting playback while the centre Play has focus on
    a mouse device (where it hides while playing), moves focus to the dock's Play/Pause.
  - Touch targets are at least 44 px under `(pointer: coarse)`.
  - `prefers-reduced-motion` turns off transitions.
- **AetherFlow contract** (`crates/mchub-web/tests/design_contract.rs`):
  - no gradients, `backdrop-filter`, `text-shadow`, or `drop-shadow`;
  - `box-shadow` only `none` or `var(--af-v2-shadow-popover)`;
  - radii only from the allowed set;
  - `font-weight` at most 600 and `font-size` at least 12 px;
  - no inline `style="…"` (single-property `style:prop=` is fine);
  - any new token must exist in both `:root` and `html[data-theme="light"]`.

---

## 9. Integrations

Files:

- `crates/mchub-web/src/player/integrations.rs`
- Watch entry points in `pages/home.rs` (and any other "Open in Jellyfin" call sites)
- `pages/issues.rs` (draft consumption)
- `AppContext` helpers in `lib.rs`
- the **Player integrations** CSS block

The server-side snapshot work is in `crates/mchub-server/src/issues.rs` and
`crates/mchub-server/src/player/` (B-SERVER).

- **Watch entry points:**
  - `AppContext::open_watch(item_id)` validates `is_safe_media_id(item_id)` and calls
    `navigate("/watch/{item_id}")`.
  - **Card and continue-watching actions:** Playable `MediaItem` entries (`Movie`, `Series`,
    `Episode`, `LiveTv` with a safe `item.id`) across Home poster shelves, the Continue Watching
    row, and library search results navigate in-app to `/watch/{id}` (preserving native link
    behaviour for modified/non-primary clicks). Continue Watching cards with a saved position
    link to `/watch/{id}?start=resume`, so they resume without the prompt. When `item.jellyfin_url` is set, "Open in
    Jellyfin" stays available as a secondary external-link icon action in the card footer.
    Non-playable items retain their prior behaviour. Upcoming calendar entries (`UpcomingDrop`)
    carry Sonarr/Radarr/Seerr calendar ids rather than Jellyfin item ids and currently stay
    non-playable cards.
  - **Live channel cards:** the footer "Watch" link navigates in-app to `/watch/{channel_id}`,
    with the secondary "Open in Jellyfin" icon link kept beside "Help" when configured.
  - **Demo mode:** Watch navigates directly to `/watch/{id}` with no demo-mode toast so demo items
    play the embedded demo media (or the preview backend while `preview.rs` handles the route).
- **Watch party (`WatchPartyPanel`):**
  - Mounted by the player UI with `controller: PlayerController` and `on_close: Callback<()>`;
    fills its host container (`width: 100%; height: 100%; min-width: 0; min-height: 0`) so it fits
    both the 380 px docked panel and the compact layouts ([§8](#8-player-ui)). Embedded in the
    player it shows a single header with the channel name as its subtitle. Carries `data-ui="v2"`
    so shared AetherFlow v2 primitives stay styled independently of the host wrapper.
  - Shows the title's default chat channel (`MediaKind::default_channel()`) in a compact live
    view: loads the last 50 top-level messages (`GET /api/hub/chat/channels/{slug}/messages?limit=50`;
    the live list keeps 50, or up to 300 while scrolled up),
    subscribes over WebSocket (`WsClientEvent::Subscribe`), resyncs on `resync_epoch`, and handles
    `MessageCreated` (including reply-count increments), `MessageUpdated` (preserving
    `viewer_reacted`), `MessageDeleted`, `MessageReactionUpdated` (with one-click toggle on
    existing chips via `POST /api/hub/chat/messages/{id}/reactions`), and `ChannelsUpdated`.
  - Messages whose `media_ref.item_id` matches the current `item.id`, `series_id`, or
    `resolved_from` are highlighted; non-matching media tags render statically so tapping them
    cannot interrupt playback. Bodies are rendered as text nodes only (never `inner_html`),
    reusing `mchub_models::parse_message_segments` for `@mentions` and interactive spoiler toggles.
  - The composer posts via `POST /api/hub/chat/channels/{slug}/messages` with the current title's
    `MediaRef` attached and an optional timestamp toggle chip (hidden on live TV). Turning the chip
    on latches the current position (`at 12:34`) until the message is sent or the chip is turned
    off, and the message is prefixed with `[m:ss] ` or `[h:mm:ss] ` unless the draft already
    begins with one. Leading `[m:ss]`/`[h:mm:ss]` tags in messages matching the current `item.id`
    render as seek buttons calling `controller.seek_to` (disabled until the session is seekable;
    static text on live TV). On compact layouts a seek button also closes the chat sheet so the
    video shows.
  - Archived channels replace the composer with the compact read-only archived banner (and HTTP
    `409` responses refresh channel state). Active mute (`403`), rate-limit (`429`), validation, and
    network errors render inline inside the panel (`role="alert"`) so they stay visible even in
    fullscreen. Non-`Escape` keystrokes stop propagation inside the composer textarea so player
    shortcuts cannot hijack typing (Tab still moves focus out, and IME composition is left
    alone); `Escape` invokes `on_close`. The composer takes focus on open only on desktop.
  - Matches `pages/discuss.rs` read tracking by calling `POST /api/hub/chat/channels/{slug}/read`
    for non-archived channels on initial bottom-scrolled load, on outbound send, when new messages
    arrive while following the bottom, and when jumping/scrolling back to the latest message.
- **Report a problem (`report_problem`):**
  1. Pause playback (`controller.pause()`) and leave fullscreen and Picture-in-Picture.
  2. When item metadata is loaded, set `AppContext.issue_draft` with:
     - `media_kind` (`MediaKind::Series` for episodes to match `MediaKind::ISSUE_CHOICES` and
       `/issues` media filtering, `MediaKind::LiveTv` for live channels, otherwise `item.kind`);
     - `media_item_id` (`Some(item.id)`);
     - `media_title` (series name for episodes when present, channel name for live TV, otherwise
       `item.title`);
     - `media_detail`, e.g. `"S01E02 · at 12:34"` for episodes (falling back to the resume position
       before a session starts), `"Channel 101 · Evening Bulletin"` for live TV, or `"at 1:02:03"`
       for movies;
     - `platform: Web` and `from_native_player: true`;
     - `diagnostics`: a short plain-text summary of the player state (the error, if any; engine
       and play method; transcode reasons; codecs and resolution; and similar), with no handles
       or URLs.
  3. Navigate to `/issues?new=1`. When `pages/issues.rs` consumes `issue_draft`, it skips hydrating
     an older synced `issue:new` draft on mount, preserves/re-triggers the
     `/api/hub/issues/playback-context` fetch even if the report drawer effect already ran while
     open, checks for duplicate reports, and highlights the "TV show" choice for both `Series` and
     `Episode` drafts. For a draft from the player it also:
     - preselects Web browser and applies the playback snapshot without the "Yes, use this"
       confirmation, but only when the snapshot is for the reported item;
     - shows the diagnostics in a "Playback diagnostics attached from player" card and appends
       them to the description on submit;
     - offers a "Back to watching" link (and a toast action after submitting) that returns to
       the item at the reported position (resuming when the position isn't known). The player
       tags the report's history entry, so from that entry the link goes back to the player's
       own entry, rewrites it to `/watch/{id}?t=<position>` (`?start=resume` when the position
       isn't known) as it lands, and starts there, so a
       reload (and the synced workspace route, which Back/Forward now update like any
       navigation) lands there too. The history gains no duplicate player entry, and the
       player's Back still leads where it did before the report. If the player had switched to
       another item in place since, the reported item opens there instead, and a second click
       before the first lands is ignored. Anywhere else it replaces the
       report's entry with `/watch/{id}?t=<position>` (or `?start=resume`), which is also the
       link's address for opening in a new tab. Either way the player's Back never reopens the
       report.

  The server makes `/api/hub/issues/playback-context` prefer the user's most recent native
  player handle, whether live or stopped within the last 10 minutes, over Jellyfin session
  scraping. It builds the `PlaybackSnapshot` from the handle:
  - client "McHub Web" and the browser family;
  - play method and transcode reasons;
  - codecs, container, and bitrate;
  - subtitle codec;
  - position.

  The suggestion then describes exactly what the player was doing.
- **Chat about this** (top bar → Chat) opens the panel in place; playback continues.

---

## 10. Demo mode

With `MCHUB_DEMO_MODE=true`, the player endpoints serve embedded, synthetic, MIT-licensed assets
from `crates/mchub-server/assets/demo-player/`. They are generated by
`scripts/gen_demo_player_assets.py` and their provenance is recorded in that
directory's `README.md`. The assets are:

- `demo.mp4`: 45 s, H.264 + AAC, `+faststart`, about 1.04 MB.
- `demo-trickplay-320.jpg`: 5×5 tiles of 320×180, 2 s interval, 23 thumbnails.
- `demo.en.tracks.json`.
- `demo.en.vtt`.
- `demo.styled.ass`.

Behaviour:

- Every demo catalog item (movies and episodes) plays this file as `direct_play` `Progressive`
  with Range support.
- Every item gets:
  - chapters (Cold Open, Intro, Feature Preview, Outro);
  - segments (Intro 3–12 s, Outro 38–45 s);
  - trickplay;
  - one audio track;
  - subtitle tracks: English (text) and Styled (ASS).
- Demo episodes form a queue (previous/next/episodes) within their demo series.
- Demo live channels play the same file with `is_live: true` and `can_seek: false`.
- Events, stats, and stop are accepted and no-op.

---

## 11. Vendored libraries and licensing

The repository is MIT. jellyfin-web and Jellyfin server are GPL-2.0; use them as behavioural
references only and copy no code from them. Vendored files live under
`public/player/vendor/<name>-<version>/` and are produced by `scripts/vendor_player_libs.sh`.
The script:

- downloads the pinned npm tarballs;
- verifies the npm `integrity` sha512;
- installs bundling dependencies from the committed lockfile in `scripts/player-vendor/` using
  `npm ci --ignore-scripts` inside `~/.cache/mchub-player-vendor/work` (portable Node.js `v22.14.0`
  verified against nodejs.org `SHASUMS256` and pinned SHA-256 digests; Node is never needed at
  build or runtime);
- bundles the ESM entry points with esbuild (`scripts/player-vendor/bundle.mjs`) and strips
  trailing `sourceMappingURL` comments (maps are not shipped);
- writes `public/player/vendor/THIRD_PARTY_NOTICES.md` with package integrities, sizes, and
  per-file SHA-256 digests.

| Library | Version | License | Files |
| --- | --- | --- | --- |
| hls.js | 1.7.5 | Apache-2.0 | `hls.min.mjs`, `hls.worker.js`, `LICENSE`, `LICENSE-Apache-2.0.txt` |
| jassub | 2.5.38 | MIT, with bundled `abslink` (Apache-2.0) and `throughput` (MIT). The WASM statically links libass 0.17.5 (ISC), GNU FriBidi 1.0.16 (LGPL-2.1+), FreeType 2.14.3 (FTL elected), HarfBuzz 8.5.0 (Old MIT), Brotli 1.2.0 (MIT), zlib (Zlib), and the Emscripten runtime (MIT; musl MIT; LLVM libc++/compiler-rt Apache-2.0 with LLVM Exception). `default.woff2` is Liberation Sans (OFL-1.1) | `jassub.mjs` (bundled), `jassub-worker.js` (bundled module worker), `wasm/jassub-worker.js`, `wasm/jassub-worker-modern.js`, `wasm/jassub-worker.wasm`, `wasm/jassub-worker-modern.wasm`, `default.woff2`, `LICENSE`, `LICENSE-LGPL-2.1.txt`, `LICENSE-FTL.txt`, `LICENSE-Apache-2.0.txt`, `LICENSE-OFL-1.1.txt`, `NOTICE.txt` (every bundled and linked notice) |
| libbitsub | 1.13.3 | MIT | `libbitsub.mjs` (bundled), `libbitsub-worker.js` (extracted same-origin module worker), `pkg/libbitsub.js`, `pkg/libbitsub_bg.wasm`, `pkg-compat/libbitsub.js`, `pkg-compat/libbitsub_bg.wasm`, `LICENSE` |

jassub licensing notes:

- FreeType is dual-licensed. McHub elects the FreeType License, so no GPL text ships, and
  `NOTICE.txt` carries the FTL credit line.
- FriBidi is LGPL-2.1. jassub doesn't tag its npm releases, so the notices link the commit npm
  published as 2.5.38 (`fe37d397`). Its pinned submodules and Emscripten build scripts are the
  corresponding source needed to rebuild and relink FriBidi.
- Fontconfig, Expat, and libunibreak were checked and are not linked into these builds.

Bundle-time adjustments recorded in `scripts/player-vendor/bundle.mjs` and
`public/player/vendor/THIRD_PARTY_NOTICES.md`:

- **`jassub` `rvfc-polyfill` substitution:** upstream depends on GPL-3.0 `rvfc-polyfill` for a pure
  side-effect `requestVideoFrameCallback` polyfill. To keep the bundle MIT-compatible, esbuild
  aliases it to McHub's minimal MIT fallback shim (`scripts/player-vendor/rvfc-shim.js`).
- **`jassub` `lfa-ponyfill` stub:** aliased to a no-op (`scripts/player-vendor/lfa-stub.js`)
  because McHub enforces `connect-src 'self'` and sets `queryFonts: false`.
- **`libbitsub` same-origin module worker:** upstream creates a `blob:` URL worker inside
  `dist/ts/worker.js`, which would violate `worker-src 'self'`. Under libbitsub's MIT license, the
  bundler extracts `createWorkerScript()` verbatim into `libbitsub-worker.js`, instantiates it via
  `new URL('./libbitsub-worker.js', import.meta.url)`, and rewrites relative `../../pkg/` and
  `../../pkg-compat/` URLs to `./pkg/` and `./pkg-compat/`.

The libraries are loaded lazily by `crates/mchub-web/js/player-bridge.js` (a wasm-bindgen module
snippet) through `import()`. hls.js is loaded only for HLS streams, jassub only when an ASS track
is selected, and libbitsub only for bitmap tracks.

---

## 12. Verification

- **Rust:**
  - `cargo fmt --all -- --check`
  - `cargo clippy --workspace --all-targets -- -D warnings`
  - `cargo clippy -p mchub-web --target wasm32-unknown-unknown -- -D warnings`
  - `cargo test --locked`, which includes `design_contract`
  - `trunk build --release`
- **Server tests:**
  - A mock Jellyfin (axum on an ephemeral port) serving the **redacted** fixtures.
  - Profile builder unit tests.
  - Playlist rewrite tests:
    - token stripping;
    - `#EXT-X-IMAGE-STREAM-INF` dropped;
    - absolute URI, `..`, or `METHOD=AES-128` rejected;
    - live bare paths accepted.
  - Allowlist tests, Range passthrough tests (206/416/HEAD), handle ownership tests (foreign
    session → 404), CSRF tests, the reaper test, and route/path-builder parity tests.
- **End to end** (Playwright, McHub against the real Jellyfin 12.4). The suite runs in both Chrome for
  Testing and Firefox, which take different negotiation paths: the multi-track and PGS items
  direct-play in Chrome but transcode over hls.js in Firefox.
  Each scenario checks Jellyfin's `/Sessions` for the play method, pause state and `Stopped`.
  It fails on any of these:
  - a cross-origin request from the page;
  - a token in a request URL or in a player API or playlist body;
  - a CSP violation.

  The scenarios:
  - DirectPlay start, seek, and pause, mirrored in Jellyfin's `PlayState`.
  - Resume persistence, and the resume prompt on reopen.
  - HEVC 10-bit → transcode over HLS (hls.js).
  - Multi-track item: text subtitles, and an audio switch that renegotiates.
  - ASS through jassub with attached fonts, and PGS through libbitsub. Each is checked by
    diffing a paused frame with the track on and off.
  - Chapter-name skip intro: the `Intro` chapter becomes a segment and `S` skips to its end.
  - Next-episode autoplay, and series → next-up resolution.
  - Live TV start, zap, and stop (live streams released).
  - Live TV go-live: after a 25 s pause the player reports `behindLive`, and `goLive()` resumes
    much closer to the edge, with Jellyfin unpaused.
  - Trickplay: hovering the seek bar shows a same-origin tile cropped from Jellyfin's sprite
    sheet.
  - Expired-handle reconnect: the handle is retired behind the player's back, the player
    renegotiates once, and playback continues.
  - `pagehide` stop with the service worker in control.
  - Report a problem: the draft names the title, preselects Web browser, attaches player
    diagnostics, and "Back to watching" returns to the item and plays.
  - Demo mode playback from Home's Continue Watching, which resumes directly
    (`?start=resume`).
  - Screenshot pack of every UI state in dark and light themes, at desktop and mobile sizes.

---

## 13. Parity matrix

| jellyfin-web feature | McHub | Notes |
| --- | --- | --- |
| DirectPlay / DirectStream / Transcode negotiation | ✅ | Server-built DeviceProfile from a real probe |
| hls.js + native HLS | ✅ | Native only on WebKit |
| Resume prompt / start position | ✅ | |
| Chapters, chapter images | ✅ | |
| Trickplay thumbnails | ✅ | |
| Media segments (skip intro/outro/…) with Ask/Skip/Ignore | ✅ | Plus chapter-name fallback |
| Up Next + autoplay, remember tracks | ✅ | |
| Audio track switch (in place / renegotiate) | ✅ | `IsSecondaryAudio` profile |
| Text subs with appearance settings | ✅ | Overlay; no `text-shadow` (stroke instead) |
| ASS/SSA (libass) with attachments | ✅ | jassub instead of libass-wasm |
| PGS / VobSub | ✅ | libbitsub, burn-in fallback |
| Secondary subtitle, subtitle offset | ✅ | |
| Quality / bitrate test / max bitrate | ✅ | Test measures client ↔ McHub |
| Versions (media sources) | ✅ | |
| Speed, aspect ratio, fullscreen, PiP, AirPlay | ✅ | |
| Media Session, wake lock | ✅ | |
| Keyboard shortcuts, touch double-tap seek | ✅ | |
| Playback info / stats | ✅ | |
| Live TV: programme info, channel zapping, guide | ✅ | No DVR seek |
| Session reporting (Playing/Progress/Ping/Stopped) | ✅ | |
| SyncPlay, cast/remote control, music/books players, downloads | ❌ | Out of scope ([§1](#1-scope)) |

---

## 14. File ownership

Parallel builders work in separate worktrees from the skeleton commit. Stay inside your own
files. If you need something from another area, write it in your final report rather than
editing outside your scope.

| Builder | Owns |
| --- | --- |
| **B-SERVER** | `crates/mchub-server/**` (new `src/player/` module; `state.rs`, `lib.rs` CSP/static/cache, `error.rs` `Coded`, `media.rs` image `kind`, `issues.rs` playback-context preference); `crates/mchub-server/assets/demo-player/**`; `crates/mchub-server/tests/**`; server dependency changes in `crates/mchub-server/Cargo.toml`; this doc §3–§6 and §10; `ARCHITECTURE.md` §1 (API contract) and §2 (backend module map) |
| **B-ENGINE** | `crates/mchub-web/src/player/{mod.rs, controller.rs, engine.rs, session.rs, capabilities.rs, bridge.rs, subtitles.rs, prefs.rs, media_session.rs, preview.rs}`; `crates/mchub-web/js/**`; `public/player/**`; `scripts/vendor_player_libs.sh`; web-sys features in the root `Cargo.toml` (insert after `"MediaQueryList",`); this doc §7 and §11 |
| **B-UI** | `crates/mchub-web/src/player/ui/**`; `crates/mchub-web/src/pages/watch.rs`; `crates/mchub-web/src/shell.rs` (immersive route); `crates/mchub-web/src/icons.rs`; the **Native player** block in `styles/mchub.css` (new tokens go in both themes); web-sys features in the root `Cargo.toml` (insert after `"HtmlIFrameElement",`); this doc §8; `ARCHITECTURE.md` §3 (frontend module map) and §4 (CSS vocabulary) |
| **B-INT** | `crates/mchub-web/src/player/integrations.rs`; `crates/mchub-web/src/pages/home.rs`; `crates/mchub-web/src/pages/issues.rs`; `crates/mchub-web/src/lib.rs` (`AppContext` helpers only); the **Player integrations** block in `styles/mchub.css`; this doc §9 |

The controller's public API (signals and command signatures) is frozen for the parallel phase:

- B-ENGINE may add private engine state and new commands.
- B-ENGINE must not rename or remove anything the UI uses.
- B-UI and B-INT use only the public controller API.
