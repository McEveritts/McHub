#!/usr/bin/env python3
"""Put the release web app into dist/: CI's bundle when it fits the files on disk, else a new build.

    python3 scripts/web_dist.py              # takes seconds when CI has the bundle
    python3 scripts/web_dist.py --self-test  # tests this script, no build needed

A checkout that changes only the server or the browser tests needs a bundle, but not a new one. CI
keeps each bundle that it builds for 7 days. Taking it needs `glab`, logged in to GitLab. When that
fails, or when a file of the web app differs from what CI built, this runs `trunk build --release`.

CI's bundle has the version label of the commit that CI built. It shows in crash messages. Run
`trunk build --release` yourself when the label has to name your own commit.

This is for local work. CI, releases and Docker images always run `trunk build --release`.
"""

from __future__ import annotations

import argparse
import functools
import json
import os
import re
import signal
import subprocess
import sys
import tempfile
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
# Files that cannot change the bundle. Crates that the web app does not need are left out as well.
# Every other file counts, also a new one. In doubt remove a name here: that costs a build at worst.
NOT_WEB = re.compile(
    r"(\.claude|\.github|\.gitlab|assets|crates/mchub-web/tests|deploy|docs|e2e|helpers|site)/"
    r"|scripts/(?!finalize_dist\.py)|[^/]+\.md$"
    r"|Dockerfile|LICENSE$|deny\.toml$|docker-compose\.yml$|\.dockerignore$|\.env\.example$"
)


def run(*command: str) -> str:
    done = subprocess.run(command, cwd=ROOT, capture_output=True, text=True, timeout=120)
    if done.returncode != 0:
        said = " ".join(done.stderr.split())
        raise RuntimeError(f"`{command[0]} {command[1]}` failed: {said[:300]}")
    return done.stdout


@functools.cache
def unused_crates() -> tuple[str, ...]:
    """The source folders of the crates in this workspace that the web app does not need."""
    found = json.loads(run("cargo", "metadata", "--no-deps", "--offline", "--format-version=1"))
    crates = {crate["name"]: crate["dependencies"] for crate in found["packages"]}
    used, todo = set(), {"mchub-web"}
    while todo:
        name = todo.pop()
        used.add(name)
        needs = {need["name"] for need in crates[name] if need["kind"] != "dev"}
        todo |= needs & crates.keys() - used
    return tuple(f"crates/{name}/" for name in crates.keys() - used)


def is_web(name: str) -> bool:
    """Whether a file can change the bundle."""
    if NOT_WEB.match(name):
        return False
    return name.endswith("/Cargo.toml") or not name.startswith(unused_crates())


def web_files(*command: str) -> list[str]:
    """Those of the files listed by a git command that can change the bundle."""
    return [name for name in run("git", *command).split("\0") if name and is_web(name)]


def changed(*commits: str) -> list[str]:
    """The web files that differ between two commits, or between one commit and the disk."""
    return web_files("diff", "--name-only", "--no-renames", "-z", *commits, "--")


def ci_job() -> tuple[int, str]:
    """The newest CI job with a bundle of the same web files, and its commit."""
    known = set(run("git", "rev-list", "--all", "HEAD").split())
    for page in range(1, 6):
        query = f"projects/:id/jobs?scope[]=success&per_page=100&page={page}"
        for job in json.loads(run("glab", "api", query)):
            # A job that found an earlier pass on the same files has no archive.
            archive = (job.get("artifacts_file") or {}).get("filename", "")
            commit = job["commit"]["id"]
            if not archive.startswith("mchub-dist-") or commit not in known:
                continue
            if not changed(commit, "HEAD"):
                return job["id"], commit[:8]
    raise LookupError("CI has no bundle of these web files")


def take_from_ci() -> str:
    """Put CI's bundle into dist/. The old one stays until the new one is complete and checked."""
    if os.environ.get("CI"):
        raise LookupError("CI makes its own bundle")
    own = changed("HEAD") + web_files("ls-files", "--others", "--exclude-standard", "-z")
    if own:
        raise LookupError(f"CI does not have your changes to {', '.join(own[:5])}")
    number, commit = ci_job()
    (ROOT / ".build-cache").mkdir(exist_ok=True)  # Git ignores this folder.
    with tempfile.TemporaryDirectory(dir=ROOT / ".build-cache") as name:
        temp, dist = Path(name), ROOT / "dist"
        with open(temp / "zip", "wb") as file:
            command = ["glab", "api", f"projects/:id/jobs/{number}/artifacts"]
            subprocess.run(command, cwd=ROOT, stdout=file, check=True, timeout=300)
        with zipfile.ZipFile(temp / "zip") as archive:
            archive.extractall(temp)
        # The app says itself which commit it was built from.
        [app] = (temp / "dist").glob("*_bg.wasm")
        labels = set(re.findall(rb"\d+\.\d+\.\d+\+([0-9a-f]{8})", app.read_bytes()))
        if labels != {commit.encode()}:
            raise LookupError(f"CI's bundle of {commit} was built from something else")
        if dist.exists():
            dist.rename(temp / "old")
        (temp / "dist").rename(dist)
    return f"dist/ now holds CI's bundle of {commit}, built from the same web files"


def self_test() -> None:
    """Run this script in a small repository, with stand-ins for glab, cargo and trunk."""
    with tempfile.TemporaryDirectory() as folder:
        tools, repo = Path(folder, "tools"), Path(folder, "repo")
        # In a Git hook, GIT_DIR names the real repository. This test must not touch that one.
        env = {name: value for name, value in os.environ.items() if not name.startswith("GIT_")}
        env |= {"CI": "", "GIT_CONFIG_GLOBAL": os.devnull, "PATH": f"{tools}:{env['PATH']}"}

        def write(path: Path, text: str) -> None:
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(text, encoding="utf-8")
            path.chmod(0o755)

        def call(command: str) -> str:
            words = command.split()
            done = subprocess.run(words, cwd=repo, env=env, check=True, capture_output=True)
            return done.stdout.decode().strip()

        def commit() -> str:
            call("git add -A")
            call("git -c user.name=a -c user.email=a@example.invalid commit -qm a")
            return call("git rev-parse HEAD")

        def result() -> str:
            call("python3 scripts/web_dist.py")
            assert not list(repo.glob(".build-cache/*"))
            return (repo / "dist/index.html").read_text(encoding="utf-8").strip()

        def archive(label: str) -> None:
            with zipfile.ZipFile(tools / "zip", "w") as file:
                file.writestr("dist/index.html", "from CI")
                file.writestr("dist/app_bg.wasm", f"0.2.3+{label[:8]}")

        needs = [{"name": "mchub-models", "kind": None}, {"name": "mchub-server", "kind": "dev"}]
        crates = {"mchub-web": needs, "mchub-models": [], "mchub-server": []}
        packages = [{"name": name, "dependencies": needs} for name, needs in crates.items()]
        write(tools / "crates", json.dumps({"packages": packages}))
        write(tools / "cargo", '#!/bin/sh\ncat "${0%/*}/crates"')
        write(tools / "trunk", '#!/bin/sh\nmkdir -p dist; echo "$@" > dist/index.html')
        write(tools / "glab", '''#!/bin/sh
case $2 in
    */jobs[?]*) cat "${0%/*}/jobs" ;;
    */jobs/5/artifacts) cat "${0%/*}/zip" ;;
    *) exit 1 ;;
esac''')
        write(repo / "scripts/web_dist.py", Path(__file__).read_text(encoding="utf-8"))
        write(repo / ".gitignore", "/dist/\n/.build-cache/\n")
        write(repo / "crates/mchub-web/src/a.rs", "first")
        call("git init -q")
        first = commit()
        job = {"id": 5, "commit": {"id": first}, "artifacts_file": {"filename": "mchub-dist-1.zip"}}
        write(tools / "jobs", json.dumps([{"id": 6, "commit": {"id": first}}, job]))
        archive(first)

        for name in ("crates/mchub-server/src/a.rs", "docs/a", "a.md", "scripts/a.py", "e2e/a.ts"):
            write(repo / name, "changed")
        assert result() == "from CI"
        commit()
        assert result() == "from CI"
        for name in (
            "crates/mchub-web/src/a.rs",
            "crates/mchub-models/src/a.rs",
            "crates/mchub-server/Cargo.toml",
            "public/new.js",
            "scripts/finalize_dist.py",
            "something-new",
        ):
            write(repo / name, "changed")
            assert result() == "build --release", f"not committed: {name}"
            other = commit()
            assert result() == "build --release", f"committed: {name}"
            call(f"git reset -q --hard {first}")
            assert result() == "from CI"
        env["CI"] = "true"
        assert result() == "build --release", "in CI"
        env["CI"] = ""
        archive(other)
        assert result() == "build --release", "the app was built from another commit"
        archive(first)
        assert result() == "from CI"
        for name in ("zip", "jobs", "glab"):
            write(tools / name, "broken")
            assert result() == "build --release", f"broken: {name}"

    for path in (ROOT / "crates").rglob("*.rs"):
        if is_web(path.relative_to(ROOT).as_posix()):
            for name in re.findall(r'include\w*!\(\s*"([^"]+)"', path.read_text(encoding="utf-8")):
                file = Path(os.path.normpath(path.parent / name)).relative_to(ROOT).as_posix()
                assert is_web(file), f"NOT_WEB ignores {file}, but {path} includes it"
    print("OK")


def main() -> None:
    form = argparse.RawDescriptionHelpFormatter
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=form)
    parser.add_argument("--self-test", action="store_true", help="test this script and exit")
    if parser.parse_args().self_test:
        self_test()
        return
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))  # Removes the temporary folder first.
    try:
        print(take_from_ci())
        return
    except Exception as err:  # Whatever went wrong, a build gives the right result.
        print(f"[web_dist] building: {err}", file=sys.stderr, flush=True)
    # Turn into the build, so that signals and the exit code are the build's own.
    command = ["trunk", "build", "--release"]
    if (ROOT / "scripts/lean.py").exists():  # It waits until the machine has room for a build.
        command = [sys.executable, "scripts/lean.py", *command]
    os.chdir(ROOT)
    os.execvp(command[0], command)


if __name__ == "__main__":
    main()
