"""Tests of a module the workload loaded under another name (a dotted-suffix alias such as
`src.pkg.store` for `pkg.store`): the probe reads every loaded copy and never imports.

    python3 -m unittest discover -s harness/python -p 'test_agent_*.py'
"""

import gc
import importlib
import json
import os
import sys
import tempfile
import time
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))

STORE = """
_CACHE = {}
class Registry:
    shared = {}
    def __init__(self):
        self._entries = {}
def fill(n):
    for i in range(n):
        _CACHE[i] = i
        Registry.shared[i] = i
"""


def load_agent():
    import importlib.util

    spec = importlib.util.spec_from_file_location("dla_agent_alias", os.path.join(HERE, "sitecustomize.py"))
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


class Alias(unittest.TestCase):
    def setUp(self):
        self.agent = load_agent()
        self.tmp = tempfile.TemporaryDirectory()
        root = self.tmp.name
        os.makedirs(os.path.join(root, "src", "pkg"))
        open(os.path.join(root, "src", "pkg", "__init__.py"), "w").close()
        with open(os.path.join(root, "src", "pkg", "store.py"), "w") as fh:
            fh.write(STORE)
        sys.path.insert(0, root)
        sys.path.insert(1, os.path.join(root, "src"))
        self.keep = list(sys.modules)
        self.addCleanup(self.cleanup)

    def cleanup(self):
        for name in list(sys.modules):
            if name not in self.keep:
                sys.modules.pop(name, None)
        sys.path[:] = [p for p in sys.path if not p.startswith(self.tmp.name)]
        self.tmp.cleanup()

    def probe(self, specs):
        path = os.path.join(self.tmp.name, "probes.json")
        with open(path, "w") as fh:
            json.dump(specs, fh)
        os.environ["DLA_HARNESS_PROBES"] = path
        self.addCleanup(os.environ.pop, "DLA_HARNESS_PROBES", None)
        lims = []
        self.agent._instance_specs_cache = None
        instances = self.agent._instance_index(gc.get_objects(), lims)
        return self.agent._probes(lims, instances), lims

    GLOBAL = [{"id": "P1", "target": {"kind": "py-global", "module": "pkg.store", "name": "_CACHE"}}]
    ATTR = [{"id": "P2", "target": {"kind": "py-attr", "module": "pkg.store", "qualname": "Registry.shared"}}]

    def test_a_module_loaded_only_as_src_dot_name_is_read(self):
        alias = importlib.import_module("src.pkg.store")
        alias.fill(5)
        for specs in (self.GLOBAL, self.ATTR):
            recs, lims = self.probe(specs)
            self.assertEqual([r["size"] for r in recs if r["error"] is None], [5.0], lims)
        self.assertFalse([x for x in lims if "not loaded" in x], lims)
        self.assertIn("probe pkg.store.Registry.shared: ok", lims)
        self.assertTrue([x for x in lims if "src.pkg.store" in x and "same code" in x], lims)

    def test_both_names_loaded_are_summed_and_said(self):
        alias = importlib.import_module("src.pkg.store")
        plain = importlib.import_module("pkg.store")
        alias.fill(5)
        plain.fill(3)
        recs, lims = self.probe(self.GLOBAL)
        self.assertEqual(recs[0]["size"], 8.0, recs)
        self.assertTrue([x for x in lims if "2 names" in x and "separate" not in x and "own state" in x], lims)

    def test_an_instance_probe_finds_the_class_in_the_alias(self):
        alias = importlib.import_module("src.pkg.store")
        keep = [alias.Registry() for _ in range(3)]
        for i, r in enumerate(keep):
            r._entries.update({j: j for j in range(i + 1)})
        spec = [{"id": "P3", "target": {"kind": "py-instance", "module": "pkg.store", "qualname": "Registry", "attr": "_entries"}}]
        recs, lims = self.probe(spec)
        self.assertEqual(recs[0]["size"], 6.0, recs)
        self.assertEqual(recs[0]["error"], None, recs)

    def test_a_module_loaded_under_no_name_keeps_the_old_record(self):
        recs, lims = self.probe(self.GLOBAL)
        self.assertTrue(recs[0]["error"] and "not loaded" in recs[0]["error"], recs)
        self.assertNotIn("pkg.store", sys.modules)  # a probe never imports
        self.assertNotIn("src.pkg.store", sys.modules)

    def test_an_unrelated_module_with_the_same_last_name_is_not_a_copy(self):
        os.makedirs(os.path.join(self.tmp.name, "other"))
        open(os.path.join(self.tmp.name, "other", "__init__.py"), "w").close()
        with open(os.path.join(self.tmp.name, "other", "store.py"), "w") as fh:
            fh.write(STORE)
        other = importlib.import_module("other.store")
        other.fill(40)
        single = [{"id": "P4", "target": {"kind": "py-module", "module": "store"}}]
        for specs in (self.GLOBAL, single):
            recs, lims = self.probe(specs)
            self.assertFalse([r for r in recs if r["error"] is None], recs)
            self.assertFalse([x for x in lims if "other.store" in x], lims)

    def test_a_copy_that_cannot_be_read_makes_the_sum_partial(self):
        a = {"id": "P", "name": "x", "path": "p", "size": 5.0, "reachable": 5.0, "bytes": 9.0, "error": None}
        b = dict(a, size=None, reachable=None, bytes=None)
        got = self.agent._merge_records([a, b])
        self.assertEqual(got["size"], 5.0)
        self.assertTrue(got["error"] and got["error"].startswith("walk stopped"), got)
        self.assertEqual(self.agent._holder_status("p", got).split(": ")[1], self.agent._PARTIAL_MARK)


if __name__ == "__main__":
    unittest.main()
