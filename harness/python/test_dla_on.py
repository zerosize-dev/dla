"""The thread helper of the Python loop driver: dla_on(where, fn) runs a task on the threads
`where` names, waits for it, re-raises its error and counts tasks, threads and reused threads."""

import os
import re
import threading
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))


def load_block():
    """The DLA-CHOICE block of the template, run as its own module namespace."""
    with open(os.path.join(HERE, "dla_harness.py"), encoding="utf-8") as f:
        text = f.read()
    block = re.search(r"# DLA-CHOICE-BEGIN\n(.*?)# DLA-CHOICE-END", text, re.S).group(1)
    ns = {"__name__": "dla_choice_block"}
    exec(compile(block, "dla_harness.py", "exec"), ns)
    return ns


class DlaOnTest(unittest.TestCase):
    def setUp(self):
        self.ns = load_block()
        self.on = self.ns["dla_on"]

    def counts(self):
        s = self.ns["_ON_STATS"]
        return s["tasks"], len(self.ns["_ON_SEEN"]), s["reused"]

    def test_pool_reuses_at_most_four_threads(self):
        ids = []
        for _ in range(20):
            self.on("pool", lambda: ids.append(threading.get_ident()))
        tasks, distinct, reused = self.counts()
        self.assertEqual(tasks, 20)
        self.assertLessEqual(distinct, 4)
        self.assertGreaterEqual(distinct, 2)
        self.assertGreaterEqual(reused, 16)
        self.assertNotIn(threading.get_ident(), ids)

    def test_shared_is_the_pool_in_python(self):
        for _ in range(8):
            self.on("shared", lambda: None)
        tasks, distinct, reused = self.counts()
        self.assertEqual((tasks, distinct, reused), (8, 4, 4))

    def test_fresh_is_a_new_thread_every_time(self):
        for _ in range(20):
            self.on("fresh", lambda: None)
        self.assertEqual(self.counts(), (20, 20, 0))

    def test_caller_is_one_thread(self):
        ids = []
        for _ in range(5):
            self.on("caller", lambda: ids.append(threading.get_ident()))
        self.assertEqual(set(ids), {threading.get_ident()})
        self.assertEqual(self.counts(), (5, 1, 4))

    def test_the_result_and_the_error_come_back(self):
        self.assertEqual(self.on("pool", lambda: 7), 7)

        def boom():
            raise KeyError("x")

        for where in ("caller", "pool", "fresh"):
            with self.assertRaises(KeyError):
                self.on(where, boom)
        self.assertEqual(self.counts()[0], 4)

    def test_an_unknown_place_is_refused(self):
        with self.assertRaises(ValueError):
            self.on("elsewhere", lambda: None)
        self.assertEqual(self.counts()[0], 0)

    def test_the_note_has_the_counts_and_is_absent_without_tasks(self):
        self.assertIsNone(self.ns["_threads_note"]())
        for _ in range(12):
            self.on("pool", lambda: None)
        self.assertEqual(
            self.ns["_threads_note"](), "the units ran 12 tasks on 4 threads, 8 on a reused thread"
        )


if __name__ == "__main__":
    unittest.main()
