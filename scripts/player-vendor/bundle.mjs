#!/usr/bin/env node
// Bundles integrity-verified npm tarballs of hls.js, jassub, and libbitsub into
// self-contained, strict-CSP-compliant ESM assets under public/player/vendor/.
import crypto from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import vm from "node:vm";
import { createRequire } from "node:module";

const [, , workDir, outRoot, scriptVendorDir] = process.argv;
if (!workDir || !outRoot || !scriptVendorDir) {
  console.error("usage: bundle.mjs <workDir> <outRoot> <scriptVendorDir>");
  process.exit(1);
}

const require = createRequire(path.join(workDir, "package.json"));
const esbuild = require("esbuild");

const HLS_VER = process.env.HLS_VER || "1.7.5";
const JASSUB_VER = process.env.JASSUB_VER || "2.5.38";
const LIBBITSUB_VER = process.env.LIBBITSUB_VER || "1.13.3";
// jassub does not tag npm releases upstream. This is the commit that npm published as
// JASSUB_VER (2.5.38, published 2026-11-16); its pinned submodules are the statically
// linked library sources referenced in the notices below.
const JASSUB_SOURCE_COMMIT =
  process.env.JASSUB_SOURCE_COMMIT || "fe37d397b19d328d549844f892f40aed3e5a4a9e";

const HLS_INTEGRITY =
  process.env.HLS_INTEGRITY ||
  "sha512-QeE7+eC4fQ5LoeUbfg86tf6M5Nr9LMPMtRCRN42SsKM7AAKGjNULFFlWfKlNZDtBbFBmwQ8VM/pKIcx7TvNE5g==";
const JASSUB_INTEGRITY =
  process.env.JASSUB_INTEGRITY ||
  "sha512-JlWOEobmIPLlAquiD3kEdzkyNVh8HH9nFnMhBKHmh7ORPLuqBW9VPFpUDub0rwI7KvHXHF01t7EOWo96YfWsvg==";
const LIBBITSUB_INTEGRITY =
  process.env.LIBBITSUB_INTEGRITY ||
  "sha512-5KKffROFUIDxOD5TlgsNTzgI4UcQmHNubOJfsuaOu7T++0l0dWMP6AcfFfods9M7LFRUU8Z9XM0NwpkmX8wImg==";

const unpacked = path.join(workDir, "unpacked");
const hlsPkg = path.join(unpacked, "hls.js", "package");
const jassubPkg = path.join(unpacked, "jassub", "package");
const libbitsubPkg = path.join(unpacked, "libbitsub", "package");
const licensesSrc = path.join(scriptVendorDir, "licenses");

function cleanDir(dir) {
  fs.rmSync(dir, { recursive: true, force: true });
  fs.mkdirSync(dir, { recursive: true });
}

function stripSourceMapComment(src) {
  return src.replace(/\r?\n\/\/# sourceMappingURL=[^\r\n]*$/g, "") + "\n";
}

function copyTextNoSourceMap(src, dst) {
  fs.mkdirSync(path.dirname(dst), { recursive: true });
  fs.writeFileSync(dst, stripSourceMapComment(fs.readFileSync(src, "utf8")), "utf8");
}

function copyBin(src, dst) {
  fs.mkdirSync(path.dirname(dst), { recursive: true });
  fs.copyFileSync(src, dst);
}

cleanDir(outRoot);

// 1. hls.js (already prebuilt ESM + standalone worker)
const hlsOut = path.join(outRoot, `hls.js-${HLS_VER}`);
cleanDir(hlsOut);
copyTextNoSourceMap(path.join(hlsPkg, "dist/hls.min.mjs"), path.join(hlsOut, "hls.min.mjs"));
copyTextNoSourceMap(path.join(hlsPkg, "dist/hls.worker.js"), path.join(hlsOut, "hls.worker.js"));
copyBin(path.join(hlsPkg, "LICENSE"), path.join(hlsOut, "LICENSE"));
copyBin(path.join(licensesSrc, "Apache-2.0.txt"), path.join(hlsOut, "LICENSE-Apache-2.0.txt"));

// 2. jassub (bundle main entry and module worker; preserve dynamic wasm loader files)
const jassubOut = path.join(outRoot, `jassub-${JASSUB_VER}`);
cleanDir(jassubOut);
const nodeModulesDir = path.join(workDir, "node_modules");

const jassubAliasPlugin = {
  name: "jassub-aliases",
  setup(build) {
    build.onResolve({ filter: /^rvfc-polyfill$/ }, () => ({
      path: path.join(scriptVendorDir, "rvfc-shim.js"),
    }));
    build.onResolve({ filter: /^lfa-ponyfill$/ }, () => ({
      path: path.join(scriptVendorDir, "lfa-stub.js"),
    }));
    build.onResolve({ filter: /^abslink(\/.*)?$/ }, (args) => ({
      path: require.resolve(args.path, { paths: [workDir] }),
    }));
    build.onResolve({ filter: /^throughput$/ }, (args) => ({
      path: require.resolve(args.path, { paths: [workDir] }),
    }));
  },
};

await esbuild.build({
  entryPoints: [path.join(jassubPkg, "dist/jassub.js")],
  outfile: path.join(jassubOut, "jassub.mjs"),
  bundle: true,
  format: "esm",
  target: "es2022",
  minify: true,
  nodePaths: [nodeModulesDir],
  plugins: [jassubAliasPlugin],
  legalComments: "inline",
});

await esbuild.build({
  entryPoints: [path.join(jassubPkg, "dist/worker/worker.js")],
  outfile: path.join(jassubOut, "jassub-worker.js"),
  bundle: true,
  format: "esm",
  target: "es2022",
  minify: true,
  nodePaths: [nodeModulesDir],
  plugins: [jassubAliasPlugin],
  legalComments: "inline",
});

for (const name of ["jassub-worker.js", "jassub-worker-modern.js"]) {
  copyTextNoSourceMap(
    path.join(jassubPkg, "dist/wasm", name),
    path.join(jassubOut, "wasm", name),
  );
}
for (const name of ["jassub-worker.wasm", "jassub-worker-modern.wasm"]) {
  copyBin(path.join(jassubPkg, "dist/wasm", name), path.join(jassubOut, "wasm", name));
}
copyBin(path.join(jassubPkg, "dist/default.woff2"), path.join(jassubOut, "default.woff2"));
copyBin(path.join(jassubPkg, "LICENSE"), path.join(jassubOut, "LICENSE"));
copyBin(path.join(licensesSrc, "Apache-2.0.txt"), path.join(jassubOut, "LICENSE-Apache-2.0.txt"));
copyBin(path.join(licensesSrc, "FTL.txt"), path.join(jassubOut, "LICENSE-FTL.txt"));
copyBin(path.join(licensesSrc, "LGPL-2.1.txt"), path.join(jassubOut, "LICENSE-LGPL-2.1.txt"));
copyBin(path.join(licensesSrc, "OFL-1.1.txt"), path.join(jassubOut, "LICENSE-OFL-1.1.txt"));
copyBin(path.join(licensesSrc, "jassub-NOTICE.txt"), path.join(jassubOut, "NOTICE.txt"));

// 3. libbitsub (extract inline Blob worker to a static same-origin module worker for `worker-src 'self'`,
//    and rewrite relative pkg/pkg-compat URLs to sit beside libbitsub.mjs)
const libbitsubOut = path.join(outRoot, `libbitsub-${LIBBITSUB_VER}`);
cleanDir(libbitsubOut);

const workerSrcPath = path.join(libbitsubPkg, "dist/ts/worker.js");
const workerSrc = fs.readFileSync(workerSrcPath, "utf8");
const fnStart = workerSrc.indexOf("function createWorkerScript()");
const fnEnd = workerSrc.indexOf("/** Whether the shared worker", fnStart);
if (fnStart === -1 || fnEnd === -1) {
  throw new Error("Failed to locate createWorkerScript() in libbitsub dist/ts/worker.js");
}
const extractedWorkerScript = vm.runInNewContext(
  `${workerSrc.slice(fnStart, fnEnd)}\ncreateWorkerScript();`,
);
if (typeof extractedWorkerScript !== "string" || !extractedWorkerScript.includes("initComplete")) {
  throw new Error("Extracted libbitsub worker script failed sanity check");
}
fs.writeFileSync(
  path.join(libbitsubOut, "libbitsub-worker.js"),
  extractedWorkerScript.trimStart() + "\n",
  "utf8",
);

const blobSnippet =
  "const blob = new Blob([createWorkerScript()], { type: 'application/javascript' });\n" +
  "    const workerUrl = URL.createObjectURL(blob);\n" +
  "    let worker;\n" +
  "    try {\n" +
  "        worker = new Worker(workerUrl, { type: 'module' });\n" +
  "    }\n" +
  "    catch (error) {\n" +
  "        URL.revokeObjectURL(workerUrl);\n" +
  "        throw error instanceof Error ? error : new Error(String(error));\n" +
  "    }";

const normalizedWorkerSrc = workerSrc.replace(/\r\n/g, "\n");
if (!normalizedWorkerSrc.includes(blobSnippet)) {
  throw new Error("Failed to locate Blob worker creation snippet in libbitsub dist/ts/worker.js");
}
const patchedWorkerSrc = normalizedWorkerSrc
  .replace(
    normalizedWorkerSrc.slice(
      normalizedWorkerSrc.indexOf("function createWorkerScript()"),
      normalizedWorkerSrc.indexOf("/** Whether the shared worker"),
    ),
    "",
  )
  .replace(
    blobSnippet,
    "const workerUrl = new URL('./libbitsub-worker.js', import.meta.url).href;\n" +
      "    const worker = new Worker(workerUrl, { type: 'module' });",
  )
  .replace(/URL\.revokeObjectURL\(workerUrl\);/g, "/* static same-origin worker */");

const wasmSrcPath = path.join(libbitsubPkg, "dist/ts/wasm.js");
const rawWasmSrc = fs.readFileSync(wasmSrcPath, "utf8").replace(/\r\n/g, "\n");
const patchedWasmSrc = rawWasmSrc
  .replaceAll("'../../pkg/libbitsub'", "'./pkg/libbitsub.js'")
  .replaceAll("'../../pkg-compat/libbitsub'", "'./pkg-compat/libbitsub.js'")
  .replaceAll("'../../pkg/libbitsub_bg.wasm'", "'./pkg/libbitsub_bg.wasm'")
  .replaceAll("'../../pkg-compat/libbitsub_bg.wasm'", "'./pkg-compat/libbitsub_bg.wasm'")
  .replaceAll("'../../pkg/libbitsub.js'", "'./pkg/libbitsub.js'")
  .replaceAll("'../../pkg-compat/libbitsub.js'", "'./pkg-compat/libbitsub.js'")
  .replaceAll("/libbitsub/", `/player/vendor/libbitsub-${LIBBITSUB_VER}/`);

if (patchedWasmSrc === rawWasmSrc) {
  throw new Error("Failed to rewrite pkg URLs in libbitsub dist/ts/wasm.js");
}

const libbitsubPatchPlugin = {
  name: "libbitsub-csp-and-paths",
  setup(build) {
    build.onResolve({ filter: /^\.\/pkg(-compat)?\/libbitsub\.js$/ }, (args) => ({
      path: args.path,
      external: true,
    }));
    build.onLoad({ filter: /[/\\]dist[/\\]ts[/\\]worker\.js$/ }, () => ({
      contents: patchedWorkerSrc,
      loader: "js",
    }));
    build.onLoad({ filter: /[/\\]dist[/\\]ts[/\\]wasm\.js$/ }, () => ({
      contents: patchedWasmSrc,
      loader: "js",
    }));
  },
};

await esbuild.build({
  entryPoints: [path.join(libbitsubPkg, "dist/index.js")],
  outfile: path.join(libbitsubOut, "libbitsub.mjs"),
  bundle: true,
  format: "esm",
  target: "es2022",
  minify: true,
  plugins: [libbitsubPatchPlugin],
  legalComments: "inline",
});

for (const variant of ["pkg", "pkg-compat"]) {
  copyTextNoSourceMap(
    path.join(libbitsubPkg, variant, "libbitsub.js"),
    path.join(libbitsubOut, variant, "libbitsub.js"),
  );
  copyBin(
    path.join(libbitsubPkg, variant, "libbitsub_bg.wasm"),
    path.join(libbitsubOut, variant, "libbitsub_bg.wasm"),
  );
}
copyBin(path.join(libbitsubPkg, "LICENSE"), path.join(libbitsubOut, "LICENSE"));

// Sanity-check no blob worker creation survived in libbitsub.mjs
const builtLibbitsub = fs.readFileSync(path.join(libbitsubOut, "libbitsub.mjs"), "utf8");
if (builtLibbitsub.includes("createObjectURL")) {
  throw new Error("Unexpected createObjectURL left in bundled libbitsub.mjs");
}

// 4. Generate THIRD_PARTY_NOTICES.md with inventory (sizes + SHA-256)
function listFiles(dir, prefix = "") {
  const out = [];
  for (const entry of fs.readdirSync(dir, { withFileTypes: true }).sort((a, b) => a.name.localeCompare(b.name))) {
    const abs = path.join(dir, entry.name);
    const rel = prefix ? `${prefix}/${entry.name}` : entry.name;
    if (entry.isDirectory()) {
      out.push(...listFiles(abs, rel));
    } else if (entry.isFile() && rel !== "THIRD_PARTY_NOTICES.md") {
      const data = fs.readFileSync(abs);
      const sha256 = crypto.createHash("sha256").update(data).digest("hex");
      out.push({ rel, size: data.byteLength, sha256 });
    }
  }
  return out;
}

const files = listFiles(outRoot);
const rows = files.map((f) => `| \`${f.rel}\` | ${f.size} | \`${f.sha256}\` |`).join("\n");

const notices = `# Third-Party Notices — Native Player Vendored Libraries

These runtime assets are produced deterministically from pinned npm tarballs by
\`scripts/vendor_player_libs.sh\`. Node.js is only used when regenerating this
directory and is never required to build or run McHub.

## Pinned Packages

### hls.js ${HLS_VER}
- **License:** Apache-2.0 (\`hls.js-${HLS_VER}/LICENSE\`, \`hls.js-${HLS_VER}/LICENSE-Apache-2.0.txt\`)
- **Upstream:** https://github.com/video-dev/hls.js/tree/v${HLS_VER}
- **Tarball:** https://registry.npmjs.org/hls.js/-/hls.js-${HLS_VER}.tgz
- **Integrity:** \`${HLS_INTEGRITY}\`
- **Notes:** \`hls.min.mjs\` and \`hls.worker.js\` copied verbatim (trailing \`sourceMappingURL\` comment removed).

### jassub ${JASSUB_VER}
- **License:** MIT (\`jassub-${JASSUB_VER}/LICENSE\`). Verified against the compiled WebAssembly binaries (\`wasm/jassub-worker.wasm\` and \`wasm/jassub-worker-modern.wasm\`), the prebuilt Emscripten modules statically link:
  - **libass** 0.17.5 (ISC; see \`jassub-${JASSUB_VER}/NOTICE.txt\`) — https://github.com/libass/libass
  - **GNU FriBidi** 1.0.16 (LGPL-2.1-or-later; see \`jassub-${JASSUB_VER}/LICENSE-LGPL-2.1.txt\`) — https://github.com/fribidi/fribidi
  - **FreeType** 2.14.3 (dual-licensed under the FreeType License (FTL) or GPL-2.0-or-later; McHub elects and redistributes FreeType under the FreeType License — see \`jassub-${JASSUB_VER}/LICENSE-FTL.txt\`. Portions of this software are copyright © 2026 The FreeType Project (www.freetype.org). All rights reserved.) — https://freetype.org/
  - **HarfBuzz** 8.5.0 (Old MIT / \`MIT-Modern-Variant\`; see \`jassub-${JASSUB_VER}/NOTICE.txt\`) — https://github.com/harfbuzz/harfbuzz
  - **Brotli** 1.2.0 (MIT; see \`jassub-${JASSUB_VER}/NOTICE.txt\`) — https://github.com/google/brotli
  - **zlib** (Zlib License; see \`jassub-${JASSUB_VER}/NOTICE.txt\`) — https://zlib.net/
  - **Emscripten runtime & sysroot** (Emscripten under MIT / NCSA — MIT elected, musl libc under MIT, and LLVM libc++/libc++abi/compiler-rt under Apache-2.0 with LLVM Exception; see \`jassub-${JASSUB_VER}/NOTICE.txt\` and \`jassub-${JASSUB_VER}/LICENSE-Apache-2.0.txt\`) — https://emscripten.org/
  - *(Verified absent from these WASM builds: Fontconfig, Expat, and libunibreak.)*
- **Bundled font:** **Liberation Sans** (\`default.woff2\`, SIL OFL-1.1; see \`jassub-${JASSUB_VER}/LICENSE-OFL-1.1.txt\`) — https://github.com/liberationfonts/liberation-fonts
- **GNU FriBidi LGPL-2.1 relinking & corresponding source:** Under LGPL-2.1 §6, the corresponding source code, pinned submodules, and Emscripten build scripts needed to modify and relink FriBidi into the jassub WebAssembly modules are available in the upstream jassub source for this release (commit \`${JASSUB_SOURCE_COMMIT.slice(0, 12)}\`, published to npm as ${JASSUB_VER}; upstream does not tag releases): https://github.com/ThaUnknown/jassub/tree/${JASSUB_SOURCE_COMMIT}
- **Tarball:** https://registry.npmjs.org/jassub/-/jassub-${JASSUB_VER}.tgz
- **Integrity:** \`${JASSUB_INTEGRITY}\`
- **Bundled JS dependencies** (see \`jassub-${JASSUB_VER}/NOTICE.txt\`):
  - \`abslink\` 1.3.1 (Apache-2.0; see \`jassub-${JASSUB_VER}/LICENSE-Apache-2.0.txt\`) — https://github.com/ThaUnknown/abslink
  - \`throughput\` 1.0.2 (MIT; see \`jassub-${JASSUB_VER}/NOTICE.txt\`) — https://github.com/ThaUnknown/throughput
- **Bundling substitutions:**
  - \`rvfc-polyfill\` (GPL-3.0) is replaced at bundle time with McHub's MIT-licensed \`requestVideoFrameCallback\` fallback shim (\`scripts/player-vendor/rvfc-shim.js\`).
  - \`lfa-ponyfill\` is replaced at bundle time with a no-op stub (\`scripts/player-vendor/lfa-stub.js\`) because McHub enforces \`connect-src 'self'\` and passes \`queryFonts: false\`.

### libbitsub ${LIBBITSUB_VER}
- **License:** MIT (\`libbitsub-${LIBBITSUB_VER}/LICENSE\`)
- **Upstream:** https://github.com/altqx/libbitsub/tree/${LIBBITSUB_VER}
- **Tarball:** https://registry.npmjs.org/libbitsub/-/libbitsub-${LIBBITSUB_VER}.tgz
- **Integrity:** \`${LIBBITSUB_INTEGRITY}\`
- **Bundling modifications (under MIT license):**
  - The inline worker body returned by \`createWorkerScript()\` in \`dist/ts/worker.js\` is extracted verbatim to \`libbitsub-${LIBBITSUB_VER}/libbitsub-worker.js\`, and \`initializeWorker()\` instantiates it via \`new Worker(new URL('./libbitsub-worker.js', import.meta.url).href, { type: 'module' })\` instead of a \`blob:\` URL so McHub's strict \`worker-src 'self'\` CSP stays intact with zero violations.
  - Relative \`../../pkg/\` and \`../../pkg-compat/\` dynamic import and asset URLs in \`dist/ts/wasm.js\` are rewritten to \`./pkg/\` and \`./pkg-compat/\` alongside \`libbitsub.mjs\`.

## File Inventory

| File | Bytes | SHA-256 |
| --- | ---: | --- |
${rows}
`;

fs.writeFileSync(path.join(outRoot, "THIRD_PARTY_NOTICES.md"), notices, "utf8");
console.log(`[vendor] wrote ${files.length} files + THIRD_PARTY_NOTICES.md under ${outRoot}`);
