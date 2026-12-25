# Adding a CI Runner or Build Machine

How to give McHub's checks more computing power, and what a machine needs before it helps. For running McHub itself, see the [Operations Guide](OPERATIONS.md).

## Before You Add a Machine

- **Look at queue time and job time separately.** If jobs wait, add slots or a machine. If single jobs are slow, more cores rarely help: compiling the web app's own crate and linking are mostly one-threaded, so a faster core beats many slow ones.
- **A machine counts by its free memory, not its idle CPU.** A full test build peaked at about 11 GB with 36 compile jobs. If that does not fit next to what the machine already does, it is not spare capacity.
- **Keep builds off production.** A build that runs out of memory can take the media server down with it.

The public GitHub copy of the repository already runs [`ci.yml`](../.github/workflows/ci.yml) on GitHub's runners, for every pull request there and for every push to `nightly` (through [`release.yml`](../.github/workflows/release.yml)). Those runners cost nothing for a public repository. Anything sent there is public for good, also after its branch is deleted.

## Requirements

| | Minimum | Comfortable |
| :--- | :--- | :--- |
| **Memory** | 16 GB for one job at a time | 12 GB per job that runs at the same time |
| **CPU** | 4 threads per job, x86-64 | A current desktop or server CPU with high single-core speed |
| **Disk** | 60 GB free, SSD | 200 GB, so the compile cache can grow |
| **Availability** | Always on | A laptop that sleeps leaves jobs hanging |

Installed for the user that runs the jobs:

- `rustup` ([`rust-toolchain.toml`](../rust-toolchain.toml) picks the version), `trunk`, `cargo-deny`, `cargo-audit`
- `git`, Python 3.11 or newer, `brotli`, a C compiler, Node.js 22.13 or newer
- Playwright's Chromium for the `browser-smoke` job: `npx playwright install chromium` in `e2e/`, again after each Playwright update
- `sccache` (optional; the jobs use it when it is there)

## Register the Runner

1. In GitLab, create a project or group runner. Give it both tags the jobs ask for: `self-hosted` and `linux`. Leave **Run untagged jobs** off.
2. On the machine, create a user only for CI, without `sudo`, SSH keys or saved logins.
3. As that user, run `gitlab-runner register` with the `shell` executor. Let it ask for the token, so the token does not end up in the shell history.
4. Run it as a service with limits (below), then start a pipeline and check the runner name at the top of the job log.

GitLab gives each job to whichever matching runner asks first. A slow machine with the same tags therefore makes some pipelines slower. Give it its own tag and send only small jobs there.

## Limits

Set `concurrent` in the runner's `config.toml` to the smaller of *memory ÷ 12 GB* and *threads ÷ 4*. Then cap the service, so a runaway job is stopped before the machine is:

```ini
# systemd service of the runner
[Service]
# Far less if the machine does anything else.
MemoryMax=90%
# Other services win when the CPU is full.
CPUWeight=50
# A killed job does not take the runner with it.
OOMPolicy=continue
```

Each job otherwise starts one compiler per thread of the machine. `CARGO_BUILD_JOBS`, set to *threads ÷ concurrent* in the runner's `environment`, keeps jobs from fighting over the CPU.

Register only one runner per machine. The browser tests pick their port from the runner's slot number, and two runners would pick the same one.

## Cache

- Point `SCCACHE_DIR` at a local SSD folder that belongs to the CI user, and give it 20 GB or more with `SCCACHE_CACHE_SIZE`. When the cache is full, it drops entries that the next pipeline needs.
- One `sccache` server answers for the whole machine and keeps the settings it was started with. Restart it (`sccache --stop-server`) after changing them, and do not run other builds on a CI machine with different settings.
- Give every machine its own cache. A shared one needs a fast network, and a job that can write to it can slip altered build results into everyone else's builds.

## Security

> [!WARNING]
> The `shell` executor runs whatever the merge request contains, with all rights of its user. Anyone who can start a pipeline can read that user's files and reach that machine's network.

- Never run it as root, as your own login, or as a user that holds deploy keys, access tokens or production data.
- Do not start pipelines for merge requests from forks before reading the change, including build scripts, `.gitlab-ci.yml` and the npm lockfiles.
- If people you do not know can open merge requests, use the `docker` executor or a throwaway virtual machine per job instead.
- Keep signing keys and release credentials out of runners that take merge requests. Mark the variables and the runner that needs them as **protected**.
- The runner only makes outgoing connections. It needs no open port.

## Remove It

Pause the runner in GitLab and let running jobs finish. Then run `gitlab-runner unregister --all-runners`, remove the service, and delete the CI user with its home folder.
