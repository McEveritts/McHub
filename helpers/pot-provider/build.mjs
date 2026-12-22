// Packs the upstream PO-token provider into a few plain files McHub can ship.
//
//   npm ci --ignore-scripts && node build.mjs --upstream ./upstream --out <dir>
//
// `scripts/build_pot_helper.sh` fetches the pinned upstream commit and runs this. Keep the
// checkout at ./upstream: its path ends up in comments in the bundle.
import * as esbuild from "esbuild";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { parseArgs } from "node:util";

const here = path.dirname(fileURLToPath(import.meta.url));
const { values: args } = parseArgs({
  options: { upstream: { type: "string" }, out: { type: "string" } },
});
if (!args.upstream || !args.out) {
  console.error("usage: node build.mjs --upstream <checkout> --out <dir>");
  process.exit(2);
}
const upstream = path.resolve(args.upstream);
const out = path.resolve(args.out);
const modules = path.join(here, "node_modules");
const pkg = JSON.parse(fs.readFileSync(path.join(here, "package.json"), "utf8"));

const upstreamVersion = JSON.parse(
  fs.readFileSync(path.join(upstream, "server/package.json"), "utf8"),
).version;
if (upstreamVersion !== pkg.version || upstreamVersion !== pkg.upstream.tag) {
  throw new Error(
    `upstream is ${upstreamVersion}, package.json expects ${pkg.version} (tag ${pkg.upstream.tag})`,
  );
}

// Upstream features McHub never uses. Leaving them out drops about 60 packages.
const unused = {
  "proxy-agent": `export class ProxyAgent { constructor() { throw new Error("proxies are not supported by the helper bundled with McHub"); } }`,
  "youtubei.js": `export const Innertube = { create() { throw new Error("content_binding is required by the helper bundled with McHub"); } };`,
};

// jsdom reads two of its own files from disk at runtime. Inline the stylesheet and
// drop the synchronous-XHR worker, so the bundle needs nothing next to it.
const done = new Set();
function rewrite(name, file, from, to) {
  const before = fs.readFileSync(file, "utf8");
  const after = before.replace(from, () => to);
  if (after === before) throw new Error(`${name}: expected code not found in ${file}`);
  done.add(name);
  return { contents: after, loader: "js" };
}
const plugin = {
  name: "mchub-pot-helper",
  setup(build) {
    build.onResolve({ filter: /^(proxy-agent|youtubei\.js)$/ }, (a) => ({
      path: a.path,
      namespace: "unused",
    }));
    build.onLoad({ filter: /.*/, namespace: "unused" }, (a) => ({
      contents: unused[a.path],
      loader: "js",
    }));
    build.onLoad({ filter: /jsdom\/lib\/jsdom\/living\/css\/helpers\/computed-style\.js$/ }, (a) => {
      const css = path.resolve(path.dirname(a.path), "../../../browser/default-stylesheet.css");
      return rewrite(
        "stylesheet",
        a.path,
        /fs\.readFileSync\(\s*path\.resolve\(__dirname, "[^"]+default-stylesheet\.css"\),\s*\{ encoding: "utf-8" \}\s*\)/,
        JSON.stringify(fs.readFileSync(css, "utf8")),
      );
    });
    build.onLoad({ filter: /jsdom\/lib\/jsdom\/living\/xhr\/XMLHttpRequest-impl\.js$/ }, (a) =>
      rewrite("sync-xhr", a.path, `require.resolve("./xhr-sync-worker.js")`, `"/nonexistent"`),
    );
  },
};

fs.rmSync(out, { recursive: true, force: true });
fs.mkdirSync(path.join(out, "source"), { recursive: true });
const result = await esbuild.build({
  absWorkingDir: here,
  entryPoints: [path.join(upstream, "server/src/main.ts")],
  nodePaths: [modules],
  outfile: path.join(out, "main.cjs"),
  bundle: true,
  platform: "node",
  target: "node22",
  format: "cjs",
  // Optional native add-on: the helper runs without permission to load any.
  external: ["canvas"],
  // The ESM build of css-tree loads JSON through createRequire(), which can't be bundled.
  alias: { "css-tree": path.join(modules, "css-tree/cjs/index.cjs") },
  // Readable output, so what ships can be reviewed and patched in place.
  minify: false,
  legalComments: "eof",
  metafile: true,
  plugins: [plugin],
  logLevel: "warning",
});
for (const name of ["stylesheet", "sync-xhr"]) {
  if (!done.has(name)) throw new Error(`jsdom rewrite "${name}" never ran`);
}

fs.copyFileSync(path.join(here, "run.cjs"), path.join(out, "run.cjs"));
fs.copyFileSync(path.join(here, "README.md"), path.join(out, "README.md"));
fs.copyFileSync(path.join(upstream, "LICENSE"), path.join(out, "LICENSE"));
fs.cpSync(path.join(upstream, "server/src"), path.join(out, "source/upstream/server/src"), { recursive: true });
fs.copyFileSync(path.join(upstream, "server/package.json"), path.join(out, "source/upstream/server/package.json"));
fs.copyFileSync(path.join(upstream, "LICENSE"), path.join(out, "source/upstream/LICENSE"));
for (const f of ["package.json", "package-lock.json", "build.mjs", "run.cjs", "README.md"]) {
  fs.copyFileSync(path.join(here, f), path.join(out, "source", f));
}

// Licence texts of every npm package that ended up in main.cjs.
const packages = new Map();
for (const input of Object.keys(result.metafile.inputs)) {
  const m = input.match(/^(.*node_modules\/(?:@[^/]+\/)?[^/]+)\//);
  if (m) packages.set(path.resolve(here, m[1]), true);
}
const notices = [...packages.keys()]
  .map((dir) => {
    const meta = JSON.parse(fs.readFileSync(path.join(dir, "package.json"), "utf8"));
    const texts = fs
      .readdirSync(dir)
      .filter((f) => /^(licen[cs]e|copying|notice)/i.test(f))
      .sort()
      .map((f) => fs.readFileSync(path.join(dir, f), "utf8").trim());
    return { id: `${meta.name}@${meta.version}`, license: meta.license ?? "unknown", texts };
  })
  .sort((a, b) => a.id.localeCompare(b.id, "en"));
fs.writeFileSync(
  path.join(out, "THIRD_PARTY_LICENSES.txt"),
  notices
    .map((n) => `${"=".repeat(78)}\n${n.id} (${n.license})\n${"=".repeat(78)}\n${n.texts.join("\n\n") || "No licence file in the package."}\n`)
    .join("\n"),
);
console.log(`Packed PO-token helper ${pkg.version} with ${packages.size} packages into ${out}`);
