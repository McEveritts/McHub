# PO-token helper

YouTube asks some of its players for a "proof of origin" (PO) token. This helper makes those tokens
for McHub's YouTube engine. It is
[bgutil-ytdlp-pot-provider](https://github.com/Brainicism/bgutil-ytdlp-pot-provider) 2.0.2
(commit `26475e9d3665b972c4aeb83b4dbaafcf64b88438`), packed into a few files so it can ship inside
McHub's Linux release archives.

McHub starts it by itself when the server has Node.js 22.13 or newer. See "Native YouTube Engine &
PO-Token Provider" in McHub's `docs/OPERATIONS.md` for how it runs and how to turn it off.

## Licence

The helper is a separate program under the **GPL-3.0**, not McHub's MIT licence. McHub starts it as
its own process and talks to it over HTTP. In a release archive:

- `LICENSE` is the helper's GPL-3.0 licence.
- `THIRD_PARTY_LICENSES.txt` covers the npm packages packed into `main.cjs`.
- `source/` holds the upstream source and everything needed to rebuild `main.cjs`.

## What differs from upstream

- Upstream's source is not modified. Proxy support and the fallback that looks up visitor data are
  left out, because McHub never uses them.
- The optional native `canvas` package is not included.
- `run.cjs` is added. It stops the helper when McHub goes away.
- npm packages are pinned by our own `package-lock.json`, so they can be newer than upstream's.

## Building it

From a McHub checkout, with git, Node.js 22.13+ and npm:

```bash
scripts/build_pot_helper.sh target/pot-provider
```

From a release archive's `source/` folder, where `upstream/` is already in place:

```bash
npm ci --ignore-scripts
node build.mjs --upstream ./upstream --out ./out
```

## Updating it

1. Set `version`, `upstream.tag` and `upstream.commit` in `package.json`, and match its
   `dependencies` to upstream's `server/package.json`.
2. Run `npm install --package-lock-only --ignore-scripts` here.
3. Update the version and commit in this file.
4. Run the build script above. It starts the result locked down and checks that it answers.
