#!/usr/bin/env python3
"""Run a build or test command with less work, and share the machine with other builds.

    scripts/lean.py cargo test -p mchub-server   # put it in front of any cargo or trunk command
    scripts/lean.py changed                      # format, Clippy and tests for what you changed
    scripts/lean.py changed --print              # only print those commands
    scripts/lean.py slots                        # who is building now, and who waits
    scripts/lean.py --self-test                  # tests this script, no build needed

It needs only Python and the usual toolchain. When they are there, it also uses:

- sccache: compiled crates are shared between checkouts and git worktrees.
- a build budget: every build started this way, in any checkout of the same user, takes a part of
  the machine's CPUs and memory, and waits when there is none left. A build that ends or is killed
  gives its part back. docs/BUILDING.md describes the files.

Settings (environment):
  BUILD_SLOTS_DIR   folder of the budget; "off" turns the budget off
  BUILD_SLOTS_WAIT  longest wait for a place, in seconds (default 1200)
  CARGO_BUILD_JOBS  compile jobs at once; without it the script chooses
  LEAN_SCCACHE      0 turns sccache off

The exit code is the one of the command, 75 when there was not enough memory for it in time, or
2 for wrong use.
"""

from __future__ import annotations

import argparse
import contextlib
import os
import re
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

try:
    import fcntl
except ImportError:  # Windows: no budget there.
    fcntl = None

ROOT = Path(__file__).resolve().parent.parent
EXIT_NO_ROOM = 75
WASM = ["--target", "wasm32-unknown-unknown"]


def say(text: str) -> None:
    print(f"[lean] {text}", file=sys.stderr, flush=True)


# --- The build budget ("build-slots v1", docs/BUILDING.md) ---------------------------------------


class NoRoom(Exception):
    """The build did not get enough memory in time."""


class Budget:
    """One file per job in a folder of this user; the owner's lock on it says the job is alive."""

    def __init__(self, folder: Path, cpus: int, available_mb, margin_mb: int, extra_locks=()):
        self.folder = folder
        self.cpus = cpus
        self.available_mb = available_mb
        self.margin_mb = margin_mb
        self.extra_locks = list(extra_locks)
        self.own: tuple[int, Path, int] | None = None  # number, file, descriptor
        self.label = ""

    @contextlib.contextmanager
    def admitted(self):
        """Hold admit.lock. It is only ever held for milliseconds, so a long wait means trouble."""
        # Descriptors that Python opens are not passed on to programs it starts.
        fd = os.open(self.folder / "admit.lock", os.O_RDWR | os.O_CREAT, 0o600)
        try:
            deadline = time.monotonic() + 10
            while not try_lock(fd):
                if time.monotonic() > deadline:
                    raise OSError("admit.lock stays locked")
                time.sleep(0.01)
            yield
        finally:
            os.close(fd)

    def jobs(self) -> list[dict]:
        """Every live job. Removes files whose owner is gone. Needs admit.lock."""
        found = []
        for path in sorted(self.folder.glob("job-*")):
            match = re.fullmatch(r"job-(\d+)-\d+", path.name)
            if not match:
                continue
            number = int(match.group(1))
            if not (self.own and path == self.own[1]):
                try:
                    fd = os.open(path, os.O_RDWR)
                except FileNotFoundError:
                    continue
                try:
                    if try_lock(fd):
                        path.unlink(missing_ok=True)
                        continue
                finally:
                    os.close(fd)
            found.append({"number": number, **read_job(path)})
        return sorted(found, key=lambda job: job["number"])

    def write(self, state: str, mem_mb: int, cpus: int) -> None:
        text = (
            f"state={state}\nmem_mb={mem_mb}\ncpus={cpus}\npid={os.getpid()}\n"
            f"since={int(time.time())}\nlabel={self.label}\n"
        )
        fd = self.own[2]
        os.ftruncate(fd, 0)
        os.pwrite(fd, text.encode(), 0)

    def enter(self, label: str, mem_mb: int, cpus: int) -> None:
        self.label = " ".join(label.split())[:200]
        with self.admitted():
            number = max((job["number"] for job in self.jobs()), default=0) + 1
            path = self.folder / f"job-{number:010d}-{os.getpid()}"
            fd = os.open(path, os.O_RDWR | os.O_CREAT | os.O_EXCL, 0o600)
            fcntl.flock(fd, fcntl.LOCK_EX)
            self.own = (number, path, fd)
            self.write("waiting", mem_mb, cpus)

    def start(self, need, most: int, least: int, late: bool = False) -> tuple[int, str]:
        """Try to start with up to `most` CPUs; need(cpus) is the memory in MB that takes.

        Returns the CPUs, or 0 and the reason to wait. With `late` only memory counts.
        """
        with self.admitted():
            others = [job for job in self.jobs() if job["number"] != self.own[0]]
            running = [job for job in others if job["state"] == "running"]
            if not late:
                ahead = [job for job in others if job not in running and job["number"] < self.own[0]]
                if ahead:
                    return 0, f"{len(ahead)} other(s) in the queue"
            busy = sum(job["cpus"] for job in running)
            free_mb = self.available_mb() - self.margin_mb
            free_mb -= sum(max(0, job["mem_mb"] - used_mb(job)) for job in running)
            for mem_mb, cpus, paths in self.extra_locks:
                if any(is_locked(path) for path in paths):
                    busy += cpus
                    free_mb -= mem_mb
            free = least if late else min(most, self.cpus - busy)
            # Alone on the machine: rather slow with few jobs than not at all.
            floor = least if running else 1
            if free < min(floor, self.cpus):
                return 0, f"{busy} of {self.cpus} CPUs are taken"
            for cpus in range(free, min(floor, free) - 1, -1):
                if need(cpus) <= free_mb:
                    self.write("running", need(cpus), cpus)
                    return cpus, ""
            return 0, f"needs {need(min(floor, free))} MB of memory, {max(0, int(free_mb))} MB are free"

    def wait(self, need, most: int, least: int, limit: float, pause: float = 1.0) -> int:
        """Block until the job may start, but never longer than `limit` seconds."""
        began = time.monotonic()
        next_word = began
        while True:
            cpus, reason = self.start(need, most, least)
            if cpus:
                return cpus
            now = time.monotonic()
            if now - began >= limit:
                break
            if now >= next_word:
                say(f"waiting for a place to build: {reason} (scripts/lean.py slots shows who)")
                next_word = now + 60
            time.sleep(min(pause, max(0.0, limit - (now - began))))
        # Too many builds only makes them slow, so go on with few jobs. Too little memory kills them.
        cpus, reason = self.start(need, most, least, late=True)
        if not cpus:
            raise NoRoom(reason)
        say(f"waited {int(limit)} s; starting anyway with {cpus} jobs")
        return cpus

    def leave(self) -> None:
        if self.own:
            _, path, fd = self.own
            self.own = None
            with contextlib.suppress(OSError):
                path.unlink(missing_ok=True)
            os.close(fd)


def try_lock(fd: int) -> bool:
    try:
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        return False
    return True


def is_locked(path: str) -> bool:
    try:
        fd = os.open(path, os.O_RDONLY)
    except OSError:
        return False
    try:
        return not try_lock(fd)
    finally:
        os.close(fd)


def read_job(path: Path) -> dict:
    """The fields of a job file. Another program may have written it, so nothing is taken for granted."""
    fields = {"state": "waiting", "mem_mb": 0, "cpus": 0, "pid": 0, "since": 0, "label": "", "cgroup": ""}
    with contextlib.suppress(OSError):
        for key, value in read_pairs(path):
            if isinstance(fields.get(key), int):
                fields[key] = int(value) if value.isdecimal() else 0
            elif key in fields:
                fields[key] = value
    return fields


def read_pairs(path: Path) -> list[tuple[str, str]]:
    lines = path.read_text(encoding="utf-8", errors="replace").splitlines()
    pairs = (line.partition("=") for line in lines if "=" in line and not line.startswith("#"))
    return [(key.strip(), value.strip()) for key, _, value in pairs]


def used_mb(job: dict) -> int:
    """Memory a running job has already taken, so that it is not counted twice."""
    if job["cgroup"]:
        try:
            stat = Path("/sys/fs/cgroup", job["cgroup"].lstrip("/"), "memory.stat").read_text()
        except OSError:
            return 0
        fields = dict(line.split() for line in stat.splitlines())
        return (int(fields.get("anon", 0)) + int(fields.get("shmem", 0))) // 2**20
    return tree_mb(job["pid"]) if job["pid"] > 1 else 0


def tree_mb(root: int) -> int:
    """Private memory of a process and everything below it, in MB. 0 where there is no /proc."""
    children: dict[int, list[int]] = {}
    memory: dict[int, int] = {}
    for entry in Path("/proc").glob("[0-9]*/status"):
        try:
            text = entry.read_text()
        except OSError:
            continue
        parent = re.search(r"^PPid:\s+(\d+)", text, re.M)
        anon = re.search(r"^RssAnon:\s+(\d+)", text, re.M)
        pid = int(entry.parent.name)
        if parent:
            children.setdefault(int(parent.group(1)), []).append(pid)
        memory[pid] = int(anon.group(1)) if anon else 0
    total, todo = 0, [root]
    while todo:
        pid = todo.pop()
        total += memory.get(pid, 0)
        todo += children.get(pid, [])
    return total // 1024


def memory_mb(field: str) -> float:
    """A value from /proc/meminfo. Unlimited where the system does not have it, such as macOS."""
    try:
        match = re.search(rf"^{field}:\s+(\d+)", Path("/proc/meminfo").read_text(), re.M)
    except OSError:
        match = None
    return int(match.group(1)) / 1024 if match else float("inf")


def machine_cpus() -> int:
    if hasattr(os, "sched_getaffinity"):
        return len(os.sched_getaffinity(0))
    return os.cpu_count() or 1


def open_budget(environ=os.environ) -> Budget | None:
    """The budget of this user on this machine, or None when there cannot be one."""
    chosen = environ.get("BUILD_SLOTS_DIR", "")
    # BUILD_SLOTS_HELD: this script was started by a build that already has its place.
    if fcntl is None or chosen == "off" or environ.get("BUILD_SLOTS_HELD"):
        return None
    if chosen:
        folder = Path(chosen).absolute()
    else:
        runtime = Path(environ.get("XDG_RUNTIME_DIR") or f"/run/user/{os.getuid()}")
        if not runtime.is_dir():
            return None
        folder = runtime / "build-slots"
    try:
        folder.mkdir(mode=0o700, parents=bool(chosen), exist_ok=True)
        info = folder.lstat()
    except OSError as err:
        say(f"no build budget: {err}")
        return None
    if folder.is_symlink() or info.st_uid != os.getuid() or info.st_mode & 0o022:
        say(f"no build budget: {folder} must be a folder that only you can write to")
        return None

    cpus, extra = machine_cpus(), []
    total = memory_mb("MemTotal")
    margin = 1024 if total == float("inf") else int(min(4096, max(512, total / 20)))
    config = Path(environ.get("XDG_CONFIG_HOME") or Path.home() / ".config") / "build-slots.conf"
    with contextlib.suppress(OSError):
        for key, value in read_pairs(config):
            words = value.split()
            if key == "cpus" and value.isdecimal() and int(value) > 0:
                cpus = int(value)
            elif key == "margin_mb" and value.isdecimal():
                margin = int(value)
            elif key == "extra_lock" and len(words) > 2 and words[0].isdecimal() and words[1].isdecimal():
                extra.append((int(words[0]), int(words[1]), words[2:]))
    return Budget(folder, cpus, lambda: memory_mb("MemAvailable"), margin, extra)


# --- What to run ---------------------------------------------------------------------------------

NATIVE = ["mchub-models", "mchub-youtube", "mchub-server", "mchub-design"]
# A change in one crate also needs the checks of the crates that use it.
USED_BY = {
    "mchub-models": {"mchub-youtube", "mchub-server", "mchub-web"},
    "mchub-youtube": {"mchub-server"},
    # The design contract reads source files of the server and of the web app.
    "mchub-server": {"mchub-design"},
    "mchub-web": {"mchub-design"},
    "mchub-design": set(),
}
EVERY_CRATE = set(USED_BY)
# Stands for the style sheet, which one unit test of the web app contains.
STYLES = "styles"


def memory_need(command: list[str], jobs: int) -> int | None:
    """Memory in MB for this command with so many compile jobs. None: it needs no place at all."""
    program = Path(command[0]).stem
    action = next((word for word in command[1:] if not word.startswith(("-", "+"))), "")
    if program == "cargo":
        if action in ("check", "c", "clippy"):
            return 2500 + 200 * jobs
        if action in ("build", "b", "test", "t", "nextest", "bench", "rustc", "doc"):
            return 3000 + 1100 * jobs
        # Quick ones such as fmt, and `run`, which would keep its place as long as the server runs.
        return None
    if program == "trunk":
        return None if action in ("serve", "watch") else 3000 + 200 * jobs
    return 2000 + 200 * jobs


def git(*args: str) -> str | None:
    result = subprocess.run(["git", *args], cwd=ROOT, capture_output=True, text=True, check=False)
    return result.stdout if result.returncode == 0 else None


def changed_files(base: str | None) -> list[str] | None:
    """Files that differ from the target branch, committed or not. None when that is unknown."""
    for name in [base] if base else ["origin/nightly", "upstream/nightly", "nightly"]:
        fork = git("merge-base", "HEAD", name)
        if fork:
            break
    else:
        return None
    tracked = git("diff", "--name-only", "--no-renames", "-z", fork.strip())
    fresh = git("ls-files", "--others", "--exclude-standard", "-z")
    if tracked is None or fresh is None:
        return None
    return sorted({name for name in (tracked + fresh).split("\0") if name})


def affected(files: list[str]) -> set[str]:
    """The crates whose checks can turn out differently after a change to these files."""
    crates: set[str] = set()
    for name in files:
        parts = name.split("/")
        if parts[0] == "crates" and len(parts) > 2 and parts[1] in USED_BY:
            crates |= {parts[1]} | USED_BY[parts[1]]
        elif parts[0] == "crates" or name in ("Cargo.toml", "Cargo.lock", "rust-toolchain.toml"):
            return set(EVERY_CRATE)
        elif name == "styles/mchub.css":
            crates |= {"mchub-design", STYLES}
        elif parts[0] in ("styles", "public", "index.html"):
            crates.add("mchub-design")
    return crates


def check_commands(crates: set[str], files: list[str] | None) -> list[list[str]]:
    """The commands CI runs, for these crates only."""
    commands = []
    if crates & EVERY_CRATE - {"mchub-design"}:
        commands.append(["cargo", "fmt", "--all", "--", "--check"])
    native = [arg for name in NATIVE if name in crates for arg in ("-p", name)]
    if native:
        commands.append(["cargo", "clippy", "--locked", *native, "--all-targets", "--", "-D", "warnings"])
        commands.append(["cargo", "test", "--locked", *native])
    web = ["--locked", "-p", "mchub-web"]
    if "mchub-web" in crates:
        commands.append(["cargo", "clippy", *web, *WASM, "--all-targets", "--", "-D", "warnings"])
    if crates & {"mchub-web", STYLES}:
        commands.append(["cargo", "test", *web, "--lib"])
    for script in ("scripts/lean.py", "scripts/ci_reuse.py", "scripts/check_wasm_size.py"):
        if files is None or script in files:
            commands.append([sys.executable, script, "--self-test"])
    return commands


# --- Running it ----------------------------------------------------------------------------------


def sccache_env(environ) -> dict[str, str]:
    """Settings that let every checkout share compiled crates. Empty when sccache is not usable."""
    if environ.get("LEAN_SCCACHE") == "0" or "RUSTC_WRAPPER" in environ:
        return {}
    program = shutil.which("sccache", path=environ.get("PATH"))
    if not program:
        return {}
    env = {
        "RUSTC_WRAPPER": program,
        # Two checkouts at different paths get the same key ...
        "SCCACHE_BASEDIRS_GIT_ROOT": "true",
        # ... except crates that keep their own path in the result.
        "SCCACHE_BASEDIRS_VERBATIM_ENV_DEPS": "CARGO_MANIFEST_DIR,CARGO_MANIFEST_PATH",
        "SCCACHE_CACHE_PROC_MACROS": "1",
        "SCCACHE_ALLOW_INCREMENTAL": "1",
        # Compile in this process tree, not in the server, so that our priority and limits apply.
        "SCCACHE_CLIENT_SIDE": "1",
        "SCCACHE_IGNORE_SERVER_IO_ERROR": "1",
    }
    config = Path(environ.get("XDG_CONFIG_HOME") or Path.home() / ".config") / "sccache" / "config"
    if not any(name.startswith("SCCACHE_") for name in environ) and not config.exists():
        # An sccache server keeps the folder and size of whoever started it. So use a server of our
        # own, which everybody starts with the same settings. It ends by itself when idle.
        cache = Path(environ.get("XDG_CACHE_HOME") or Path.home() / ".cache") / "mchub-build"
        with contextlib.suppress(OSError):
            cache.mkdir(mode=0o700, parents=True, exist_ok=True)
        env["SCCACHE_DIR"] = str(cache / "sccache")
        env["SCCACHE_CACHE_SIZE"] = "20G"
        env["SCCACHE_SERVER_UDS"] = str(cache / "sccache.sock")
    try:
        start = subprocess.run(
            [program, "--start-server"],
            env={**environ, **env},
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            timeout=30,
            check=False,
        )
        # "Address in use": it already runs.
        usable = start.returncode == 0 or "in use" in start.stdout + start.stderr
    except (OSError, subprocess.TimeoutExpired):
        usable = False
    if not usable:
        say("sccache does not answer; building without it")
        return {}
    return env


ENDING = [getattr(signal, name) for name in ("SIGINT", "SIGTERM", "SIGHUP") if os.name == "posix"]


def web_env(command: list[str], environ) -> dict[str, str]:
    """Faster checks and unit tests of the web app: `view!` then builds boxed instead of nested types.

    Leptos made this switch for development builds. Never for a bundle, so not for trunk or --release.
    """
    text = f" {shlex.join(command)} "
    packages = set(re.findall(r" (?:-p|--package)[ =]?([\w-]+)", text.partition(" -- ")[0]))
    action = next((word for word in command[1:] if not word.startswith(("-", "+"))), "")
    if (
        Path(command[0]).stem != "cargo"
        or action not in ("check", "c", "clippy", "test", "t", "nextest")
        or packages != {"mchub-web"}
        or re.search(r" (-r|--release|--profile)[ =]", text)
        or "RUSTFLAGS" in environ
        or "CARGO_ENCODED_RUSTFLAGS" in environ
    ):
        return {}
    return {"RUSTFLAGS": "--cfg erase_components"}


class Runner:
    """Runs commands one after another and passes signals on to all of their processes."""

    def __init__(self) -> None:
        self.child: subprocess.Popen | None = None
        self.stopped = 0
        # On a terminal the command stays in our process group: Ctrl-C reaches it there, and it can
        # read what is typed. Anywhere else it gets its own group, so that we can end all of it.
        self.own_group = not (sys.stdin and sys.stdin.isatty())

    def on_signal(self, number: int, _frame) -> None:
        if self.child is None:
            raise SystemExit(128 + number)
        # A second signal means the first was not enough.
        self.send(self.child.pid, signal.SIGKILL if self.stopped else number)
        self.stopped = number

    def send(self, pid: int, number: int) -> None:
        with contextlib.suppress(OSError):
            if self.own_group:
                os.killpg(pid, number)
            elif number != signal.SIGINT:
                os.kill(pid, number)

    def __enter__(self) -> Runner:
        for number in ENDING:
            signal.signal(number, self.on_signal)
        return self

    def __exit__(self, *_exc) -> None:
        for number in ENDING:
            signal.signal(number, signal.SIG_DFL)

    def run(self, command: list[str], env: dict[str, str]) -> int:
        options = {"preexec_fn": child_setup(self.own_group)} if os.name == "posix" else {}
        # Hold signals back until we know whom to pass them on to.
        if ENDING:
            signal.pthread_sigmask(signal.SIG_BLOCK, ENDING)
        try:
            self.child = child = subprocess.Popen(command, env=env, **options)
        except OSError as err:
            say(f"cannot run {command[0]}: {err}")
            return 127
        finally:
            if ENDING:
                signal.pthread_sigmask(signal.SIG_UNBLOCK, ENDING)
        try:
            code = child.wait()
        finally:
            self.child = None
        if self.stopped:
            if self.own_group:
                self.send(child.pid, signal.SIGTERM)  # Whatever it left behind.
            raise SystemExit(128 + self.stopped)
        return code if code >= 0 else 128 - code


def child_setup(own_group: bool):
    """What the child does before it becomes the command: low priority, and an end when we are killed."""
    prctl = None
    if sys.platform == "linux":
        with contextlib.suppress(ImportError, OSError, AttributeError):
            import ctypes

            prctl = ctypes.CDLL(None, use_errno=True).prctl

    def setup() -> None:
        signal.pthread_sigmask(signal.SIG_UNBLOCK, ENDING)
        if own_group:
            os.setpgid(0, 0)
        with contextlib.suppress(OSError):
            os.nice(10)
        if prctl is not None:
            prctl(1, signal.SIGTERM)  # PR_SET_PDEATHSIG

    return setup


def positive(value: str | None, fallback: int) -> int:
    return int(value) if value and value.isdecimal() and int(value) > 0 else fallback


def chosen_jobs(commands: list[list[str]]) -> int:
    """The number of jobs the user asked for, 0 when they left it open."""
    match = re.search(r" (?:-j|--jobs)[ =]?(\d+)\b", " ".join(commands[0]).partition(" -- ")[0])
    return positive(match.group(1) if match else os.environ.get("CARGO_BUILD_JOBS"), 0)


def execute(commands: list[list[str]], loud: bool = False) -> int:
    """Take a part of the machine, run the commands one after another, give the part back.

    Every command runs, also after a failure. Returns the first exit code that is not 0.
    """

    def need(jobs: int) -> int:
        return max(memory_need(command, jobs) or 0 for command in commands)

    budget = open_budget() if need(1) else None
    cpus = budget.cpus if budget else machine_cpus()
    chosen = chosen_jobs(commands)
    # A McHub build seldom keeps more than 12 CPUs busy, so on a big machine leave the rest.
    most = min(cpus, chosen or max(8, cpus // 3))
    least = most if chosen else max(1, most // 3)

    with Runner() as runner:
        jobs = most
        try:
            if budget:
                label = "McHub: " + "; ".join(shlex.join(command) for command in commands)
                try:
                    budget.enter(label, need(least), least)
                    limit = positive(os.environ.get("BUILD_SLOTS_WAIT"), 1200)
                    jobs = budget.wait(need, most, least, limit)
                except NoRoom as err:
                    say(f"not started, there is too little memory: {err}")
                    say("BUILD_SLOTS_DIR=off starts it anyway")
                    return EXIT_NO_ROOM
                except OSError as err:
                    say(f"no build budget: {err}")
            env = {**os.environ, **sccache_env(os.environ), "BUILD_SLOTS_HELD": "1"}
            env.setdefault("CARGO_BUILD_JOBS", str(jobs))
            env.setdefault("RUST_TEST_THREADS", str(jobs))
            first = 0
            failed = []
            for command in commands:
                if loud:
                    say(f"$ {shlex.join(command)}")
                code = runner.run(command, {**env, **web_env(command, env)})
                if code:
                    first = first or code
                    failed.append(command)
            if loud:
                for command in failed:
                    say(f"FAILED: {shlex.join(command)}")
            return first
        finally:
            if budget:
                budget.leave()


def show_slots() -> int:
    budget = open_budget()
    if not budget:
        print("There is no build budget here.")
        return 0
    with budget.admitted():
        jobs = budget.jobs()
    print(f"{budget.folder}: {budget.cpus} CPUs, {len(jobs)} job(s)")
    for job in jobs:
        minutes = max(0, int(time.time()) - job["since"]) // 60
        print(
            f"  {job['state']:<8} {job['cpus']:>3} CPUs {job['mem_mb']:>6} MB "
            f"{minutes:>4} min  pid {job['pid']}  {job['label']}"
        )
    return 0


def run_changed(arguments: list[str]) -> int:
    parser = argparse.ArgumentParser(
        prog="lean.py changed", description="Format, Clippy and tests for the crates you changed."
    )
    parser.add_argument("--base", help="branch to compare with (default origin/nightly)")
    parser.add_argument("--print", action="store_true", help="only print the commands, one per line")
    options = parser.parse_args(arguments)

    files = changed_files(options.base)
    if files is None:
        say("cannot tell what changed (no nightly branch to compare with), so checking everything")
        crates = set(EVERY_CRATE)
    else:
        crates = affected(files)
    commands = check_commands(crates, files)
    if options.print:
        for command in commands:
            print(shlex.join(command))
        return 0
    if not commands:
        say("no Rust, style or web file changed, so there is nothing to build or test")
        return 0
    os.chdir(ROOT)
    return execute(commands, loud=True)


def main(arguments: list[str]) -> int:
    first = arguments[0] if arguments else "--help"
    if first in ("-h", "--help"):
        print(__doc__.strip())
        return 0 if arguments else 2
    if first == "--self-test":
        return self_test()
    if first == "changed":
        return run_changed(arguments[1:])
    if first == "slots":
        return show_slots()
    if first == "--":
        arguments = arguments[1:]
    if not arguments or arguments[0].startswith("-"):
        say(f"unknown option {first}; see scripts/lean.py --help")
        return 2
    return execute([arguments])


# --- Tests ---------------------------------------------------------------------------------------

HOLDER = """
import sys, time
sys.dont_write_bytecode = True
sys.path.insert(0, sys.argv[1])
import lean
budget = lean.Budget(lean.Path(sys.argv[2]), 8, lambda: 10000, 0)
budget.enter("holder", 4000, 8)
assert budget.start(lambda cpus: 4000, 8, 8)[0] == 8
print("ready", flush=True)
time.sleep(60)
"""


@unittest.skipIf(fcntl is None, "no file locks on this system")
class BudgetTest(unittest.TestCase):
    def setUp(self) -> None:
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.folder = Path(temporary.name)

    def budget(self, cpus: int = 8, free_mb: int = 10000) -> Budget:
        budget = Budget(self.folder, cpus, lambda: free_mb, 0)
        self.addCleanup(budget.leave)
        return budget

    def running(self, cpus: int, mem_mb: int, **options) -> Budget:
        budget = self.budget(**options)
        budget.enter("test", mem_mb, cpus)
        self.assertEqual(budget.start(lambda _: mem_mb, cpus, cpus), (cpus, ""))
        return budget

    def holder(self) -> subprocess.Popen:
        command = [sys.executable, "-c", HOLDER, str(Path(__file__).resolve().parent), str(self.folder)]
        process = subprocess.Popen(command, stdout=subprocess.PIPE, text=True)
        self.addCleanup(process.stdout.close)
        self.addCleanup(process.wait)
        self.addCleanup(process.kill)
        self.assertEqual(process.stdout.readline(), "ready\n")
        return process

    def test_a_second_build_gets_what_is_left(self) -> None:
        self.running(5, 1000)
        second = self.budget()
        second.enter("second", 1000, 2)
        self.assertEqual(second.start(lambda _: 1000, 8, 2), (3, ""))

    def test_waits_while_the_cpus_are_taken_and_starts_after(self) -> None:
        first = self.running(8, 1000)
        second = self.budget()
        second.enter("second", 1000, 4)
        cpus, reason = second.start(lambda _: 1000, 8, 4)
        self.assertEqual((cpus, reason), (0, "8 of 8 CPUs are taken"))
        first.leave()
        self.assertEqual(second.start(lambda _: 1000, 8, 4)[0], 8)

    def test_nobody_overtakes_the_queue(self) -> None:
        self.running(6, 1000)
        big, small = self.budget(), self.budget()
        big.enter("big", 1000, 4)
        small.enter("small", 1000, 1)
        self.assertEqual(big.start(lambda _: 1000, 4, 4)[0], 0)
        self.assertEqual(small.start(lambda _: 1000, 1, 1), (0, "1 other(s) in the queue"))
        big.leave()
        self.assertEqual(small.start(lambda _: 1000, 1, 1)[0], 1)

    def test_fewer_jobs_when_memory_is_short(self) -> None:
        budget = self.budget(free_mb=5000)
        budget.enter("test", 0, 1)
        self.assertEqual(budget.start(lambda cpus: 3000 + 500 * cpus, 8, 2), (4, ""))

    def test_reserved_memory_is_not_given_away_twice(self) -> None:
        self.running(2, 7000)
        second = self.budget()
        second.enter("second", 4000, 2)
        cpus, reason = second.start(lambda _: 4000, 2, 2)
        self.assertEqual(cpus, 0)
        self.assertIn("needs 4000 MB of memory", reason)

    def test_waiting_ends(self) -> None:
        self.running(8, 1000)
        patient = self.budget()
        patient.enter("patient", 1000, 2)
        with contextlib.redirect_stderr(None):
            self.assertEqual(patient.wait(lambda _: 1000, 8, 2, limit=0.2, pause=0.05), 2)
        too_big = self.budget()
        too_big.enter("too big", 99999, 2)
        with contextlib.redirect_stderr(None), self.assertRaises(NoRoom):
            too_big.wait(lambda _: 99999, 8, 2, limit=0.2, pause=0.05)

    def test_a_killed_build_gives_its_place_back(self) -> None:
        process = self.holder()
        second = self.budget()
        second.enter("second", 1000, 4)
        self.assertEqual(second.start(lambda _: 1000, 8, 4)[0], 0)
        process.kill()
        process.wait()
        self.assertEqual(second.start(lambda _: 1000, 8, 4)[0], 8)
        self.assertEqual(len(list(self.folder.glob("job-*"))), 1)

    def test_a_program_that_outlives_the_build_keeps_no_place(self) -> None:
        first = self.running(8, 1000)
        daemon = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(60)"], close_fds=False)
        self.addCleanup(daemon.wait)
        self.addCleanup(daemon.kill)
        fd = first.own[2]
        first.own = None
        os.close(fd)  # As when the script is killed: the file stays, the lock goes.
        self.assertIsNone(daemon.poll())
        second = self.budget()
        second.enter("second", 1000, 8)
        self.assertEqual(second.start(lambda _: 1000, 8, 8)[0], 8)

    def test_files_of_other_programs_do_no_harm(self) -> None:
        empty, strange = self.folder / "job-0000000001-1", self.folder / "job-0000000002-1"
        empty.write_bytes(b"")
        strange.write_bytes(b"state=running\ncpus=many\nmem_mb=-5\ncolour=\xff\nno pair\n")
        (self.folder / "job-notes.txt").write_text("keep me")
        for path in (empty, strange):
            fd = os.open(path, os.O_RDONLY)
            self.addCleanup(os.close, fd)
            fcntl.flock(fd, fcntl.LOCK_EX)
        budget = self.budget()
        budget.enter("test", 1000, 1)
        self.assertEqual(budget.own[0], 3)
        self.assertEqual(budget.start(lambda _: 1000, 1, 1), (0, "1 other(s) in the queue"))
        empty.unlink()
        self.assertEqual(budget.start(lambda _: 1000, 1, 1)[0], 1)
        self.assertTrue((self.folder / "job-notes.txt").exists())

    def test_an_older_lock_counts_while_it_is_held(self) -> None:
        old = self.folder / "old.lock"
        old.touch()
        budget = self.budget()
        budget.extra_locks = [(1000, 6, [str(old), str(self.folder / "missing.lock")])]
        budget.enter("test", 1000, 1)
        with old.open() as held:
            fcntl.flock(held, fcntl.LOCK_EX)
            self.assertEqual(budget.start(lambda _: 1000, 8, 1)[0], 2)
        self.assertEqual(budget.start(lambda _: 1000, 8, 1)[0], 8)

    def test_only_a_folder_of_our_own_is_used(self) -> None:
        shared = self.folder / "shared"
        shared.mkdir()
        shared.chmod(0o777)
        link = self.folder / "link"
        link.symlink_to(self.folder)
        with contextlib.redirect_stderr(None):
            self.assertIsNone(open_budget({"BUILD_SLOTS_DIR": str(shared)}))
            self.assertIsNone(open_budget({"BUILD_SLOTS_DIR": str(link)}))
            self.assertIsNone(open_budget({"BUILD_SLOTS_DIR": "/proc/none"}))
        self.assertIsNone(open_budget({"BUILD_SLOTS_DIR": "off"}))
        self.assertIsNone(open_budget({"XDG_RUNTIME_DIR": str(self.folder / "none")}))

    def test_machine_settings(self) -> None:
        text = "# comment\ncpus=3\nmargin_mb=77\nextra_lock=9000 6 /a /b\nextra_lock=bad\n"
        (self.folder / "build-slots.conf").write_text(text)
        environ = {"BUILD_SLOTS_DIR": str(self.folder / "new/slots"), "XDG_CONFIG_HOME": str(self.folder)}
        budget = open_budget(environ)
        self.assertEqual((budget.cpus, budget.margin_mb), (3, 77))
        self.assertEqual(budget.extra_locks, [(9000, 6, ["/a", "/b"])])
        self.assertEqual(budget.folder.stat().st_mode & 0o777, 0o700)


class SelectionTest(unittest.TestCase):
    def commands(self, *files: str) -> str:
        return "\n".join(shlex.join(line) for line in check_commands(affected(list(files)), list(files)))

    def test_only_the_changed_crate_and_its_users(self) -> None:
        self.assertEqual(affected(["crates/mchub-server/src/auth.rs"]), {"mchub-server", "mchub-design"})
        self.assertEqual(affected(["crates/mchub-youtube/src/lib.rs"]), {"mchub-youtube", "mchub-server"})
        self.assertEqual(affected(["crates/mchub-web/js/a.js"]), {"mchub-web", "mchub-design"})
        self.assertEqual(affected(["crates/mchub-models/src/lib.rs"]), EVERY_CRATE - {"mchub-design"})
        self.assertEqual(affected(["Cargo.lock"]), EVERY_CRATE)
        self.assertEqual(affected(["docs/OPERATIONS.md"]), set())

    def test_the_users_of_a_crate_match_the_manifests(self) -> None:
        for user in EVERY_CRATE - {"mchub-design"}:
            manifest = (ROOT / "crates" / user / "Cargo.toml").read_text(encoding="utf-8")
            for crate, users in USED_BY.items():
                self.assertEqual(f"\n{crate}" in manifest, user in users, f"{user} uses {crate}")

    def test_the_design_contract_runs_after_a_change_to_what_it_reads(self) -> None:
        contract = (ROOT / "crates/mchub-web/tests/design_contract.rs").read_text(encoding="utf-8")
        read = set(re.findall(r'"crates/(mchub-[a-z]+)/', contract))
        self.assertIn("mchub-server", read)
        for crate in read:
            self.assertIn("mchub-design", affected([f"crates/{crate}/src/lib.rs"]), crate)

    def test_web_change_builds_no_server(self) -> None:
        text = self.commands("crates/mchub-web/src/lib.rs")
        self.assertNotIn("mchub-server", text)
        self.assertIn("--target wasm32-unknown-unknown", text)
        self.assertIn("cargo test --locked -p mchub-design", text)
        self.assertIn("cargo test --locked -p mchub-web --lib", text)

    def test_page_and_style_changes_do_not_run_clippy_on_the_web_app(self) -> None:
        self.assertNotIn("mchub-web", self.commands("public/sw.js", "index.html"))
        text = self.commands("styles/mchub.css")
        self.assertIn("cargo test --locked -p mchub-web --lib", text)
        self.assertNotIn("wasm32", text)

    def test_a_document_needs_nothing(self) -> None:
        self.assertEqual(self.commands("README.md"), "")


@unittest.skipUnless(os.name == "posix", "needs POSIX processes")
class RunTest(unittest.TestCase):
    def setUp(self) -> None:
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.folder = Path(temporary.name)

    def script(self, name: str, text: str) -> None:
        path = self.folder / name
        path.write_text(f"#!/bin/sh\n{text}\n")
        path.chmod(0o755)

    def start(self, *command: str, **environ: str) -> subprocess.Popen:
        env = {
            **os.environ,
            "BUILD_SLOTS_DIR": str(self.folder / "slots"),
            "XDG_CONFIG_HOME": str(self.folder),
            "LEAN_SCCACHE": "0",
            **environ,
        }
        env.pop("BUILD_SLOTS_HELD", None)
        process = subprocess.Popen(
            [sys.executable, __file__, *command],
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        self.addCleanup(process.communicate)
        self.addCleanup(process.kill)
        return process

    def test_exit_code_and_settings_reach_the_command(self) -> None:
        process = self.start("sh", "-c", 'echo "$CARGO_BUILD_JOBS $BUILD_SLOTS_HELD"; exit 3')
        out, _ = process.communicate(timeout=30)
        self.assertEqual(process.returncode, 3)
        self.assertRegex(out, r"^\d+ 1\n$")

    def test_quick_and_endless_commands_take_no_place(self) -> None:
        for text in ("cargo fmt --all", "cargo run -p mchub-server", "trunk serve", "cargo --version"):
            self.assertIsNone(memory_need(text.split(), 4), text)
        for text in ("cargo +stable test", "/usr/bin/cargo build", "trunk build --release", "npx playwright"):
            self.assertGreater(memory_need(text.split(), 4), 0, text)

    def test_only_checks_and_tests_of_the_web_app_use_boxed_views(self) -> None:
        for text in ("cargo test --locked -p mchub-web --lib", "cargo clippy --package=mchub-web -- -D warnings"):
            self.assertEqual(web_env(text.split(), {}), {"RUSTFLAGS": "--cfg erase_components"}, text)
            self.assertEqual(web_env(text.split(), {"RUSTFLAGS": ""}), {}, text)
        for text in (
            "trunk build --release",
            "cargo build -p mchub-web",
            "cargo test -p mchub-web --release",
            "cargo test -p mchub-web -p mchub-server",
            "cargo test",
        ):
            self.assertEqual(web_env(text.split(), {}), {}, text)

    def test_the_number_of_jobs_can_be_chosen(self) -> None:
        for text in ("cargo test -j 3", "cargo test -j3", "cargo test --jobs=3 -- --test-threads 9"):
            self.assertEqual(chosen_jobs([text.split()]), 3, text)

    def test_a_missing_command_is_an_error(self) -> None:
        process = self.start("mchub-no-such-command")
        process.communicate(timeout=30)
        self.assertEqual(process.returncode, 127)

    def test_ending_the_script_ends_the_build(self) -> None:
        # The grandchild stands for a compiler that cargo started.
        for number in (signal.SIGTERM, signal.SIGINT):
            process = self.start("sh", "-c", "sleep 60 & echo $!; wait")
            grandchild = int(process.stdout.readline())
            process.send_signal(number)
            process.communicate(timeout=30)
            self.assertEqual(process.returncode, 128 + number)
            self.assert_gone(grandchild)
            self.assertEqual(list((self.folder / "slots").glob("job-*")), [])

    @unittest.skipUnless(sys.platform == "linux", "uses a Linux feature")
    def test_killing_the_script_ends_the_command(self) -> None:
        process = self.start("sh", "-c", "echo $$; exec sleep 60")
        child = int(process.stdout.readline())
        process.kill()
        process.wait()
        self.assert_gone(child)

    def assert_gone(self, pid: int) -> None:
        for _ in range(100):
            try:
                os.kill(pid, 0)
                if Path(f"/proc/{pid}/stat").read_text().rpartition(")")[2].split()[0] == "Z":
                    return
            except OSError:
                return
            time.sleep(0.05)
        self.fail(f"process {pid} still runs")

    def test_builds_without_a_usable_sccache(self) -> None:
        with contextlib.redirect_stderr(None):
            self.assertEqual(sccache_env({"PATH": str(self.folder)}), {})
            self.script("sccache", "exit 1")
            environ = {"PATH": str(self.folder), "XDG_CACHE_HOME": str(self.folder)}
            self.assertEqual(sccache_env(environ), {})

    def test_every_checkout_uses_one_sccache_server(self) -> None:
        self.script("sccache", "exit 0")
        environ = {
            "PATH": str(self.folder),
            "XDG_CACHE_HOME": str(self.folder / "cache"),
            "XDG_CONFIG_HOME": str(self.folder),
        }
        env = sccache_env(environ)
        self.assertEqual(env["SCCACHE_DIR"], str(self.folder / "cache/mchub-build/sccache"))
        self.assertEqual(env["SCCACHE_SERVER_UDS"], str(self.folder / "cache/mchub-build/sccache.sock"))
        # Whoever has their own sccache settings keeps them.
        self.assertNotIn("SCCACHE_DIR", sccache_env({**environ, "SCCACHE_BUCKET": "mine"}))
        self.assertEqual(sccache_env({**environ, "RUSTC_WRAPPER": "other"}), {})


def self_test() -> int:
    suite = unittest.defaultTestLoader.loadTestsFromModule(sys.modules[__name__])
    return 0 if unittest.TextTestRunner(verbosity=1).run(suite).wasSuccessful() else 1


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
