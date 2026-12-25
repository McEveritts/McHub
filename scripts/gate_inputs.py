"""What a step of scripts/gate.py depends on: the files, tools, variables and settings behind its key.

A step that has passed with the same key is skipped. If something is missing here, a step is skipped
although it would fail now. So the rule is: when in doubt, it counts. The worst that can do is to run
a step again.
"""

from __future__ import annotations

import contextlib
import functools
import hashlib
import json
import os
import platform
import re
import shlex
import subprocess
import time
from dataclasses import dataclass, field
from pathlib import Path

import gate_steps

ROOT = Path(__file__).resolve().parent.parent


@dataclass(frozen=True)
class Step:
    """One entry of STEPS in gate_steps.py."""

    name: str
    run: str  # CI's command
    locally: str = ""  # a script that gives the same result faster; used if this checkout has it
    reads: tuple = ()  # the AREAS it reads, besides the files that are in no area
    tools: tuple = ()  # the TOOLS it uses
    needs: tuple = ()  # steps whose output it uses
    output: str = ""  # the file or folder it makes for them
    lane: str = ""  # steps in one lane take turns
    compiles: bool = False  # gets the prefix for cargo commands
    folder: str = "."  # where it runs
    env: dict = field(default_factory=dict)  # {root}, {target} and {port} are filled in
    valid_days: float = 7  # an older pass does not count: some tests depend on the date
    only_warns: bool = False  # a failure is shown but does not fail the gate
    minutes: float = 120  # stopped after that

    def command(self) -> list:
        local = shlex.split(self.locally)
        if local and (ROOT / local[-1]).is_file():
            return local  # Without the prefix: it knows itself whether it has to compile.
        return (cargo_prefix() if self.compiles else []) + shlex.split(self.run)


STEPS = [Step(**entry) for entry in gate_steps.STEPS]


def cargo_prefix() -> list:
    """What goes before every command that compiles. The one place to change it."""
    default = gate_steps.CARGO_PREFIX if (ROOT / gate_steps.CARGO_PREFIX).is_file() else ""
    return shlex.split(os.environ.get("GATE_CARGO_PREFIX", default))


# Settings that cargo, rustfmt, Clippy, npm and the programs find in the worktree, in any folder above
# it or in the home folder, also when git ignores them.
SETTINGS = [".env", ".npmrc", ".cargo/config", ".cargo/config.toml", "rustfmt.toml", ".rustfmt.toml",
            ".config/rustfmt/rustfmt.toml", ".config/rustfmt/.rustfmt.toml", "clippy.toml", ".clippy.toml",
            "rust-toolchain", "rust-toolchain.toml"]

# The environment variables that count, for every step. No others do.
VARIABLES = re.compile(gate_steps.VARIABLES + r"|CARGO|RUST|CLIPPY|TRUNK|WASM|BINARYEN|NODE|NPM|npm_|PLAYWRIGHT|"
                       r"PYTHON(PATH|HOME)$|LD_|DYLD_|((HOST|TARGET)_)?(CC|CXX|AR|(C|CXX|CPP|LD|AR)FLAGS)(_|$)|"
                       r"CPATH|C_INCLUDE_PATH|CPLUS_INCLUDE_PATH|LIBRARY_PATH|COMPILER_PATH|GCC_EXEC_PREFIX|SOURCE_DATE_EPOCH|"
                       r"PKG_CONFIG|SDKROOT|MACOSX|(?i:\w+_PROXY$)|TZ$|LC_|LANG")
# Except these: where files go, how much runs at once, how things look.
WITHOUT_EFFECT = re.compile(r"CARGO_(TARGET_DIR|BUILD_(TARGET_DIR|BUILD_DIR|JOBS)|HOME|INCREMENTAL|NET_.*|TERM_.*)$|"
                            r"RUSTUP_HOME$")

# Left out on purpose: the commit id that build.rs compiles in. It is only displayed, and cargo does
# not rebuild for it either. With it, every commit would run everything again.

AREAS = {area: re.compile("|".join(re.escape(p).replace(r"\*", "[^/]*") + ("" if p.endswith("/") else "$") for p in patterns))
         for area, patterns in gate_steps.AREAS.items()}


def sha(text: str) -> str:
    return hashlib.sha256(text.encode()).hexdigest()


def stamp(path: Path):
    """Changes whenever the file is written or replaced, also when the content ends up the same."""
    try:
        s = os.stat(path)
        return (s.st_mtime_ns, s.st_ctime_ns, s.st_size, s.st_ino, s.st_mode)
    except OSError:
        return None


def files_in(folder: Path) -> list:
    return sorted(path for path in folder.rglob("*") if not path.is_dir())


_digests: dict = {}


def digest(path: Path) -> str:
    """The content of a file, or of everything in a folder; "" if there is none."""
    if path.is_dir():
        return sha(repr([(str(p.relative_to(path)), digest(p)) for p in files_in(path)]))
    now = stamp(path)
    if now is None:
        return ""
    if _digests.get(path, (None,))[0] == now:
        return _digests[path][1]
    begun = time.time_ns()
    content = hashlib.sha256(b"program" if now[4] & 0o100 else b"file")
    try:
        with open(path, "rb") as f:
            for block in iter(lambda: f.read(1 << 20), b""):
                content.update(block)
    except OSError:
        return "cannot be read"
    if begun - max(now[:2]) > 2e9:  # A file written just now can change again and keep the same times.
        _digests[path] = (now, content.hexdigest())
    return content.hexdigest()


@functools.lru_cache(maxsize=None)
def versions() -> dict:
    """{tool: version}, "" for a tool that is missing. Asked once, all at the same time."""
    asked = {}
    for tool, command in gate_steps.TOOLS.items():
        with contextlib.suppress(OSError):
            asked[tool] = subprocess.Popen(shlex.split(command), cwd=ROOT, stdin=subprocess.DEVNULL,
                                           stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
    texts = {tool: process.communicate()[0].decode(errors="replace").strip() for tool, process in asked.items()}
    return {tool: texts[tool] if tool in asked and asked[tool].returncode == 0 else "" for tool in gate_steps.TOOLS}


def all_inputs() -> dict:
    """{step: {what: its hash, version or text}}: everything the result of each step depends on."""
    shared = {"system": f"{platform.system()} {platform.machine()}"}
    cargo_home = Path(os.environ.get("CARGO_HOME") or Path.home() / ".cargo")
    for path in [*(folder / name for folder in [ROOT, *ROOT.parents, Path.home()] for name in SETTINGS),
                 cargo_home / "config", cargo_home / "config.toml"]:
        if path.is_file():
            shared[f"file {path.relative_to(ROOT) if ROOT in path.parents else path}"] = digest(path)
    for name, value in os.environ.items():
        if VARIABLES.match(name) and not WITHOUT_EFFECT.match(name):
            shared[f"variable {name}"] = sha(value)

    # As they are on disk now, committed or not; without what git ignores.
    listed = subprocess.run(["git", "ls-files", "-z", "--cached", "--others", "--exclude-standard"], cwd=ROOT, check=True,
                            stdout=subprocess.PIPE).stdout.decode(errors="surrogateescape").split("\0")
    files = {name: digest(ROOT / name) for name in listed if name and (ROOT / name).exists()}
    areas = {name: {area for area, pattern in AREAS.items() if pattern.match(name)} for name in files}

    result: dict = {}
    for step in STEPS:
        inputs = {**shared, "command": repr((step.command(), step.folder, sorted(step.env.items())))}
        inputs.update({f"tool {tool}": versions()[tool] for tool in step.tools})
        # A file in no area counts for every step, so that a new folder is never overlooked.
        inputs.update({f"file {name}": files[name] for name in files if not areas[name] or areas[name] & set(step.reads)})
        inputs.update({f"step {other}": key_of(result[other]) for other in step.needs})
        result[step.name] = inputs
    return result


def key_of(inputs: dict) -> str:
    return sha(json.dumps(inputs, sort_keys=True))


def differences(old: dict, new: dict) -> list:
    """Names what differs between two sets of inputs."""
    what = [w for w in {*old, *new} if old.get(w) != new.get(w)]
    return [w[5:] if w.startswith("file ") else w for w in sorted(what, key=lambda w: (w.startswith("step "), w))]
