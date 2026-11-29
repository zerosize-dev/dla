"""Tests of the instance probe of the agent: a sum that left instances out is marked `partial read`
(the trend never reads such a sum as flat), a value of the empty kind is not an unsized one, the walk
of the values has a clock, and the probes count in the forecast of the last checkpoint.

Run with the interpreter that runs the targets, from any directory:

    python3 -m unittest discover -s harness/python -p 'test_agent_*.py'
"""

import gc
import os
import sys
import time
import types
import unittest
import weakref

HERE = os.path.dirname(os.path.abspath(__file__))


def load_agent():
    import importlib.util

    spec = importlib.util.spec_from_file_location("dla_agent_instances", os.path.join(HERE, "sitecustomize.py"))
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


class Holder(unittest.TestCase):
    def setUp(self):
        self.agent = load_agent()
        self.mod = types.ModuleType("synth_pkg")
        exec("class Cache:\n    def __init__(self):\n        self.items = {}\n", self.mod.__dict__)
        sys.modules["synth_pkg"] = self.mod
        self.agent._instance_specs_cache = [("P1", "synth_pkg", "Cache", "items")]
        self.agent._instance_state.clear()
        self.addCleanup(sys.modules.pop, "synth_pkg", None)
        self.addCleanup(gc.unfreeze)

    def read(self):
        lims = []
        index = self.agent._instance_index(gc.get_objects(), lims)
        rec = self.agent._instance_record("P1", "synth_pkg", "Cache", "items", index, time.monotonic() + 30, lims)
        return rec, lims

    def partial(self, lims):
        return [x for x in lims if x.startswith("probe synth_pkg.Cache.items: partial read")]

    def test_a_sum_read_while_instances_are_frozen_says_partial_read_and_still_has_its_sum(self):
        a = self.mod.Cache()
        gc.collect()
        gc.freeze()  # `a` is now invisible to the scan
        b = self.mod.Cache()
        b.items.update({1: 1, 2: 2})
        rec, lims = self.read()
        self.assertEqual(rec["size"], 2.0, "the sum of the instances it can see stays, for its growth")
        self.assertEqual(len(self.partial(lims)), 1, lims)
        self.assertIn("objects are frozen (gc.freeze)", self.partial(lims)[0])
        del a, b

    def test_every_instance_frozen_is_a_partial_read_not_a_missing_instance(self):
        a = self.mod.Cache()
        gc.collect()
        gc.freeze()
        rec, lims = self.read()
        self.assertTrue(rec["error"].startswith("partial read"), rec["error"])
        self.assertNotIn("no live instance of ", rec["error"])
        del a

    def test_a_sum_with_no_frozen_object_has_no_partial_line(self):
        gc.unfreeze()
        a = self.mod.Cache()
        a.items[1] = 1
        rec, lims = self.read()
        self.assertEqual(rec["size"], 1.0)
        self.assertEqual(self.partial(lims), [])
        del a

    def test_an_instance_with_a_value_of_another_kind_makes_the_sum_partial_but_none_does_not(self):
        gc.unfreeze()
        a, b, c = self.mod.Cache(), self.mod.Cache(), self.mod.Cache()
        a.items[1] = 1
        b.items = weakref.WeakValueDictionary()  # a container the probe does not size
        c.items = None  # an empty slot
        rec, lims = self.read()
        self.assertEqual(rec["size"], 1.0)
        found = self.partial(lims)
        self.assertEqual(len(found), 1, lims)
        self.assertIn("not a built-in container", found[0])
        # With only the None instance, the sum is not partial: nothing is written, and it says why.
        del a, b
        gc.collect()
        rec, lims = self.read()
        self.assertIsNone(rec["size"])
        self.assertEqual(self.partial(lims), [])
        self.assertIn("None", rec["error"])
        del c

    def test_the_walk_of_the_values_stops_at_its_clock(self):
        agent = self.agent
        big = [[i] for i in range(5000)]
        count, _bytes, cut = agent.walk(big, deadline=time.monotonic() - 1.0)
        self.assertTrue(cut)
        self.assertLess(count, 5000)
        count, _bytes, cut = agent.walk(big, deadline=time.monotonic() + 60)
        self.assertFalse(cut)

    def test_the_clock_of_the_walk_is_read_for_skipped_objects_too(self):
        # One list held 5000 times: after the first visit every pop is a skipped, seen object.
        agent = self.agent
        shared = []
        root = [shared] * 5000
        real = time.monotonic
        calls = []

        def counting():
            calls.append(1)
            return real()

        agent.time = types.SimpleNamespace(monotonic=counting)
        count, _bytes, cut = agent.walk(root, deadline=real() + 60)
        self.assertFalse(cut)
        self.assertLess(count, 10)
        self.assertGreaterEqual(len(calls), 10, "the clock was read only %d times" % len(calls))

    def test_the_instance_step_of_a_checkpoint_is_the_sum_of_all_its_probes(self):
        import json
        import tempfile

        agent = self.agent
        agent._deadline_on = lambda: True

        def slow(probe_id, *args, **kwargs):
            time.sleep(0.05)
            if probe_id == "P3":
                raise RuntimeError("boom")  # a probe that raised took its time too
            return {"id": probe_id, "size": 1.0, "error": None}

        agent._instance_record = slow
        with tempfile.TemporaryDirectory() as tmp:
            path = os.path.join(tmp, "probes.json")
            specs = [
                {"id": f"P{i}", "target": {"kind": "py-instance", "module": "synth_pkg", "qualname": "Cache", "attr": "items"}}
                for i in (1, 2, 3)
            ]
            with open(path, "w", encoding="utf-8") as fh:
                json.dump(specs, fh)
            os.environ["DLA_HARNESS_PROBES"] = path
            self.addCleanup(os.environ.pop, "DLA_HARNESS_PROBES", None)
            agent._probes([], instances={})
        # The dearest single read is 0.05 s; the step is all three together.
        self.assertGreaterEqual(agent._deadline["instance"], 0.14)

    def test_a_module_walk_stopped_at_the_deadline_is_a_partial_read_not_a_failed_path(self):
        import json
        import tempfile

        agent = self.agent
        self.mod.TABLE = {i: [i] for i in range(50)}
        with tempfile.TemporaryDirectory() as tmp:
            path = os.path.join(tmp, "probes.json")
            with open(path, "w", encoding="utf-8") as fh:
                json.dump([{"id": "P2", "target": {"kind": "py-module", "module": "synth_pkg"}}], fh)
            os.environ["DLA_HARNESS_PROBES"] = path
            self.addCleanup(os.environ.pop, "DLA_HARNESS_PROBES", None)
            agent._PROBE_DEADLINE_S = -1.0  # the clock is already spent
            lims = []
            agent._probes(lims)
        said = [x for x in lims if x.startswith("probe synth_pkg: ")]
        self.assertEqual(len(said), 1, lims)
        self.assertTrue(said[0].startswith("probe synth_pkg: partial read: "), said)
        self.assertNotIn("attribute path failed", said[0])

    def test_a_module_walk_cut_after_a_container_was_read_is_still_a_partial_read(self):
        import json
        import tempfile

        agent = self.agent
        exec("A = {1: [1]}\nB = {2: [2]}\n", self.mod.__dict__)
        real = agent._record

        def slow(*args, **kwargs):
            time.sleep(0.3)
            return real(*args, **kwargs)

        agent._record = slow
        agent._PROBE_DEADLINE_S = 0.2
        with tempfile.TemporaryDirectory() as tmp:
            path = os.path.join(tmp, "probes.json")
            with open(path, "w", encoding="utf-8") as fh:
                json.dump([{"id": "P2", "target": {"kind": "py-module", "module": "synth_pkg"}}], fh)
            os.environ["DLA_HARNESS_PROBES"] = path
            self.addCleanup(os.environ.pop, "DLA_HARNESS_PROBES", None)
            lims = []
            out = agent._probes(lims)
        self.assertTrue(out, "a container was read before the cut")
        said = [x for x in lims if x.startswith("probe synth_pkg: ")]
        self.assertEqual(len(said), 1, lims)
        self.assertTrue(said[0].startswith("probe synth_pkg: partial read: "), said)

    def test_a_module_container_whose_walk_hit_the_object_cap_is_a_partial_read_not_ok(self):
        import json
        import tempfile

        agent = self.agent
        self.mod.BIG = {i: [i] for i in range(200)}
        agent._MAX_OBJECTS = 20
        with tempfile.TemporaryDirectory() as tmp:
            path = os.path.join(tmp, "probes.json")
            with open(path, "w", encoding="utf-8") as fh:
                json.dump([{"id": "P2", "target": {"kind": "py-module", "module": "synth_pkg"}}], fh)
            os.environ["DLA_HARNESS_PROBES"] = path
            self.addCleanup(os.environ.pop, "DLA_HARNESS_PROBES", None)
            lims = []
            agent._probes(lims)
        said = [x for x in lims if x.startswith("probe synth_pkg: ")]
        self.assertEqual(len(said), 1, lims)
        self.assertTrue(said[0].startswith("probe synth_pkg: partial read: walk truncated"), said)

    def _probe_with_faulty_record(self, exc):
        import json
        import tempfile

        agent = self.agent
        exec("A = {1: [1]}\n", self.mod.__dict__)

        def boom(*args, **kwargs):
            raise exc

        agent._record = boom
        with tempfile.TemporaryDirectory() as tmp:
            path = os.path.join(tmp, "probes.json")
            with open(path, "w", encoding="utf-8") as fh:
                json.dump([{"id": "P3", "target": {"kind": "py-global", "module": "synth_pkg", "name": "A"}}], fh)
            os.environ["DLA_HARNESS_PROBES"] = path
            self.addCleanup(os.environ.pop, "DLA_HARNESS_PROBES", None)
            lims = []
            agent._probes(lims)
        return [x for x in lims if x.startswith("probe synth_pkg.A: ")]

    def test_a_read_fault_that_is_not_a_failed_path_does_not_say_attribute_path_failed(self):
        said = self._probe_with_faulty_record(TypeError("odd value"))
        self.assertEqual(len(said), 1, said)
        self.assertTrue(said[0].startswith("probe synth_pkg.A: could not read the field: TypeError"), said)
        self.assertNotIn("attribute path failed", said[0])

    def test_a_resource_limit_during_a_probe_read_is_a_partial_read(self):
        said = self._probe_with_faulty_record(MemoryError())
        self.assertEqual(len(said), 1, said)
        self.assertTrue(said[0].startswith("probe synth_pkg.A: partial read: MemoryError"), said)

    def test_a_module_read_to_the_end_is_ok_though_the_clock_passed_the_deadline_after_it(self):
        import json
        import tempfile

        agent = self.agent
        exec("A = {1: [1]}\n", self.mod.__dict__)
        real = agent._record

        def slow(*args, **kwargs):
            time.sleep(0.3)  # the last name is read, then the deadline is past
            return real(*args, **kwargs)

        agent._record = slow
        agent._PROBE_DEADLINE_S = 0.2
        with tempfile.TemporaryDirectory() as tmp:
            path = os.path.join(tmp, "probes.json")
            with open(path, "w", encoding="utf-8") as fh:
                json.dump([{"id": "P2", "target": {"kind": "py-module", "module": "synth_pkg"}}], fh)
            os.environ["DLA_HARNESS_PROBES"] = path
            self.addCleanup(os.environ.pop, "DLA_HARNESS_PROBES", None)
            lims = []
            agent._probes(lims)
        said = [x for x in lims if x.startswith("probe synth_pkg: ")]
        self.assertEqual(said, ["probe synth_pkg: ok"], lims)

    def test_the_walks_of_all_instance_probes_share_one_budget(self):
        agent = self.agent
        a = self.mod.Cache()
        a.items.update({1: [1], 2: [2]})
        lims = []
        index = agent._instance_index(gc.get_objects(), lims)
        rec = agent._instance_record("P1", "synth_pkg", "Cache", "items", index, time.monotonic() + 30, lims, time.monotonic() - 1.0)
        self.assertEqual(rec["size"], 2.0, "the sum is read")
        self.assertIsNone(rec["reachable"])
        self.assertIn("walk stopped at the deadline", rec["error"])
        del a

    def _probe_global_with_cap(self, cap):
        import json
        import tempfile

        agent = self.agent
        self.mod.BIG = {i: [i] for i in range(50)}
        agent._MAX_OBJECTS = cap
        with tempfile.TemporaryDirectory() as tmp:
            path = os.path.join(tmp, "probes.json")
            with open(path, "w", encoding="utf-8") as fh:
                json.dump([{"id": "P4", "target": {"kind": "py-global", "module": "synth_pkg", "name": "BIG"}}], fh)
            os.environ["DLA_HARNESS_PROBES"] = path
            self.addCleanup(os.environ.pop, "DLA_HARNESS_PROBES", None)
            lims = []
            out = agent._probes(lims)
        return out, [x for x in lims if x.startswith("probe synth_pkg.BIG: ")]

    def test_a_global_whose_walk_hit_the_object_cap_says_partial_read_never_ok(self):
        out, said = self._probe_global_with_cap(20)
        self.assertEqual(out[0]["size"], 50, "the length of the holder is still read")
        self.assertTrue(out[0]["error"].startswith("walk truncated"), out[0])
        self.assertEqual(len(said), 1, said)
        self.assertTrue(said[0].startswith("probe synth_pkg.BIG: partial read: walk truncated"), said)

    def test_a_global_read_to_the_end_is_ok(self):
        _out, said = self._probe_global_with_cap(1_000_000)
        self.assertEqual(said, ["probe synth_pkg.BIG: ok"])

    def test_a_class_made_inside_a_function_cannot_be_found_at_module_level_and_says_so(self):
        agent = self.agent
        exec("def make():\n    class Local:\n        pass\n    return Local\n", self.mod.__dict__)
        lims = []
        index = agent._instance_index(gc.get_objects(), lims)
        rec = agent._instance_record("P1", "synth_pkg", "make.<locals>.Local", "items", index, time.monotonic() + 30, lims)
        self.assertTrue(rec["error"].startswith("attribute path failed: class make.<locals>.Local of synth_pkg cannot be found at module level"), rec["error"])

    def test_an_instance_probe_keeps_the_forecast_of_an_ordinary_checkpoint_near_the_one_without(self):
        agent = self.agent
        agent._deadline_on = lambda: True
        agent._traced = lambda: None
        os.environ["DLA_INSTANCE_SECS"] = "10"
        self.addCleanup(os.environ.pop, "DLA_INSTANCE_SECS", None)
        agent._instance_specs_cache = []
        without = agent.reserve_secs(20)
        ckpt_without = agent._ckpt_cost()
        agent._instance_specs_cache = [("P1", "synth_pkg", "Cache", "items")]
        with_spec = agent.reserve_secs(20)
        # Only the last checkpoint reads the most instances: 19 ordinary ones do not take the floor.
        self.assertEqual(agent._ckpt_cost(), ckpt_without)
        floor = 2.0 * 10.0 * agent._DEADLINE_MARGIN
        self.assertLess(with_spec - without, floor, (without, with_spec))
        # The last checkpoint counts the read time and the shared walk time of the instance step.
        self.assertGreaterEqual(agent._steps_need(False), floor)

    def test_the_probe_forecast_counts_the_instance_index(self):
        agent = self.agent
        real = agent._instance_index

        def slow(*args, **kwargs):
            time.sleep(0.3)
            return real(*args, **kwargs)

        agent._instance_index = slow
        agent._CAPTURE_ON = True
        os.environ["DLA_KILL_AT"] = str(time.time() + 1000)
        self.addCleanup(os.environ.pop, "DLA_KILL_AT", None)
        agent._build("checkpoint", 1, False)
        self.assertGreaterEqual(agent._deadline["probe"], 0.3)


if __name__ == "__main__":
    unittest.main()
