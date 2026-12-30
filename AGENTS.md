# Working in this repository

Written for coding agents, useful for people too: which command to run, how long it takes, and how to wait for it. The rest is in:

- [`CONTRIBUTING.md`](CONTRIBUTING.md): tools to install, required checks, design rules, what must never be committed
- [`ARCHITECTURE.md`](ARCHITECTURE.md): routes, modules, CSS classes
- [`docs/OPERATIONS.md`](docs/OPERATIONS.md): every setting of the server
- [`docs/BUILDING.md`](docs/BUILDING.md): how `scripts/lean.py` saves work and shares the machine
- [`e2e/README.md`](e2e/README.md): browser tests, checks for one day, pictures of pages

Start new work from the branch `nightly` and open the pull request against it.

## Commands

Nearly all the time goes into compiling, so run the smallest command that answers your question. The times are typical for daily work on a busy machine. Yours will differ, but the order stays. A check takes seconds when nothing has changed.

| To | Run | Time |
| :--- | :--- | :--- |
| see whether the server compiles | `scripts/lean.py cargo check --locked` | 2 min |
| see whether the web app compiles | `scripts/lean.py cargo check --locked -p mchub-web --target wasm32-unknown-unknown` | 1 to 2 min |
| run one server test | `scripts/lean.py cargo test --locked -p mchub-server --lib NAME` (or `--test FILE NAME`) | 2 to 3 min |
| run one web app test | `scripts/lean.py cargo test --locked -p mchub-web --lib NAME` | 5 min |
| check the design rules after a style or template edit | `scripts/lean.py cargo test --locked -p mchub-design` | 3 s, the first time 1 min |
| check the crates you changed | `scripts/lean.py changed` | not timed as a whole: format, Clippy and tests of these crates and of those that use them, one after another |
| check everything CI checks | `scripts/gate.py` | 32 min in a new checkout (8 compile jobs, load 23), again on the same files: 4 s |
| get the release web app into `dist/` | `python3 scripts/web_dist.py` | 10 s if CI has built the same files, else as long as a release build: 18 to 28 min |
| look at a web app change in a browser (says nothing about speed or size) | `scripts/lean.py trunk build --dist target/quick-dist`, then `MCHUB_E2E_DIST=../target/quick-dist` in front of the commands in `e2e/` | 1 to 4 min after an edit, 4 min the first time (8 compile jobs, load 5 to 13, one run each) |
| take or compare pictures of pages | `npm run shots -- --pages NAME` in `e2e/` (options: `--help`) | 1 min for a few pages, 10 min for all 700 pictures |
| answer a question about pages once | a small test in `e2e/checks/`, then `npm run check -- NAME` in `e2e/` | 1 min |
| test in a browser | `npx playwright test` in `e2e/` | 1 min |

Pictures, checks and browser tests use `dist/` and a debug server: `scripts/lean.py cargo build --locked -p mchub-server`, 3 min.

- **Plain `cargo test`, `cargo check` and `cargo clippy` skip the web app.** Only its design rules are part of plain `cargo test`. For the rest, name it with `-p mchub-web`. It is one large crate, so any edit in it compiles all of it again.
- **`scripts/lean.py` checks and tests the web app with simpler view types.** That is faster, but it does not prove that the release build compiles. `scripts/gate.py` and CI build that too.
- A test name shortens the run, not the compiling. `--lib` or `--test FILE` shortens both: without it, Cargo builds all 25 test programs of the server.
- `cargo clippy` reports every error that `cargo check` reports. Run one of them, not both.
- Cargo commands in one checkout wait for each other. Starting several at once gains nothing.
- A result is about the files as the build read them. If you edit them later, run it again.
- **Don't write your own script for these jobs.** `scripts/gate.py` runs the checks side by side, stops at the first failure, and skips what has already passed on exactly the same files, in any worktree. `npm run shots` takes any address and compares with an earlier run. If you need to look something up in the running app, write a test into `e2e/checks/`: it gets signed-in pages on servers of its own. `e2e/README.md` has an example.

## Waiting

- **Longer than two minutes: run it in the background** and go on with work that doesn't need the result. If your tool tells you when it ends, don't build a loop that waits for it. With nothing left to do, end your turn.
- **If your answer ends your task, as for a subagent, a delegated thread or a one-shot run, don't answer before you have the result.** Wait in the foreground, with the longest limit your tool allows. If the tool moves the command to the background, keep waiting in short steps. For example, `scripts/gate.py --wait --for 100` returns after 100 seconds, with exit code 75 while the checks are still running.
- **Never wait for a process by name, and never stop one by name.** On Linux both find their own shell: `while pgrep -f NAME; do sleep 5; done` never ends, and `pkill -f NAME` ends your own command, together with other people's servers and builds. Save the process id when you start something (`pid=$!`). Then stop it with `kill "$pid"`, or wait for it in a loop with a limit: `for i in $(seq 250); do kill -0 "$pid" 2>/dev/null || break; sleep 2; done`
- **Don't put `timeout` in front of a build.** It mostly kills healthy builds, and the lost part starts again.
- **Don't send a quick command in the same message as a slow one.** You get both answers only when the slow one is done.
- **Keep the whole output in a file:** `COMMAND > FILE 2>&1; echo "exit $?"`. Then read the lines you need. Tools cut long output, and a pipe into `tail` hides a failure.

## Running the server

`mchub-server` knows the arguments `build-info`, `release` and `healthcheck`. With anything else, even `--version` or `--help`, it starts, listens on port 8080 and writes a database into `./data`. It also reads a `.env` file from the current folder or any folder above, perhaps one with real addresses. So set everything yourself for a test run of a debug server:

```bash
MCHUB_DEMO_MODE=true MCHUB_BIND=127.0.0.1:18080 MCHUB_PUBLIC_URL=http://127.0.0.1:18080 \
MCHUB_DATA_DIR="$(mktemp -d)" MCHUB_DIST_DIR=dist MCHUB_TRUST_PROXY=false JELLYFIN_URL= JELLYSEERR_URL= \
target/debug/mchub-server
```

Sign in as `alex` / `demo` or `admin` / `admin`. `scripts/dev.sh --demo` does the same with release builds. In a new checkout they take about 6 minutes for the server, and for the web app the time of `web_dist.py`.

## Worktrees

- When several agents or people share a clone, give each task its own `git worktree`. Otherwise someone switches the branch under your build.
- `target/` grows to tens of gigabytes. Keep it on a real disk, not in a `/tmp` that lives in memory, and search with `rg` or `git grep`, which skip it. `grep -r` reads all of it.

## What `.claude/` does

It is for Claude Code only. `settings.json` moves a command of the main conversation to the background after two minutes; the command goes on, and you are told when it ends. In a one-shot run (`claude -p "TEXT"`) it is stopped after 10 more minutes; set `BASH_DEFAULT_TIMEOUT_MS=1800000` when you start Claude Code to make that 30. `hooks/endless_wait.py` refuses `pgrep -f` loops that would wait for themselves. To change this for yourself, use `env` in `.claude/settings.local.json`: `CLAUDE_CODE_AUTO_BACKGROUND_TIMEOUT_MS` holds the two minutes, and `AGENT_GUARD` set to `off` turns the hook off.
