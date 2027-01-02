#!/usr/bin/env python3
"""Create the next nightly version tag on Gitea.

    python3 scripts/ci/nightly_tag.py              # used by .gitea/workflows/nightly-tag.yml
    python3 scripts/ci/nightly_tag.py --self-test  # tests this script with throwaway repositories

A push to `nightly` gets the next nightly tag. A push to `main` first moves `nightly` up to `main`,
unless `nightly` has commits that `main` lacks. The mirror copies both to GitHub, where
.github/workflows/release.yml waits for the tag and then builds and publishes it.
"""

from __future__ import annotations

import os
import re
import subprocess
import sys
import tempfile
import tomllib
import unittest
from pathlib import Path

STABLE_RE = re.compile(r"^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$")
NIGHTLY_RE = re.compile(r"^v[0-9]+\.[0-9]+\.[0-9]+-nightly\.([0-9]+)\.[0-9]+$")
# Reads the job token from the environment, so it never shows up in a command line or the job log.
CREDENTIAL_HELPER = '!f() { echo username=gitea-actions; echo "password=$GITEA_TOKEN"; }; f'


def git(*args: str, check: bool = True) -> subprocess.CompletedProcess[str]:
    command = ["git", "-c", "credential.helper=", "-c", f"credential.helper={CREDENTIAL_HELPER}", *args]
    return subprocess.run(command, check=check, text=True, stdout=subprocess.PIPE)


def remote_refs(remote: str) -> dict[str, str]:
    """Return {ref: commit}. Annotated tags point at their commit, not at the tag object."""
    refs = {}
    for line in git("ls-remote", remote, "refs/heads/nightly", "refs/tags/v*").stdout.splitlines():
        sha, ref = line.split("\t")
        refs[ref.removesuffix("^{}")] = sha
    return refs


def next_tag(workspace_version: str, tags: set[str]) -> str:
    """Name the version after the newest stable one. The nightly number only ever goes up."""
    match = STABLE_RE.match(workspace_version)
    if not match:
        sys.exit(f"Invalid [workspace.package].version in Cargo.toml: {workspace_version!r}")
    major, minor, patch = (int(part) for part in match.groups())
    while f"v{major}.{minor}.{patch}" in tags:
        patch += 1
    numbers = [int(found[1]) for tag in tags if (found := NIGHTLY_RE.match(tag))]
    return f"v{major}.{minor}.{patch}-nightly.{max(numbers, default=0) + 1}.1"


def is_ancestor(remote: str, ancestor: str, descendant: str) -> bool:
    git("fetch", "--quiet", "--no-tags", remote, "refs/heads/nightly")
    code = git("merge-base", "--is-ancestor", ancestor, descendant, check=False).returncode
    if code not in (0, 1):
        sys.exit(f"Could not compare {ancestor} with {descendant}.")
    return code == 0


def tag_push(remote: str, branch: str, sha: str) -> str:
    refs = remote_refs(remote)
    tags = {ref.removeprefix("refs/tags/"): commit for ref, commit in refs.items() if ref.startswith("refs/tags/")}
    nightly = refs.get("refs/heads/nightly")
    updates = []
    if branch == "main" and nightly != sha:
        if nightly and not is_ancestor(remote, nightly, sha):
            return "nightly has commits that main lacks, so it stays as it is. Merge main into nightly to build both."
        updates.append(f"{sha}:refs/heads/nightly")
    elif branch == "nightly" and nightly != sha:
        return f"nightly has moved on from {sha}. The newer commit gets the tag."

    existing = [tag for tag, commit in tags.items() if commit == sha and NIGHTLY_RE.match(tag)]
    tag = existing[-1] if existing else next_tag(workspace_version(), set(tags))
    if not existing:
        updates.append(f"{sha}:refs/tags/{tag}")
    if not updates:
        return f"{sha} is already tagged {tag}."
    git("push", "--atomic", remote, *updates)
    return f"Pushed {', '.join(update.split(':', 1)[1] for update in updates)} at {sha}."


def workspace_version() -> str:
    data = tomllib.loads(Path("Cargo.toml").read_text(encoding="utf-8"))
    return str(data["workspace"]["package"]["version"])


class SelfTest(unittest.TestCase):
    def setUp(self) -> None:
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.addCleanup(os.chdir, os.getcwd())
        self.remote = f"{temporary.name}/remote.git"
        self.run_git("init", "--quiet", "--bare", self.remote)
        self.run_git("init", "--quiet", "--initial-branch=main", f"{temporary.name}/work")
        os.chdir(f"{temporary.name}/work")
        Path("Cargo.toml").write_text('[workspace.package]\nversion = "0.2.3"\n', encoding="utf-8")
        self.run_git("add", "Cargo.toml")
        self.first = self.commit()
        self.push(f"{self.first}:refs/heads/nightly", f"{self.first}:refs/tags/v0.2.3")

    @staticmethod
    def run_git(*args: str) -> str:
        identity = ["-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "commit.gpgsign=false"]
        return subprocess.run(["git", *identity, *args], check=True, text=True, capture_output=True).stdout.strip()

    def commit(self) -> str:
        self.run_git("commit", "--quiet", "--allow-empty", "-m", "change")
        return self.run_git("rev-parse", "HEAD")

    def push(self, *refspecs: str) -> None:
        self.run_git("push", "--quiet", "--force", self.remote, *refspecs)

    def nightlies(self) -> dict[str, str]:
        return {ref: sha for ref, sha in remote_refs(self.remote).items() if "nightly" in ref}

    def test_numbers_continue_across_versions(self) -> None:
        tags = {"v0.2.2", "v0.2.3", "v0.2.4-nightly.66.1", "v0.2.4-nightly.9.2", "v0.1.8-nightly.20261212"}
        self.assertEqual(next_tag("0.2.3", tags), "v0.2.4-nightly.67.1")
        self.assertEqual(next_tag("0.3.0", tags), "v0.3.0-nightly.67.1")
        self.assertEqual(next_tag("0.1.0", set()), "v0.1.0-nightly.1.1")

    def test_nightly_push_is_tagged_once(self) -> None:
        tag_push(self.remote, "nightly", self.first)
        self.assertIn("already tagged", tag_push(self.remote, "nightly", self.first))
        self.assertEqual(
            self.nightlies(),
            {"refs/heads/nightly": self.first, "refs/tags/v0.2.4-nightly.1.1": self.first},
        )

    def test_annotated_tag_counts_for_its_commit(self) -> None:
        self.run_git("tag", "-a", "v0.2.4-nightly.5.1", "-m", "tag", self.first)
        self.push("refs/tags/v0.2.4-nightly.5.1")
        self.assertIn("already tagged", tag_push(self.remote, "nightly", self.first))

    def test_replaced_nightly_commit_is_not_tagged(self) -> None:
        newer = self.commit()
        self.push(f"{newer}:refs/heads/nightly")
        self.assertIn("moved on", tag_push(self.remote, "nightly", self.first))
        self.assertEqual(self.nightlies(), {"refs/heads/nightly": newer})

    def test_main_push_moves_nightly_up(self) -> None:
        newer = self.commit()
        tag_push(self.remote, "main", newer)
        self.assertEqual(
            self.nightlies(),
            {"refs/heads/nightly": newer, "refs/tags/v0.2.4-nightly.1.1": newer},
        )

    def test_main_push_keeps_unmerged_nightly_commits(self) -> None:
        ahead = self.commit()
        self.push(f"{ahead}:refs/heads/nightly")
        self.run_git("reset", "--quiet", "--hard", self.first)
        self.run_git("commit", "--quiet", "--allow-empty", "-m", "main only")
        self.assertIn("main lacks", tag_push(self.remote, "main", self.run_git("rev-parse", "HEAD")))
        self.assertEqual(self.nightlies(), {"refs/heads/nightly": ahead})


if __name__ == "__main__":
    if sys.argv[1:] == ["--self-test"]:
        unittest.main(argv=sys.argv[:1])
    repository = f"{os.environ['GITHUB_SERVER_URL']}/{os.environ['GITHUB_REPOSITORY']}.git"
    print(tag_push(repository, os.environ["GITHUB_REF_NAME"], os.environ["GITHUB_SHA"]))
