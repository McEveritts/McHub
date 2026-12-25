# Building with Less Work

`scripts/lean.py` runs a build or test command so that it repeats less work and leaves room for other builds on the same machine. It is optional: every command in [`CONTRIBUTING.md`](../CONTRIBUTING.md) also works without it, and it works on a machine that has only the usual toolchain.

```bash
scripts/lean.py cargo test -p mchub-server   # put it in front of any cargo or trunk command
scripts/lean.py changed                      # format, Clippy and tests for the crates you changed
scripts/lean.py slots                        # who is building now, and who waits
```

## The Shared Cache

With [sccache](https://github.com/mozilla/sccache) 0.23 or newer on the `PATH`, compiled crates are kept in `~/.cache/mchub-build` and used by every checkout and git worktree, whatever its path. The script starts its own sccache server there, because a server keeps the folder and size of whoever started it. The server ends when it has been idle for ten minutes.

If you already set `RUSTC_WRAPPER`, any `SCCACHE_*` variable, or an sccache configuration file, your settings stay as they are. `LEAN_SCCACHE=0` turns the cache off, and deleting the folder is always safe.

This cache is the only thing checkouts should share. Give each its own `target` folder: Cargo decides by path inside the repository and file time what is up to date, so with a shared folder it can run a program that was built from the other checkout.

## Boxed Views in Checks of the Web App

Most of the time in `mchub-web` goes into the very long types that Leptos builds from `view!`. For `check`, `clippy` and `test` of `mchub-web` alone, the script sets `RUSTFLAGS="--cfg erase_components"`, the switch Leptos has for development builds, and views become boxed values with short types. A `cargo check` after an edit then took 69 instead of 347 seconds of CPU time (measured once). Bundles and `--release` builds never get it, and it is left out when you set `RUSTFLAGS` yourself.

One difference matters: a check through `lean.py` can pass while the release build fails, because two branches of different view types compile with boxed views and not without them. CI catches that, since it also builds the release bundle. To be sure before you push, run `cargo check -p mchub-web --target wasm32-unknown-unknown` without the script.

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
