"""The connected-pair recipe of `references/python.md`, run on a synthetic project: a holder on a session
object (a table of pending replies that a server which drops them never empties) is reached only while
the two ends are connected. A driver builds the pair once in `setup` (one daemon thread that owns an
event loop), sends one request per unit and keeps the pair open to the last checkpoint: the instance probe
reads the one live session and its sum grows with the units. A driver that makes a pair in every unit
(`asyncio.run` per unit) never has a session alive at a checkpoint, and the sum does not scale.

Run with the interpreter that runs the targets, from any directory:

    python3 -m unittest discover -s harness/python -p 'test_agent_*.py'

Each case starts a fresh interpreter with the agent first on PYTHONPATH, as `dla harness run` does.
"""

import json
import os
import subprocess
import sys
import tempfile
import textwrap
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))

PKG = textwrap.dedent(
    """\
    import asyncio


    class Session:
        def __init__(self, to_server, from_server):
            self.to_server = to_server
            self.from_server = from_server
            self.pending = {}

        async def request(self, key):
            reply = asyncio.get_running_loop().create_future()
            self.pending[key] = reply  # a reply that never comes keeps its entry
            await self.to_server.put(key)
            return await reply


    async def serve(inbox, outbox):
        while True:
            await inbox.get()  # the server drops every reply


    class connected:
        \"\"\"The two ends over two in-memory queues: `async with connected() as session`.\"\"\"

        async def __aenter__(self):
            inbox, outbox = asyncio.Queue(), asyncio.Queue()
            self.task = asyncio.ensure_future(serve(inbox, outbox))
            return Session(inbox, outbox)

        async def __aexit__(self, *exc):
            self.task.cancel()
    """
)

# The recipe: one daemon thread owns the loop; the coroutine that enters `connected()` waits on a stop event
# (enter and exit in one task); each unit sends through `run_coroutine_threadsafe` and catches the timeout.
POSITIVE = textwrap.dedent(
    """\
    import asyncio
    import concurrent.futures
    import threading

    import pkg
    import sitecustomize as agent

    CLOSE_IN_UNIT = False  # the mistake: closing the pair inside the unit
    state = {}


    def setup():
        loop = asyncio.new_event_loop()
        threading.Thread(target=loop.run_forever, daemon=True).start()
        ready = threading.Event()

        async def hold():
            async with pkg.connected() as session:
                state["session"] = session
                state["stop"] = asyncio.Event()
                ready.set()
                await state["stop"].wait()

        state["loop"] = loop
        state["holder"] = asyncio.run_coroutine_threadsafe(hold(), loop)
        assert ready.wait(10)


    def unit(i):
        try:
            asyncio.run_coroutine_threadsafe(state["session"].request(i), state["loop"]).result(0.01)
        except concurrent.futures.TimeoutError:
            pass  # the server never replies
        if CLOSE_IN_UNIT:
            state["loop"].call_soon_threadsafe(state["stop"].set)
            state["holder"].result(5)
            state["session"] = None


    setup()
    done = 0
    for upto in (10, 30):
        while done < upto:
            done += 1
            unit(done)
            if CLOSE_IN_UNIT:
                setup()  # a pair for the next unit
        agent.checkpoint(done, last=upto == 30)
    """
)

NEGATIVE = textwrap.dedent(
    """\
    import asyncio

    import pkg
    import sitecustomize as agent


    async def one(i):
        async with pkg.connected() as session:
            try:
                await asyncio.wait_for(session.request(i), 0.01)
            except (asyncio.TimeoutError, TimeoutError):
                pass
            return session


    SESSIONS = []
    done = 0
    for upto in (10, 30):
        while done < upto:
            done += 1
            asyncio.run(one(done))  # a pair made and dropped in every unit (the session is not kept)
        agent.checkpoint(done, last=upto == 30)
    """
)


def run_driver(driver):
    """Runs the driver in a child; returns the probe records of its checkpoint rows."""
    with tempfile.TemporaryDirectory() as tmp:
        project = os.path.realpath(os.path.join(tmp, "project"))
        os.makedirs(os.path.join(project, "pkg"))
        with open(os.path.join(project, "pkg", "__init__.py"), "w", encoding="utf-8") as fh:
            fh.write(PKG)
        script = os.path.join(project, "drive.py")
        with open(script, "w", encoding="utf-8") as fh:
            fh.write(driver)
        probes = os.path.join(tmp, "probes.json")
        with open(probes, "w", encoding="utf-8") as fh:
            json.dump([{"id": "P1", "target": {"kind": "py-instance", "module": "pkg", "qualname": "Session", "attr": "pending"}}], fh)
        env = {k: v for k, v in os.environ.items() if not k.startswith("DLA_")}
        out = os.path.join(tmp, "out.jsonl")
        env.update(
            PYTHONPATH=HERE + os.pathsep + project,
            PYTHONDONTWRITEBYTECODE="1",
            DLA_HARNESS_OUT=out,
            DLA_PROJECT=project,
            DLA_HARNESS_PROBES=probes,
        )
        done = subprocess.run([sys.executable, script], cwd=project, env=env, capture_output=True, text=True, timeout=120)
        rows = []
        if os.path.exists(out):
            with open(out, encoding="utf-8") as fh:
                rows = [json.loads(line) for line in fh if '"phase"' in line]
        rows = [r for r in rows if r.get("phase") == "checkpoint"]
        return [r["probes"][0] for r in rows], done


class Pair(unittest.TestCase):
    def test_a_pair_kept_open_gives_one_live_session_and_a_growing_sum(self):
        probes, done = run_driver(POSITIVE)
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(len(probes), 2, probes)
        for rec in probes:
            self.assertEqual(rec["instances"], 1.0, rec)
            self.assertIsNone(rec["error"], rec)
        self.assertEqual(probes[0]["size"], 10.0, probes)
        self.assertEqual(probes[1]["size"], 30.0, "the sum grows with the units")

    def test_a_pair_made_in_every_unit_is_gone_at_the_checkpoint_and_the_sum_does_not_scale(self):
        probes, done = run_driver(NEGATIVE)
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(len(probes), 2, probes)
        for rec in probes:
            self.assertTrue(rec["size"] is None or rec["size"] <= 1.0, rec)
            self.assertTrue(rec["instances"] is None or rec["instances"] <= 1.0, rec)


if __name__ == "__main__":
    unittest.main()
