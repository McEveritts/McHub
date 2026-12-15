# Third-Party Notices — Native Player Vendored Libraries

These runtime assets are produced deterministically from pinned npm tarballs by
`scripts/vendor_player_libs.sh`. Node.js is only used when regenerating this
directory and is never required to build or run McHub.

## Pinned Packages

### hls.js 1.7.5
- **License:** Apache-2.0 (`hls.js-1.7.5/LICENSE`, `hls.js-1.7.5/LICENSE-Apache-2.0.txt`)
- **Upstream:** https://github.com/video-dev/hls.js/tree/v1.7.5
- **Tarball:** https://registry.npmjs.org/hls.js/-/hls.js-1.7.5.tgz
- **Integrity:** `sha512-QeE7+eC4fQ5LoeUbfg86tf6M5Nr9LMPMtRCRN42SsKM7AAKGjNULFFlWfKlNZDtBbFBmwQ8VM/pKIcx7TvNE5g==`
- **Notes:** `hls.min.mjs` and `hls.worker.js` copied verbatim (trailing `sourceMappingURL` comment removed).

### jassub 2.5.38
- **License:** MIT (`jassub-2.5.38/LICENSE`). Verified against the compiled WebAssembly binaries (`wasm/jassub-worker.wasm` and `wasm/jassub-worker-modern.wasm`), the prebuilt Emscripten modules statically link:
  - **libass** 0.17.5 (ISC; see `jassub-2.5.38/NOTICE.txt`) — https://github.com/libass/libass
  - **GNU FriBidi** 1.0.16 (LGPL-2.1-or-later; see `jassub-2.5.38/LICENSE-LGPL-2.1.txt`) — https://github.com/fribidi/fribidi
  - **FreeType** 2.14.3 (dual-licensed under the FreeType License (FTL) or GPL-2.0-or-later; McHub elects and redistributes FreeType under the FreeType License — see `jassub-2.5.38/LICENSE-FTL.txt`. Portions of this software are copyright © 2026 The FreeType Project (www.freetype.org). All rights reserved.) — https://freetype.org/
  - **HarfBuzz** 8.5.0 (Old MIT / `MIT-Modern-Variant`; see `jassub-2.5.38/NOTICE.txt`) — https://github.com/harfbuzz/harfbuzz
  - **Brotli** 1.2.0 (MIT; see `jassub-2.5.38/NOTICE.txt`) — https://github.com/google/brotli
  - **zlib** (Zlib License; see `jassub-2.5.38/NOTICE.txt`) — https://zlib.net/
  - **Emscripten runtime & sysroot** (Emscripten under MIT / NCSA — MIT elected, musl libc under MIT, and LLVM libc++/libc++abi/compiler-rt under Apache-2.0 with LLVM Exception; see `jassub-2.5.38/NOTICE.txt` and `jassub-2.5.38/LICENSE-Apache-2.0.txt`) — https://emscripten.org/
  - *(Verified absent from these WASM builds: Fontconfig, Expat, and libunibreak.)*
- **Bundled font:** **Liberation Sans** (`default.woff2`, SIL OFL-1.1; see `jassub-2.5.38/LICENSE-OFL-1.1.txt`) — https://github.com/liberationfonts/liberation-fonts
- **GNU FriBidi LGPL-2.1 relinking & corresponding source:** Under LGPL-2.1 §6, the corresponding source code, pinned submodules, and Emscripten build scripts needed to modify and relink FriBidi into the jassub WebAssembly modules are available in the upstream jassub source for this release (commit `fe37d397b19d`, published to npm as 2.5.38; upstream does not tag releases): https://github.com/ThaUnknown/jassub/tree/fe37d397b19d328d549844f892f40aed3e5a4a9e
- **Tarball:** https://registry.npmjs.org/jassub/-/jassub-2.5.38.tgz
- **Integrity:** `sha512-JlWOEobmIPLlAquiD3kEdzkyNVh8HH9nFnMhBKHmh7ORPLuqBW9VPFpUDub0rwI7KvHXHF01t7EOWo96YfWsvg==`
- **Bundled JS dependencies** (see `jassub-2.5.38/NOTICE.txt`):
  - `abslink` 1.3.1 (Apache-2.0; see `jassub-2.5.38/LICENSE-Apache-2.0.txt`) — https://github.com/ThaUnknown/abslink
  - `throughput` 1.0.2 (MIT; see `jassub-2.5.38/NOTICE.txt`) — https://github.com/ThaUnknown/throughput
- **Bundling substitutions:**
  - `rvfc-polyfill` (GPL-3.0) is replaced at bundle time with McHub's MIT-licensed `requestVideoFrameCallback` fallback shim (`scripts/player-vendor/rvfc-shim.js`).
  - `lfa-ponyfill` is replaced at bundle time with a no-op stub (`scripts/player-vendor/lfa-stub.js`) because McHub enforces `connect-src 'self'` and passes `queryFonts: false`.

### libbitsub 1.13.3
- **License:** MIT (`libbitsub-1.13.3/LICENSE`)
- **Upstream:** https://github.com/altqx/libbitsub/tree/1.13.3
- **Tarball:** https://registry.npmjs.org/libbitsub/-/libbitsub-1.13.3.tgz
- **Integrity:** `sha512-5KKffROFUIDxOD5TlgsNTzgI4UcQmHNubOJfsuaOu7T++0l0dWMP6AcfFfods9M7LFRUU8Z9XM0NwpkmX8wImg==`
- **Bundling modifications (under MIT license):**
  - The inline worker body returned by `createWorkerScript()` in `dist/ts/worker.js` is extracted verbatim to `libbitsub-1.13.3/libbitsub-worker.js`, and `initializeWorker()` instantiates it via `new Worker(new URL('./libbitsub-worker.js', import.meta.url).href, { type: 'module' })` instead of a `blob:` URL so McHub's strict `worker-src 'self'` CSP stays intact with zero violations.
  - Relative `../../pkg/` and `../../pkg-compat/` dynamic import and asset URLs in `dist/ts/wasm.js` are rewritten to `./pkg/` and `./pkg-compat/` alongside `libbitsub.mjs`.

### shaka-player 5.3.8
- **License:** Apache-2.0 (`shaka-player-5.3.8/LICENSE`)
- **Upstream:** https://github.com/shaka-project/shaka-player/tree/v5.3.8
- **Tarball:** https://registry.npmjs.org/shaka-player/-/shaka-player-5.3.8.tgz
- **Notes:** `dist/shaka-player.compiled.js` (core player without Shaka UI, using native `NativeTextDisplayer` captions) copied verbatim for lazy-loaded DASH/ManagedMediaSource playback in McHub's native YouTube frontend.

## File Inventory

| File | Bytes | SHA-256 |
| --- | ---: | --- |
| `hls.js-1.7.5/hls.min.mjs` | 597973 | `a4b544be4f2f44b3209b1a1acc23d5cb81195ac462cb1b9fdc416750f92eff18` |
| `hls.js-1.7.5/hls.worker.js` | 118509 | `5c289e1e6848602b01d416567c9b2822050ca92790bcd31d445090cab94380ee` |
| `hls.js-1.7.5/LICENSE` | 1338 | `ca8773cf798c7ed997d4dd7c8e23c348699f8d5b7462636694cc14de6cda12db` |
| `hls.js-1.7.5/LICENSE-Apache-2.0.txt` | 11358 | `cfc7749b96f63bd31c3c42b5c471bf756814053e847c10f3eb003417bc523d30` |
| `jassub-2.5.38/default.woff2` | 145972 | `886929903707c5bb28b07cd2eed69921b3d5ef5c49c73a0dd1e187ebf6546a4c` |
| `jassub-2.5.38/jassub-worker.js` | 39947 | `38b4c08f135cc3cf8d193cf542de1b5bf124b449c5d6f2510fa0bc9601e24cfb` |
| `jassub-2.5.38/jassub.mjs` | 13161 | `3c5308ecaffa803c24046ff84dee1ab12c2bf5e86d04db5087f08924e8ead90b` |
| `jassub-2.5.38/LICENSE` | 1167 | `f300758600ecf59b736407f80f6dc8338a9879a062c6bcb16cc739d14814ec75` |
| `jassub-2.5.38/LICENSE-Apache-2.0.txt` | 11358 | `cfc7749b96f63bd31c3c42b5c471bf756814053e847c10f3eb003417bc523d30` |
| `jassub-2.5.38/LICENSE-FTL.txt` | 6599 | `c6ddf5b4ef8c8a9eab01a08cb638b876c63d01f632211568e4446460dab77f73` |
| `jassub-2.5.38/LICENSE-LGPL-2.1.txt` | 26419 | `20e50fe7aae3e56378ebf0417d9de904f55a0e61e4df315333e632a4d3555d95` |
| `jassub-2.5.38/LICENSE-OFL-1.1.txt` | 4414 | `93fed46019c38bbe566b479d22148e2e8a1e85ada614accb0211c37b2c61c19b` |
| `jassub-2.5.38/NOTICE.txt` | 10237 | `58dd9e977b7ae13cdd6fdd7eff777493e0de03de464e5a2597eb69dc6a0ff3bd` |
| `jassub-2.5.38/wasm/jassub-worker-modern.js` | 83104 | `c05b26b0e4f5e8fe064a9edf84a30e3643ac7c55b878be8d1c95406e86b7dbbf` |
| `jassub-2.5.38/wasm/jassub-worker-modern.wasm` | 2198354 | `8707827c9063ba67742a3d85e6b6062e55aee9ac01395831b5c94d1b12d0f612` |
| `jassub-2.5.38/wasm/jassub-worker.js` | 80383 | `904e6879dabb76e7a998776247d0d56cca67552e370c8b228d93a01d85f11681` |
| `jassub-2.5.38/wasm/jassub-worker.wasm` | 2054361 | `314197e1d0ea9baca8b8605247f02a61789fd835c700c2d426de2d872829d3ab` |
| `libbitsub-1.13.3/libbitsub-worker.js` | 32601 | `337083ebd97e34cbcdb91e47bf50d796dd806b19e11c54ac0d096ff495832588` |
| `libbitsub-1.13.3/libbitsub.mjs` | 124847 | `70acb0ae3f2697ec41e94b5080285833d2e2a9ef8165cc69b8967ddb2a22d801` |
| `libbitsub-1.13.3/LICENSE` | 1128 | `e052a6a20dd3ae7714556dca283e9edadc4bf4d98438581ff9429392cfdf3188` |
| `libbitsub-1.13.3/pkg/libbitsub_bg.wasm` | 162519 | `e557e6401b54e14e952b8da7b6dbf017a271a55ed0546f3af33f11b30158efb5` |
| `libbitsub-1.13.3/pkg/libbitsub.js` | 39756 | `3030591b1de77b062b8792cc9070163d7e0d255d18a222502da621abf5b40462` |
| `libbitsub-1.13.3/pkg-compat/libbitsub_bg.wasm` | 164082 | `63acef67e96539dadd02315de054e654e8a06186744361c8d64654c4cd332331` |
| `libbitsub-1.13.3/pkg-compat/libbitsub.js` | 42756 | `87ba5afae09cbd43647e26a8276176b0fe50499549909153e9b4a364851dc163` |
| `shaka-player-5.3.8/shaka-player.compiled.js` | 894600 | `df0bcfdc9775be4c886fef2015e9fe0e94df244073d166785b19ac92dd524ac0` |
| `shaka-player-5.3.8/LICENSE` | 14924 | `20ce2eba547fd0a8c4023511c003eabe510982a335cccd4e270f1f55ffbd2250` |
