"""Tests of the detector pass of the agent (`DLA_DETECT=1`, set by the runner for the detector pass of a
Python run): each unclosed object prints one line on stderr that names the project line that made it,

    ResourceWarning: <kind> made at <file>:<line>
    ResourceWarning: <kind> made at <file>:<line> (alive at exit)
    ResourceWarning: <kind> made at no project frame (<why>)

so the runner can site a hit where the object was made, not in the library that freed it.

Run with the interpreter that runs the targets, from any directory:

    python3 -m unittest discover -s harness/python -p 'test_agent_*.py'

Each case starts a fresh interpreter (tracemalloc and the warning filters are process-wide), with the
agent first on PYTHONPATH and `PYTHONWARNINGS=error::ResourceWarning`, as the detector pass runs.
"""

import os
import re
import subprocess
import sys
import tempfile
import textwrap
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))

LIB = textwrap.dedent(
    """\
    import os


    def open_stream():
        return open(os.devnull)


    def deep(n):
        if n == 0:
            return open(os.devnull)
        return deep(n - 1)
    """
)

HIT = re.compile(r"^ResourceWarning: (?P<kind>[^\n]*?) made at (?P<where>.*?)(?P<exit> \(alive at exit\))?$")


def run_case(files, main, env_extra=None):
    """Runs `main` (a script in the project) with `files` (name -> text, in the project) and the
    library module `libmod` outside it. Returns (the hit lines of stderr, stderr, the process)."""
    with tempfile.TemporaryDirectory() as tmp:
        project = os.path.realpath(os.path.join(tmp, "project"))
        library = os.path.realpath(os.path.join(tmp, "library"))
        os.makedirs(os.path.join(project, "pkg"))
        os.makedirs(library)
        with open(os.path.join(library, "libmod.py"), "w", encoding="utf-8") as fh:
            fh.write(LIB)
        with open(os.path.join(project, "pkg", "__init__.py"), "w", encoding="utf-8") as fh:
            fh.write("")
        for name, text in files.items():
            with open(os.path.join(project, name), "w", encoding="utf-8") as fh:
                fh.write(text)
        script = os.path.join(project, "main.py")
        with open(script, "w", encoding="utf-8") as fh:
            fh.write(main)
        env = {k: v for k, v in os.environ.items() if not k.startswith("DLA_")}
        env.update(
            PYTHONPATH=os.pathsep.join([HERE, library, project]),
            PYTHONDONTWRITEBYTECODE="1",
            PYTHONWARNINGS="error::ResourceWarning",
            DLA_HARNESS_OUT=os.path.join(tmp, "out.jsonl"),
            DLA_PROJECT=project,
            DLA_DETECT="1",
        )
        env.update(env_extra or {})
        done = subprocess.run([sys.executable, script], cwd=project, env=env, capture_output=True, text=True, timeout=120)
        hits = [line for line in done.stderr.splitlines() if line.startswith("ResourceWarning: ") and " made at " in line]
        return hits, done.stderr, done


def line_of(text, needle):
    for number, line in enumerate(text.splitlines(), 1):
        if needle in line:
            return number
    raise AssertionError(needle)


class Detect(unittest.TestCase):
    def test_a_hit_names_the_project_line_that_made_the_object_not_the_library(self):
        app = textwrap.dedent(
            """\
            import gc
            import libmod


            def make():
                f = libmod.open_stream()  # MADE
                del f
                gc.collect()
            """
        )
        hits, err, done = run_case({"pkg/app.py": app}, "from pkg import app\napp.make()\n")
        self.assertEqual(done.returncode, 0, err)
        line = line_of(app, "# MADE")
        self.assertEqual(hits, [f"ResourceWarning: unclosed file made at pkg/app.py:{line}"], err)
        self.assertNotIn("libmod", "\n".join(hits))
        self.assertNotIn("(alive at exit)", hits[0])

    def test_the_detector_pass_keeps_ten_frames_unless_the_frames_variable_says_otherwise(self):
        probe = "import tracemalloc\nprint('FRAMES', tracemalloc.get_traceback_limit())\n"
        _hits, err, done = run_case({}, probe)
        self.assertIn("FRAMES 10", done.stdout, err)
        _hits, err, done = run_case({}, probe, {"DLA_TRACEMALLOC_FRAMES": "3"})
        self.assertIn("FRAMES 3", done.stdout, err)

    def test_a_hit_that_cannot_be_traced_to_the_project_says_why_and_holds_no_path_and_line(self):
        app = textwrap.dedent(
            """\
            import gc
            import libmod


            def make():
                f = libmod.deep(14)
                del f
                gc.collect()
            """
        )
        hits, err, done = run_case({"pkg/app.py": app}, "from pkg import app\napp.make()\n")
        self.assertEqual(done.returncode, 0, err)
        self.assertEqual(hits, ["ResourceWarning: unclosed file made at no project frame (frames cut at 10)"], err)
        self.assertIsNone(re.search(r"[\w./-]+\.\w{1,4}:\d+", hits[0]), "no path and line")

    def test_a_hit_with_no_allocation_traceback_says_so(self):
        # The object was made before tracing could see it: the interpreter's own file object, closed late.
        main = "import os, gc, tracemalloc\ntracemalloc.stop()\nf = open(os.devnull)\ntracemalloc.start(10)\ndel f\ngc.collect()\n"
        hits, err, done = run_case({}, main)
        self.assertEqual(hits, ["ResourceWarning: unclosed file made at no project frame (no allocation traceback)"], err)

    def test_at_most_twenty_lines_a_site_and_fifty_sites(self):
        loop = textwrap.dedent(
            """\
            import gc
            import libmod


            def make():
                for _ in range(50):
                    f = libmod.open_stream()  # SAME SITE
                    del f
                gc.collect()
            """
        )
        hits, err, done = run_case({"pkg/loop.py": loop}, "from pkg import loop\nloop.make()\n")
        self.assertEqual(len(hits), 20, err)
        many = "import gc\nimport libmod\n\n\ndef make():\n" + "".join(f"    f = libmod.open_stream()\n    del f\n" for _ in range(60)) + "    gc.collect()\n"
        hits, err, done = run_case({"pkg/many.py": many}, "from pkg import many\nmany.make()\n")
        self.assertEqual(len(hits), 50, err)
        self.assertEqual(len(set(hits)), 50, "each of the fifty keys prints once")

    def test_collected_sites_past_the_cap_do_not_hide_an_object_held_until_the_exit(self):
        # The held object is the only hit that stays a lead: the 50 keys of the collected hits must not
        # use up its key. Each kind says once when it reached its cap.
        many = (
            "import gc\nimport libmod\n\n\ndef make():\n"
            + "".join("    f = libmod.open_stream()\n    del f\n" for _ in range(60))
            + "    gc.collect()\n"
        )
        main = "from pkg import many\nmany.make()\nimport libmod\nKEEP = libmod.open_stream()  # HELD\n"
        hits, err, done = run_case({"pkg/many.py": many}, main)
        held = [h for h in hits if h.endswith("(alive at exit)")]
        self.assertEqual(held, [f"ResourceWarning: unclosed file made at main.py:{line_of(main, '# HELD')} (alive at exit)"], err)
        self.assertEqual(len(hits) - len(held), 50, "the collected hits are capped on their own")
        said = [line for line in err.splitlines() if line.startswith("dla agent: detector lines")]
        self.assertEqual(len(said), 1, err)
        self.assertIn("collected", said[0])
        self.assertNotIn("ResourceWarning", said[0], "the runner reads every line with that word as a hit")

    def test_an_object_held_until_the_exit_says_so_and_one_that_was_collected_does_not(self):
        held = "import libmod\nKEEP = libmod.open_stream()  # HELD\n"
        hits, err, done = run_case({}, held)
        self.assertEqual(done.returncode, 0, err)
        self.assertEqual(hits, [f"ResourceWarning: unclosed file made at main.py:{line_of(held, '# HELD')} (alive at exit)"], err)
        dropped = "import gc\nimport libmod\nf = libmod.open_stream()  # DROPPED\ndel f\ngc.collect()\n"
        hits, err, done = run_case({}, dropped)
        self.assertEqual(hits, [f"ResourceWarning: unclosed file made at main.py:{line_of(dropped, '# DROPPED')}"], err)

    def test_a_run_that_is_not_the_detector_pass_prints_no_line(self):
        app = "import gc\nimport libmod\nf = libmod.open_stream()\ndel f\ngc.collect()\n"
        hits, err, done = run_case({}, app, {"DLA_DETECT": "0"})
        self.assertEqual(hits, [], err)


if __name__ == "__main__":
    unittest.main()
