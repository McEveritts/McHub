# Building with Less Work

`scripts/lean.py` runs a build or test command with cheaper settings where that is safe, and leaves room for other builds on the same machine. It is optional: every command in [`CONTRIBUTING.md`](../CONTRIBUTING.md) also works without it, and it works on a machine that has only the usual toolchain.

```bash
scripts/lean.py cargo test -p mchub-server   # put it in front of any cargo or trunk command
scripts/lean.py changed                      # format, Clippy and tests for the crates you changed
scripts/lean.py slots                        # who is building now, and who waits
```

## One Target Folder per Checkout

Never point two checkouts at the same `target` folder. Cargo decides by path inside the repository and by file time what is up to date, so it can run a program that was built from the other checkout. `sccache` does not replace a shared folder here: for debug builds it saved less than a tenth of the CPU time, because it runs the compiler once for every hit to list the sources.

## Boxed Views in Checks of the Web App

Most of the time in `mchub-web` goes into the very long types that Leptos builds from `view!`. For `check`, `clippy` and `test` of `mchub-web` alone, and for the quick bundle below, the script sets `RUSTFLAGS="--cfg erase_components"`, the switch Leptos has for development builds, and views become boxed values with short types. A `cargo check` after an edit then took 69 instead of 347 seconds of CPU time (measured once). `--release` builds never get it, and it is left out when you set `RUSTFLAGS` yourself.

One difference matters: a check through `lean.py` can pass while the release build fails, because two branches of different view types compile with boxed views and not without them. CI catches that, since it also builds the release bundle. To be sure before you push, run `cargo check -p mchub-web --target wasm32-unknown-unknown` without the script.

## A Quick Bundle to Look at a Change

`trunk build` and `trunk serve` without `--release` use the profile `wasm-quick`: little optimisation and incremental compiling. That is enough to look at a change and for the browser tests. It says nothing about speed or size, it does not prove that the release build compiles, and it is never shipped.

```bash
scripts/lean.py trunk build --dist target/quick-dist
cd e2e && MCHUB_E2E_DIST=../target/quick-dist npx playwright test
```

With `--dist` the release bundle in `dist/` stays as it is. The build needs about 2 GB more in `target/`. Trunk warns that the profile from `Trunk.toml` is overridden; that is meant to be.

A release build compiles the whole web app again after every edit, a quick build only the parts that the edit touches. Times by the clock and processor time with 8 compile jobs, at a load of 5 to 25, one run for each number:

| | Quick build | Release build |
| :--- | :--- | :--- |
| After one changed text on one page | 1 min, 157 CPU s | 22 min, 1,754 CPU s |
| After a change of 157 lines | 2 min, 404 CPU s | not timed, the same work as above |
| After a change of 372 lines | 3 min, 438 CPU s | not timed, the same work as above |
| After both changes at once | 4 min, 410 CPU s | not timed, the same work as above |
| The first build in a checkout | 4 min, 796 CPU s | 23 and 28 min, 2,085 and 2,240 CPU s |

The quick builds were started with `scripts/lean.py`. Without it the views are not boxed, and that was not timed.

## The Build Budget

Builds started through the script, in any checkout of the same user, share the machine's CPUs and memory. A build takes up to a third of the CPUs (all of them on a machine with eight or fewer). When too little is left, it waits in line, at most 20 minutes (`BUILD_SLOTS_WAIT`, in seconds). After that it starts with few jobs if only CPUs are missing, and stops with exit code 75 if memory is missing. A build that ends, fails or is killed gives its part back by itself. `BUILD_SLOTS_DIR=off` turns the budget off.

### File Format (`build-slots v1`)

Other projects on the same machine can take part. They only need to follow this format:

- **Folder:** `$BUILD_SLOTS_DIR`, else `$XDG_RUNTIME_DIR/build-slots`, else `/run/user/<uid>/build-slots`, with mode `0700`. If it cannot be created, there is no budget and the command simply runs.
- **`admit.lock`:** hold `flock(LOCK_EX)` on it to look, decide, and create, change or delete job files. Hold it for milliseconds, never while waiting or building.
- **`job-<10-digit number>-<pid>`:** one file per job, waiting or running. The number is the highest existing one plus one, and is the place in the queue.
- **Alive or not:** the owner holds `flock(LOCK_EX)` (`flock(2)`, not `fcntl` locks) on its own job file from creation until its build has ended. Whoever holds `admit.lock` and can lock a job file knows that its owner is gone, and deletes the file. The lock must not leak into the build: a daemon started there would hold the place forever.
- **Content:** `key=value` lines, rewritten in place under `admit.lock`: `state=waiting|running`, `mem_mb`, `cpus`, `pid` (a parent of the build), `since` (seconds since 1970), `label`, and optionally `cgroup` (path below `/sys/fs/cgroup`). Unknown keys are ignored. A missing or broken number counts as 0, and an empty but locked file counts as waiting.
- **A job may start when** no live job with a lower number is still waiting, the CPUs of the running jobs and its own fit the machine, and its `mem_mb` fits into `MemAvailable` minus a margin minus what running jobs have reserved but not yet used. A reader may count the use of a job from its `cgroup`, from the process tree below `pid`, or as 0.
- **Giving up:** a job that stops waiting deletes its own file first.
- **No nesting:** the build runs with `BUILD_SLOTS_HELD=1`. Whoever sees that variable takes no place.
- **Machine settings**, optional, in `~/.config/build-slots.conf`: `cpus=`, `margin_mb=`, and `extra_lock=<mem_mb> <cpus> <path> [<path>...]`, which counts that much while anyone holds one of those lock files.
