#!/usr/bin/env python3
"""Tell a GitLab CI job that the same job already passed on the same files.

    python3 scripts/ci_reuse.py "$CI_JOB_NAME"   # inside a CI job
    python3 scripts/ci_reuse.py --self-test      # tests this script, no network needed

Exit codes: 42 the job already passed on these files, so it can stop here. Anything else,
including a crash of this script, means "run the job".

A pass counts only when all of this holds:

- GitLab's own job list says so. Nothing on the runner's disk is trusted, because every job and
  every local process on that machine could write it.
- The commit it ran on has the same files as this one, apart from those listed in NOT_READ for the
  job. `.gitlab-ci.yml`, this script and rust-toolchain.toml always count, so a change to what a
  job does or to the pinned toolchain runs everything again.
- It ran for a merge request, or for a push to a protected branch. Runs started by hand never count
  and never skip: use "Run pipeline" to get a full run.
- It ran on this runner, after the newest change to the tools it uses, in the last MAX_AGE_DAYS.
- It did the work itself. A job that stopped early because of an older pass does not count, or such
  jobs could vouch for each other for ever.

GitLab cannot see a change to the runner's settings or to the project's CI/CD variables. After one
of those, use "Run pipeline" as well.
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
# A job that did the work took at least this many seconds; the shortest one on record took 157. A job
# that stops early takes its checkout (34 s at most so far) plus this script, which .gitlab-ci.yml
# stops after 45 s.
SHORTEST_REAL_RUN = 120
# How far to look: commits in the history, and how many of those to ask GitLab about.
MAX_COMMITS = 100
MAX_LOOKUPS = 8
PROTECTED_BRANCHES = ("main", "nightly")

# Files no job reads. A path that ends in "/" covers the whole folder.
# Anything not listed counts as read, so a new file or folder is safe by default.
DOCUMENTS = (
    ".dockerignore",
    ".env.example",
    ".github/",
    ".gitlab/",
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


def counts(pipeline: dict) -> bool:
    source = pipeline["source"]
    return source == "merge_request_event" or (
        source == "push" and pipeline["ref"] in PROTECTED_BRANCHES
    )


def passed(entry: dict, job: str, runner: int, not_before: datetime) -> bool:
    return (
        entry["name"] == job
        and entry["status"] == "success"
        and (entry["duration"] or 0) >= SHORTEST_REAL_RUN
        and (entry["runner"] or {}).get("id") == runner
        and datetime.fromisoformat(entry["started_at"]) > not_before
    )


def find_pass(
    job: str,
    commits: Iterable[str],
    fetch: Callable[..., list[dict]],
    *,
    this_pipeline: int,
    runner: int,
    not_before: datetime,
) -> dict:
    """The earlier job that proves this one, as GitLab describes it."""
    for commit in list(commits)[:MAX_LOOKUPS]:
        for pipeline in fetch("pipelines", sha=commit):
            if pipeline["id"] == this_pipeline or pipeline["sha"] != commit or not counts(pipeline):
                continue
            for entry in fetch(f"pipelines/{int(pipeline['id'])}/jobs"):
                if passed(entry, job, runner, not_before):
                    return entry
    raise Unproven("no earlier pass on the same files")


def fetch_from_gitlab(path: str, **query: str) -> list[dict]:
    env = os.environ
    url = f"{env['CI_API_V4_URL']}/projects/{int(env['CI_PROJECT_ID'])}/{path}?" + (
        urllib.parse.urlencode({**query, "per_page": "100"})
    )
    request = urllib.request.Request(url)
    # "Unredirected": the token is never passed on if GitLab answers with a redirect.
    request.add_unredirected_header("JOB-TOKEN", env["CI_JOB_TOKEN"])
    with urllib.request.urlopen(request, timeout=10) as response:
        return json.load(response)


def refusals(pipeline: int, commit: str) -> list[str]:
    """What GitLab does not let this job read.

    Asked first, because the search below only reads a job list when it finds an older pipeline.
    Without this, a missing permission could look like "no earlier pass" for a long time.
    """
    problems = []
    for path, query in (("pipelines", {"sha": commit}), (f"pipelines/{pipeline}/jobs", {})):
        try:
            fetch_from_gitlab(path, **query)
        except urllib.error.HTTPError as err:
            answer = err.read(300).decode(errors="replace")
            problems.append(f"{path} gave {err.code} {answer}")
    return problems


def check(job: str) -> dict:
    env = os.environ
    if job not in NOT_READ:
        raise Unproven("this job always runs")
    if not counts({"source": env["CI_PIPELINE_SOURCE"], "ref": env["CI_COMMIT_REF_NAME"]}):
        raise Unproven("this pipeline was started by hand")
    if problems := refusals(int(env["CI_PIPELINE_ID"]), env["CI_COMMIT_SHA"]):
        raise Unproven("GitLab refused to answer: " + "; ".join(problems))
    oldest = datetime.now(timezone.utc) - timedelta(days=MAX_AGE_DAYS)

    def earlier_pass(name: str) -> dict:
        return find_pass(
            name,
            commits_with_same_files(name),
            fetch_from_gitlab,
            this_pipeline=int(env["CI_PIPELINE_ID"]),
            runner=int(env["CI_RUNNER_ID"]),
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
    print(f"{args.job} already passed on the same files: {earlier['web_url']}")
    return ALREADY_PASSED


class FingerprintTest(unittest.TestCase):
    BASE = {"crates/a.rs": "1", "docs/a.md": "1", "e2e/a.ts": "1", ".gitlab-ci.yml": "1"}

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
            for path in ("crates/a.rs", ".gitlab-ci.yml", "new/file", "docs.rs", "x/README.md"):
                self.assertFalse(self.same(job, **{path: "2"}), f"{job} {path}")
            self.assertFalse(self.same(job, **{"crates/a.rs": None}), job)

    def test_browser_tests_do_not_affect_the_rust_tests(self) -> None:
        self.assertTrue(self.same("lint-and-test", **{"e2e/a.ts": "2"}))
        self.assertFalse(self.same("browser-smoke", **{"e2e/a.ts": "2"}))

    def test_what_defines_a_job_always_counts(self) -> None:
        for job in NOT_READ:
            for path in (".gitlab-ci.yml", "scripts/ci_reuse.py", "rust-toolchain.toml"):
                self.assertTrue(is_read(path, job), f"{job} {path}")

    def test_a_job_that_stops_early_is_never_taken_for_a_real_run(self) -> None:
        ci = (Path(__file__).resolve().parents[1] / ".gitlab-ci.yml").read_text(encoding="utf-8")
        limits = re.findall(r"timeout (\d+) python3 scripts/ci_reuse\.py", ci)
        self.assertEqual(len(limits), 1)
        self.assertLessEqual(int(limits[0]) + 60, SHORTEST_REAL_RUN)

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
    PIPELINE = {
        "id": 7,
        "sha": "aaa",
        "source": "merge_request_event",
        "ref": "refs/merge-requests/1/head",
    }
    JOB = {
        "name": "lint-and-test",
        "status": "success",
        "started_at": "2026-01-03T00:00:00.000Z",
        "duration": 600.5,
        "runner": {"id": 5},
        "web_url": "https://gitlab.example/job",
    }

    def proven(self, pipeline: dict | None = None, job: dict | None = None) -> bool:
        def fetch(path: str, **query: str) -> list[dict]:
            if path == "pipelines":
                return [{**self.PIPELINE, **(pipeline or {})}]
            return [{**self.JOB, **(job or {})}]

        try:
            find_pass(
                "lint-and-test", ["aaa"], fetch, this_pipeline=9, runner=5, not_before=self.SINCE
            )
        except Unproven:
            return False
        return True

    def test_a_pass_for_a_merge_request_or_a_protected_branch_counts(self) -> None:
        self.assertTrue(self.proven())
        self.assertTrue(self.proven({"source": "push", "ref": "nightly"}))

    def test_other_pipelines_do_not_count(self) -> None:
        for pipeline in (
            {"id": 9},  # this one
            {"sha": "bbb"},
            {"source": "push", "ref": "some-branch"},
            {"source": "web", "ref": "nightly"},
            {"source": "api", "ref": "nightly"},
        ):
            self.assertFalse(self.proven(pipeline), pipeline)

    def test_other_jobs_do_not_count(self) -> None:
        for job in (
            {"name": "wasm-and-dist"},
            {"status": "failed"},
            {"status": "canceled"},
            {"status": "running"},
            {"runner": {"id": 6}},
            {"runner": None},
            {"duration": 9.5},  # stopped early itself
            {"duration": 80},  # the same on a busy machine
            {"duration": None},
            {"started_at": "2026-01-01T00:00:00.000Z"},  # before the tools changed
        ):
            self.assertFalse(self.proven(job=job), job)

    def test_the_number_of_lookups_is_limited(self) -> None:
        fetch = mock.Mock(return_value=[])
        with self.assertRaises(Unproven):
            find_pass(
                "lint-and-test", ["c"] * 50, fetch, this_pipeline=9, runner=5, not_before=self.SINCE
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
    """Runs the whole command in a small repository, with GitLab's answers made up."""

    ENV = {
        "CI_PIPELINE_SOURCE": "push",
        "CI_COMMIT_REF_NAME": "nightly",
        "CI_PIPELINE_ID": "9",
        "CI_COMMIT_SHA": "bbb",
        "CI_RUNNER_ID": "5",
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
        self.enterContext(mock.patch(f"{__name__}.fetch_from_gitlab", self.gitlab))

    def commit(self, path: str, text: str) -> str:
        Path(path).parent.mkdir(exist_ok=True)
        Path(path).write_text(text, encoding="utf-8")
        git("add", "--all")
        git("commit", "--quiet", "--message", "x")
        return git("rev-parse", "HEAD").decode().strip()

    def gitlab(self, path: str, **query: str) -> list[dict]:
        if path == "pipelines":
            known = {**FindPassTest.PIPELINE, "sha": self.tested}
            return [known] if query["sha"] == self.tested else []
        now = datetime.now(timezone.utc).isoformat()
        return [{**FindPassTest.JOB, "name": job, "started_at": now} for job in self.passed_jobs]

    def run_for(self, job: str) -> tuple[int, str]:
        with contextlib.redirect_stdout(io.StringIO()) as output:
            return main([job]), output.getvalue()

    def test_the_same_files_do_not_run_twice(self) -> None:
        self.commit("docs/a.md", "1")
        for job in NOT_READ:
            code, output = self.run_for(job)
            self.assertEqual(code, ALREADY_PASSED, output)
            self.assertIn("https://gitlab.example/job", output)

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

    def test_a_pipeline_started_by_hand_runs_everything(self) -> None:
        with mock.patch.dict(os.environ, {"CI_PIPELINE_SOURCE": "web"}):
            self.assertEqual(self.run_for("lint-and-test")[0], RUN_THE_JOB)

    def test_jobs_that_are_not_listed_always_run(self) -> None:
        self.assertEqual(self.run_for("cargo-deny")[0], RUN_THE_JOB)

    def test_a_refusal_runs_the_job_and_names_each_call(self) -> None:
        def refuse(path: str, **query: str) -> list[dict]:
            raise urllib.error.HTTPError(path, 403, "Forbidden", {}, io.BytesIO(b"no permission"))

        with mock.patch(f"{__name__}.fetch_from_gitlab", refuse):
            code, output = self.run_for("lint-and-test")
        self.assertEqual(code, RUN_THE_JOB)
        self.assertIn("pipelines gave 403 no permission", output)
        self.assertIn("pipelines/9/jobs gave 403 no permission", output)

    def test_any_error_runs_the_job(self) -> None:
        with mock.patch(f"{__name__}.fetch_from_gitlab", side_effect=OSError("no network")):
            code, output = self.run_for("lint-and-test")
        self.assertEqual(code, RUN_THE_JOB)
        self.assertIn("no network", output)
        with mock.patch.dict(os.environ):
            del os.environ["CI_RUNNER_ID"]
            self.assertEqual(self.run_for("lint-and-test")[0], RUN_THE_JOB)


if __name__ == "__main__":
    sys.exit(main())
