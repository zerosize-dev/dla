"""DLA loop driver. One process, one checkpoint record per round (x = units completed).

Fill the two DLA-HOOK bodies below and nothing else; keep the loop as it is.

Keys: DLA_KEY_MODE=fresh uses key = i (every unit sees a new key); DLA_KEY_MODE=repeated uses
key = i % repeat (a bounded key space). Rounds: DLA_WARMUP warm-up rounds, then DLA_ROUNDS
measured rounds of DLA_STEP units each (defaults are baked in at generation time).

Run from the scratch project root with the harness directory first on PYTHONPATH:

    PYTHONPATH=<harness dir>:. python <harness dir>/dla_harness.py
"""

import os
import sys
import time

import sitecustomize as dla  # the DLA agent; writes the checkpoint records

# A `src/` layout project that is not installed: its `src` directory is added to the END of sys.path, so
# an installed or editable copy of the project still wins and the code imports by its plain import path.
SRC_DIR = "@@DLA_SRC_DIR@@"
if SRC_DIR:
    _src = os.path.join(os.getcwd(), SRC_DIR)
    if os.path.isdir(_src) and _src not in sys.path:
        sys.path.append(_src)

STEP = int(os.environ.get("DLA_STEP") or "@@DLA_STEP@@")
WARMUP = int(os.environ.get("DLA_WARMUP") or "@@DLA_WARMUP@@")
ROUNDS = int(os.environ.get("DLA_ROUNDS") or "@@DLA_ROUNDS@@")
REPEAT = int(os.environ.get("DLA_REPEAT") or "@@DLA_REPEAT@@")
REPEATED = os.environ.get("DLA_KEY_MODE") == "repeated"

# Time limit of this process (seconds; `dla harness run` sets DLA_TIME_LIMIT_SECS from the harness
# timeout, 0 or unset = no fitting). The loop fits its rounds into it: once MIN_STEP units have run
# (inside the first round, so one slow round cannot outlast the limit before the first look) and
# after every round it knows the time per unit, and when the units left would not fit (margin: 15
# percent and 5 seconds for the final checkpoint and the exit; a capture run that has a kill time
# keeps the agent's forecast of the checkpoints left and of the last one instead) it lowers the step of the round in
# progress and of the rounds left, never below MIN_STEP. 10 units: with fewer, the per-round costs
# (the forced collection and the checkpoint) and the heap noise swamp a leak of one entry per
# unit. The x axis stays the cumulative unit count.
LIMIT_SECS = float(os.environ.get("DLA_TIME_LIMIT_SECS") or "0")
MIN_STEP = 10
_T0 = time.monotonic()

_state = {}


def _kill_budget(checkpoints_left):
    """Seconds the units may take before the kill, after the agent's forecast for the checkpoints left
    (the last one in full, with its retention record); None when the runner gave no kill time."""
    try:
        left = dla.kill_left()
        if left is None:
            return None
        return left - dla.reserve_secs(checkpoints_left)
    except BaseException:
        return None


def setup():
    """Build the objects under test once, before the first round."""
    # A target read from an instance attribute needs one live owner object at the checkpoints: build it in setup or keep it in the state the units share.
    # A target on an object that exists only while two ends are connected (a session, a connection, a transport): build the connected pair in setup the way the project's tests do, keep it open to the last checkpoint, send one request per unit. Async code: one daemon thread that owns an event loop (references/python.md, Connected pairs).
    # DLA-HOOK setup: import the project modules and construct the services/caches/pools the workload needs; keep them in _state (or module globals) for unit()
    raise NotImplementedError("DLA-HOOK setup has not been filled in")


# DLA-CHOICE-BEGIN
_CHOICE_N = [0, 0, 0, 0, 0, 0, 0, 0]  # the n of each slot seen so far: the radix of the later slots and the report


def dla_choice(key, slot, n):
    """Choice number `slot` of `n` options, from the digits of `key` in mixed radix.

    Deterministic, no allocation and no state beyond the n of each slot (8 slots): the
    combinations of the slots used in order 0, 1, 2, ... all occur within n0*n1*... keys and
    repeat evenly. Call it with the same n for a slot in every unit.
    """
    div = 1
    j = 0
    while j < slot and j < 8:
        div *= _CHOICE_N[j] or 1
        j += 1
    if slot < 8:
        _CHOICE_N[slot] = n
    return (key // div) % n


def _choices_note(done):
    slots = 0
    product = 1
    for n in _CHOICE_N:
        if n:
            slots += 1
            product *= n
    if slots == 0:
        return None
    took = min(product, done)
    more = f" (of {product} possible)" if product > took else ""
    return f"the units took {took} combinations of {slots} choices{more}"


import itertools as _itertools  # noqa: E402
import queue as _queue  # noqa: E402
import threading as _threading  # noqa: E402

_ON_POOL_SIZE = 4
_ON_LOCK = _threading.Lock()
_ON_LOCAL = _threading.local()
_ON_NUMBERS = _itertools.count(1)
_ON_SEEN = set()  # the numbers of the threads that ran a task (a number is never reused, a thread id can be)
_ON_STATS = {"tasks": 0, "reused": 0}
_ON_POOL = []
_ON_NEXT = [0]


def _on_record():
    num = getattr(_ON_LOCAL, "num", None)
    if num is None:
        num = next(_ON_NUMBERS)
        _ON_LOCAL.num = num
    with _ON_LOCK:
        _ON_STATS["tasks"] += 1
        if num in _ON_SEEN:
            _ON_STATS["reused"] += 1
        _ON_SEEN.add(num)


def _on_run(fn, out, done):
    try:
        _on_record()
        out.append((True, fn()))
    except BaseException as exc:
        out.append((False, exc))
    finally:
        done.set()


def _on_pool_worker(box):
    while True:
        box.get()()


def _on_pool_box():
    with _ON_LOCK:
        if not _ON_POOL:
            for _ in range(_ON_POOL_SIZE):
                box = _queue.SimpleQueue()
                _threading.Thread(target=_on_pool_worker, args=(box,), name="dla-on-pool", daemon=True).start()
                _ON_POOL.append(box)
        box = _ON_POOL[_ON_NEXT[0] % _ON_POOL_SIZE]
        _ON_NEXT[0] += 1
        return box


def dla_on(where, fn):
    """Run `fn()` on the threads `where` names, wait for it (the unit stays one unit) and return its
    result or re-raise its error. The tool counts the tasks and the threads they ran on.

    `where`: "caller" (this thread), "pool" (a fixed pool of 4 threads kept across units, used in
    turn), "shared" (the same as "pool" in Python), "fresh" (a new thread that ends, joined).
    """
    out = []
    done = _threading.Event()
    if where == "caller":
        _on_run(fn, out, done)
    elif where in ("pool", "shared"):
        _on_pool_box().put(lambda: _on_run(fn, out, done))
    elif where == "fresh":
        _threading.Thread(target=_on_run, args=(fn, out, done), name="dla-on-fresh", daemon=True).start()
    else:
        raise ValueError(f"dla_on: where is caller, pool, shared or fresh, not {where!r}")
    done.wait()
    ok, value = out[0]
    if not ok:
        raise value
    return value


def _threads_note():
    with _ON_LOCK:
        tasks, reused, distinct = _ON_STATS["tasks"], _ON_STATS["reused"], len(_ON_SEEN)
    if tasks == 0:
        return None
    return f"the units ran {tasks} tasks on {distinct} threads, {reused} on a reused thread"


# DLA-CHOICE-END


def unit(i, key):
    """One unit of work for `key` (i is the 1-based unit number)."""
    # Choices: `dla_choice(key, slot, n)` is choice number `slot` of `n` options, taken from the digits of `key` in mixed radix (all combinations of the slots occur within n1*n2*... keys).
    # Write the unit as choices (depth, which object gets the ending call, when intermediates are released, the order of releases, success or failure), not as one fixed sequence.
    # Targets kept per thread: run the unit's work through dla_on("caller" | "pool" | "shared" | "fresh", fn); the tool counts the tasks, the threads and the tasks on a reused thread.
    # Per-connection targets: vary the connection with dla_choice (long-lived pair, short pair closed, short pair dropped).
    # DLA-HOOK unit: perform exactly one unit of the workload for this key (derive request ids/names/payloads from key so a repeated key reproduces an earlier request)
    raise NotImplementedError("DLA-HOOK unit has not been filled in")


def main():
    dla.mark_phase("hook setup (the project imports and the objects under test)")
    setup()
    total = WARMUP + ROUNDS
    loop_start = time.monotonic()
    step = STEP
    done = 0
    warned = False

    def fit(round_no, in_round):
        """Lower `step` when the units left would not fit; `in_round` units of `round_no` have run."""
        nonlocal step, warned
        if not LIMIT_SECS > 0 or done == 0:
            return
        left = total - round_no
        per_unit = (time.monotonic() - loop_start) / done
        budget = _kill_budget(left + 1)
        if budget is None:
            budget = LIMIT_SECS * 0.85 - 5 - (time.monotonic() - _T0)
        need = per_unit * (step - in_round + step * left)
        if need <= budget:
            return
        units = int(budget / per_unit)
        lowered = max(min(MIN_STEP, step), min(step, (units + in_round) // (left + 1)))
        if lowered < step:
            dla.note(
                f"the driver lowered its step from {step} to {lowered} units per round in round {round_no} "
                f"(after {in_round} units of it): one unit takes {per_unit * 1000:.1f} ms and the {LIMIT_SECS:g} s "
                "time limit would cut the process (the x axis is still the cumulative unit count)"
            )
            step = lowered
        need = per_unit * (step - in_round + step * left)
        if not warned and need > budget:
            warned = True
            dla.note(
                f"the unit is too slow for a series: even {step} units per round (the floor) needs {need:.0f} s "
                f"for the units left and {max(0.0, budget):.0f} s remain; make the unit cheaper (one call, no sleeps, "
                "smaller payloads) or raise timeout_secs in harness.json"
            )

    for round_no in range(1, total + 1):
        dla.mark_phase(f"hook unit (round {round_no} of {total}, units {done + 1} to {done + step})")
        n = 0
        while n < step:
            n += 1
            done += 1
            unit(done, done % REPEAT if REPEATED else done)
            if n == min(MIN_STEP, STEP):
                fit(round_no, n)
        if round_no == total and (line := _choices_note(done)):
            dla.note(line)
        if round_no == total and (line := _threads_note()):
            dla.note(line)
        if dla.checkpoint(done, last=round_no == total) and round_no < total:
            # The agent took the last checkpoint and the retention record here: the time left would not
            # hold another round and them.
            sys.stderr.write(f"DLA: the series stopped at round {round_no} of {total} (time limit)\n")
            break
        if round_no < total:
            fit(round_no + 1, 0)


if __name__ == "__main__":
    # The process ends when the loop is done and the last checkpoint is written: non-daemon threads,
    # servers and sockets of the units must not hold it until the kill (os._exit skips the atexit
    # handlers; the agent's own exit record is not wanted after a driver's last checkpoint, and the
    # coverage rides on the checkpoint records).
    code = 0
    try:
        main()
    except SystemExit as exc:
        code = exc.code if isinstance(exc.code, int) else 1
    except BaseException:
        import traceback

        traceback.print_exc()
        code = 1
    try:
        sys.stdout.flush()
        sys.stderr.flush()
    finally:
        os._exit(code)
