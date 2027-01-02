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
- `sccache`

## Register the Runner

1. In Gitea, open the settings of the repository or the organisation, then **Actions → Runners**, and create a registration token.
2. On the machine, create a user only for CI, without `sudo`, SSH keys or saved logins.
3. As that user, run `gitea-runner register`. Let it ask for the token, so the token does not end up in the shell history. Give it a name that no other runner has, and both labels the jobs ask for, as host labels: `self-hosted:host,linux:host`.
4. Run it as a service with limits (below), then start a workflow and check the runner name at the top of the job log.

Gitea gives each job to whichever matching runner asks first. A slow machine with the same labels therefore makes some runs slower. Give it its own label and send only small jobs there.

## Limits

Set `capacity` in the runner's `config.yaml` to the smaller of *memory ÷ 12 GB* and *threads ÷ 4*. Then cap the service, so a runaway job is stopped before the machine is:

```ini
# systemd service of the runner
[Service]
# Far less if the machine does anything else.
MemoryMax=90%
# Other services win when the CPU is full.
CPUWeight=50
# A killed job does not take the runner with it.
OOMPolicy=continue
# The tests open many files at once.
LimitNOFILE=65536
```

Each job otherwise starts one compiler per thread of the machine. `CARGO_BUILD_JOBS`, set to *threads ÷ capacity* under `envs` in the runner's `config.yaml`, keeps jobs from fighting over the CPU.

Register only one runner per machine. Two would together take more jobs than these limits allow.

## Cache

- Point `SCCACHE_DIR` at a local SSD folder that belongs to the CI user, and give it 20 GB or more with `SCCACHE_CACHE_SIZE`. When the cache is full, it drops entries that the next run needs.
- One `sccache` server answers for the whole machine and keeps the settings it was started with. Restart it (`sccache --stop-server`) after changing them, and do not run other builds on a CI machine with different settings.
- Give every machine its own cache. A shared one needs a fast network, and a job that can write to it can slip altered build results into everyone else's builds.

## Security

> [!WARNING]
> A runner with host labels runs whatever the pull request contains, with all rights of its user. Anyone who can start a workflow can read that user's files and reach that machine's network.

- Never run it as root, as your own login, or as a user that holds deploy keys, access tokens or production data.
- Do not approve workflows of pull requests from forks before reading the change, including build scripts, `.gitea/workflows/` and the npm lockfiles.
- If people you do not know can open pull requests, use a throwaway virtual machine per job instead.
- Keep signing keys and release credentials out of runners that take pull requests.
- The runner only makes outgoing connections. It needs no open port.

## Remove It

Disable the runner in Gitea and let running jobs finish. Then delete it there, remove the service, and delete the CI user with its home folder.
