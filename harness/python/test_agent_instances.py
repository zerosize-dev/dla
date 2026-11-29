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


def agent_start(agent):
    """What the agent's start does about frozen objects, which these tests do not run (`_init`): the
    count the interpreter keeps of its own (some builds keep a few hundred objects frozen and put them
    back at each collection after gc.unfreeze) is read before any probed module is loaded."""
    gc.unfreeze()
    gc.collect()
    agent._freeze_baseline()


class Holder(unittest.TestCase):
    def setUp(self):
        self.agent = load_agent()
        agent_start(self.agent)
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

    def test_instances_that_hold_the_field_through_a_property_make_the_sum_partial(self):
        # A subclass keeps the field behind a property: the probe never runs it, so those instances are
        # left out. The sum of the plain ones may show growth, but it must say it is partial.
        exec(
            "class Wrapped(Cache):\n"
            "    def __init__(self):\n"
            "        self._hidden = {}\n"
            "    @property\n"
            "    def items(self):\n"
            "        return self._hidden\n",
            self.mod.__dict__,
        )
        gc.unfreeze()
        plain, wrapped = self.mod.Cache(), self.mod.Wrapped()
        plain.items[1] = 1
        wrapped._hidden.update({k: k for k in range(50)})
        rec, lims = self.read()
        self.assertEqual(rec["size"], 1.0, "the property instance is not read")
        found = self.partial(lims)
        self.assertEqual(len(found), 1, lims)
        self.assertIn("property or descriptor", found[0])
        # Every instance behind a property: nothing is written, with its own error and no partial note.
        del plain
        gc.collect()
        rec, lims = self.read()
        self.assertIsNone(rec["size"])
        self.assertIn("property or descriptor", rec["error"])
        self.assertEqual(self.partial(lims), [])
        del wrapped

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


SYNTH = """
import dataclasses
import typing


class Model:
    # A base that moves an annotated field to the instances: the class keeps no value for it.
    def __init_subclass__(cls):
        # `cls.__annotations__` (not the class dictionary): Python 3.14 makes the annotations on demand.
        for name in list(cls.__annotations__):
            if name in cls.__dict__:
                delattr(cls, name)

    def __init__(self):
        self.rows = {}


class Item(Model):
    rows: dict = {}


class Slotted:
    __slots__ = ("rows",)

    def __init__(self):
        self.rows = {}


@dataclasses.dataclass
class Plain:
    rows: list = dataclasses.field(default_factory=list)


class Cache:
    shared = {}

    def __init__(self):
        self.x = 1


class Meta(type):
    pool = {}


class Pooled(metaclass=Meta):
    pass


@dataclasses.dataclass
class Hdr:
    headers: typing.Optional[dict] = None


class Rec:
    def __init__(self, name="", blob=b"", count=0):
        self.name = name
        self.blob = blob
        self.count = count


class LongStr(str):
    def __len__(self):
        return 99


class Outer:
    pass


class Lazy:
    # Plain class, annotated, with a None default: on 3.14 the annotations are made on demand, so the
    # class dictionary holds only a function for them until something reads `__annotations__`.
    rows: dict | None = None

    def __init__(self):
        self.rows = {}
"""


class Fallback(unittest.TestCase):
    """A dotted `py-attr` whose class does not hold the name as a value is read from the live
    instances; a freeze before any instance existed hides nothing."""

    def setUp(self):
        import json
        import tempfile

        self.agent = load_agent()
        agent_start(self.agent)
        self.mod = types.ModuleType("synth_pkg")
        exec(SYNTH, self.mod.__dict__)
        sys.modules["synth_pkg"] = self.mod
        self.addCleanup(sys.modules.pop, "synth_pkg", None)
        self.addCleanup(gc.unfreeze)
        gc.unfreeze()
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.probes = os.path.join(self.tmp.name, "probes.json")
        self.json = json
        self.real_freeze, self.real_unfreeze = gc.freeze, gc.unfreeze
        self.addCleanup(self._restore_gc)

    def _restore_gc(self):
        gc.freeze, gc.unfreeze = self.real_freeze, self.real_unfreeze

    def specs(self, *items):
        """Writes probes.json: `(kind, qualname)` pairs of the module `synth_pkg`."""
        specs = [{"id": f"P{i}", "target": {"kind": kind, "module": "synth_pkg", "qualname": qual, **({"attr": attr} if attr else {})}} for i, (kind, qual, attr) in enumerate(items, 1)]
        with open(self.probes, "w", encoding="utf-8") as fh:
            self.json.dump(specs, fh)
        os.environ["DLA_HARNESS_PROBES"] = self.probes
        self.addCleanup(os.environ.pop, "DLA_HARNESS_PROBES", None)
        self.agent._instance_specs_cache = None
        self.agent._fallback_specs_cache = None

    def read(self):
        """One checkpoint's probe step: `(records, limitations)`."""
        lims = []
        index = self.agent._instance_index(gc.get_objects(), lims)
        out = self.agent._probes(lims, index)
        return {r["name"]: r for r in out}, lims

    def said(self, lims, path):
        return [x for x in lims if x.startswith(f"probe {path}: ")]

    # ---- tests 1 to 6: the read

    def test_a_field_a_base_class_moved_to_the_instances_is_read_from_them(self):
        self.specs(("py-attr", "Item.rows", None))
        items = [self.mod.Item() for _ in range(3)]
        for n, item in enumerate(items, 1):
            item.rows.update({k: k for k in range(n)})
        recs, lims = self.read()
        rec = recs["Item.rows"]
        self.assertEqual(rec["size"], 6.0, rec)  # the three instances hold 1, 2 and 3 entries
        self.assertEqual(rec["instances"], 3.0)
        self.assertFalse([x for x in lims if "attribute path failed" in x], lims)
        del items

    def test_slots_and_a_default_factory_read_the_same_way_and_a_class_value_reads_through_the_class(self):
        self.specs(("py-attr", "Slotted.rows", None), ("py-attr", "Plain.rows", None), ("py-attr", "Cache.shared", None))
        a, b, c = self.mod.Slotted(), self.mod.Plain(), self.mod.Cache()
        a.rows[1] = 1
        b.rows.extend([1, 2])
        self.mod.Cache.shared[7] = 7
        recs, lims = self.read()
        self.assertEqual(recs["Slotted.rows"]["size"], 1.0, recs)
        self.assertEqual(recs["Slotted.rows"]["instances"], 1.0)
        self.assertEqual(recs["Plain.rows"]["size"], 2.0, recs)
        self.assertEqual(recs["Plain.rows"]["instances"], 1.0)
        # A class that holds the value is read through the class: no instance column, an `ok` status.
        self.assertEqual(recs["Cache.shared"]["size"], 1)
        self.assertNotIn("instances", recs["Cache.shared"])
        self.assertEqual(self.said(lims, "synth_pkg.Cache.shared"), ["probe synth_pkg.Cache.shared: ok"])
        del a, b, c

    def test_a_value_the_metaclass_holds_reads_through_the_class(self):
        # The class dictionaries do not hold `pool`, but `Pooled.pool` finds it on the metaclass: a
        # class read, not an instance read (an instance never sees a metaclass attribute).
        self.specs(("py-attr", "Pooled.pool", None))
        self.mod.Meta.pool.update({1: 1, 2: 2})
        recs, lims = self.read()
        rec = recs["Pooled.pool"]
        self.assertEqual(rec["size"], 2, rec)
        self.assertNotIn("instances", rec)
        self.assertEqual(self.said(lims, "synth_pkg.Pooled.pool"), ["probe synth_pkg.Pooled.pool: ok"])

    def test_an_annotated_name_the_class_keeps_as_none_is_read_from_the_instances(self):
        self.specs(("py-attr", "Hdr.headers", None))
        a, b = self.mod.Hdr(), self.mod.Hdr()
        a.headers = {"x": 1, "y": 2}
        b.headers = {"z": 3}
        recs, lims = self.read()
        rec = recs["Hdr.headers"]
        self.assertEqual(rec["size"], 3.0, rec)
        self.assertEqual(rec["instances"], 2.0)
        a.headers["w"] = 4
        recs, _lims = self.read()
        self.assertEqual(recs["Hdr.headers"]["size"], 4.0, "the growth is read")
        del a, b

    def test_a_plain_annotated_none_default_is_read_from_the_instances_with_lazy_annotations_too(self):
        self.specs(("py-attr", "Lazy.rows", None))
        a, b = self.mod.Lazy(), self.mod.Lazy()
        a.rows.update({1: 1, 2: 2})
        b.rows[3] = 3
        recs, lims = self.read()
        self.assertEqual(recs["Lazy.rows"]["size"], 3.0, recs)
        self.assertEqual(recs["Lazy.rows"]["instances"], 2.0)
        # The class dictionary of 3.14 holds only a function that makes the annotations (stubbed here, so
        # every interpreter runs the case): its presence counts, and the function is not run.
        ran = []
        stub = type("Stub", (), {"rows": None, "__annotate_func__": lambda *args: ran.append(1) or {}})
        self.assertTrue(self.agent._declares_on_instances(stub, "rows"))
        self.assertEqual(ran, [])
        plain = type("PlainNone", (), {"rows": None})
        self.assertFalse(self.agent._declares_on_instances(plain, "rows"), "no annotation: the class value")
        del a, b

    def test_the_source_of_a_reading_that_changes_between_checkpoints_is_a_partial_read(self):
        self.specs(("py-attr", "Item.rows", None))
        item = self.mod.Item()
        item.rows[1] = 1
        recs, lims = self.read()
        self.assertEqual(recs["Item.rows"]["instances"], 1.0)
        self.assertFalse([x for x in lims if "source of the reading changed" in x], lims)
        self.mod.Item.rows = {1: 1, 2: 2, 3: 3}  # the class holds a value now
        recs, lims = self.read()
        self.assertEqual(recs["Item.rows"]["size"], 3, "the class value is read")
        flip = [x for x in lims if x.startswith("probe synth_pkg.Item.rows: partial read: the source of the reading changed")]
        self.assertEqual(len(flip), 1, lims)
        self.assertTrue(recs["Item.rows"]["partial"], "no flat reading is written across two sources")
        del item

    def test_a_middle_part_that_fails_keeps_attribute_path_failed(self):
        self.specs(("py-attr", "Outer.Missing.field", None))
        self.mod.Outer()
        recs, lims = self.read()
        self.assertEqual(recs, {}, "no record: the path failed")
        failed = self.said(lims, "synth_pkg.Outer.Missing.field")
        self.assertEqual(len(failed), 1, lims)
        self.assertIn("attribute path failed at 'Missing'", failed[0])

    def test_text_and_bytes_fields_are_sized_and_a_number_is_not(self):
        agent = self.agent
        a, b = self.mod.Rec("abc", b"1234"), self.mod.Rec("de", b"12")

        def one(attr):
            lims = []
            index = agent._instance_index(gc.get_objects(), lims)
            return agent._instance_record("P1", "synth_pkg", "Rec", attr, index, time.monotonic() + 30, lims), lims

        self.specs(("py-instance", "Rec", "name"))
        rec, _ = one("name")
        self.assertEqual(rec["size"], 5.0, rec)
        a.name += "xx"
        rec, _ = one("name")
        self.assertEqual(rec["size"], 7.0, "a growing text is a growing sum")
        rec, _ = one("blob")
        self.assertEqual(rec["size"], 6.0, rec)
        a.name = self.mod.LongStr("ab")  # its own __len__ says 99: the probe reads str.__len__
        rec, _ = one("name")
        self.assertEqual(rec["size"], 4.0, rec)
        rec, _ = one("count")
        self.assertIsNone(rec["size"])
        self.assertIn("not a built-in container", rec["error"])
        del a, b

    # ---- tests 7 to 12: the freeze rule

    def instance_path(self):
        return "synth_pkg.Cache.items"

    def wrapped(self):
        """The agent's gc.freeze wrapper, installed; returns (the wrapped freeze, the C function)."""
        self.agent._install_gc_freeze()
        return gc.freeze, self.real_freeze

    def cache_specs(self):
        exec("class Box:\n    def __init__(self):\n        self.items = {}\n", self.mod.__dict__)
        self.specs(("py-instance", "Box", "items"))
        return "synth_pkg.Box.items"

    def test_a_freeze_notes_the_instances_of_a_fallback_path_too(self):
        # A dotted py-attr path read from instances (no py-instance spec at all) is hidden by a freeze
        # like a py-instance one: the wrapper counts its class, and the read says so.
        self.specs(("py-attr", "Item.rows", None))
        path = "synth_pkg.Item.rows"
        self.assertEqual(self.agent._instance_specs(), [], "only a fallback spec")
        freeze, _c = self.wrapped()
        gc.unfreeze()
        gc.collect()
        none_alive = self.mod.Item()
        del none_alive
        gc.collect()
        freeze()  # no instance alive: nothing is hidden
        self.assertEqual(self.agent._freeze["hid"], {})
        first = self.mod.Item()
        freeze()  # `first` is frozen now
        self.assertEqual(self.agent._freeze["hid"], {path: 1})
        recs, lims = self.read()
        self.assertTrue(recs["Item.rows"].get("partial"), recs)
        self.assertIn("partial read", recs["Item.rows"]["error"])
        self.assertEqual(len(self.said(lims, path)), 1, lims)
        self.assertIn("partial read: objects are frozen (gc.freeze)", self.said(lims, path)[0])
        # An unfrozen instance alongside: the sum is written, never flat without the note.
        second = self.mod.Item()
        second.rows[1] = 1
        recs, lims = self.read()
        self.assertEqual(recs["Item.rows"]["size"], 1.0, recs)
        self.assertEqual(len(self.said(lims, path)), 1, lims)
        self.assertIn("partial read", self.said(lims, path)[0])
        del first, second

    def test_a_freeze_before_any_instance_existed_hides_nothing(self):
        path = self.cache_specs()
        freeze, _c = self.wrapped()
        freeze()  # no instance of the class exists yet
        box = self.mod.Box()
        box.items.update({1: 1, 2: 2})
        recs, lims = self.read()
        self.assertEqual(recs["Box.items"]["size"], 2.0, recs)
        self.assertEqual(self.said(lims, path), [], lims)
        self.assertFalse(self.agent._instance_state[path]["tainted"])
        self.assertFalse([x for x in lims if "objects are frozen (gc.freeze)" in x], lims)
        # With no instance built the probe says there is none, not that the read is partial.
        del box
        gc.collect()
        recs, lims = self.read()
        self.assertTrue(recs["Box.items"]["error"].startswith("no live instance of synth_pkg.Box"), recs)
        self.assertFalse(recs["Box.items"].get("partial"))

    def test_a_freeze_with_an_instance_alive_makes_the_read_partial_and_growth_is_still_counted(self):
        path = self.cache_specs()
        freeze, _c = self.wrapped()
        first = self.mod.Box()
        freeze()  # `first` is frozen now
        second = self.mod.Box()
        second.items[1] = 1
        recs, lims = self.read()
        self.assertEqual(recs["Box.items"]["size"], 1.0)
        self.assertEqual(len(self.said(lims, path)), 1, lims)
        self.assertIn("partial read: objects are frozen (gc.freeze)", self.said(lims, path)[0])
        second.items[2] = 2
        recs, lims = self.read()
        self.assertEqual(recs["Box.items"]["size"], 2.0, "growth is counted, never read as flat")
        self.assertEqual(len(self.said(lims, path)), 1, lims)
        del first, second

    def test_a_scan_that_fails_hides_the_path(self):
        path = self.cache_specs()
        freeze, _c = self.wrapped()
        box = self.mod.Box()
        box.items[1] = 1
        agent = self.agent
        real_gc = agent.gc

        class Broken:
            def __getattr__(self, name):
                return getattr(real_gc, name)

            def get_objects(self, *args):
                raise RuntimeError("no objects")

        agent.gc = Broken()
        try:
            freeze()
        finally:
            agent.gc = real_gc
        self.assertTrue(agent._freeze["unknown"])
        recs, lims = self.read()
        self.assertEqual(len(self.said(lims, path)), 1, lims)
        self.assertIn("partial read", self.said(lims, path)[0])
        del box

    def test_another_live_thread_at_a_freeze_call_hides_the_path_but_an_agent_thread_does_not(self):
        self.cache_specs()
        agent = self.agent
        self.mod.Box()  # a class that is loaded: the thread rule is looked at
        real = agent.threading
        me = real.current_thread()

        class Fake:
            def __init__(self, name):
                self.name = name

        class Threads:
            def __init__(self, others):
                self.others = others

            def __getattr__(self, name):
                return getattr(real, name)

            def enumerate(self):
                return [me] + self.others

        agent.threading = Threads([Fake("dla-tick")])
        try:
            agent._note_freeze_instances()
            self.assertFalse(agent._freeze["unknown"], "the agent's own thread is not a doubt")
            agent.threading = Threads([Fake("worker-1")])
            agent._note_freeze_instances()
            self.assertTrue(agent._freeze["unknown"])
        finally:
            agent.threading = real

    def test_a_freeze_the_wrapper_did_not_see_is_found_and_so_is_one_after_the_count_fell(self):
        path = self.cache_specs()
        freeze, c_freeze = self.wrapped()
        agent = self.agent
        # (1) A freeze through the original function, with an instance alive.
        box = self.mod.Box()
        box.items[1] = 1
        c_freeze()
        recs, lims = self.read()
        self.assertTrue(agent._freeze["unknown"])
        self.assertEqual(len(self.said(lims, path)), 1, lims)
        del box
        gc.unfreeze()
        recs, lims = self.read()
        self.assertFalse(agent._freeze["unknown"], "everything unfrozen: nothing is in doubt")
        # (2) A wrapped freeze, then the frozen objects die and the count falls, then an unwrapped freeze
        # that brings it back up to below where the wrapper left it: the ratchet still sees the rise.
        junk = [[] for _ in range(1000)]
        freeze()
        top = agent._freeze_count()
        recs, lims = self.read()  # the checkpoint after the wrapped freeze
        del junk
        gc.collect()
        recs, lims = self.read()  # the count fell: the ratchet lowers `covered`
        low = agent._freeze_count()
        self.assertLess(low, top - 500)
        box = self.mod.Box()
        box.items[1] = 1
        more = [[] for _ in range(500)]
        c_freeze()
        now = agent._freeze_count()
        self.assertTrue(low < now <= top, (low, now, top))
        recs, lims = self.read()
        self.assertTrue(agent._freeze["unknown"], "a rise above what the wrapper saw, though below its first count")
        self.assertEqual(len(self.said(lims, path)), 1, lims)
        del box, more

    def test_unfreezing_everything_clears_what_the_freeze_calls_noted(self):
        path = self.cache_specs()
        freeze, c_freeze = self.wrapped()
        agent = self.agent
        box = self.mod.Box()
        freeze()
        self.assertEqual(agent._freeze["hid"], {path: 1})
        junk = [[] for _ in range(50)]
        c_freeze()  # a freeze the wrapper did not see
        self.read()
        self.assertTrue(agent._freeze["unknown"])
        gc.unfreeze()
        recs, lims = self.read()  # nothing is frozen: everything is scanned again
        self.assertEqual(agent._freeze["hid"], {})
        self.assertFalse(agent._freeze["unknown"])
        del junk
        del box
        gc.collect()
        freeze()  # no instance alive now
        late = self.mod.Box()
        late.items[1] = 1
        recs, lims = self.read()
        self.assertEqual(recs["Box.items"]["size"], 1.0)
        self.assertEqual(self.said(lims, path), [], "the old note does not hide a later instance")
        del late


class FreezeFloor(unittest.TestCase):
    """Objects frozen before the agent started, while no probed module was loaded, cannot be instances
    of a probed class (a class exists before its instances): they hide nothing, also when they come
    back at a collection after gc.unfreeze (as some interpreter builds do with objects of their own)."""

    def setUp(self):
        gc.unfreeze()
        self.addCleanup(gc.unfreeze)
        self.agent = load_agent()
        self.agent._instance_specs_cache = [("P1", "synth_pkg", "Cache", "items")]
        self.agent._fallback_specs_cache = []
        self.agent._instance_state.clear()
        self.real_freeze, self.real_unfreeze = gc.freeze, gc.unfreeze
        self.addCleanup(self._restore_gc)

    def _restore_gc(self):
        gc.freeze, gc.unfreeze = self.real_freeze, self.real_unfreeze

    def load_pkg(self):
        mod = types.ModuleType("synth_pkg")
        exec("class Cache:\n    def __init__(self):\n        self.items = {}\n", mod.__dict__)
        sys.modules["synth_pkg"] = mod
        self.addCleanup(sys.modules.pop, "synth_pkg", None)
        return mod

    def read(self):
        lims = []
        index = self.agent._instance_index(gc.get_objects(), lims)
        rec = self.agent._instance_record("P1", "synth_pkg", "Cache", "items", index, time.monotonic() + 30, lims)
        return rec, [x for x in lims if x.startswith("probe synth_pkg.Cache.items: partial read")]

    def test_a_freeze_before_the_start_with_no_probed_module_loaded_hides_nothing(self):
        junk = [[] for _ in range(20)]
        self.real_freeze()  # before the agent's start: the probed module is not loaded yet
        self.agent._freeze_baseline()
        self.assertGreater(self.agent._freeze["base"], 0)
        mod = self.load_pkg()
        c = mod.Cache()
        c.items.update({1: 1, 2: 2})
        rec, partial = self.read()
        self.assertEqual(rec["size"], 2.0, rec)
        self.assertEqual(partial, [])
        del c
        gc.collect()
        rec, partial = self.read()
        self.assertTrue(rec["error"].startswith("no live instance of synth_pkg.Cache"), rec)
        self.assertFalse(rec.get("partial"), rec)
        del junk

    def test_with_a_probed_module_loaded_at_the_start_the_count_is_no_floor(self):
        mod = self.load_pkg()
        a = mod.Cache()
        self.real_freeze()  # `a` is frozen: the class existed
        self.agent._freeze_baseline()
        self.assertEqual(self.agent._freeze["base"], 0)
        rec, partial = self.read()
        self.assertTrue(rec.get("partial"), rec)
        self.assertEqual(len(partial), 1)
        del a

    def test_the_count_back_at_the_floor_after_an_unfreeze_hides_nothing(self):
        # The interpreter's own frozen objects come back at the collection after gc.unfreeze on some
        # builds: a fixed count stands for them here, so the test does not depend on the build.
        from unittest import mock

        with mock.patch.object(gc, "get_freeze_count", return_value=375):
            self.agent._freeze_baseline()
            self.agent._install_gc_freeze()
            self.assertEqual(self.agent._freeze["base"], 375)
            mod = self.load_pkg()
            c = mod.Cache()
            c.items[1] = 1
            gc.unfreeze()  # the wrapper: what it covered is 0 now
            rec, partial = self.read()
            self.assertEqual(rec["size"], 1.0, rec)
            self.assertEqual(partial, [])
            self.assertFalse(self.agent._freeze["unknown"])
        del c


if __name__ == "__main__":
    unittest.main()
