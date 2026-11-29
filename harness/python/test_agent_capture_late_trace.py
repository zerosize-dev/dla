"""Tests of the late start of tracing in a capture run of a test loop (`DLA_TRACE_AFTER=1`): the agent
does not trace at import, starts tracemalloc and memray at `start_tracing()` (after the loop's warm-up
checkpoint), numbers its dump points over the traced checkpoints only, forgets what the untraced
warm-up cost, and says what the capture covers.

Run with the interpreter that runs the targets, from any directory:

    python3 -m unittest discover -s harness/python -p 'test_agent_*.py'

Each case starts a fresh interpreter with the agent first on PYTHONPATH, as `dla harness run` does
(tracing and the warning filters are process-wide). No test sleeps.
"""

import json
import os
import subprocess
import sys
import tempfile
import textwrap
import time
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))

# What the child does: `{body}` runs with the agent imported as `agent` and `out` (a dict that is
# printed as one JSON line at the end).
CHILD = textwrap.dedent(
    """\
    import json
    import tracemalloc
    import sitecustomize as agent

    out = {{}}
    {body}
    print("DLA-OUT " + json.dumps(out, default=str))
    """
)


def run_child(body, extra=None, kill_in=None, capture="alloc", rounds="6", dumps="3"):
    """Runs `body` in a child interpreter; returns (what it put in `out`, the rows written, the files
    the capture wrote, the process)."""
    with tempfile.TemporaryDirectory() as tmp:
        project = os.path.realpath(os.path.join(tmp, "project"))
        os.makedirs(project)
        script = os.path.join(project, "drive.py")
        with open(script, "w", encoding="utf-8") as fh:
            fh.write(CHILD.format(body=textwrap.dedent(body).strip("\n")))
        env = {k: v for k, v in os.environ.items() if not k.startswith("DLA_")}
        out_path = os.path.join(tmp, "out.jsonl")
        env.update(
            PYTHONPATH=HERE + os.pathsep + project,
            PYTHONDONTWRITEBYTECODE="1",
            DLA_HARNESS_OUT=out_path,
            DLA_CAPTURE=capture,
            DLA_CAPTURE_DIR=os.path.join(tmp, "cap"),
            DLA_CAPTURE_DUMPS=dumps,
            DLA_PROJECT=project,
            DLA_WARMUP="1",
            DLA_ROUNDS=rounds,
            DLA_TRACE_AFTER="1",
            DLA_PY_MEMRAY="0",
            DLA_HEAP_SECS="60",
        )
        if kill_in is not None:
            env["DLA_KILL_AT"] = str(time.time() + kill_in)
        env.update(extra or {})
        done = subprocess.run([sys.executable, script], cwd=project, env=env, capture_output=True, text=True, timeout=300)
        printed = {}
        for line in done.stdout.splitlines():
            if line.startswith("DLA-OUT "):
                printed = json.loads(line[len("DLA-OUT ") :])
        rows = []
        if os.path.exists(out_path):
            with open(out_path, encoding="utf-8") as fh:
                rows = [json.loads(line) for line in fh if '"phase"' in line]
        rows = [r for r in rows if r.get("phase") == "checkpoint"]
        files = {}
        for root, _dirs, names in os.walk(os.path.join(tmp, "cap")):
            for name in names:
                with open(os.path.join(root, name), "rb") as fh:
                    files[name] = fh.read()
        return printed, rows, files, done


def took_alloc(row):
    return any(c.get("kind") == "alloc" for c in row.get("captures") or [])


class LateStart(unittest.TestCase):
    def test_tracing_starts_at_start_tracing_and_not_at_import(self):
        out, _rows, _files, done = run_child(
            """
            out["at_import"] = tracemalloc.is_tracing()
            out["state_at_import"] = agent._trace_state
            out["memray_started_at_import"] = agent._memray["started"]
            calls = []
            real = agent._start_tracemalloc
            agent._start_tracemalloc = lambda *a: (calls.append(1), real(*a))[1]
            agent.start_tracing()
            out["after"] = tracemalloc.is_tracing()
            out["frames"] = tracemalloc.get_traceback_limit()
            agent.start_tracing()  # a second call changes nothing
            out["calls"] = len(calls)
            out["state"] = agent._trace_state
            """
        )
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertFalse(out["at_import"], "tracing must not start at import")
        self.assertEqual(out["state_at_import"], "pending")
        self.assertFalse(out["memray_started_at_import"])
        self.assertTrue(out["after"])
        self.assertEqual(out["frames"], 10)
        self.assertEqual(out["calls"], 1, "the second call started nothing")
        self.assertEqual(out["state"], "on")

    def test_a_run_that_did_not_ask_for_the_late_start_traces_at_import_and_start_tracing_changes_nothing(self):
        out, _rows, _files, done = run_child(
            """
            out["at_import"] = tracemalloc.is_tracing()
            agent.start_tracing()
            out["state"] = agent._trace_state
            """,
            extra={"DLA_TRACE_AFTER": "0"},
        )
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertTrue(out["at_import"])
        self.assertIsNone(out["state"])
        # The flag is read only in a capture run: with no capture it asks for nothing.
        out, _rows, _files, done = run_child(
            """
            out["at_import"] = tracemalloc.is_tracing()
            out["state"] = agent._trace_state
            """,
            capture="",
        )
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertTrue(out["at_import"])
        self.assertIsNone(out["state"])

    def test_the_non_heap_capture_keeps_tracing_from_start_up_and_says_so(self):
        out, rows, _files, done = run_child(
            """
            out["at_import"] = tracemalloc.is_tracing()
            out["state"] = agent._trace_state
            agent.checkpoint(1, last=True)
            """,
            capture="alloc,nonheap",
        )
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertTrue(out["at_import"])
        self.assertIsNone(out["state"])
        self.assertTrue(any(x.startswith("DLA_TRACE_AFTER was not used") for x in rows[0]["limitations"]), rows[0]["limitations"])
        # A capture with no allocation profile has nothing to start late either.
        out, _rows, _files, done = run_child(
            """
            out["at_import"] = tracemalloc.is_tracing()
            """,
            capture="heap",
        )
        self.assertTrue(out["at_import"])

    def test_the_detector_flag_does_not_start_a_late_run_early(self):
        # DLA_DETECT gives 10 frames, but a capture run with the late start still waits for start_tracing().
        out, _rows, _files, done = run_child(
            """
            out["at_import"] = tracemalloc.is_tracing()
            agent.start_tracing()
            out["frames"] = tracemalloc.get_traceback_limit()
            """,
            extra={"DLA_DETECT": "1"},
        )
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertFalse(out["at_import"])
        self.assertEqual(out["frames"], 10)

    def test_dump_points_are_numbered_over_the_traced_checkpoints_only(self):
        _out, rows, files, done = run_child(
            """
            agent.checkpoint(1)  # the warm-up: untraced
            agent.start_tracing()
            for i in range(2, 8):
                agent.checkpoint(i, last=i == 7)
            """
        )
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(len(rows), 7)
        # Six traced checkpoints, three dump points: traced 1, 3 and 6 (rows 1, 3 and 6), none at the warm-up.
        self.assertEqual([i for i, r in enumerate(rows) if took_alloc(r)], [1, 3, 6])
        self.assertEqual(sorted(n for n in files if n.endswith(".alloc.json")), ["py-1.alloc.json", "py-2.alloc.json", "py-3.alloc.json"])

    def test_one_traced_round_gives_one_dump_point_and_the_warm_up_takes_no_capture(self):
        _out, rows, files, done = run_child(
            """
            agent.checkpoint(1)
            agent.start_tracing()
            agent.checkpoint(2, last=True)
            """,
            capture="alloc,heap",
        )
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertFalse(rows[0].get("captures"), rows[0].get("captures"))
        self.assertFalse([x for x in rows[0]["limitations"] if "capture was not written" in x], rows[0]["limitations"])
        self.assertIn("tracemalloc not tracing: the py.blocks columns are unavailable", rows[0]["limitations"])
        self.assertNotIn("py.traced", rows[0]["values"])
        self.assertIn("py.traced", rows[1]["values"])
        found = [n for n in files if n.endswith(".retain.json")]
        self.assertEqual(len(found), 1, sorted(files))
        doc = json.loads(files[found[0]])
        self.assertTrue(any("one dump point only" in n for n in doc["limitations"]), doc["limitations"])

    def test_the_deadline_model_forgets_the_warm_up(self):
        out, rows, _files, done = run_child(
            """
            agent.checkpoint(1)
            agent.checkpoint(2)  # a warm-up of two rounds
            out["after_pending"] = {k: agent._deadline[k] for k in ("block", "alloc", "other", "probe", "ckpt")}
            out["rounds_after_pending"] = list(agent._deadline["rounds"])
            # A reading that got in anyway (taken some other way) is forgotten at the start of tracing.
            agent._deadline["block"] = 0.01
            agent._deadline["ckpt"] = 0.01
            agent._deadline["rounds"] = [0.01]
            agent.start_tracing()
            out["ckpt_secs"] = agent.ckpt_secs()
            out["reserve"] = agent.reserve_secs(1)
            out["prior_ckpt"] = (5.0 + 2.0) * agent._DEADLINE_MARGIN  # the first guesses: block 5 s, probe 2 s
            out["stop"] = agent.checkpoint(3)  # the first traced checkpoint
            """,
            kill_in=5.0,
            capture="alloc",
        )
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(out["after_pending"], {"block": 0.0, "alloc": 0.0, "other": 0.0, "probe": 0.0, "ckpt": 0.0}, "the warm-up left no reading")
        self.assertEqual(out["rounds_after_pending"], [])
        self.assertAlmostEqual(out["ckpt_secs"], out["prior_ckpt"])
        self.assertGreater(out["reserve"], 5.0 + out["prior_ckpt"], "the reserve is the first guess for traced work")
        # With a kill 5 s away every later checkpoint would stop the series; the first traced one never does.
        self.assertFalse(out["stop"], rows[-1].get("series_end"))
        self.assertNotIn("series_end", rows[-1])

    def test_the_scope_is_part_of_the_no_growth_note(self):
        import gc
        import importlib.util
        import tracemalloc

        spec = importlib.util.spec_from_file_location("dla_agent_scope", os.path.join(HERE, "sitecustomize.py"))
        agent = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(agent)
        started = not tracemalloc.is_tracing()
        if started:
            tracemalloc.start()
        self.addCleanup(lambda: tracemalloc.stop() if started else None)
        # No scope: the note is as it was.
        doc = agent._heap_build(gc.get_objects(), {}, {}, [])
        said = [n for n in doc["limitations"] if n.startswith("no site grew")]
        self.assertEqual(said, ["no site grew between the first and the last dump point"])
        agent.scope("the capture ran 2 of 5 test files")
        doc = agent._heap_build(gc.get_objects(), {}, {}, [])
        said = [n for n in doc["limitations"] if n.startswith("no site grew")]
        self.assertEqual(len(said), 1, doc["limitations"])
        self.assertIn("the capture ran 2 of 5 test files", said[0])

    def test_a_last_checkpoint_that_is_still_pending_says_no_capture_was_taken(self):
        _out, rows, files, done = run_child(
            """
            agent.checkpoint(1, last=True)
            """,
            capture="alloc,heap",
        )
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(len(rows), 1)
        self.assertFalse(rows[0].get("captures"))
        self.assertTrue(any(x.startswith("no capture: tracemalloc had not started") for x in rows[0]["limitations"]), rows[0]["limitations"])
        self.assertEqual(files, {})


if __name__ == "__main__":
    unittest.main()
