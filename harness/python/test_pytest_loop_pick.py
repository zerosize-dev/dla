"""Tests of the pytest loop's choice of test files for a capture run that starts tracing after its warm-up
(`DLA_TRACE_AFTER=1`): `_pick_files` is pure, and a small fake loop shows that no file is dropped once
tracing has started.

Run with the interpreter that runs the targets, from any directory:

    python3 -m unittest discover -s harness/python -p 'test_*.py'

The loop file holds `@@...@@` slots that `dla harness gen` fills; the tests fill them the same way. The
loop imports the agent as `sitecustomize`: a fake takes its place, so nothing is traced and no pytest
runs (the fake run takes the seconds the test says).
"""

import io
import json
import os
import sys
import tempfile
import types
import unittest
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))
LOOP = os.path.join(HERE, "dla_pytest_loop.py")


class FakeAgent:
    """What the loop asks of the agent: notes, checkpoints, the time left, the late start."""

    def __init__(self):
        self.notes = []
        self.scopes = []
        self.checkpoints = 0
        self.traced_after_checkpoint = None

    def mark_phase(self, _text):
        pass

    def note(self, text):
        self.notes.append(text)

    def checkpoint(self, _x, last=False):
        self.checkpoints += 1
        return False

    def kill_left(self):
        return None

    def ckpt_secs(self):
        return 0.0

    def reserve_secs(self, _n):
        return 0.0

    def start_tracing(self):
        self.traced_after_checkpoint = self.checkpoints

    def scope(self, text):
        self.scopes.append(text)


def load_loop(env, agent):
    """The loop file as a module, with its slots filled (one round of warm-up, six measured rounds)."""
    with open(LOOP, encoding="utf-8") as fh:
        source = fh.read()
    source = source.replace("@@DLA_STEP@@", "1").replace("@@DLA_WARMUP@@", "1").replace("@@DLA_ROUNDS@@", "6").replace("@@DLA_TESTS@@", "['t']")
    mod = types.ModuleType("dla_loop_under_test")
    mod.__file__ = LOOP
    with mock.patch.dict(os.environ, env), mock.patch.dict(sys.modules, {"sitecustomize": agent}):
        exec(compile(source, LOOP, "exec"), mod.__dict__)
    return mod


class Pick(unittest.TestCase):
    def pick(self, **kw):
        loop = load_loop({}, FakeAgent())
        return loop._pick_files(**kw)

    def test_takes_one_per_directory_first(self):
        secs = {"d1/a.py": 1.0, "d1/b.py": 2.0, "d2/c.py": 5.0}
        # Two files fit (slow 1, margin 1.3, one round): the cheapest of each directory, not the two cheapest.
        kept = self.pick(file_secs=secs, budget=8.0, slow=1.0, traced_rounds=1, ckpt=0.0)
        self.assertEqual(kept, ["d1/a.py", "d2/c.py"])

    def test_then_takes_the_cheapest_of_the_rest(self):
        secs = {"d1/a.py": 1.0, "d1/b.py": 2.0, "d1/c.py": 3.0, "d2/z.py": 4.0}
        kept = self.pick(file_secs=secs, budget=100.0, slow=1.0, traced_rounds=1, ckpt=0.0)
        self.assertEqual(kept, sorted(secs), "everything fits")
        # a (first of d1), z (first of d2), then the cheapest left: b.
        kept = self.pick(file_secs=secs, budget=1.3 * (1 + 4 + 3) + 0.01, slow=1.0, traced_rounds=1, ckpt=0.0)
        self.assertEqual(kept, ["d1/a.py", "d1/b.py", "d2/z.py"])

    def test_fits_the_budget_with_slow_and_margin(self):
        secs = {"d/a.py": 1.0, "d/b.py": 1.0}
        # One file costs 1 s * 10 (traced) * 1.3 (margin) * 3 rounds = 39 s.
        self.assertEqual(len(self.pick(file_secs=secs, budget=40.0, slow=10.0, traced_rounds=3, ckpt=0.0)), 1)
        self.assertEqual(len(self.pick(file_secs=secs, budget=78.0, slow=10.0, traced_rounds=3, ckpt=0.0)), 2)
        # Each traced round also takes a checkpoint: 3 rounds of 1 s leave room for one file only.
        self.assertEqual(len(self.pick(file_secs=secs, budget=78.0, slow=10.0, traced_rounds=3, ckpt=1.0)), 1)
        # More runs per round cost more.
        self.assertEqual(len(self.pick(file_secs=secs, budget=78.0, slow=10.0, traced_rounds=3, ckpt=0.0, step=2)), 1)

    def test_keeps_at_least_one_file(self):
        secs = {"d1/a.py": 5.0, "d2/b.py": 1.0}
        kept = self.pick(file_secs=secs, budget=0.0, slow=10.0, traced_rounds=3, ckpt=1.0)
        self.assertEqual(kept, ["d2/b.py"], "the cheapest, though it does not fit")
        self.assertEqual(self.pick(file_secs={}, budget=10.0, slow=1.0, traced_rounds=1, ckpt=0.0), [])


class Frozen(unittest.TestCase):
    def run_fake_loop(self, factor):
        """A loop of six files in three directories, a time limit that holds two of them traced; every
        traced run takes `factor` times the plain time. Returns (calls of the fake pytest, agent,
        counts, the files record)."""
        agent = FakeAgent()
        with tempfile.TemporaryDirectory() as tmp:
            env = {
                "DLA_CAPTURE": "alloc",
                "DLA_TRACE_AFTER": "1",
                "DLA_TIME_LIMIT_SECS": "100",
                "DLA_HARNESS_OUT": os.path.join(tmp, "out.jsonl"),
                "DLA_STEP": "1",
                "DLA_WARMUP": "1",
                "DLA_ROUNDS": "6",
            }
            loop = load_loop(env, agent)
            files = ["a/t1.py", "a/t2.py", "b/t3.py", "b/t4.py", "c/t5.py", "c/t6.py"]
            loop.TESTS = list(files)
            calls = []

            def fake_run(chosen, tally):
                traced = agent.traced_after_checkpoint is not None
                calls.append((list(chosen), traced))
                took = 0.0
                for f in chosen:
                    tally.files[f] = [1, 0, 0, 1.0]
                    took += 1.0 * (factor if traced else 1.0)
                tally.ran = len(chosen)
                return 0, took, "", 0

            loop._run_pytest = fake_run
            counts = {"units": 0, "tests_run": 0, "skipped": 0, "files": 6, "dropped": 0, "failed_units": 0, "dead_units": 0, "cut_units": 0, "cut_runs": 0, "repeats": 0, "first_failure": None}
            fake_pytest = types.ModuleType("pytest")
            with mock.patch.dict(os.environ, env), mock.patch.dict(sys.modules, {"sitecustomize": agent, "pytest": fake_pytest}), mock.patch.object(sys, "stderr", io.StringIO()):
                loop.main(counts)
            with open(os.path.join(tmp, "pytest-files.json"), encoding="utf-8") as fh:
                record = json.load(fh)
        return calls, agent, counts, record

    def test_fit_never_drops_files_once_tracing_started(self):
        # The assumed slowdown is 10; the traced runs are 100 times slower, so after the first traced unit not
        # even three rounds fit: the rounds are cut (to two, and a note says so), never the files.
        calls, agent, counts, record = self.run_fake_loop(100.0)
        traced = [c for c in calls if c[1]]
        self.assertGreaterEqual(len(traced), 2, calls)
        chosen = traced[0][0]
        self.assertEqual(len(chosen), 2, "two of the six files fit three traced rounds")
        for files, _ in traced:
            self.assertEqual(files, chosen, "the file set never changes after tracing started")
        self.assertEqual(sorted(record["files"]), sorted(chosen))
        self.assertEqual(len(record["dropped"]), 4)
        self.assertEqual(counts["dropped"], 4)
        self.assertEqual(agent.traced_after_checkpoint, 1, "tracing starts after the warm-up round's checkpoint")
        self.assertEqual(len(agent.scopes), 1)
        self.assertIn("2 of 6 test files", agent.scopes[0])
        self.assertFalse([n for n in agent.notes if n.startswith("dropped test file") and "left out from run" in n and "series would not fit" in n], agent.notes)
        self.assertTrue(any("traced 2 of 6 test files for up to" in n for n in agent.notes), agent.notes)
        self.assertTrue(any("only 2 traced rounds fit: the capture rule needs 3" in n for n in agent.notes), agent.notes)

    def test_the_warm_up_runs_every_file(self):
        calls, _agent, _counts, _record = self.run_fake_loop(10.0)
        self.assertEqual(len(calls[0][0]), 6)
        self.assertFalse(calls[0][1])


if __name__ == "__main__":
    unittest.main()
