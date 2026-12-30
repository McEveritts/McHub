#!/usr/bin/env python3
"""Run every check CI runs, side by side where possible, and show the first failure at once.

    scripts/gate.py                 run what is needed, wait for it, print one table
    scripts/gate.py fmt clippy      only these steps
    scripts/gate.py --plan          what would run and why; runs nothing
    scripts/gate.py --wait          go on waiting for this worktree's run, or show how the last one ended
    scripts/gate.py --for 540       stop waiting after 9 minutes; the run goes on
    scripts/gate.py --status        how far the run is, without waiting
    scripts/gate.py --stop          stop it
    scripts/gate.py --keep-going    run everything, also after a failure
    scripts/gate.py --fresh         repeat also what has passed earlier
    scripts/gate.py --self-test     test this script; needs no compiler. With "table" after it, only
                                    the list of steps: is it what CI runs, and does it miss no file?

How it works:

* The steps are in gate_steps.py: the ones CI runs, with the same commands.
* They run in a process of their own. A caller that is cut off by a time limit can wait again, and a
  second call in the same worktree joins the run that is going.
* On Linux with systemd, that process also gets a scope of its own (systemd-run --user), so the run goes
  on when systemd ends the whole session that started it. Elsewhere, whatever ends all processes of a
  session ends the run too. --stop works in both cases.
* The first failure is shown at once and stops the rest.
* A pass is saved when its step ends, so a run that is killed loses only what was running. It counts
  again, in every worktree, as long as nothing has changed that the step depends on: the files as they
  are on disk (committed or not), its command, and the tools, settings and environment variables
  listed in gate_inputs.py and gate_steps.py. If anything else changes, such as another variable or a
  system library, use --fresh.
* When a file changes while a step that reads it runs, that result does not count and the step runs
  again. The answer is always about the files as they are at the end.
* Saved passes are for people and agents. CI must not trust them: with CI set, none are used or saved.

Exit codes: 0 every step passed on these files, now or earlier. 1 a step failed. 2 wrong use.
3 no answer: a tool is missing, files kept changing, or the run was stopped or killed. 75 still running.

GATE_CARGO_PREFIX is put before every command that compiles, for example "nice -n 15"; the default is
in gate_steps.py. GATE_DIR moves the saved passes and logs, which are in ~/.cache/gate. GATE_PORT sets
the port for steps that need one; otherwise a free one is picked.
"""

from __future__ import annotations

import argparse
import collections
import contextlib
import fcntl
import functools
import json
import os
import re
import resource
import shlex
import shutil
import signal
import socket
import subprocess
import sys
import time
import traceback
from dataclasses import dataclass, field
from pathlib import Path

sys.dont_write_bytecode = True  # A __pycache__ in scripts/ would be a new folder in the worktree.
import gate_steps  # noqa: E402
from gate_inputs import (ROOT, STEPS, Step, all_inputs, differences, digest, files_in, key_of, sha, stamp,  # noqa: E402
                         versions)

SCRIPT = Path(__file__).resolve()
CALL = SCRIPT.relative_to(ROOT)
NAMES = [step.name for step in STEPS]
WORKTREE = sha(str(ROOT))[:12]
KEEP_DAYS = 7
STARTS = 3  # how often a step may start in one run because its files changed while it ran
# Systemd ends a service or scope with everything in its control group, and a new session does not leave
# that group. This does. The slice stays, and with it any limits on memory and processors.
OWN_SCOPE = ["systemd-run", "--user", "--scope", "--quiet", "--collect", "--slice-inherit", "--"]

# What a step can be, and how it is shown.
GOOD = {"passed": "passed", "earlier": "passed earlier", "warned": "WARNING"}
BAD = {"failed": "FAILED", "cannot run": "CANNOT RUN", "changed": "NO ANSWER"}
LABELS = {**GOOD, **BAD, "running": "running", "again": "to run again", "stopped": "stopped", "to run": "to run",
          "": "not run"}


# --- Files ---------------------------------------------------------------------------------------


def write_json(path: Path, data: dict) -> None:
    """Written next to it and then renamed, so nobody ever sees half a file."""
    path.parent.mkdir(parents=True, exist_ok=True)
    part = path.with_name(f".{path.name}.{os.getpid()}")
    try:
        part.write_text(json.dumps(data), encoding="utf-8")
        os.replace(part, path)
    finally:
        with contextlib.suppress(OSError):
            part.unlink()


def read_json(path: Path) -> dict:
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
        return data if isinstance(data, dict) else {}
    except (OSError, ValueError):
        return {}


def try_lock(file, how=fcntl.LOCK_EX) -> bool:
    """The system drops the lock when its holder ends, however it ends."""
    try:
        fcntl.flock(file, how | fcntl.LOCK_NB)
        return True
    except OSError:
        return False


class Store:
    """The folder with the passes and the runs of all worktrees.

    passes/STEP/KEY-WORKTREE.json   {key, when, seconds, inputs, outputs: hashes of what the step made}
    runs/WORKTREE-TIME/             see Run
    runs/WORKTREE.start             locked while a call decides whether to start a run
    """

    def __init__(self, base: Path, trusted: bool):
        self.base, self.trusted = base, trusted

    def find(self, step: Step, key: str) -> dict:
        """The pass of a step with this key, if there is one that still counts, in any worktree."""
        passes = [read_json(path) for path in self.base.glob(f"passes/{step.name}/{key}-*.json")] if self.trusted else []
        when = max((about.get("when", 0) for about in passes), default=0)
        if not 0 <= time.time() - when < step.valid_days * 86400:
            return {}
        outputs = [output for about in passes for output in about.get("outputs", [])]
        return {"status": "earlier", "key": key, "when": when, "outputs": outputs}

    def save(self, step: Step, about: dict, inputs: dict) -> None:
        if self.trusted:
            write_json(self.base / "passes" / step.name / f"{about['key']}-{WORKTREE}.json", {**about, "inputs": inputs})

    def why(self, step: Step, inputs: dict) -> str:
        """Why no pass counts: what differs from the one that is nearest."""
        passes = [read_json(path).get("inputs", {}) for path in self.base.glob(f"passes/{step.name}/*.json")]
        nearest = min((differences(old, inputs) for old in passes), key=len, default=None)
        return "never passed yet" if nearest is None else f"{some(nearest)} changed" if nearest else "the last pass is too old"

    def newest(self) -> Run | None:
        """The last run of this worktree."""
        found = max(self.base.glob(f"runs/{WORKTREE}-*/state.json"), default=None)
        return Run(found.parent) if found else None

    def tidy(self) -> None:
        """Removes what is too old to count."""
        for path in [*self.base.glob("passes/*/*"), *self.base.glob("runs/*-*")]:
            with contextlib.suppress(OSError):
                if path.stat().st_mtime < time.time() - KEEP_DAYS * 86400:
                    shutil.rmtree(path) if path.is_dir() else path.unlink()


def open_store() -> Store:
    cache = os.environ.get("GATE_DIR") or Path(os.environ.get("XDG_CACHE_HOME") or Path.home() / ".cache") / "gate"
    base = Path(cache) / gate_steps.PROJECT
    try:
        write_json(base / "writable", {})
    except OSError as err:
        raise NoAnswer(f"Passes and logs cannot be written: {err}. GATE_DIR can name another folder.")
    if os.environ.get("CI"):
        say("CI is set: saved passes are neither used nor written.")
    return Store(base, trusted=not os.environ.get("CI"))


class Run:
    """A folder with a log for each step, a lock that is held while the run goes on, "started" (see
    run_in_background), and state.json:

    wanted, keep_going, fresh, trusted, pid, ended, problem
    steps: {name: {status, key, when (it started or ended), seconds, note, pid, outputs}}
    """

    def __init__(self, folder: Path, state: dict | None = None):
        self.folder = folder
        self.state = state or read_json(folder / "state.json")

    def save(self) -> None:
        write_json(self.folder / "state.json", self.state)

    def alive(self) -> bool:
        try:
            with open(self.folder / "lock") as lock:
                return not try_lock(lock, fcntl.LOCK_SH)
        except OSError:
            return False

    def look(self) -> bool:
        """Reads what has happened since. True when the run is over."""
        over = not self.alive()  # Asked first, so that the last state of a run that ends now is not missed.
        self.state = read_json(self.folder / "state.json") or self.state
        if over and not self.state.get("ended"):  # Killed, or it could not write any more.
            full = shutil.disk_usage(self.folder).free < 1e6
            self.state["problem"] = f"The disk of {self.folder} is full." if full else "The run was killed."
            for about in self.state["steps"].values():
                about["status"] = "stopped" if about["status"] == "running" else about["status"]
        return over

    def status(self, name: str) -> str:
        return self.state["steps"].get(name, {}).get("status", "")


# --- The process that runs the steps -------------------------------------------------------------


def end_processes(pids: list) -> None:
    """Ends these and everything they started. Asks first; after 10 seconds, forces."""
    family, asked, begun = set(pids), set(), time.monotonic()
    while family:
        listed = subprocess.run(["ps", "-A", "-o", "pid=,ppid=,pgid=,stat="], stdout=subprocess.PIPE).stdout.decode()
        rows = [line.split() for line in listed.splitlines()]
        running = {int(pid): {int(parent), int(group)} for pid, parent, group, stat in rows if not stat.startswith("Z")}
        more = family
        while more:
            family = family | more
            more = {pid for pid, about in running.items() if family & about} - family
        alive = family & running.keys()
        waited = time.monotonic() - begun
        if not alive or waited > 15:
            return
        for pid in alive if waited > 10 else alive - asked:
            with contextlib.suppress(OSError):
                os.kill(pid, signal.SIGKILL if waited > 10 else signal.SIGTERM)
        asked |= alive
        time.sleep(0.1)


def end_group(pid: int) -> None:
    """Ends what is left of a step whose first process had this number."""
    try:
        os.killpg(pid, 0)
    except OSError:
        return  # Nothing is left, as most often. The number may already be someone else's.
    end_processes([pid])


@functools.lru_cache(maxsize=None)
def target_folder() -> str:
    """Where cargo puts what it builds."""
    out = subprocess.run(["cargo", "metadata", "--no-deps", "--offline", "--format-version", "1"], cwd=ROOT,
                         check=True, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL).stdout
    return json.loads(out)["target_directory"]


def free_port() -> str:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return str(s.getsockname()[1])


def fill_in(text: str) -> str:
    return text.format(root=ROOT, target=target_folder() if "{target}" in text else "",
                       port=(os.environ.get("GATE_PORT") or free_port()) if "{port}" in text else "")


def stamps(step: Step, inputs: dict) -> dict:
    """Of the files a step reads and the outputs it uses. See stamp()."""
    result = {what: stamp(ROOT / what[5:]) for what in inputs if what.startswith("file ")}
    for needed in STEPS:
        if needed.name in step.needs:
            output = ROOT / fill_in(needed.output)
            result[f"output of {needed.name}"] = [stamp(path) for path in [output, *files_in(output)]]
    return result


@dataclass
class Job:
    """A step that is running."""

    step: Step
    key: str
    inputs: dict
    stamps: dict
    process: subprocess.Popen
    began: float = field(default_factory=time.monotonic)


class Runner:
    """Runs steps until each has passed on the files as they are, one has failed, or nothing can run."""

    def __init__(self, run: Run, store: Store):
        self.run, self.store, self.state = run, store, run.state
        self.steps = run.state["steps"]  # the newest about each step; the callers show it
        self.jobs: dict = {}  # step -> its Job
        self.keys: dict = {}  # step -> its key for the files as they are now
        self.starts: collections.Counter = collections.Counter()
        self.told_to_stop = False

    def main(self) -> None:
        signal.signal(signal.SIGTERM, lambda *_: setattr(self, "told_to_stop", True))
        with contextlib.suppress(ValueError, OSError):  # The tests open many files; CI raises this too.
            hard = resource.getrlimit(resource.RLIMIT_NOFILE)[1]
            resource.setrlimit(resource.RLIMIT_NOFILE, (65536 if hard < 0 else min(65536, hard), hard))
        self.state["pid"] = os.getpid()
        try:
            self.loop()
        except Exception as err:  # An OSError: most often the disk is full.
            self.state["problem"] = str(err) if isinstance(err, OSError) else traceback.format_exc()
        end_processes([job.process.pid for job in self.jobs.values()])
        for name in self.jobs:
            self.steps[name] = {"status": "stopped"}
        self.state["ended"] = time.time()
        self.run.save()

    def loop(self) -> None:
        looked = float("-inf")
        while not self.told_to_stop:
            ended = [job for job in list(self.jobs.values()) if self.has_ended(job)]
            if not self.state["keep_going"] and any(self.run.status(name) == "failed" for name in NAMES):
                return
            if ended or time.monotonic() - looked > 5:
                self.look()
                looked = time.monotonic()
                if not self.jobs:  # Everything has passed, or what is left cannot run.
                    return
            time.sleep(0.1)
        self.state["problem"] = "The run was told to stop."

    def look(self) -> None:
        """Compares the files with the results so far, and starts what is missing."""
        inputs = all_inputs()
        keys = {name: key_of(about) for name, about in inputs.items()}
        if keys == self.keys:  # The same twice, so nobody is in the middle of an edit.
            for name, job in list(self.jobs.items()):
                if job.key != keys[name] and self.starts[name] < STARTS:
                    end_processes([job.process.pid])
                    del self.jobs[name]
                    self.show(job.step, "again", note=f"{some(differences(job.inputs, inputs[name]))} changed while it ran")
        self.keys = keys
        todo = self.todo()
        for step in todo:
            waits = any(other in todo or self.run.status(other.name) in BAD for other in STEPS if other.name in step.needs)
            busy = step.name in self.jobs or any(step.lane and step.lane == job.step.lane for job in self.jobs.values())
            if not waits and not busy:
                self.start(step, inputs[step.name])

    def todo(self) -> list:
        """The steps that still have to run, in order."""
        todo: list = []
        for step in reversed(STEPS):
            needed = any(step.name in other.needs for other in todo)
            if not needed and step.name not in self.state["wanted"]:
                continue
            about = self.steps.get(step.name, {})
            if step.name not in self.jobs and about.get("key") != self.keys[step.name] and about.get("status") != "changed":
                about = {} if self.state["fresh"] else self.store.find(step, self.keys[step.name])
                if about:
                    self.show(step, **about)
                elif self.run.status(step.name) not in ("", "again"):
                    self.show(step, "again", note="files changed since")
            good = about.get("status") in GOOD and (not needed or self.has_output(step, about))
            if not good and about.get("status") not in BAD:
                todo.insert(0, step)
        return todo

    def has_output(self, step: Step, about: dict) -> bool:
        """Whether the output in this worktree is one that the step made from these files."""
        return digest(ROOT / fill_in(step.output)) in about.get("outputs", [])

    def start(self, step: Step, inputs: dict) -> None:
        missing = [tool for tool in step.tools if not versions()[tool]]
        if missing:
            return self.show(step, "cannot run", note=f"{' and '.join(missing)} not installed")
        if self.starts[step.name] == STARTS:
            return self.show(step, "changed", note="files that it reads keep changing")
        self.starts[step.name] += 1
        before = self.steps.get(step.name, {})
        note = f"again: {before['note']}" if before.get("status") == "again" else ""
        command, now = step.command(), stamps(step, inputs)
        env = {**os.environ, **{name: fill_in(value) for name, value in step.env.items()}}
        try:
            with open(self.run.folder / f"{step.name}.log", "wb") as log:
                log.write(f"$ {shlex.join(command)}\n".encode())
                log.flush()
                process = subprocess.Popen(command, cwd=ROOT / step.folder, env=env, stdin=subprocess.DEVNULL,
                                           stdout=log, stderr=subprocess.STDOUT, start_new_session=True)
        except OSError as err:
            return self.show(step, "cannot run", note=str(err))
        self.jobs[step.name] = Job(step, self.keys[step.name], inputs, now, process)
        self.show(step, "running", note=note, pid=process.pid, when=time.time())

    def has_ended(self, job: Job) -> bool:
        """Takes the result of a job that has ended, unless what the step reads was written while it ran."""
        step, code, seconds = job.step, job.process.poll(), time.monotonic() - job.began
        if code is None and seconds < step.minutes * 60:
            return False
        end_group(job.process.pid)
        del self.jobs[step.name]
        output = ROOT / fill_in(step.output) if step.output else None
        status, note = "failed", f"exit code {code}"
        if code is None:
            note = f"stopped after {step.minutes:g} minutes"
        elif code == 75:  # Of a prefix or script that could not start the check.
            status = "cannot run"
        elif code == 0 and output and not output.exists():
            note = f"left no {step.output}"
        elif code == 0:
            status, note = "passed", ""
        changed = some(differences(job.stamps, stamps(step, job.inputs)) or differences(job.inputs, all_inputs()[step.name]))
        if changed and self.starts[step.name] < STARTS:
            status, note = "again", f"{changed} changed while it ran"
        elif changed:
            status, note = "changed", f"{note or status}, but {changed} changed while it ran"
        about = {"status": status, "key": job.key, "when": time.time(), "seconds": seconds, "note": note}
        if status == "passed":
            about["outputs"] = [digest(output)] if output else []
            self.store.save(step, about, job.inputs)
        self.show(step, **about)
        return True

    def show(self, step: Step, status: str, **about) -> None:
        """Notes the newest about a step, for this run and for the callers."""
        status = "warned" if step.only_warns and status in BAD else status
        about["key"] = "" if status == "again" else about.get("key", self.keys.get(step.name))
        self.steps[step.name] = {"status": status, **about}
        self.run.save()


def run_in_background(folder: Path) -> None:
    """The process that runs the steps, and a guard that cleans up if that one is killed."""
    (folder / "started").touch(exist_ok=False)  # Whoever comes second ends here, so a run never has two of them.
    if os.fork():
        os._exit(0)  # So the run is no child of the caller, and a time limit on the caller does not end it.
    run = Run(folder)
    child = os.fork()
    if child:
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
        os.waitpid(child, 0)
        for about in read_json(folder / "state.json").get("steps", {}).values():
            if about["status"] == "running":
                end_group(about["pid"])
    else:
        Runner(run, Store(folder.parent.parent, run.state["trusted"])).main()
    os._exit(0)


# --- The caller's side ---------------------------------------------------------------------------


class NoAnswer(Exception):
    """Ends the call with exit code 3."""


say = functools.partial(print, flush=True)


def some(names: list) -> str:
    return ", ".join(names[:2]) + (f" and {len(names) - 2} more" if len(names) > 2 else "")


def length(seconds: float) -> str:
    if seconds < 90:
        return f"{seconds:.0f} s"
    return f"{seconds / 60:.0f} min" if seconds < 5400 else f"{seconds / 3600:.1f} h"


def describe(about: dict) -> str:
    if about.get("status") == "earlier":
        return f"{length(time.time() - about['when'])} ago"
    if about.get("status") == "running":
        return f"for {length(time.time() - about['when'])}"
    return ", ".join(part for part in (length(about["seconds"]) if about.get("seconds") else "", about.get("note")) if part)


def table(steps: dict) -> None:
    width = max(map(len, NAMES)) + 2
    say("")
    for name in NAMES:
        if name in steps:
            say(f"  {name:<{width}}{LABELS[steps[name].get('status', '')]:<16}{describe(steps[name])}".rstrip())
    say("")


# How the part of a log that matters begins, best sign first.
SIGNS = [re.compile(sign) for sign in (r"^failures:", r"^ +1\) ", r"^error", r"^Diff in ", r"^Traceback",
                                       r"(?i)error|failed|panicked")]
NOISE = re.compile(r"\s*(Compiling|Checking|Download\w+|Finished|Running|Fresh|Blocking|Doc-tests|Updating|Locking) |"
                   r"test .* \.\.\. (ok|ignored)|running \d+ tests?$|\s*$")


def excerpt(log: Path, lines: int) -> list:
    try:
        with open(log, "rb") as f:
            f.seek(max(0, os.path.getsize(log) - 2_000_000))
            text = re.sub(r"\x1b\[[0-9;]*[A-Za-z]", "", f.read().decode(errors="replace"))
    except OSError:
        return []
    kept = [line[:300] for line in text.splitlines() if not NOISE.match(line)]
    found = (i for sign in SIGNS for i, line in enumerate(kept) if sign.search(line))
    first = next(found, max(0, len(kept) - lines))
    return kept[first:first + lines] + (["..."] + kept[-3:] if len(kept) > first + lines + 3 else [])


def follow(run: Run, keys: dict, end: float) -> bool:
    """Prints what happens until these steps have passed with these keys or the run is over. False when time is up."""
    seen: dict = {}
    while True:
        over, steps = run.look(), run.state["steps"]
        for name, about in steps.items():
            status, note = about["status"], about.get("note", "")
            if seen.get(name) != (status, note):
                clock = time.strftime("%H:%M:%S")
                if status == "running":
                    say(f"{clock}  start   {name}" + (f" ({note})" if note else ""))
                elif status not in ("earlier", "again", "stopped"):
                    say(f"{clock}  {LABELS[status]}  {name}  {describe(about)}")
                if status in ("failed", "warned", "cannot run"):
                    for line in excerpt(run.folder / f"{name}.log", 40 if status == "failed" else 10):
                        say(f"    {line}")
            seen[name] = (status, note)
        if over or all(run.status(name) in GOOD and steps[name]["key"] == key for name, key in keys.items()):
            return True
        if time.monotonic() >= end:
            return False
        time.sleep(0.2)


def passed(steps: dict, wanted: list) -> int:
    count = collections.Counter(steps[name]["status"] for name in wanted)
    say(f"PASSED on these files: {count['passed']} steps ran, {count['earlier']} had passed earlier.")
    if count["warned"]:
        say(f"Only a warning: {', '.join(name for name in wanted if steps[name]['status'] == 'warned')}.")
    if len(wanted) < len(NAMES):
        say(f"Not checked: {', '.join(name for name in NAMES if name not in wanted)}.")
    return 0


def answer(run: Run, wanted: list):
    """Prints the table and the result of a run, and returns the exit code. None if it is no answer for
    this call: files have changed since, or the run was about other steps."""
    mine = set(wanted)
    for step in reversed(STEPS):
        mine |= set(step.needs) if step.name in mine else set()
    steps = {name: run.state["steps"].get(name, {}) for name in NAMES if name in mine and (name in wanted or run.status(name))}
    failed = [name for name in steps if run.status(name) == "failed"]
    stuck = [name for name in steps if run.status(name) in BAD and name not in failed]
    good = all(run.status(name) in GOOD for name in wanted)
    keys = {name: key_of(about) for name, about in all_inputs().items()}
    if good and any(name not in keys or steps[name]["key"] != keys[name] for name in wanted):
        return None
    if not (good or failed or stuck or run.state.get("problem")):
        return None
    table(steps)
    if good:
        return passed(steps, wanted)
    if failed:
        old = " Files have changed since." if any(steps[name]["key"] != keys[name] for name in failed) else ""
        say(f"FAILED: {', '.join(failed)}.{old} The whole log: {' '.join(str(run.folder / f'{n}.log') for n in failed)}")
        return 1
    say(f"NO ANSWER. {run.state.get('problem') or 'Without a result: ' + ', '.join(stuck) + '.'}")
    return 3


def start_runner(folder: Path, lock: int) -> None:
    """Starts run_in_background, in a scope of its own if that is possible. It inherits the lock."""
    command = [sys.executable, str(SCRIPT), "--runner", str(folder)]
    ways = [command]
    if shutil.which(OWN_SCOPE[0]) and not os.environ.get("CI"):  # A CI job must end with all it started.
        ways.insert(0, OWN_SCOPE + command)
    with open(folder / "runner.log", "wb") as log:
        for way in ways:
            done = subprocess.run(way, cwd=ROOT, pass_fds=[lock], start_new_session=True, stdin=subprocess.DEVNULL,
                                  stdout=log, stderr=subprocess.STDOUT)
            if done.returncode == 0 or (folder / "started").exists():
                return
    raise NoAnswer(f"The run could not start, see {folder / 'runner.log'}")


def join_or_start(store: Store, wanted: list, args) -> tuple:
    """This worktree's run, and whether it was already going."""
    (store.base / "runs").mkdir(exist_ok=True)
    with open(store.base / "runs" / f"{WORKTREE}.start", "w") as lock:  # One call at a time decides.
        end = time.monotonic() + 60
        while not try_lock(lock):
            if time.monotonic() > end:
                raise NoAnswer("Another call has been starting a run for a minute.")
            time.sleep(0.1)
        run = store.newest()
        if run and run.alive():
            return run, True
        store.tidy()
        now = time.time()
        folder = store.base / "runs" / f"{WORKTREE}-{time.strftime('%Y%m%d-%H%M%S', time.gmtime(now))}-{int(now % 1 * 1000):03}"
        run = Run(folder, {"wanted": wanted, "keep_going": args.keep_going, "fresh": args.fresh, "trusted": store.trusted,
                           "steps": {}})
        folder.mkdir()
        with open(folder / "lock", "w") as held:
            try_lock(held)  # Before anyone can see the run. The new process inherits it.
            run.save()
            start_runner(folder, held.fileno())
        return run, False


def check(store: Store, args) -> int:
    end = time.monotonic() + args.seconds
    wanted = [name for name in NAMES if name in args.steps or not args.steps]
    while True:
        inputs = all_inputs()
        keys = {name: key_of(inputs[name]) for name in wanted}
        found = {step.name: {} if args.fresh else store.find(step, keys[step.name]) for step in STEPS if step.name in wanted}
        to_run = [step for step in STEPS if step.name in wanted and not found[step.name]]
        if args.plan:
            table({**found, **{step.name: {"status": "to run", "note": store.why(step, inputs[step.name])} for step in to_run}})
            return 0
        if not to_run:
            table(found)
            return passed(found, wanted)
        run, joined = join_or_start(store, wanted, args)
        say(f"{len(wanted) - len(to_run)} of {len(wanted)} steps passed earlier on the same files. "
            f"To run: {', '.join(step.name for step in to_run)}.")
        say(f"{'Joined the run that is going' if joined else 'Started a run'}; the logs are in {run.folder}")
        say(f"If this command is cut off, the run goes on; if that ends too, what has passed still counts. "
            f"To wait again: {CALL} --wait")
        if joined and args.fresh:
            keys = dict.fromkeys(wanted)  # Its passes are no answer. Wait until it is over.
        try:
            if not follow(run, keys, end):
                return still_running(run)
        except KeyboardInterrupt:
            if not joined:
                stop(run)
            return 3
        code = None if joined and args.fresh else answer(run, wanted)
        if code is not None:
            return code
        say("That run does not answer this call (other steps, or files changed since). Going on with what is left.")
        time.sleep(1)


def still_running(run: Run) -> int:
    running = [f"{name} {describe(about)}" for name, about in run.state["steps"].items() if about["status"] == "running"]
    say(f"STILL RUNNING: {', '.join(running) or 'starting'}. To wait again: {CALL} --wait")
    return 75


def stop(run: Run) -> None:
    end = time.monotonic() + 30
    while not run.look() and time.monotonic() < end:
        with contextlib.suppress(OSError, KeyError):  # No pid yet: it is just starting.
            os.kill(run.state["pid"], signal.SIGTERM)
        time.sleep(0.2)
    say("Still stopping." if run.alive() else "Stopped.")


def about_the_run(store: Store, args) -> int:
    """--wait, --status and --stop."""
    run = store.newest()
    if args.stop:
        stop(run) if run and run.alive() else say("Nothing is running in this worktree.")
        return 0
    if not run:
        raise NoAnswer("There has been no run in this worktree.")
    wanted = args.steps or run.state["wanted"]
    if args.status and run.alive():
        table({**{name: {"status": "to run"} for name in wanted}, **run.state["steps"]})
        return still_running(run)
    inputs = all_inputs()
    keys = {name: key_of(inputs.get(name, {})) for name in wanted}
    if not follow(run, keys, time.monotonic() + args.seconds):
        return still_running(run)
    code = answer(run, wanted)
    if code is None:
        raise NoAnswer(f"Files have changed since that run. Start one for the files as they are now: {CALL}")
    return code


def main(argv: list) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter,
                                     usage="gate.py [step ...] [options]")
    parser.add_argument("steps", nargs="*", metavar="step", help=", ".join(NAMES))
    parser.add_argument("--plan", action="store_true", help="show what would run and why")
    parser.add_argument("--wait", action="store_true", help="go on waiting for this worktree's run")
    parser.add_argument("--for", dest="seconds", type=float, default=float("inf"), metavar="SECONDS",
                        help="stop waiting after this long (exit code 75); the run goes on")
    parser.add_argument("--status", action="store_true", help="how far the run is")
    parser.add_argument("--stop", action="store_true", help="stop this worktree's run")
    parser.add_argument("--keep-going", action="store_true", help="run everything, also after a failure")
    parser.add_argument("--fresh", action="store_true", help="repeat also what has passed earlier")
    parser.add_argument("--self-test", nargs="?", const="all", choices=("all", "table"),
                        help="test this script, or only the list of steps, and exit")
    parser.add_argument("--runner", type=Path, help=argparse.SUPPRESS)
    args = parser.parse_args(argv)
    unknown = set(args.steps) - set(NAMES)
    if unknown:
        parser.error(f"no step called {', '.join(sorted(unknown))}; there are {', '.join(NAMES)}")
    for name in ("GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_PREFIX"):
        os.environ.pop(name, None)  # Set inside a git hook; they would confuse git commands in the steps.
    if args.self_test:
        import gate_test
        return gate_test.run(args.self_test)
    if args.runner:
        run_in_background(args.runner)
    sys.stdout.reconfigure(errors="replace")
    signal.signal(signal.SIGPIPE, signal.SIG_DFL)  # `gate.py | head` ends this call without an answer; the run goes on.
    try:
        store = open_store()
        return about_the_run(store, args) if args.wait or args.status or args.stop else check(store, args)
    except KeyboardInterrupt:
        say("Interrupted.")
    except NoAnswer as err:
        say(f"NO ANSWER. {err}")
    except Exception:  # Python would end with 1, and that means a step failed.
        traceback.print_exc()
        say("NO ANSWER. gate.py itself went wrong, see above.")
    return 3


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
