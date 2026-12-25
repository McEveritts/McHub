#!/usr/bin/env python3
"""Claude Code hook: refuse a wait loop that can never notice the end of the job it waits for.

    while pgrep -f "cargo test" >/dev/null; do sleep 5; done

`pgrep -f` searches whole command lines. The shell that runs this loop has "cargo test" in its own
command line, so the loop finds itself and goes on until something kills it. The hook answers with a
wait that works, and says nothing about any other command. It is for Linux: the pgrep of macOS and
BSD leaves out the shell that called it.

Claude Code starts it before shell commands (see ../settings.json) and passes the call as JSON on
stdin. It reads nothing else, writes no files and uses no network. When it is unsure, or when
anything goes wrong, it stays silent and the command runs. AGENT_GUARD=off turns it off.

    python3 .claude/hooks/endless_wait.py --self-test
"""

import os
import sys

# json, re and the rest are imported where they are used: most calls end before that.

LINUX = sys.platform.startswith("linux")
LONGEST = 32768  # characters; a longer command is left alone

REASON = (
    "Not run, because this loop would never end: `pgrep -f` with {pattern!r} also finds the shell that runs "
    "the loop, whose own command line contains that text. {notice}wait for the process id you saved "
    "(`while kill -0 PID 2>/dev/null; do sleep 5; done`), or for a file that the job writes at its end "
    "(`job > job.log 2>&1; echo $? > job.exit`)."
)
NOTICE = "If you started the job with run_in_background, no loop is needed: you are told when it ends. Otherwise "


def endless_pattern(command):
    """What the loop looks for, if it is a loop that keeps itself going. Otherwise None."""
    import re

    if "pgrep" not in command or len(command) > LONGEST:
        return None
    # A loop at the start of a command, or of the script in `bash -c '...'`.
    begin = re.compile(r"(?:^|[;&|({\n]|\b(?:do|then|else)\s|\s-l?c\s*['\"])\s*(until|while)\s")
    code = without_heredocs(command)
    for start in begin.finditer(code):
        do = re.compile(r"[;\n]\s*do\b").search(code, start.end(), start.end() + 600)
        done = do and re.compile(r"[;\n]\s*done\b").search(code, do.end(), do.end() + 1500)
        if not done:
            continue
        condition, body = code[start.end() : do.start()], code[do.end() : done.start()]
        before, found, after = condition.partition("pgrep")
        if not found or not re.search(r"\bsleep\b", body) or re.search(r"\b(break|exit|return)\b|kill\b", body):
            continue
        negated = before.rstrip().endswith("!")
        # `until a && ! pgrep x` and `while pgrep x || a` go on as long as pgrep finds something.
        # `until a || ! pgrep x` and `while pgrep x && a` have another way out.
        if start.group(1) == "until" and (not negated or "||" in condition):
            continue
        if start.group(1) == "while" and (negated or "&&" in condition):
            continue
        pattern = searched_text(after)
        if pattern and finds(pattern, condition, command):
            return pattern
    return None


def without_heredocs(command):
    """The command without the text between <<EOF and EOF, which is written somewhere and not run."""
    import re

    kept, end = [], None
    for line in command.split("\n"):
        if end is None:
            kept.append(line)
            opened = re.search(r"(?<!<)<<-?\s*(['\"]?)([A-Za-z_]\w*)\1", line)
            end = opened and opened.group(2)
        elif line.strip() == end:
            end = None
    return "\n".join(kept)


def searched_text(options):
    """x of `pgrep -f x`. None without -f, or with an option or a pipe that may leave this shell out."""
    import re
    import shlex

    lexer = shlex.shlex(re.split(r"\s\d?&?>", options)[0], posix=True, punctuation_chars=";)|&><\n")
    lexer.whitespace, lexer.whitespace_split, lexer.commenters = " \t", True, ""
    full, pattern = False, None
    for word in lexer:
        if word and word[0] in ";)|&><\n":
            if word == "|":
                return None
            break
        if word == "--full" or (word[:1] == "-" and "f" in word and set(word) <= set("-acfl")):
            full = True
        elif word[:1] == "-" or pattern is not None:
            return None
        else:
            pattern = word
    return pattern if full else None


def finds(pattern, condition, command):
    """Does the pattern find the command it stands in? No for variables and for patterns too slow to try."""
    import re

    repeats = len(re.findall(r"[*+{]", pattern))
    if re.search(r"[$`']|\)[*+{]", pattern) or repeats > 2:
        return False
    classes = {"space": r"\s", "digit": r"\d", "alnum": "A-Za-z0-9", "alpha": "A-Za-z"}
    pattern = re.sub(r"\[:(\w+):\]", lambda name: classes[name.group(1)], pattern)
    return re.search(pattern, condition if repeats else command) is not None


def answer(call):
    """What Claude Code gets for one call (the JSON it sent): JSON text, or "" to let the command run."""
    if b"pgrep" not in call:
        return ""
    import json

    data = json.loads(call)
    pattern = endless_pattern(data["tool_input"]["command"])
    if pattern is None:
        return ""
    # Jobs that a subagent started can end with it, so it is not told to stop and wait for a notice.
    reason = REASON.format(pattern=pattern, notice="Please " if data.get("agent_id") else NOTICE)
    decision = {"hookEventName": "PreToolUse", "permissionDecision": "deny", "permissionDecisionReason": reason}
    return json.dumps({"hookSpecificOutput": decision})


def main():
    if not LINUX or os.environ.get("AGENT_GUARD", "").lower() in ("off", "0", "no", "false"):
        return 0
    try:
        text = answer(sys.stdin.buffer.read())
    except Exception:  # never break the call because of a mistake in here
        return 0
    if text:
        print(text)
    return 0


def self_test():
    import json
    import subprocess
    import time
    import unittest

    def call(command, **more):
        return json.dumps({"tool_name": "Bash", "tool_input": {"command": command}, **more}).encode()

    class SelfTest(unittest.TestCase):
        def test_loops_that_keep_themselves_going(self):
            for command in (
                'while pgrep -f "cargo test" >/dev/null; do sleep 5; done',
                "until ! pgrep -f build.sh > /dev/null; do sleep 10; done; tail -3 build.log",
                "until ! pgrep -f 'node run.mjs' >/dev/null 2>&1; do\n  sleep 5\ndone\ncat out.json",
                'cd app && until [ -s test.log ] && ! pgrep -f "cargo test -p web" >/dev/null; do sleep 5; done',
                "timeout 590 bash -c 'while pgrep -f \"unittest -v tests.test_x\" >/dev/null; do sleep 5; done'; ls",
                "while pgrep -f 'targets/main' >/dev/null || pgrep -x trunk >/dev/null; do sleep 5; done; ./check.sh",
                'while pgrep -fa "a.sh|b.sh"; do sleep 1; done',
                'while pgrep --full "build[.]sh" >/dev/null; do sleep 1; done; ./build.sh',
                'while pgrep -f "bundle.sh .*dist-2" >/dev/null; do sleep 15; done; ./bundle.sh src $PWD/dist-2',
                "(while pgrep -f x.sh; do sleep 1; done) &",
                "while pgrep -f @app/x:y,z 2>/dev/null; do sleep 1; done",
                "while pgrep -f \udc80; do sleep 1; done",
            ):
                self.assertIn('"deny"', answer(call(command)), command)

        def test_everything_else_is_left_alone(self):
            for command in (
                "pgrep -f 'cargo test'",
                "while kill -0 4711 2>/dev/null; do sleep 5; done",
                'while pgrep -f "[c]argo test" >/dev/null; do sleep 5; done',
                'until grep -q DONE x.log || ! pgrep -f "x.sh" >/dev/null; do sleep 5; done',
                'while pgrep -f "x.sh" >/dev/null && [ $((n++)) -lt 60 ]; do sleep 5; done',
                'while pgrep -f "x.sh" >/dev/null; do sleep 5; [ $SECONDS -gt 600 ] && break; done',
                "while pgrep -f x.sh; do pkill -f x.sh; sleep 1; done",
                "while pgrep -x cargo >/dev/null; do sleep 5; done",
                "while pgrep -A -f x.sh >/dev/null; do sleep 5; done",
                "while pgrep cargo >/dev/null; do sleep 5; done",
                'while pgrep -f "$JOB" >/dev/null; do sleep 5; done',
                "until pgrep -f server.sh >/dev/null; do sleep 1; done; curl -s localhost",
                'while pgrep -f "x.sh" | grep -v $$ >/dev/null; do sleep 5; done',
                "P=$(pgrep -f x.sh | head -1); tail --pid=$P -f /dev/null",
                "cat > wait.sh <<'EOF'\nwhile pgrep -f x.sh >/dev/null; do sleep 5; done\nEOF\nbash wait.sh",
                "git commit -m 'Explain why while pgrep -f x; do sleep 1; done never ends'",
                'while pgrep -f "((a+)+)+$" >/dev/null; do sleep 5; done',
                "",
            ):
                self.assertEqual(answer(call(command)), "", command)

        def test_subagents_are_not_told_to_stop_and_wait(self):
            loop = "while pgrep -f x.sh; do sleep 1; done"
            self.assertIn("run_in_background", answer(call(loop)))
            self.assertNotIn("run_in_background", answer(call(loop, agent_id="a1")))

        def run_hook(self, given, **env):
            begun = time.monotonic()
            done = subprocess.run(
                [sys.executable, "-I", "-S", os.path.abspath(__file__)],
                input=given, capture_output=True, timeout=20, env={**os.environ, "AGENT_GUARD": "", **env},
            )
            self.assertEqual((done.returncode, done.stderr), (0, b""), given[:80])
            return done.stdout.decode(), time.monotonic() - begun

        def test_as_claude_code_runs_it(self):
            loop = call("while pgrep -f x.sh; do sleep 1; done")
            self.assertEqual(self.run_hook(loop, AGENT_GUARD="off")[0], "")
            if LINUX:
                output = json.loads(self.run_hook(loop)[0])["hookSpecificOutput"]
                self.assertEqual((output["hookEventName"], output["permissionDecision"]), ("PreToolUse", "deny"))
            else:
                self.assertEqual(self.run_hook(loop)[0], "")

        def test_broken_input_is_ignored(self):
            for given in (
                b"", b"pgrep", b"\xff\xfe pgrep \x00", b"[]", b'["pgrep"]', b'{"tool_input": "pgrep"}', b"null",
                b'{"tool_input": {"command": ["pgrep"]}}', b'{"tool_input": {"cmd": "pgrep"}}', b'{"pgrep": 1',
                call("while pgrep -f 'x.sh; do sleep 1; done"), call('while pgrep -f "x\\'),
                call("while pgrep -f '*('; do sleep 1; done"), call("while pgrep -f '[[:odd:]]x'; do sleep 1; done"),
            ):
                self.assertEqual(self.run_hook(given)[0], "", given[:80])

        def test_large_and_hostile_input_is_quick(self):
            for command in (
                "x" * 20_000_000 + " pgrep",
                ("while pgrep -f x " * 2000)[:LONGEST],
                ("while pgrep -f x; do sleep 1; " * 2000)[:LONGEST],
                ("while pgrep -f '" + "a" * 500 + "|c'; do break; sleep 1; done; ") * 50,
                ("until ! pgrep -f 'a" + "b" * 200 + "\n") * 150,
                ("<<'" + "a" * 40) * 700 + " pgrep",
                "while pgrep -f 'a.*b.*c" + "ab" * 250 + "'; do sleep 1; done; " + "abc" * 9000,
            ):
                self.assertLess(self.run_hook(call(command))[1], 5, command[:40])

    suite = unittest.defaultTestLoader.loadTestsFromTestCase(SelfTest)
    return 0 if unittest.TextTestRunner().run(suite).wasSuccessful() else 1


if __name__ == "__main__":
    raise SystemExit(self_test() if "--self-test" in sys.argv[1:] else main())
