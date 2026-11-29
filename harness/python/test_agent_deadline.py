"""Tests of the time limit of a capture run: the last checkpoint and the retention record are taken
before the kill (`DLA_KILL_AT`), the series ends on purpose when the time left would not hold another
round and the last checkpoint, and the retention file is written whole or not at all.

Run with the interpreter that runs the targets, from any directory:

    python3 -m unittest discover -s harness/python -p 'test_agent_*.py'

Each run starts a fresh interpreter with the agent first on PYTHONPATH, as `dla harness run` does. No
test sleeps: the cost of a checkpoint is a first guess that `DLA_PROBE_PRIOR_SECS` sets, so what a
run does does not depend on the speed of the machine.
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


def load_agent():
    """The agent's file loaded under its own name: the interpreter may already hold another
    `sitecustomize`. With no DLA_HARNESS_OUT the agent is inactive and only defines its functions."""
    import importlib.util

    spec = importlib.util.spec_from_file_location("dla_agent_under_test", os.path.join(HERE, "sitecustomize.py"))
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod

GROW = textwrap.dedent(
    """\
    KEEP = {}


    def fill(n):
        base = len(KEEP)
        for i in range(n):
            KEEP[base + i] = [i, i]  # GROWS
    """
)

DRIVER = textwrap.dedent(
    """\
    import sys
    import grow
    import sitecustomize as agent

    aware = {aware}
    rounds = {rounds}
    for i in range(1, rounds + 1):
        grow.fill(300)
        stop = agent.checkpoint(i * 300, last=i == rounds)
        if aware and stop:
            break
    """
)


def run_driver(kill_in=120.0, prior="100", rounds=6, aware=True, capture="heap,alloc", extra=None, keep=None):
    """Runs a driver of `rounds` rounds; returns (rows, files, process, directory of the capture)."""
    with tempfile.TemporaryDirectory() as tmp:
        project = os.path.realpath(os.path.join(tmp, "project"))
        os.makedirs(project)
        with open(os.path.join(project, "grow.py"), "w", encoding="utf-8") as fh:
            fh.write(GROW)
        script = os.path.join(project, "drive.py")
        with open(script, "w", encoding="utf-8") as fh:
            fh.write(DRIVER.format(aware=aware, rounds=rounds))
        env = {k: v for k, v in os.environ.items() if not k.startswith("DLA_")}
        out = os.path.join(tmp, "out.jsonl")
        env.update(
            PYTHONPATH=HERE + os.pathsep + project,
            PYTHONDONTWRITEBYTECODE="1",
            DLA_HARNESS_OUT=out,
            DLA_CAPTURE=capture,
            DLA_CAPTURE_DIR=os.path.join(tmp, "cap"),
            DLA_CAPTURE_DUMPS="4",
            DLA_PROJECT=project,
            DLA_WARMUP="1",
            DLA_ROUNDS=str(rounds - 1),
            DLA_HEAP_SECS="60",
            DLA_TRACEMALLOC_FRAMES="1",
        )
        if kill_in is not None:
            env["DLA_KILL_AT"] = str(time.time() + kill_in)
        if prior is not None:
            env["DLA_PROBE_PRIOR_SECS"] = prior
        env.update(extra or {})
        done = subprocess.run([sys.executable, script], cwd=project, env=env, capture_output=True, text=True, timeout=300)
        rows = []
        if os.path.exists(out):
            with open(out, encoding="utf-8") as fh:
                rows = [json.loads(line) for line in fh if '"phase"' in line]
        rows = [r for r in rows if r.get("phase") == "checkpoint"]
        files = {}
        cap = os.path.join(tmp, "cap")
        for root, _dirs, names in os.walk(cap):
            for name in names:
                path = os.path.join(root, name)
                with open(path, "rb") as fh:
                    files[name] = fh.read()
        if keep is not None:
            keep.append(done)
        return rows, files, done


def retention(files):
    names = sorted(n for n in files if n.endswith(".retain.json"))
    return [(n, json.loads(files[n])) for n in names]


class Forecast(unittest.TestCase):
    def agent(self):
        agent = load_agent()
        agent._deadline_on = lambda: True
        agent._traced = lambda: None
        return agent

    def test_the_heap_size_goes_with_the_dearest_block_reading(self):
        agent = self.agent()
        agent._traced = lambda: (100, 100)
        agent._deadline_note("block", 5.0)
        agent._traced = lambda: (1000, 1000)
        agent._deadline_note("block", 1.0)  # cheaper, and taken at a bigger heap
        self.assertEqual(agent._deadline["block"], 5.0)
        self.assertEqual(agent._deadline["traced"], 100)
        agent._traced = lambda: (400, 400)
        self.assertEqual(agent._scale(), 4.0)

    def test_the_probe_part_of_an_ordinary_checkpoint_has_no_instance_floor(self):
        agent = self.agent()
        os.environ["DLA_INSTANCE_SECS"] = "10"
        self.addCleanup(os.environ.pop, "DLA_INSTANCE_SECS", None)
        agent._instance_specs_cache = []
        self.assertAlmostEqual(agent._part("probe"), 2.0 * agent._DEADLINE_MARGIN)
        self.assertAlmostEqual(agent._probe_need(), 2.0 * agent._DEADLINE_MARGIN)
        agent._instance_specs_cache = [("P1", "m", "C", "a")]
        # An ordinary checkpoint keeps the measured reading; the last one counts the instance step
        # at its most (the reads, then the shared walk time).
        self.assertAlmostEqual(agent._part("probe"), 2.0 * agent._DEADLINE_MARGIN)
        self.assertAlmostEqual(agent._probe_need(), 20.0 * agent._DEADLINE_MARGIN)

    def test_a_cheap_instance_read_does_not_keep_back_the_whole_ceiling(self):
        agent = self.agent()
        os.environ["DLA_INSTANCE_SECS"] = "10"
        self.addCleanup(os.environ.pop, "DLA_INSTANCE_SECS", None)
        agent._instance_specs_cache = [("P1", "m", "C", "a")]
        margin = agent._DEADLINE_MARGIN
        # Nothing read yet: the ceiling.
        self.assertAlmostEqual(agent._probe_need(), 20.0 * margin)
        # A read that took 0.5 s: a few times that, not 20 s.
        agent._deadline_note("instance", 0.5)
        self.assertAlmostEqual(agent._probe_need(), 2.0 * margin)
        # A dear read is still capped by the ceiling.
        agent._deadline_note("instance", 30.0)
        self.assertAlmostEqual(agent._probe_need(), 20.0 * margin)


class ShouldStop(unittest.TestCase):
    def test_the_stop_rule_is_a_table(self):
        agent = load_agent()

        stop = agent._should_stop
        # left, this_cost, round_secs, final_need, seq, planned_last
        need = 10 + 1.25 * 4 + 30  # this cost + 1.25 rounds + the last checkpoint = 45
        self.assertFalse(stop(1, 10, 4, 30, 1, False), "the first checkpoint never stops")
        self.assertFalse(stop(1, 10, 4, 30, 2, True), "a planned last checkpoint never stops")
        self.assertFalse(stop(need + 0.1, 10, 4, 30, 2, False), "just over: it goes on")
        self.assertTrue(stop(need - 0.1, 10, 4, 30, 2, False), "just under: it stops")
        # A dearer round raises the bar.
        self.assertTrue(stop(need + 0.1, 10, 6, 30, 2, False))


class ForcedFinal(unittest.TestCase):
    def test_a_forced_final_takes_the_retention_record_before_the_kill(self):
        rows, files, done = run_driver()
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(len(rows), 2, [r.get("x") for r in rows])
        self.assertNotIn("series_end", rows[0])
        end = rows[-1]
        self.assertTrue(end["last"], end)
        self.assertEqual(end["series_end"]["why"], "deadline")
        self.assertEqual(end["series_end"]["round"], 2)
        self.assertEqual(end["series_end"]["planned"], 6)
        found = retention(files)
        self.assertEqual(len(found), 1, sorted(files))
        walk = found[0][1]["walk"]
        self.assertEqual(walk["bound_why"], "deadline")
        self.assertEqual(walk["bound_secs"], 10.0)
        # The walk had the base of the first checkpoint: the line that grew is named.
        self.assertTrue(any(s["blocks_first"] is not None for s in found[0][1]["sites"]), found[0][1]["sites"])
        # The captures that did not fit are named, and the retention record was taken first.
        notes = end["limitations"]
        self.assertTrue(any("allocation profile of the last round was not taken" in n for n in notes), notes)

    def test_the_final_never_stops_at_the_first_checkpoint(self):
        rows, files, done = run_driver(kill_in=1.0)
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertNotIn("series_end", rows[0], rows[0].keys())
        self.assertFalse(rows[0].get("last"))
        self.assertEqual(rows[-1]["series_end"]["round"], 2)
        self.assertEqual(len(rows), 2)

    def test_a_small_run_never_stops_early_and_without_a_kill_time_nothing_changes(self):
        # (a) no DLA_KILL_AT: every round is written, none carries a stop, and the walk keeps its bound.
        rows, files, done = run_driver(kill_in=None, prior=None)
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(len(rows), 6)
        self.assertFalse(any("series_end" in r for r in rows))
        walk = retention(files)[0][1]["walk"]
        self.assertEqual(walk["bound_secs"], 60.0)
        self.assertNotIn("bound_why", walk)
        # The retention walk is the first capture of the last record.
        kinds = [c["kind"] for c in rows[-1]["captures"]]
        self.assertEqual(kinds[0], "heap", kinds)
        self.assertIn("alloc", kinds)
        # (b) a kill 600 s away and tiny costs: the rule never fires.
        rows, files, done = run_driver(kill_in=600.0, prior=None)
        self.assertEqual(len(rows), 6)
        self.assertFalse(any("series_end" in r for r in rows))
        self.assertTrue(rows[-1].get("last") or rows[-1].get("captures"), rows[-1].keys())
        self.assertNotIn("bound_why", retention(files)[0][1]["walk"])

    def test_an_old_driver_that_ignores_the_stop_keeps_the_record(self):
        rows, files, done = run_driver(aware=False)
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(len(rows), 2, "no record is written after the stop")
        found = retention(files)
        self.assertEqual(len(found), 1, sorted(files))
        again, files2, _ = run_driver(aware=True)
        # The record of the aware driver is the same one: the stop ended its series at the same round.
        self.assertEqual(sorted(files2), sorted(files))
        self.assertEqual(len(retention(files2)), 1)


class ProbeStepNearTheKill(unittest.TestCase):
    """The probe step of a checkpoint cannot take the row with it: the instance index (one C-level
    pass that cannot be stopped) is skipped when no time is left, and an instance read stops before the
    kill instead of running to its own deadline."""

    TARGET = {"kind": "py-instance", "module": "synth_kill", "qualname": "Box", "attr": "items"}

    def setUp(self):
        self.agent = load_agent()
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        path = os.path.join(self.tmp.name, "probes.json")
        spec = {"id": "P1", "target": self.TARGET}
        with open(path, "w", encoding="utf-8") as fh:
            json.dump([spec], fh)
        os.environ["DLA_HARNESS_PROBES"] = path
        self.addCleanup(os.environ.pop, "DLA_HARNESS_PROBES", None)
        import types

        self.mod = types.ModuleType("synth_kill")
        exec("class Box:\n    def __init__(self):\n        self.items = {}\n", self.mod.__dict__)
        sys.modules["synth_kill"] = self.mod
        self.addCleanup(sys.modules.pop, "synth_kill", None)
        self.agent._deadline_on = lambda: True

    def test_the_last_checkpoint_skips_the_index_when_no_time_is_left(self):
        agent = self.agent
        agent.kill_left = lambda: 3.0  # the instance step needs 25 s at least
        agent._traced = lambda: None
        built = []
        real = agent._instance_index
        agent._instance_index = lambda *a, **k: (built.append(1), real(*a, **k))[1]
        box = self.mod.Box()
        rec = agent._build("checkpoint", 1, True)
        self.assertEqual(built, [], "the index was built with no time for it")
        self.assertTrue(any(x.startswith("instance probes were not read at this checkpoint") for x in rec["limitations"]), rec["limitations"])
        probe = rec["probes"][0]
        self.assertTrue(probe["error"].startswith("instance index not built at this point"), probe)
        self.assertIn("phase", rec, "the row is written")
        del box

    def test_the_index_is_built_when_the_time_left_holds_the_probe_step(self):
        agent = self.agent
        agent.kill_left = lambda: 3000.0
        agent._traced = lambda: None
        box = self.mod.Box()
        box.items[1] = 1
        rec = agent._build("checkpoint", 1, True)
        self.assertEqual(rec["probes"][0]["size"], 1.0, rec["probes"])
        self.assertFalse([x for x in rec["limitations"] if "were not read at this checkpoint" in x])
        del box

    def test_the_instance_read_stops_before_the_kill(self):
        agent = self.agent
        agent.kill_left = lambda: agent._DEADLINE_SLACK + 0.2  # 0.2 s before the stop point
        agent._INSTANCE_CHUNK = 1
        real = agent._read_instance_attr

        def slow(obj, names):
            time.sleep(0.02)
            return real(obj, names)

        agent._read_instance_attr = slow
        boxes = [self.mod.Box() for _ in range(40)]  # 0.8 s to read them all
        lims = []
        index = agent._instance_index(__import__("gc").get_objects(), lims)
        out = agent._probes(lims, index)
        rec = out[0]
        self.assertIsNone(rec["size"], "a partial sum is never written")
        self.assertTrue(rec["partial"])
        self.assertTrue(rec["error"].startswith("partial read: instance read stopped"), rec["error"])
        self.assertLess(int(rec["error"].split(": ")[2].split(" of ")[0]), 40, rec["error"])
        del boxes


class FallbackProbeStepNearTheKill(ProbeStepNearTheKill):
    """The same guards when the only instance probe is a dotted py-attr path (`Box.items`) that is read
    from the live instances because the class holds no value for it: it needs the instance index too."""

    TARGET = {"kind": "py-attr", "module": "synth_kill", "qualname": "Box.items"}

    def test_the_spec_is_a_fallback_one(self):
        self.assertEqual(self.agent._instance_specs(), [])
        self.assertEqual(len(self.agent._probed_fallbacks()), 1)

    def test_the_forecast_of_the_last_checkpoint_holds_the_instance_step(self):
        agent = self.agent
        os.environ["DLA_INSTANCE_SECS"] = "10"
        self.addCleanup(os.environ.pop, "DLA_INSTANCE_SECS", None)
        self.assertAlmostEqual(agent._probe_need(), 20.0 * agent._DEADLINE_MARGIN)


class AtomicWrite(unittest.TestCase):
    def test_a_write_that_does_not_finish_leaves_no_file_with_the_name(self):
        agent = load_agent()

        with tempfile.TemporaryDirectory() as tmp:
            path = os.path.join(tmp, "py-1.retain.json")
            real = os.replace

            def boom(*_a):
                raise OSError("killed before the rename")

            os.replace = boom
            try:
                with self.assertRaises(OSError):
                    agent._write_json(path, {"dla_pyretain": 1, "walk": {}})
            finally:
                os.replace = real
            self.assertFalse(os.path.exists(path))
            self.assertEqual(os.listdir(tmp), [], "a write that failed removes its half file too")
            agent._write_json(path, {"dla_pyretain": 1, "walk": {}})
            self.assertTrue(os.path.exists(path))
            self.assertEqual(os.listdir(tmp), ["py-1.retain.json"], "a normal write leaves no .tmp")


if __name__ == "__main__":
    unittest.main()
