"""Tests of gate.py and gate_inputs.py, with fake steps in small repositories. Run: scripts/gate.py --self-test"""

from __future__ import annotations

import contextlib
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import uuid
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import gate

SCRIPTS = Path(__file__).resolve().parent

# Every fake step writes its name to $RAN when it runs. "slow" is in a lane of its own, takes $SLOW seconds
# and then goes on while there is a file $RAN.hold, for five minutes at most.
FAKE_STEPS = r'''
PROJECT = "test"
CARGO_PREFIX = "scripts/prefix"
STEPS = [
    dict(name="quick", run="sh -c 'echo quick >> $RAN; test ! -e fail-quick'", reads=["app"], tools=["fake"]),
    dict(name="make", run="sh -c 'echo make >> $RAN; mkdir -p out; cp app/main.rs out/app'", reads=["app"],
         lane="build", compiles=True, output="out/app"),
    dict(name="slow", reads=["app"], lane="slow", run="sh -c 'echo slow >> $RAN; sleep ${SLOW:-0}; "
         "for i in $(seq 3000); do test -e $RAN.hold || break; sleep 0.1; done'"),
    dict(name="use", run="sh -c 'echo use >> $RAN; grep -q fn out/app'", reads=["tests"], needs=["make"]),
]
AREAS = {"app": ["app/"], "tests": ["tests/"], "read by no step": ["*.md"]}
VARIABLES = "FLAVOUR"
TOOLS = {"fake": "fake-tool --version"}
'''
ALL = ["make", "quick", "slow", "use"]
REPOS: set = set()  # the ones there are now
STOPPED = threading.Event()  # by Ctrl-C, for example; then every test ends as soon as it can


class Repo:
    """A small repository with its own copy of gate.py, its own cache and a list of the steps that ran."""

    def __init__(self, test: unittest.TestCase):
        self.home = Path(tempfile.mkdtemp(prefix="gate-test-")).resolve()
        self.calls: list = []
        REPOS.add(self)
        test.addCleanup(self.remove)
        self.root = self.home / "repo"
        self.ran_file = self.home / "ran"
        self.hold = self.home / "ran.hold"
        self.cache = self.home / "cache"
        self.env = {name: value for name, value in os.environ.items()  # In a git hook, GIT_DIR is the real repository.
                    if name not in ("CI", "GATE_CARGO_PREFIX") and not name.startswith("GIT_")}
        self.env.update(GATE_DIR=str(self.cache), RAN=str(self.ran_file), PATH=f"{self.home}/bin:{os.environ['PATH']}",
                        GIT_CONFIG_GLOBAL=os.devnull, GIT_AUTHOR_NAME="t", GIT_AUTHOR_EMAIL="t@example.invalid",
                        GIT_COMMITTER_NAME="t", GIT_COMMITTER_EMAIL="t@example.invalid")
        self.write("scripts/gate_steps.py", FAKE_STEPS)
        shutil.copy(SCRIPTS / "gate_inputs.py", self.root / "scripts")
        self.write("scripts/gate.py", (SCRIPTS / "gate.py").read_text().replace("looked > 5", "looked > 1"))
        self.write("app/main.rs", "fn main() {}\n")
        self.write("tests/test.txt", "one\n")
        self.write("tests/old.txt", "old\n")
        self.write("notes.md", "hello\n")
        self.write("other/file", "in no area\n")
        self.write(".gitignore", "/out/\n/.env\n")
        self.write("../bin/fake-tool", "#!/bin/sh\necho 1.0\n").chmod(0o755)
        self.git("init", "-q")
        self.commit()

    def remove(self) -> None:
        for call in self.calls:
            call.kill()
            call.wait()
        end = time.monotonic() + 30
        while (left := self.going()) and time.monotonic() < end:  # The test ended half way.
            for run in left:
                with contextlib.suppress(KeyError, ProcessLookupError):  # It is just starting, or has just ended.
                    os.kill(run.state["pid"], signal.SIGTERM)
            time.sleep(0.05)
        shutil.rmtree(self.home, ignore_errors=True)
        REPOS.discard(self)

    def going(self) -> list:
        """The runs that are not over."""
        runs = [gate.Run(path.parent) for path in self.cache.glob("test/runs/*/state.json")]
        return [run for run in runs if run.alive()]

    def finish(self, call: subprocess.Popen) -> str:
        """The output. A call answers a moment before its run is over; what the test does next must not get into that."""
        output = call.communicate(timeout=60)[0]
        until(lambda: not self.going())
        return output

    def write(self, name: str, text: str) -> Path:
        path = self.root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)
        return path

    def change_steps(self, old: str, new: str) -> None:
        self.write("scripts/gate_steps.py", FAKE_STEPS.replace(old, new))

    def git(self, *args) -> None:
        subprocess.run(["git", *args], cwd=self.root, env=self.env, check=True)

    def commit(self) -> None:
        self.git("add", "-A")
        self.git("commit", "-q", "--allow-empty", "-m", "x")

    def begin(self, *args, root: Path | None = None, prefix: tuple = (), **env) -> subprocess.Popen:
        """Starts the gate and does not wait."""
        if STOPPED.is_set():
            raise InterruptedError
        self.calls.append(subprocess.Popen([*prefix, sys.executable, "scripts/gate.py", *args], cwd=root or self.root,
                                           env={**self.env, **env}, text=True, stdout=subprocess.PIPE,
                                           stderr=subprocess.STDOUT))
        return self.calls[-1]

    def gate(self, *args, **env) -> tuple:
        """The exit code, the output, and the steps that ran."""
        self.ran_file.write_text("")
        process = self.begin(*args, **env)
        output = process.communicate(timeout=90)[0]
        return process.returncode, output, self.ran()

    def ran(self) -> list:
        return sorted(self.ran_file.read_text().split()) if self.ran_file.exists() else []

    def state(self) -> dict:
        """Of the newest run."""
        newest = max(self.cache.glob("test/runs/*/state.json"), default=None)
        return json.loads(newest.read_text()) if newest else {}

    def about(self, name: str) -> dict:
        return self.state().get("steps", {}).get(name, {})

    def slow_pid(self) -> int:
        """Waits until "slow" is at work."""
        until(lambda: "slow" in self.ran())
        return until(lambda: self.about("slow").get("pid"))


def until(condition, seconds: float = 30):
    end = time.monotonic() + seconds
    while time.monotonic() < end and not STOPPED.is_set():
        found = condition()
        if found:
            return found
        time.sleep(0.05)
    raise AssertionError("waited too long")


def alive(pid: int) -> bool:
    stat = subprocess.run(["ps", "-o", "stat=", "-p", str(pid)], stdout=subprocess.PIPE, text=True).stdout.strip()
    return bool(stat) and not stat.startswith("Z")


class WithRepo(unittest.TestCase):
    def setUp(self) -> None:
        self.repo = Repo(self)

    def assert_runs(self, expected: list, *args, **env) -> str:
        code, output, ran = self.repo.gate(*args, **env)
        self.assertEqual(code, 0, output)
        self.assertEqual(ran, sorted(expected), output)
        if all(call.poll() is not None for call in self.repo.calls):
            self.repo.finish(self.repo.calls[-1])
        return output


class Skipping(WithRepo):
    def test_a_pass_is_not_repeated(self) -> None:
        self.assertIn("PASSED on these files: 4 steps ran, 0 had passed earlier.", self.assert_runs(ALL))
        self.assertIn("PASSED on these files: 0 steps ran, 4 had passed earlier.", self.assert_runs([]))
        self.assert_runs(ALL, "--fresh")

    def test_what_has_no_effect_changes_nothing(self) -> None:
        self.assert_runs(ALL)
        self.repo.write("notes.md", "changed\n")
        self.assert_runs([], CARGO_TARGET_DIR="/elsewhere", CARGO_BUILD_JOBS="3", SOME_SESSION_ID="1")
        self.repo.commit()
        self.assert_runs([])

    def test_every_kind_of_input_counts(self) -> None:
        self.assert_runs(ALL)
        write, root = self.repo.write, self.repo.root
        changes = {
            "a file that a step reads": (ALL, lambda: write("app/main.rs", "fn main() { }\n")),
            "a file that only the last step reads": (["use"], lambda: write("tests/test.txt", "two\n")),
            "a new file that git does not know": (["use"], lambda: write("tests/new.txt", "")),
            "a deleted file": (["use"], lambda: (root / "tests/old.txt").unlink()),
            "a file made executable": (["use"], lambda: (root / "tests/test.txt").chmod(0o755)),
            "a file in no area": (ALL, lambda: write("other/file", "x\n")),
            "a new folder": (ALL, lambda: write("new/file", "x\n")),
            "settings that git ignores": (ALL, lambda: write(".env", "A=1\n")),
            "settings above the repository": (ALL, lambda: write("../.cargo/config.toml", "[build]\n")),
            "a tool version": (["quick"], lambda: write("../bin/fake-tool", "#!/bin/sh\necho 1.1\n")),
        }
        for what, (expected, change) in changes.items():
            with self.subTest(what):
                change()
                self.assert_runs(expected)
                self.assert_runs([])

    def test_commands_and_variables_count(self) -> None:
        self.assert_runs(ALL)
        self.assert_runs(ALL, RUSTFLAGS="-O")
        self.assert_runs(ALL, FLAVOUR="sweet")
        self.assert_runs(["make", "use"], GATE_CARGO_PREFIX="env A=1")
        self.assert_runs([])

    def test_old_or_damaged_passes_do_not_count(self) -> None:
        self.assert_runs(ALL)
        for damage in ("", "{}", "[]", "nonsense", None):
            for path in self.repo.cache.glob("test/passes/quick/*.json"):
                old = {**json.loads(path.read_text() or "{}"), "when": time.time() - 8 * 24 * 3600}
                path.write_text(json.dumps(old) if damage is None else damage)
            with self.subTest(damage):
                self.assert_runs(["quick"])

    def test_ci_neither_uses_nor_saves_passes(self) -> None:
        self.assertIn("CI is set", self.assert_runs(ALL, CI="true"))
        self.assert_runs(ALL)
        self.assert_runs(ALL, CI="true")

    def test_an_output_must_be_one_its_step_made(self) -> None:
        self.assert_runs(ALL)
        self.repo.write("out/app", "fn other() {}\n")
        self.assert_runs([])
        self.repo.write("tests/test.txt", "two\n")
        self.assert_runs(["make", "use"])
        self.repo.write("tests/test.txt", "three\n")
        self.assert_runs(["use"])

    def test_only_some_steps(self) -> None:
        self.assertIn("Not checked: quick, make, slow.", self.assert_runs(["make", "use"], "use"))
        self.assert_runs(["quick", "slow"])
        code, output, _ = self.repo.gate("nonsense")
        self.assertEqual(code, 2)
        self.assertIn("no step called nonsense", output)

    def test_the_plan_runs_nothing_and_says_why(self) -> None:
        self.assert_runs(ALL)
        self.repo.write("tests/test.txt", "two\n")
        output = self.assert_runs([], "--plan")
        self.assertRegex(output, r"use +to run +tests/test.txt changed")
        self.assertRegex(output, r"quick +passed earlier")


class Failing(WithRepo):
    def test_the_first_failure_stops_the_rest(self) -> None:
        self.repo.change_steps("test ! -e fail-quick", "sleep 1; echo error: this is why; exit 1")
        begun = time.monotonic()
        code, output, _ = self.repo.gate(SLOW="70")
        self.assertLess(time.monotonic() - begun, 60)
        self.assertEqual(code, 1, output)
        self.assertIn("error: this is why", output)
        self.assertRegex(output, r"slow +stopped")
        self.assertIn("FAILED: quick", output)
        self.assertEqual(self.repo.gate("quick")[2], ["quick"], "a failure is not remembered")

    def test_keep_going_runs_all_but_what_needs_the_failed_step(self) -> None:
        self.repo.change_steps("cp app/main.rs out/app", "exit 3")
        code, output, ran = self.repo.gate("--keep-going")
        self.assertEqual((code, ran), (1, ["make", "quick", "slow"]), output)
        self.assertRegex(output, r"make +FAILED .*exit code 3")
        self.assertRegex(output, r"use +not run")

    def test_a_step_that_left_no_output_has_failed(self) -> None:
        self.repo.change_steps("cp app/main.rs out/app", "true")
        code, output, _ = self.repo.gate("make")
        self.assertEqual(code, 1)
        self.assertIn("left no out/app", output)

    def test_a_missing_tool_is_no_pass_and_no_failure(self) -> None:
        self.repo.write("../bin/fake-tool", "#!/bin/sh\nexit 1\n")
        code, output, ran = self.repo.gate()
        self.assertEqual((code, ran), (3, ["make", "slow", "use"]), output)
        self.assertRegex(output, r"quick +CANNOT RUN +fake not installed")

    def test_a_prefix_that_gives_up_is_no_failure(self) -> None:
        code, output, _ = self.repo.gate("make", GATE_CARGO_PREFIX="sh -c 'exit 75'")
        self.assertEqual(code, 3, output)

    def test_a_step_that_only_warns(self) -> None:
        self.repo.change_steps("test ! -e fail-quick'\"", "exit 1'\", only_warns=True")
        code, output, _ = self.repo.gate()
        self.assertEqual(code, 0, output)
        self.assertIn("Only a warning: quick", output)

    def test_a_step_that_takes_too_long(self) -> None:
        self.repo.change_steps('lane="slow"', 'lane="slow", minutes=0.02')
        code, output, _ = self.repo.gate(SLOW="70")
        self.assertEqual(code, 1, output)
        self.assertIn("stopped after 0.02 minutes", output)

    def test_a_prefix_and_a_local_script(self) -> None:
        self.repo.write("scripts/prefix", "#!/bin/sh\necho prefix >> $RAN\nexec \"$@\"\n").chmod(0o755)
        self.assert_runs(["make", "prefix"], "make")
        self.repo.change_steps('dict(name="make",', 'dict(name="make", locally="sh scripts/make.sh",')
        self.assert_runs(["make", "prefix"], "make")  # There is no such script yet.
        self.repo.write("scripts/make.sh", "echo local >> $RAN; mkdir -p out; cp app/main.rs out/app\n")
        self.assert_runs(["local", "use"], "use")


class Waiting(WithRepo):
    def test_a_second_call_joins_the_run(self) -> None:
        self.repo.hold.touch()
        first = self.repo.begin()
        self.repo.slow_pid()
        second = self.repo.begin()
        self.assertIn("To run: ", second.stdout.readline())
        self.assertIn("Joined the run", second.stdout.readline())
        self.repo.hold.unlink()
        outputs = [first.communicate(timeout=60)[0], second.communicate(timeout=60)[0]]
        self.assertEqual((first.returncode, second.returncode), (0, 0), outputs)
        self.assertEqual(self.repo.ran(), ALL)

    def test_a_second_call_waits_only_for_its_own_steps(self) -> None:
        first = self.repo.begin("quick", "slow", SLOW="70")
        until(lambda: self.repo.ran() == ["quick", "slow"])
        self.assert_runs([], "quick")
        self.assertIsNone(first.poll())
        self.repo.gate("--stop")
        first.communicate()

    def test_a_second_call_runs_what_the_first_did_not(self) -> None:
        first = self.repo.begin("slow", SLOW="2")
        self.repo.slow_pid()
        self.assert_runs(["quick"], "quick")
        self.assertIn("PASSED", first.communicate()[0])

    def test_a_second_call_waits_quietly_for_a_pass_that_counts(self) -> None:
        """"make" has passed, but its file has changed since, and its lane is busy. "quick" must run once more."""
        self.repo.change_steps('reads=["app"],\n         lane="build"', 'reads=["tests"],\n         lane="slow"')
        self.repo.hold.touch()
        first = self.repo.begin()
        self.repo.slow_pid()
        until(lambda: all(self.repo.about(name).get("status") == "passed" for name in ("make", "use")))
        self.repo.write("tests/test.txt", "changed\n")
        calls = [self.repo.begin("make"), self.repo.begin("quick", "--fresh")]
        until(lambda: self.repo.about("make")["status"] == "again")
        self.assertRegex(self.repo.gate("--status")[1], r"make +to run again +files changed since")
        time.sleep(3)
        self.repo.hold.unlink()
        for call in calls:
            output = call.communicate(timeout=60)[0]
            self.assertEqual(call.returncode, 0, output)
            self.assertLess(output.count("does not answer this call"), 2, output)
        self.assertEqual(self.repo.ran(), ["make", "quick", "use"], output)
        first.communicate()

    def test_a_caller_that_is_cut_off_can_wait_again(self) -> None:
        self.repo.hold.touch()
        first = self.repo.begin()
        self.repo.slow_pid()
        first.kill()
        first.communicate()
        code, output, _ = self.repo.gate("--status")
        self.assertEqual(code, 75, output)
        self.assertRegex(output, r"slow +running")
        code, output, _ = self.repo.gate("--wait", "--for", "0.5")
        self.assertEqual(code, 75, output)
        self.assertRegex(output, "STILL RUNNING: .*slow for")
        self.repo.hold.unlink()
        code, output, _ = self.repo.gate("--wait")
        self.assertEqual(code, 0, output)
        self.assertIn("PASSED", output)

    def test_waiting_for_a_run_that_has_ended(self) -> None:
        self.assertEqual(self.repo.gate("--wait")[0], 3)
        self.assert_runs(["quick"], "quick")
        self.assert_runs([], "--wait")
        self.repo.write("app/main.rs", "something else")
        code, output, _ = self.repo.gate("--wait")
        self.assertEqual(code, 3, output)
        self.assertIn("Files have changed since", output)
        self.assertNotIn("PASSED", output)

    def test_stop(self) -> None:
        first = self.repo.begin(SLOW="70")
        pid = self.repo.slow_pid()
        self.assertEqual(self.repo.gate("--stop")[0], 0)
        self.assertIn("NO ANSWER. The run was told to stop.", first.communicate(timeout=60)[0])
        self.assertEqual(first.returncode, 3)
        self.assertFalse(alive(pid))

    def test_ctrl_c_stops_the_run(self) -> None:
        first = self.repo.begin(SLOW="70")
        pid = self.repo.slow_pid()
        first.send_signal(signal.SIGINT)
        output = first.communicate(timeout=60)[0]
        self.assertEqual(first.returncode, 3, output)
        self.assertFalse(alive(pid))

    def test_a_killed_run_leaves_nothing_but_its_passes(self) -> None:
        first = self.repo.begin(SLOW="70")
        pid = self.repo.slow_pid()
        until(lambda: all(self.repo.about(name).get("status") == "passed" for name in ("quick", "make", "use")))
        os.kill(self.repo.state()["pid"], signal.SIGKILL)
        output = first.communicate(timeout=60)[0]
        self.assertEqual(first.returncode, 3, output)
        self.assertRegex(output, r"slow +stopped")
        self.assertIn("NO ANSWER. The run was killed.", output)
        self.assertFalse(alive(pid))
        self.assert_runs(["slow"])

    def test_two_worktrees(self) -> None:
        """At the same time, on the same files, but what "make" makes is different in each."""
        self.repo.change_steps("cp app/main.rs out/app", "cp app/main.rs out/app; pwd >> out/app")
        self.repo.commit()
        other = self.repo.home / "other"
        self.repo.git("worktree", "add", "-q", str(other))
        calls = [self.repo.begin("--fresh", root=root, SLOW="1") for root in (self.repo.root, other)]
        outputs = [self.repo.finish(call) for call in calls]
        self.assertEqual([call.returncode for call in calls], [0, 0], outputs)
        for root in (self.repo.root, other):  # Later, each can go on with its own output.
            (root / "tests/test.txt").write_text(f"changed in {root}")
            self.repo.ran_file.write_text("")
            output = self.repo.finish(self.repo.begin(root=root))
            self.assertEqual(self.repo.ran(), ["use"], output)
        shutil.copy(self.repo.root / "tests/test.txt", other / "tests")
        self.assertIn("0 steps ran, 4 had passed earlier", self.repo.begin(root=other).communicate(timeout=60)[0])


class OwnScope(WithRepo):
    def test_the_run_goes_on_when_systemd_ends_the_session_of_its_caller(self) -> None:
        if not shutil.which("systemd-run") or subprocess.run([*gate.OWN_SCOPE, "true"], stderr=subprocess.DEVNULL).returncode:
            self.skipTest("no systemd for this user")
        session = f"gate-test-{uuid.uuid4().hex}.scope"
        self.repo.hold.touch()
        first = self.repo.begin(prefix=(*gate.OWN_SCOPE[:-1], f"--unit={session}", "--"))
        pid = self.repo.slow_pid()
        subprocess.run(["systemctl", "--user", "stop", session], check=True)
        self.assertEqual(first.wait(timeout=60), -signal.SIGTERM)
        self.assertTrue(alive(self.repo.state()["pid"]) and alive(pid))
        self.assertEqual(self.repo.gate("--status")[0], 75)
        self.repo.hold.unlink()
        code, output, _ = self.repo.gate("--wait")
        self.assertEqual(code, 0, output)
        self.assertRegex(output, r"PASSED on these files: 4 steps ran")

    def test_never_two_runners(self) -> None:
        """The run starts in its scope, and systemd-run fails all the same."""
        self.repo.write("../bin/systemd-run", "#!/bin/sh\n"
                        'while [ "$1" != -- ]; do shift; done\nshift; "$@"; exit 1\n').chmod(0o755)
        self.assert_runs(ALL)

    def test_a_run_that_cannot_start(self) -> None:
        script = self.repo.root / "scripts/gate.py"
        script.write_text(script.read_text().replace("run_in_background(args.runner)", "sys.exit(1)"))
        code, output, ran = self.repo.gate()
        self.assertEqual((code, ran), (3, []), output)
        self.assertIn("NO ANSWER. The run could not start", output)


class WithoutScope(Waiting):
    """The same where systemd-run is installed and cannot reach systemd, as in many containers."""

    def setUp(self) -> None:
        super().setUp()
        self.repo.write("../bin/systemd-run", "#!/bin/sh\necho >> $RAN.tried; exit 1\n").chmod(0o755)

    def tearDown(self) -> None:
        self.assertTrue((self.repo.home / "ran.tried").exists())


class ChangingFiles(WithRepo):
    def change_while_slow_runs(self, change) -> None:
        """The first result must not count."""
        self.repo.hold.touch()
        call = self.repo.begin("slow")
        self.repo.slow_pid()
        change()
        self.repo.hold.unlink()
        output = self.repo.finish(call)
        self.assertEqual(call.returncode, 0, output)
        self.assertGreater(len(self.repo.ran()), 1, output)

    def test_a_file_that_changes_while_a_step_runs(self) -> None:
        self.change_while_slow_runs(lambda: self.repo.write("app/main.rs", "new\n"))
        self.repo.git("checkout", "-q", ".")
        self.assert_runs(["slow"], "slow")  # There is no pass for the older files.

    def test_a_long_step_is_stopped_and_starts_again(self) -> None:
        self.repo.change_steps("sleep ${SLOW:-0}", "test -e app/new || { echo sleeps >> $RAN; sleep 70; }; sleep 1")
        call = self.repo.begin("slow")
        until(lambda: "sleeps" in self.repo.ran())
        pid = self.repo.slow_pid()
        self.repo.write("app/new", "")
        output = call.communicate(timeout=60)[0]
        self.assertEqual(call.returncode, 0, output)
        self.assertIn("start   slow (again: app/new changed while it ran)", output)
        self.assertFalse(alive(pid))

    def test_a_file_that_was_changed_and_put_back(self) -> None:
        def change() -> None:
            self.repo.write("app/main.rs", "something else")
            self.repo.git("checkout", "-q", ".")

        self.change_while_slow_runs(change)

    def test_a_step_that_changes_its_own_files_gets_no_answer(self) -> None:
        self.repo.change_steps("sleep ${SLOW:-0}", "echo x >> app/main.rs")
        code, output, ran = self.repo.gate("slow")
        self.assertEqual((code, ran), (3, ["slow"] * 3), output)
        self.assertRegex(output, r"slow +NO ANSWER .*passed, but app/main.rs changed while it ran")
        self.assertNotIn("PASSED", output)

    def test_two_writes_in_one_moment(self) -> None:
        """Files that change twice within the resolution of the clock."""
        import gate_inputs
        path = self.repo.write("app/x", "")
        for i in range(200):
            path.write_text(f"{i:3}")
            before = gate_inputs.digest(path)
            path.write_text(f"{i + 1:3}")
            self.assertNotEqual(gate_inputs.digest(path), before)


class Disk(WithRepo):
    def test_a_folder_that_cannot_be_written(self) -> None:
        self.repo.cache.write_text("a file where a folder should be")
        code, output, ran = self.repo.gate()
        self.assertEqual((code, ran), (3, []), output)
        self.assertIn("NO ANSWER. Passes and logs cannot be written", output)

    def test_a_pass_that_cannot_be_saved(self) -> None:
        self.repo.cache.joinpath("test/passes").mkdir(parents=True)
        self.repo.cache.joinpath("test/passes/quick").write_text("a file where a folder should be")
        code, output, _ = self.repo.gate()
        self.assertEqual(code, 3, output)
        self.assertRegex(output, r"NO ANSWER. .*test/passes/quick")
        self.assertNotIn("PASSED", output)


class ThisRepository(unittest.TestCase):
    """The real table of steps."""

    def setUp(self) -> None:
        import gate_inputs
        import gate_steps
        self.inputs, self.table = gate_inputs, gate_steps

    def test_the_steps_are_what_ci_runs(self) -> None:
        steps = {step.run: step for step in self.inputs.STEPS}
        in_ci = [split(line) for line in ci_lines((SCRIPTS.parent / self.table.CI_FILE).read_text())]
        commands, known = {command for command, _ in in_ci}, {*steps, *self.table.CI_LINES_WITHOUT_STEP}
        self.assertEqual(commands - known, set(), "CI runs this, scripts/gate_steps.py does not")
        self.assertEqual(known - commands, set(), "scripts/gate_steps.py has this, CI does not run it")
        for command, variables in in_ci:
            env = steps[command].env if command in steps else {}
            self.assertLessEqual(set(variables), set(env), command)
            for name in env:  # Values with a $ or a {} depend on the place.
                if not re.search(r"[${]", env[name] + variables.get(name, "")):
                    self.assertEqual(env[name], variables.get(name), f"{name} of: {command}")

    def test_the_table_makes_sense(self) -> None:
        before: dict = {}
        for step in self.inputs.STEPS:
            self.assertNotIn(step.name, before)
            self.assertLessEqual(set(step.needs), set(before), f"{step.name} must come after the steps it needs")
            self.assertTrue(all(before[name].output for name in step.needs), f"{step.name} needs a step without output")
            self.assertLessEqual(set(step.reads), set(self.table.AREAS))
            self.assertLessEqual(set(step.tools), set(self.table.TOOLS))
            before[step.name] = step

    def test_every_setting_of_the_server_counts(self) -> None:
        names = re.findall(r'"([A-Z][A-Z0-9]*_[A-Z0-9_]+)"', (SCRIPTS.parent / self.table.CONFIG_FILE).read_text())
        self.assertTrue(names)
        self.assertEqual({name for name in names if not self.inputs.VARIABLES.match(name)}, set(), "missing in VARIABLES")

    def test_every_file_that_a_source_names_counts(self) -> None:
        """A step that reads a source must also read the files that this source has in quotes, as in
        include_str!("../../styles/a.css"): a path from the top, from crates/ or from its own folder."""
        root, found = self.inputs.ROOT, 0
        listed = subprocess.run(["git", "ls-files", "-z"], cwd=root, stdout=subprocess.PIPE).stdout.decode()
        files = set(listed.split("\0")) - {""}
        steps = self.inputs.all_inputs()
        read = {what[5:] for about in steps.values() for what in about if what.startswith("file ")}
        for name in files & read:
            if not name.endswith((".rs", ".ts", ".js", ".mjs", ".py", ".sh")):
                continue
            if name.startswith("scripts/gate") or name == self.table.CARGO_PREFIX:
                continue  # These name files, but do not read them.
            for word in re.findall(r"""["']([^"'\s]*/[^"'\s]*)["']""", (root / name).read_text(errors="replace")):
                if word.startswith("/") and not word.startswith("/.."):
                    continue  # The path of a page.
                from_top = re.sub(r"^[./]+", "", word)
                for path in {from_top, f"crates/{from_top}", os.path.normpath(Path(name).parent / word)} & files:
                    found += 1
                    missing = [step for step in steps if f"file {name}" in steps[step] and f"file {path}" not in steps[step]]
                    self.assertEqual(missing, [], f"{name} names {path}, so these steps must read its area too")
        self.assertGreater(found, 0)

    def test_reading_the_ci_file(self) -> None:
        lines = ci_lines("""
defaults:
  run:
    shell: not this
jobs:
  job:
    steps:
      - &first
        name: nor this
        run: |
          one
          # nor this
          two || exit 1

      - *first
      - run: three
      # nor this
      - env:
          NOR: this
        run: A="b c" N=$((1 + 2)) four x=y
        with:
          nor: this
""")
        self.assertEqual(lines, ["one", "two || exit 1", "three", 'A="b c" N=$((1 + 2)) four x=y'])
        self.assertEqual(split(lines[3]), ("four x=y", {"A": "b c", "N": "$((1 + 2))"}))


def ci_lines(text: str) -> list:
    """Every line that a workflow runs in a `run:`, with blocks taken apart. A step with an &anchor counts once."""
    lines: list = []
    block = None  # how far the `run:` of the block that we are in is indented
    for line in text.splitlines():
        words, indent = line.strip(), len(line) - len(line.lstrip())
        if not words or words.startswith("#"):
            continue
        if block is not None and indent > block:
            lines.append(words)
            continue
        block = None
        found = re.match(r"( *(?:- )?)run: (.+)", line)
        if found and found[2] == "|":
            block = len(found[1])
        elif found:
            lines.append(found[2])
    return lines


def split(line: str) -> tuple:
    """A command, and the variables set in front of it."""
    variables = {}
    while True:
        found = re.match(r"""(\w+)=("[^"]*"|\$\(\([^)]*\)\)|\S*)\s+(?=\S)""", line)
        if not found:
            return line, variables
        variables[found[1]] = found[2].strip('"')
        line = line[found.end():]


def run(which: str) -> int:
    """Runs the tests side by side: each has a folder of its own, and most of the time is waiting."""
    load = unittest.defaultTestLoader
    if which == "table":
        tests = [*load.loadTestsFromTestCase(ThisRepository)]
    else:
        tests = [test for group in load.loadTestsFromModule(sys.modules[__name__]) for test in group]

    def one(test):
        result = unittest.TestResult()
        if not STOPPED.is_set():
            test.run(result)
        return result

    for sign in (signal.SIGINT, signal.SIGTERM):
        signal.signal(sign, lambda *_: STOPPED.set())
    begun = time.monotonic()
    with ThreadPoolExecutor(8) as pool:
        running = [pool.submit(one, test) for test in tests]
        while not all(test.done() for test in running):
            for call in [call for repo in list(REPOS) for call in repo.calls] if STOPPED.is_set() else []:
                call.kill()
            time.sleep(0.1)
    if STOPPED.is_set():
        print("NO ANSWER. The tests were stopped.")
        return 3
    results = [test.result() for test in running]
    problems = [problem for result in results for problem in result.failures + result.errors]
    for test, text in problems:
        print(f"FAILED: {test}\n{text}")
    for test, why in [skipped for result in results for skipped in result.skipped]:
        print(f"SKIPPED: {test}: {why}")
    print(f"{len(tests)} tests, {len(problems)} failed, {time.monotonic() - begun:.0f} s")
    return 1 if problems or not tests else 0
