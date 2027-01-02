#!/usr/bin/env python3
"""Tell a CI job that the same job already passed on the same files.

    python3 scripts/ci_reuse.py "$GITHUB_JOB"  # inside a CI job
    python3 scripts/ci_reuse.py --self-test    # tests this script, no network needed

Exit codes: 42 the job already passed on these files, so it can stop here. Anything else,
including a crash of this script, means "run the job".

A pass counts only when all of this holds:

- Gitea's own job list says so. Nothing on the runner's disk is trusted, because every job and
  every local process on that machine could write it.
- The commit it ran on has the same files as this one, apart from those listed in NOT_READ for the
  job. The workflow, this script and rust-toolchain.toml always count, so a change to what a job
  does or to the pinned toolchain runs everything again.
- It ran for a pull request, or for a push to a protected branch. Runs started by hand never count
  and never skip: use "Run workflow" to get a full run.
- It ran on this runner, after the newest change to the tools it uses, in the last MAX_AGE_DAYS.
- It did the work itself: the step named in LAST_WORK_STEP succeeded. A job that stopped early
  because of an older pass does not count, or such jobs could vouch for each other for ever.

Gitea cannot see a change to the runner's settings or to the repository's Actions variables and
secrets. After one of those, use "Run workflow" as well.
"""

from __future__ import annotations

import argparse
import contextlib
import hashlib
import io
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
import urllib.error
import urllib.parse
import urllib.request
from collections.abc import Callable, Iterable
from datetime import datetime, timedelta, timezone
from pathlib import Path
from unittest import mock

ALREADY_PASSED = 42
RUN_THE_JOB = 1

MAX_AGE_DAYS = 7
# A job that stops early ends as a success too, but Gitea lists the steps it left out as skipped. So
# this step tells the two apart. The time a job took does not, because it depends on the machine.
LAST_WORK_STEP = {
    "lint-and-test": "Tests of the web app",
    "wasm-and-dist": "Build the web app",
    "browser-smoke": "Browser tests",
}
# How far to look: commits in the history, and how many of those to ask Gitea about.
MAX_COMMITS = 100
MAX_LOOKUPS = 8
WORKFLOW = "ci.yml"
PROTECTED_BRANCHES = ("refs/heads/main", "refs/heads/nightly")

# Files no job reads. A path that ends in "/" covers the whole folder.
# Anything not listed counts as read, so a new file or folder is safe by default.
DOCUMENTS = (
    ".dockerignore",
    ".env.example",
    ".github/",
    ".gitea/issue_template/",
    ".gitea/pull_request_template.md",
    "AGENTS.md",
    "ARCHITECTURE.md",
    "CHANGELOG.md",
    "CLAUDE.md",
    "CODE_OF_CONDUCT.md",
    "CONTRIBUTING.md",
    "Dockerfile",
    "Dockerfile.distroless",
    "Dockerfile.release",
    "LICENSE",
    "README.md",
    "SECURITY.md",
    "deploy/",
    "docker-compose.yml",
    "docs/",
    "site/",
)
# Per job: the documents, and what else that job does not read.
NOT_READ = {
    "lint-and-test": (*DOCUMENTS, "e2e/"),
    "wasm-and-dist": DOCUMENTS,
    "browser-smoke": DOCUMENTS,
}

# A job that hands files to another job can only stop when that one will stop too: a job that stops
# early leaves no files behind.
HANDS_FILES_TO = {"wasm-and-dist": ("browser-smoke",)}

RUST_TOOLS = ("cargo", "cc", "ld", "python3")
TOOLS = {
    "lint-and-test": (*RUST_TOOLS, "git", "node", "npm"),
    "wasm-and-dist": (*RUST_TOOLS, "git", "trunk", "brotli"),
    # It opens the app that Trunk built, so a new Trunk needs a new browser test.
    "browser-smoke": (*RUST_TOOLS, "trunk", "brotli", "node", "npm"),
}


class Unproven(Exception):
    """Why the job has to run."""


def git(*args: str) -> bytes:
    return subprocess.run(["git", *args], check=True, stdout=subprocess.PIPE).stdout


def is_read(path: str, job: str) -> bool:
    return not any(
        path.startswith(entry) if entry.endswith("/") else path == entry for entry in NOT_READ[job]
    )


def fingerprint(listing: bytes, job: str) -> str:
    """Hash of every file `job` reads, from `git ls-tree -r -z --full-tree <commit>`."""
    digest = hashlib.sha256()
    for entry in listing.split(b"\0"):
        path = entry.partition(b"\t")[2]
        if path and is_read(os.fsdecode(path), job):
            digest.update(entry + b"\0")
    return digest.hexdigest()


def commits_with_same_files(job: str) -> list[str]:
    """HEAD and the commits before it that `job` cannot tell apart from HEAD, newest first."""

    def of(commit: str) -> str:
        return fingerprint(git("ls-tree", "-r", "-z", "--full-tree", commit), job)

    wanted = of("HEAD")
    history = git("rev-list", f"--max-count={MAX_COMMITS}", "HEAD").decode().split()
    return [commit for commit in history if of(commit) == wanted]


def installed_browsers() -> list[Path]:
    # Playwright's own rule: this variable, or a folder in the user's cache when it is not set.
    folder = os.environ.get("PLAYWRIGHT_BROWSERS_PATH")
    browsers = Path(folder) if folder else Path.home() / ".cache/ms-playwright"
    installed = sorted(browsers.glob("chromium*/INSTALLATION_COMPLETE"))
    if not installed:
        raise Unproven(f"no Chromium in {browsers}")
    return installed


def tools_changed_at(job: str) -> datetime:
    """When the newest of the tools this job uses was installed or replaced."""
    files = []
    for tool in TOOLS[job]:
        found = shutil.which(tool)
        if found is None:
            raise Unproven(f"cannot find {tool}")
        files.append(Path(found).resolve())
    # `cargo` is rustup's stand-in; the compiler itself is in the pinned toolchain.
    sysroot = Path(
        subprocess.run(
            ["rustc", "--print", "sysroot"], check=True, stdout=subprocess.PIPE, text=True
        ).stdout.strip()
    )
    files += [sysroot / "bin/rustc", sysroot / "lib/rustlib/components"]
    if job == "browser-smoke":
        files += installed_browsers()
    return datetime.fromtimestamp(max(file.stat().st_ctime for file in files), timezone.utc)


def counts(event: str, path: str) -> bool:
    """`path` is the workflow and what it ran for, such as "ci.yml@refs/pull/1/head"."""
    workflow, _, ref = path.partition("@")
    return workflow == WORKFLOW and (
        event == "pull_request" or (event == "push" and ref in PROTECTED_BRANCHES)
    )


def passed(entry: dict, job: str, runner: str, not_before: datetime) -> bool:
    if (entry["name"], entry["conclusion"], entry["runner_name"]) != (job, "success", runner):
        return False
    if datetime.fromisoformat(entry["started_at"]) <= not_before:
        return False
    work = (LAST_WORK_STEP[job], "success")
    return any((step["name"], step["conclusion"]) == work for step in entry["steps"])


def find_pass(
    job: str,
    commits: Iterable[str],
    fetch: Callable[..., list[dict]],
    *,
    this_run: int,
    runner: str,
    not_before: datetime,
) -> dict:
    """The earlier job that proves this one, as Gitea describes it."""
    for commit in list(commits)[:MAX_LOOKUPS]:
        for run in fetch("runs", head_sha=commit):
            if run["id"] == this_run or run["head_sha"] != commit:
                continue
            if not counts(run["event"], run["path"]):
                continue
            for entry in fetch(f"runs/{int(run['id'])}/jobs"):
                if passed(entry, job, runner, not_before):
                    return entry
    raise Unproven("no earlier pass on the same files")


def fetch_from_gitea(path: str, **query: str) -> list[dict]:
    env = os.environ
    url = f"{env['GITHUB_API_URL']}/repos/{env['GITHUB_REPOSITORY']}/actions/{path}?" + (
        urllib.parse.urlencode({**query, "limit": "50"})
    )
    request = urllib.request.Request(url)
    # "Unredirected": the token is never passed on if Gitea answers with a redirect.
    request.add_unredirected_header("Authorization", f"token {env['GITEA_TOKEN']}")
    with urllib.request.urlopen(request, timeout=10) as response:
        return json.load(response)["jobs" if path.endswith("/jobs") else "workflow_runs"]


def refusals(run: int, commit: str) -> list[str]:
    """What Gitea does not let this job read.

    Asked first, because the search below only reads a job list when it finds an older run.
    Without this, a missing permission could look like "no earlier pass" for a long time.
    """
    problems = []
    for path, query in (("runs", {"head_sha": commit}), (f"runs/{run}/jobs", {})):
        try:
            fetch_from_gitea(path, **query)
        except urllib.error.HTTPError as err:
            answer = err.read(300).decode(errors="replace")
            problems.append(f"{path} gave {err.code} {answer}")
    return problems


def check(job: str) -> dict:
    env = os.environ
    if job not in NOT_READ:
        raise Unproven("this job always runs")
    if not counts(env["GITHUB_EVENT_NAME"], f"{WORKFLOW}@{env['GITHUB_REF']}"):
        raise Unproven("this run was started by hand")
    if problems := refusals(int(env["GITHUB_RUN_ID"]), env["GITHUB_SHA"]):
        raise Unproven("Gitea refused to answer: " + "; ".join(problems))
    oldest = datetime.now(timezone.utc) - timedelta(days=MAX_AGE_DAYS)

    def earlier_pass(name: str) -> dict:
        return find_pass(
            name,
            commits_with_same_files(name),
            fetch_from_gitea,
            this_run=int(env["GITHUB_RUN_ID"]),
            runner=env["RUNNER_NAME"],
            not_before=max(oldest, tools_changed_at(name)),
        )

    for name in HANDS_FILES_TO.get(job, ()):
        try:
            earlier_pass(name)
        except Unproven as reason:
            raise Unproven(f"{name} needs its files ({reason})") from None
    return earlier_pass(job)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Exit with 42 when this CI job already passed on the same files."
    )
    parser.add_argument("job", nargs="?", help="name of the CI job")
    parser.add_argument("--self-test", action="store_true", help="test this script and exit")
    args = parser.parse_args(argv)
    if args.self_test:
        suite = unittest.defaultTestLoader.loadTestsFromModule(sys.modules[__name__])
        return 0 if unittest.TextTestRunner().run(suite).wasSuccessful() else 1
    if not args.job:
        parser.error("give the name of the CI job")
    try:
        earlier = check(args.job)
    except Unproven as reason:
        print(f"Running {args.job}: {reason}.")
        return RUN_THE_JOB
    except Exception as err:  # Whatever went wrong, the answer is to run the job.
        problem = f"{type(err).__name__}: {err}"
        print(f"Running {args.job}: could not look for an earlier pass ({problem}).")
        return RUN_THE_JOB
    print(f"{args.job} already passed on the same files: {earlier['html_url']}")
    return ALREADY_PASSED


class FingerprintTest(unittest.TestCase):
    BASE = {"crates/a.rs": "1", "docs/a.md": "1", "e2e/a.ts": "1", ".gitea/workflows/ci.yml": "1"}

    def fingerprint(self, job: str, **changed: str | None) -> str:
        files = {**self.BASE, **{path: blob for path, blob in changed.items() if blob}}
        for path in (path for path, blob in changed.items() if blob is None):
            del files[path]
        listing = "".join(f"100644 blob {blob}\t{path}\0" for path, blob in sorted(files.items()))
        return fingerprint(listing.encode(), job)

    def same(self, job: str, **changed: str | None) -> bool:
        return self.fingerprint(job) == self.fingerprint(job, **changed)

    def test_only_unread_files_can_change(self) -> None:
        for job in NOT_READ:
            self.assertTrue(self.same(job, **{"docs/a.md": "2"}), job)
            self.assertTrue(self.same(job, **{"docs/a.md": None, "docs/new/b.md": "1"}), job)
            for path in (
                "crates/a.rs",
                ".gitea/workflows/ci.yml",
                ".gitea/workflows/new.yml",
                "new/file",
                "docs.rs",
                "x/README.md",
            ):
                self.assertFalse(self.same(job, **{path: "2"}), f"{job} {path}")
            self.assertFalse(self.same(job, **{"crates/a.rs": None}), job)

    def test_browser_tests_do_not_affect_the_rust_tests(self) -> None:
        self.assertTrue(self.same("lint-and-test", **{"e2e/a.ts": "2"}))
        self.assertFalse(self.same("browser-smoke", **{"e2e/a.ts": "2"}))

    def test_what_defines_a_job_always_counts(self) -> None:
        for job in NOT_READ:
            for path in (".gitea/workflows/ci.yml", "scripts/ci_reuse.py", "rust-toolchain.toml"):
                self.assertTrue(is_read(path, job), f"{job} {path}")

    def test_a_job_that_stops_early_is_never_taken_for_a_real_run(self) -> None:
        workflows = Path(__file__).resolve().parents[1] / ".gitea/workflows"
        ci = (workflows / WORKFLOW).read_text(encoding="utf-8")
        # ["", name of job 1, text of job 1, name of job 2, ...]
        parts = re.split(r"^  ([\w-]+):\n", ci.partition("\njobs:\n")[2], flags=re.MULTILINE)
        jobs = dict(zip(parts[1::2], parts[2::2], strict=True))
        skipped = "        if: steps.earlier.outputs.already_passed != 'true'\n"
        self.assertEqual(LAST_WORK_STEP.keys(), NOT_READ.keys())
        for job, step in LAST_WORK_STEP.items():
            self.assertEqual(jobs[job].count(f"      - name: {step}\n{skipped}"), 1, job)

    def test_no_crate_or_browser_test_opens_an_unread_file(self) -> None:
        root = Path(__file__).resolve().parents[1]
        names = "|".join(re.escape(entry) for entry in DOCUMENTS)
        opens = re.compile(rf"""["'`](?:\.{{1,2}}/)*(?:{names})""")
        sources = [*(root / "crates").rglob("*.rs"), *(root / "e2e").glob("*.ts")]
        sources += (root / "e2e/tests").rglob("*.ts")
        self.assertGreater(len(sources), 100)
        for source in sources:
            text = source.read_text(encoding="utf-8")
            for found in opens.finditer(text):
                line = text[text.rfind("\n", 0, found.start()) + 1 : found.end()]
                if not line.lstrip().startswith("//"):
                    self.fail(
                        f"{source.relative_to(root)} uses a file that DOCUMENTS in "
                        f"scripts/ci_reuse.py says no job reads. Take it off: {line.strip()}"
                    )


class FindPassTest(unittest.TestCase):
    SINCE = datetime(2026, 1, 2, tzinfo=timezone.utc)
    RUN = {
        "id": 7,
        "head_sha": "aaa",
        "event": "pull_request",
        "path": "ci.yml@refs/pull/1/head",
    }
    JOB = {
        "name": "lint-and-test",
        "conclusion": "success",
        "started_at": "2026-01-03T00:00:00Z",
        "completed_at": "2026-01-03T00:10:00Z",
        "runner_name": "this",
        "html_url": "https://gitea.example/job",
        "steps": [
            {"name": "Tests", "conclusion": "success"},
            {"name": "Tests of the web app", "conclusion": "success"},
        ],
    }
    STOPPED_EARLY = [
        {"name": "Set up job", "conclusion": "success"},
        {"name": "Tests", "conclusion": "skipped"},
        {"name": "Tests of the web app", "conclusion": "skipped"},
    ]

    def proven(self, run: dict | None = None, job: dict | None = None) -> bool:
        def fetch(path: str, **query: str) -> list[dict]:
            if path == "runs":
                return [{**self.RUN, **(run or {})}]
            return [{**self.JOB, **(job or {})}]

        try:
            find_pass(
                "lint-and-test", ["aaa"], fetch, this_run=9, runner="this", not_before=self.SINCE
            )
        except Unproven:
            return False
        return True

    def test_a_pass_for_a_pull_request_or_a_protected_branch_counts(self) -> None:
        self.assertTrue(self.proven())
        self.assertTrue(self.proven({"event": "push", "path": "ci.yml@refs/heads/nightly"}))

    def test_a_quick_pass_counts(self) -> None:
        self.assertTrue(self.proven(job={"completed_at": "2026-01-03T00:00:44Z"}))

    def test_other_runs_do_not_count(self) -> None:
        for run in (
            {"id": 9},  # this one
            {"head_sha": "bbb"},
            {"path": "other.yml@refs/pull/1/head"},
            {"event": "push", "path": "ci.yml@refs/heads/some-branch"},
            {"event": "push", "path": "ci.yml@refs/tags/nightly"},
            {"event": "workflow_dispatch", "path": "ci.yml@refs/heads/nightly"},
        ):
            self.assertFalse(self.proven(run), run)

    def test_other_jobs_do_not_count(self) -> None:
        for job in (
            {"name": "wasm-and-dist"},
            {"conclusion": "failure"},
            {"conclusion": "cancelled"},
            {"conclusion": None, "completed_at": None},  # still running
            {"runner_name": "other"},
            {"steps": self.STOPPED_EARLY},
            {"steps": []},
            {"started_at": "2026-01-01T00:00:00Z"},  # before the tools changed
        ):
            self.assertFalse(self.proven(job=job), job)

    def test_the_number_of_lookups_is_limited(self) -> None:
        fetch = mock.Mock(return_value=[])
        with self.assertRaises(Unproven):
            find_pass(
                "lint-and-test", ["c"] * 50, fetch, this_run=9, runner="this", not_before=self.SINCE
            )
        self.assertEqual(fetch.call_count, MAX_LOOKUPS)


class InstalledBrowsersTest(unittest.TestCase):
    def setUp(self) -> None:
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.home = Path(folder.name)
        self.enterContext(mock.patch.dict(os.environ, {"HOME": folder.name}))
        os.environ.pop("PLAYWRIGHT_BROWSERS_PATH", None)

    def install(self, browsers: str) -> Path:
        done = self.home / browsers / "chromium-1/INSTALLATION_COMPLETE"
        done.parent.mkdir(parents=True)
        done.touch()
        return done

    def test_a_runner_that_does_not_set_the_folder_uses_the_default_one(self) -> None:
        default = self.install(".cache/ms-playwright")
        self.assertEqual(installed_browsers(), [default])

    def test_the_folder_that_is_set_wins(self) -> None:
        self.install(".cache/ms-playwright")
        chosen = self.install("elsewhere")
        os.environ["PLAYWRIGHT_BROWSERS_PATH"] = str(self.home / "elsewhere")
        self.assertEqual(installed_browsers(), [chosen])

    def test_without_a_browser_nothing_is_proven(self) -> None:
        with self.assertRaises(Unproven):
            installed_browsers()


class CommandTest(unittest.TestCase):
    """Runs the whole command in a small repository, with Gitea's answers made up."""

    ENV = {
        "GITHUB_EVENT_NAME": "push",
        "GITHUB_REF": "refs/heads/nightly",
        "GITHUB_RUN_ID": "9",
        "GITHUB_SHA": "bbb",
        "RUNNER_NAME": "this",
        "GIT_CONFIG_GLOBAL": os.devnull,
        "GIT_AUTHOR_NAME": "t",
        "GIT_AUTHOR_EMAIL": "t@example.com",
        "GIT_COMMITTER_NAME": "t",
        "GIT_COMMITTER_EMAIL": "t@example.com",
    }

    def setUp(self) -> None:
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.enterContext(contextlib.chdir(folder.name))
        self.enterContext(mock.patch.dict(os.environ))
        # A Git hook sets GIT_DIR. With it, the commits below would land in the real repository.
        for name in [name for name in os.environ if name.startswith("GIT_")]:
            del os.environ[name]
        os.environ.update(self.ENV)
        long_ago = datetime.min.replace(tzinfo=timezone.utc)
        self.enterContext(mock.patch(f"{__name__}.tools_changed_at", return_value=long_ago))
        git("init", "--quiet")
        self.tested = self.commit("code.rs", "1")
        self.passed_jobs = ["lint-and-test", "wasm-and-dist", "browser-smoke"]
        self.enterContext(mock.patch(f"{__name__}.fetch_from_gitea", self.gitea))

    def commit(self, path: str, text: str) -> str:
        Path(path).parent.mkdir(exist_ok=True)
        Path(path).write_text(text, encoding="utf-8")
        git("add", "--all")
        git("commit", "--quiet", "--message", "x")
        return git("rev-parse", "HEAD").decode().strip()

    def gitea(self, path: str, **query: str) -> list[dict]:
        if path == "runs":
            known = {**FindPassTest.RUN, "head_sha": self.tested}
            return [known] if query["head_sha"] == self.tested else []
        now = datetime.now(timezone.utc)
        times = {
            "started_at": (now - timedelta(minutes=10)).isoformat(),
            "completed_at": now.isoformat(),
        }
        return [
            {
                **FindPassTest.JOB,
                "name": job,
                "steps": [{"name": LAST_WORK_STEP[job], "conclusion": "success"}],
                **times,
            }
            for job in self.passed_jobs
        ]

    def run_for(self, job: str) -> tuple[int, str]:
        with contextlib.redirect_stdout(io.StringIO()) as output:
            return main([job]), output.getvalue()

    def test_the_same_files_do_not_run_twice(self) -> None:
        self.commit("docs/a.md", "1")
        for job in NOT_READ:
            code, output = self.run_for(job)
            self.assertEqual(code, ALREADY_PASSED, output)
            self.assertIn("https://gitea.example/job", output)

    def test_changed_files_run(self) -> None:
        self.commit("code.rs", "2")
        for job in NOT_READ:
            self.assertEqual(self.run_for(job)[0], RUN_THE_JOB)

    def test_going_back_to_tested_files_does_not_run_them_again(self) -> None:
        self.commit("code.rs", "2")
        self.commit("code.rs", "1")
        self.assertEqual(self.run_for("lint-and-test")[0], ALREADY_PASSED)

    def test_the_web_app_is_built_when_the_browser_tests_need_it(self) -> None:
        self.passed_jobs.remove("browser-smoke")
        code, output = self.run_for("wasm-and-dist")
        self.assertEqual(code, RUN_THE_JOB)
        self.assertIn("browser-smoke needs its files", output)
        self.assertEqual(self.run_for("lint-and-test")[0], ALREADY_PASSED)

    def test_a_run_started_by_hand_runs_everything(self) -> None:
        with mock.patch.dict(os.environ, {"GITHUB_EVENT_NAME": "workflow_dispatch"}):
            self.assertEqual(self.run_for("lint-and-test")[0], RUN_THE_JOB)

    def test_jobs_that_are_not_listed_always_run(self) -> None:
        self.assertEqual(self.run_for("cargo-deny")[0], RUN_THE_JOB)

    def test_a_refusal_runs_the_job_and_names_each_call(self) -> None:
        def refuse(path: str, **query: str) -> list[dict]:
            raise urllib.error.HTTPError(path, 403, "Forbidden", {}, io.BytesIO(b"no permission"))

        with mock.patch(f"{__name__}.fetch_from_gitea", refuse):
            code, output = self.run_for("lint-and-test")
        self.assertEqual(code, RUN_THE_JOB)
        self.assertIn("runs gave 403 no permission", output)
        self.assertIn("runs/9/jobs gave 403 no permission", output)

    def test_any_error_runs_the_job(self) -> None:
        with mock.patch(f"{__name__}.fetch_from_gitea", side_effect=OSError("no network")):
            code, output = self.run_for("lint-and-test")
        self.assertEqual(code, RUN_THE_JOB)
        self.assertIn("no network", output)
        with mock.patch.dict(os.environ):
            del os.environ["RUNNER_NAME"]
            self.assertEqual(self.run_for("lint-and-test")[0], RUN_THE_JOB)


if __name__ == "__main__":
    sys.exit(main())
