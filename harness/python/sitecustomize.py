"""DLA measurement agent for Python processes.

Placed first on PYTHONPATH by `dla harness run`. It chain-imports the project's own
sitecustomize (if any), starts tracemalloc (DLA_TRACEMALLOC_FRAMES frames: 10 when allocation or non-heap
captures are asked for, else _DRIVER_FRAMES in driver mode (DLA_KEY_MODE is set), else 1) and, on Python 3.12+, a sys.monitoring
PY_START coverage collector, and writes one JSON record per dump to the file named by
DLA_HARNESS_OUT: an `exit` record from an atexit handler, `checkpoint` records when a driver calls
`checkpoint()`, and optional light `tick` records every DLA_TICK_MS (a tick reads no heap: no gc.get_objects, no referrers, no snapshot).

Environment: DLA_HARNESS_OUT, DLA_HARNESS_PROBES (probes.json), DLA_PURGE (trim|gc|none),
DLA_PROJECT (scratch root), DLA_TICK_MS, DLA_ITER. Raw captures (`dla harness run --capture`):
DLA_CAPTURE (comma list of histogram, alloc, nonheap, heap), DLA_CAPTURE_DIR, DLA_CAPTURE_DUMPS,
DLA_TRACEMALLOC_FRAMES, DLA_PY_MEMRAY=0 to leave memray out of `alloc`, DLA_RAW_VALUES (1 lets `heap` write
dict keys), DLA_HEAP_SECS (time bound of `heap`, default 60). The module never raises
into the target.

Driver mode also counts the live traced blocks per allocation site at every checkpoint (see
"py.blocks" below): each checkpoint record carries its own counts, and the agent keeps nothing
between checkpoints that grows with their number; `dla harness run` picks the columns.
"""

import atexit
import collections
import collections.abc
import gc
import importlib
import importlib.machinery
import importlib.util
import itertools
import json
import os
import sys
import threading
import time
import types

try:
    import re as _re
except BaseException:  # a broken stdlib must not stop the target
    _re = None

_HERE = os.path.dirname(os.path.abspath(__file__))
_AGENT_FILE = os.path.realpath(__file__)
_T0 = time.monotonic()
_MAX_OBJECTS = 2_000_000
_COVERAGE_CAP = 20000
_PROBE_DEADLINE_S = 60.0
_INSTANCE_WALK_TOP = 2000  # values whose reachable memory an instance probe walks
_INSTANCE_CHUNK = 500  # instances read between two looks at the clock
_MODULE_NAME_CAP = 150
_checkpoint_written = False
_checkpoint_count = 0
_lock = threading.RLock()
_coverage = set()
_coverage_on = False
_chain_error = None


def _env(name):
    value = os.environ.get(name)
    return value if value else None


def mark_phase(text):
    """Records what the process is doing in `<DLA_HARNESS_OUT>.phase` (one line, overwritten), so
    that a point killed at its timeout can say where it was stuck. Never raises."""
    out = _env("DLA_HARNESS_OUT")
    if out is None or not _ACTIVE:
        return
    try:
        with open(out + ".phase", "w", encoding="utf-8") as fh:
            fh.write(f"{text} (at {int((time.monotonic() - _T0) * 1000)} ms)\n")
    except BaseException:
        pass


def _is_tool_process():
    """True for packaging/venv tool runs, which are never measured."""
    argv = list(getattr(sys, "orig_argv", None) or sys.argv)
    for i, arg in enumerate(argv[:-1]):
        if arg == "-m" and argv[i + 1].split(".")[0] in ("pip", "ensurepip", "venv", "setuptools", "build", "wheel"):
            return True
    return False


# ---------------------------------------------------------------------------------------------
# start-up: tracemalloc, coverage, chain import
# ---------------------------------------------------------------------------------------------

_ACTIVE = _env("DLA_HARNESS_OUT") is not None and not _is_tool_process()


_TRACEMALLOC_FRAMES_MAX = 60
# Frames tracemalloc keeps per block in driver mode when no capture asks for more. The site of a
# block (py.blocks) is its innermost project frame, so a block made inside a library function that
# project code called has a site only when enough frames are kept. Chosen by measuring the unit time
# of a driver run at 1, 2, 4 and 8 frames (harness/python/README.md): the deepest within 1.25 times
# the time at one frame.
_DRIVER_FRAMES = 1


def _int_env(name, fallback):
    raw = _env(name)
    try:
        return int(raw) if raw is not None else fallback
    except ValueError:
        return fallback


def _capture_kinds():
    kinds = set()
    for part in (_env("DLA_CAPTURE") or "").split(","):
        part = part.strip().lower()
        if part:
            kinds.add(part)
    return kinds


_CAPTURE_KINDS = _capture_kinds()
_CAPTURE_DIR = _env("DLA_CAPTURE_DIR")


_DETECT_FRAMES = 10  # frames kept in the detector pass


def _tracemalloc_frames():
    """Frames tracemalloc keeps per block: `DLA_TRACEMALLOC_FRAMES`, then 10 in the detector pass
    (`DLA_DETECT`: the project line that made an object is found through library frames), then 10 when
    a capture asks for allocations, else the driver rule."""
    if "alloc" in _CAPTURE_KINDS or "nonheap" in _CAPTURE_KINDS:
        fallback = 10
    else:
        fallback = _DRIVER_FRAMES if _env("DLA_KEY_MODE") is not None else 1
    if _env("DLA_DETECT") == "1":
        fallback = _DETECT_FRAMES
    frames = _int_env("DLA_TRACEMALLOC_FRAMES", fallback)
    return max(1, min(frames, _TRACEMALLOC_FRAMES_MAX))


def _start_tracemalloc():
    if _trace_state == "pending":
        return  # `start_tracing()` starts it after the warm-up
    try:
        import tracemalloc

        if not tracemalloc.is_tracing():
            tracemalloc.start(_tracemalloc_frames())
    except BaseException:
        pass


def _project_root():
    root = _env("DLA_PROJECT")
    if root is None:
        return None
    return os.path.realpath(root)


def _start_coverage():
    """Collect `module:qualname@file:line` of every project function started (3.12+)."""
    global _coverage_on
    mon = getattr(sys, "monitoring", None)
    root = _project_root()
    if mon is None or root is None:
        return
    prefix = root + os.sep
    decided = {}

    def on_start(code, offset):
        try:
            filename = code.co_filename
            rel = decided.get(filename)
            if rel is None:
                real = os.path.realpath(filename) if not filename.startswith("<") else ""
                if real.startswith(prefix):
                    rel = os.path.relpath(real, root)
                else:
                    # A package installed in editable mode runs from the source tree.
                    rel = _source_rel(filename) or ""
                    rel = rel.replace("/", os.sep)
                decided[filename] = rel
            if rel:
                module = rel[:-3] if rel.endswith(".py") else rel
                module = module.replace(os.sep, ".")
                if module.endswith(".__init__"):
                    module = module[: -len(".__init__")]
                if len(_coverage) < _COVERAGE_CAP:
                    _coverage.add(f"{module}:{code.co_qualname}@{rel}:{code.co_firstlineno}")
        except BaseException:
            pass
        return mon.DISABLE

    for tool_id in (mon.COVERAGE_ID, 3, 4):
        try:
            mon.use_tool_id(tool_id, "dla")
        except BaseException:
            continue
        try:
            mon.register_callback(tool_id, mon.events.PY_START, on_start)
            mon.set_events(tool_id, mon.events.PY_START)
            _coverage_on = True
        except BaseException:
            pass
        return


# ---------------------------------------------------------------------------------------------
# line counts: how often a target line was executed (DLA_LINES)
# ---------------------------------------------------------------------------------------------
#
# Function coverage says that a function ran, not that one of its lines did: a line on a branch
# the unit does not take allocates nothing, so no block of it stays, and that is no evidence
# against a leak at the line. `dla harness run` names the lines it needs in DLA_LINES (a comma
# list of project-relative `file:line`: the sites of the findings the harness targets, and the
# site of the finding an alloc-test is about). The agent counts how often each one was executed
# and every checkpoint and exit record carries `line_counts`: `{"file:line": count}` since the
# process started, a line never executed with 0. With no DLA_LINES nothing is installed and no
# record has the key.
#
# 3.12 and newer: `sys.monitoring`. A PY_START callback looks at each code object once; only a
# code object that holds a target line gets LINE events (`set_local_events`), and the lines of it
# that are not targets disable themselves at their first event. The cost of a target is one Python
# call per execution of its line; a function with no target line costs one PY_START call per code
# object, once. Older interpreters (and DLA_LINES_MODE=settrace, which forces it for a test) use a
# `sys.settrace` function that is asked once per frame (a function call) and returns a line tracer
# only for a frame whose code holds a target line: every call of any function costs one Python
# call, and the lines of a target function cost one each.

_LINES_CAP = 200
_lines = {"on": False, "counts": {}, "mode": None, "note": None}


def _line_targets():
    """`{project-relative file: {line numbers}}` from DLA_LINES, at most `_LINES_CAP` lines."""
    raw = _env("DLA_LINES")
    targets = {}
    if raw is None:
        return targets
    taken = 0
    for item in raw.split(","):
        item = item.strip()
        file, _, line = item.rpartition(":")
        if not file or not line.isdigit() or taken >= _LINES_CAP:
            continue
        targets.setdefault(file.replace("\\", "/"), set()).add(int(line))
        taken += 1
    return targets


def _start_lines():
    """Installs the counting for the lines of DLA_LINES. Never raises."""
    targets = _line_targets()
    if not targets:
        return
    _lines["counts"] = {f"{rel}:{n}": 0 for rel, wanted in targets.items() for n in wanted}
    counts = _lines["counts"]
    by_code = {}  # code object -> {line: "file:line"} of its target lines, or None

    def held(code):
        """`{line: site}` of the target lines the code object holds, else None."""
        try:
            rel = _project_rel(code.co_filename) or _source_rel(code.co_filename)
            wanted = targets.get(rel) if rel else None
            if not wanted:
                return None
            lines = {ln for _start, _end, ln in code.co_lines() if ln in wanted}
            return {ln: f"{rel}:{ln}" for ln in lines} or None
        except BaseException:
            return None

    mon = getattr(sys, "monitoring", None)
    if mon is not None and _env("DLA_LINES_MODE") != "settrace":
        tool = None
        for tool_id in (3, 4, 5, 2):
            try:
                mon.use_tool_id(tool_id, "dla-lines")
                tool = tool_id
                break
            except BaseException:
                continue
        if tool is not None:
            def on_start(code, offset):
                try:
                    got = held(code)
                    if got is not None:
                        by_code[code] = got
                        mon.set_local_events(tool, code, mon.events.LINE)
                except BaseException:
                    pass
                return mon.DISABLE

            def on_line(code, line):
                site = by_code.get(code, {}).get(line)
                if site is None:
                    return mon.DISABLE
                counts[site] += 1
                return None

            try:
                mon.register_callback(tool, mon.events.PY_START, on_start)
                mon.register_callback(tool, mon.events.LINE, on_line)
                mon.set_events(tool, mon.events.PY_START)
                _lines.update(on=True, mode="monitoring")
                return
            except BaseException:
                try:
                    mon.free_tool_id(tool)
                except BaseException:
                    pass
    if sys.gettrace() is not None:
        _lines["note"] = "line counts unavailable: another tool already traces this process (sys.settrace)"
        return
    unset = object()

    def line_tracer(frame, event, arg):
        if event == "line":
            site = by_code[frame.f_code].get(frame.f_lineno)
            if site is not None:
                counts[site] += 1
        return line_tracer

    def call_tracer(frame, event, arg):
        code = frame.f_code
        got = by_code.get(code, unset)
        if got is unset:
            got = by_code[code] = held(code)
        if got is None:
            return None
        return line_tracer

    try:
        sys.settrace(call_tracer)
        threading.settrace(call_tracer)
        _lines.update(on=True, mode="settrace")
    except BaseException:
        _lines["note"] = "line counts unavailable: sys.settrace could not be installed"


def _chain_sitecustomize():
    """Import the next sitecustomize on sys.path (the project's or the system's), if any."""
    global _chain_error
    try:
        paths = [p for p in sys.path if os.path.abspath(p or ".") != _HERE]
        spec = importlib.machinery.PathFinder.find_spec("sitecustomize", paths)
        if spec is None or spec.loader is None:
            return
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
    except BaseException as exc:  # a broken project sitecustomize must not stop the measurement
        _chain_error = f"chained sitecustomize failed: {exc!r}"


# ---------------------------------------------------------------------------------------------
# reading values
# ---------------------------------------------------------------------------------------------


def _os_values():
    out = {}
    keys = {
        "VmRSS": "os.rss",
        "RssAnon": "os.rss_anon",
        "RssFile": "os.rss_file",
        "RssShmem": "os.rss_shmem",
        "VmSwap": "os.swap",
        "VmData": "os.vm_data",
        "VmHWM": "os.vm_hwm",
    }
    try:
        with open("/proc/self/status", encoding="ascii", errors="replace") as fh:
            for line in fh:
                key, _, rest = line.partition(":")
                if key in keys:
                    out[keys[key]] = int(rest.split()[0]) * 1024
                elif key == "Threads":
                    out["os.threads"] = int(rest.split()[0])
    except BaseException:
        pass
    return out


def _traced():
    try:
        import tracemalloc

        if tracemalloc.is_tracing():
            return tracemalloc.get_traced_memory()
    except BaseException:
        pass
    return None


def _type_name(tp):
    mod = getattr(tp, "__module__", "") or ""
    qual = getattr(tp, "__qualname__", getattr(tp, "__name__", str(tp)))
    return qual if mod in ("builtins", "") else f"{mod}.{qual}"


def _types_top(objs, limit=20):
    counts = collections.Counter()
    sizes = collections.Counter()
    for obj in objs:
        tp = type(obj)
        counts[tp] += 1
        try:
            sizes[tp] += sys.getsizeof(obj)
        except BaseException:
            pass
    return [{"name": _type_name(tp), "count": n, "bytes": sizes[tp]} for tp, n in counts.most_common(limit)]


# ---------------------------------------------------------------------------------------------
# bounded reachable walk
# ---------------------------------------------------------------------------------------------

_SKIP_TYPES = tuple(
    t
    for t in (
        type,
        types.ModuleType,
        types.CodeType,
        types.FrameType,
        types.BuiltinFunctionType,
        types.MethodDescriptorType,
        types.WrapperDescriptorType,
        types.GetSetDescriptorType,
        types.MemberDescriptorType,
        types.MethodWrapperType,
        types.ClassMethodDescriptorType,
    )
)
_LEAF_TYPES = (types.GeneratorType, types.CoroutineType, types.AsyncGeneratorType, types.TracebackType)
_SINGLETONS = (None, True, False, Ellipsis, NotImplemented)
# Objects of these stdlib packages are counted but never descended into: they lead to the whole
# interpreter (loggers, event loops, threads) and not to data the program holds.
_OPAQUE_ROOTS = frozenset({"logging", "threading", "asyncio", "concurrent", "multiprocessing", "socket", "ssl", "selectors"})


def _children(obj):
    if isinstance(obj, types.FunctionType):
        out = []
        for cell in obj.__closure__ or ():
            try:
                out.append(cell.cell_contents)
            except ValueError:
                pass
        if obj.__defaults__:
            out.extend(obj.__defaults__)
        if obj.__kwdefaults__:
            out.extend(obj.__kwdefaults__.values())
        return out
    if isinstance(obj, types.MethodType):
        return [obj.__self__]
    return gc.get_referents(obj)


def _opaque(obj):
    root = (getattr(type(obj), "__module__", "") or "").split(".")[0]
    return root in _OPAQUE_ROOTS


def walk(root, *more, deadline=None):
    """Return (objects, shallow_bytes, truncated) reachable from root (and from `more`, sharing
    one visited set, so an object two roots hold is counted once); iterative and bounded by the
    object cap and, when `deadline` (a `time.monotonic()` value) is given, by the clock."""
    seen = set()
    stack = [root, *more]
    count = 0
    total = 0
    pops = 0  # the clock is read every 256th pop, skipped objects included
    while stack:
        obj = stack.pop()
        if deadline is not None and not pops & 255 and time.monotonic() > deadline:
            return count, total, True
        pops += 1
        ident = id(obj)
        if ident in seen:
            continue
        seen.add(ident)
        if obj is None or obj is True or obj is False or obj is Ellipsis or obj is NotImplemented:
            continue
        if isinstance(obj, _SKIP_TYPES):
            continue
        if count >= _MAX_OBJECTS:
            return count, total, True
        count += 1
        try:
            total += sys.getsizeof(obj)
        except BaseException:
            pass
        if isinstance(obj, _LEAF_TYPES) or _opaque(obj):
            continue
        try:
            stack.extend(_children(obj))
        except BaseException:
            pass
    return count, total, False


# ---------------------------------------------------------------------------------------------
# probes
# ---------------------------------------------------------------------------------------------

_CONTAINERS = (
    list,
    dict,
    set,
    bytearray,
    collections.deque,
    collections.abc.MutableMapping,
    collections.abc.MutableSequence,
    collections.abc.MutableSet,
)


def _is_cache(obj):
    return callable(getattr(obj, "cache_info", None)) and callable(getattr(obj, "cache_clear", None))


def _size_of(obj):
    try:
        if _is_cache(obj):
            return int(obj.cache_info().currsize)
        if hasattr(obj, "__len__") and not isinstance(obj, (str, bytes, type)):
            return int(len(obj))
    except BaseException:
        pass
    return None


def _record(probe_id, name, path, value, error=None):
    if error is not None:
        return {"id": probe_id, "name": name, "path": path, "size": None, "reachable": None, "bytes": None, "error": error}
    reachable, nbytes, truncated = walk(value)
    rec = {"id": probe_id, "name": name, "path": path, "size": _size_of(value), "reachable": reachable, "bytes": nbytes, "error": None}
    if truncated:
        rec["error"] = f"walk truncated at {_MAX_OBJECTS} objects"
    return rec


def _find_module(name):
    """The module the workload has already imported, or None. A probe never imports: importing
    runs the module's top level, which can start a server or block, and it would change the
    state under measurement."""
    if not isinstance(name, str) or not name:
        return None
    mod = sys.modules.get(name)
    if mod is not None:
        return mod
    main = sys.modules.get("__main__")
    spec = getattr(main, "__spec__", None)
    if spec is not None and getattr(spec, "name", None) == name:
        return main
    return None


def _find_modules(name):
    """Every loaded copy of a module: `[(loaded name, module)]`, the module by its own name first,
    then the module loaded as `src.` + name (the layout alias: a `src/` directory without
    `__init__.py` is no package, so the same file can be imported with that prefix). No other
    name counts: a module that only shares the last part of the name is other code. Never imports."""
    first = _find_module(name)
    out = []
    if first is not None:
        out.append((name, first))
    if not isinstance(name, str) or not name:
        return out
    alias = "src." + name
    try:
        mod = sys.modules.get(alias)
    except BaseException:
        mod = None
    if mod is not None and mod is not first:
        out.append((alias, mod))
    return out


def _copies_note(modname, copies, limitations):
    """Say it when a module was read under another name, or under more than one."""
    if not copies or (len(copies) == 1 and copies[0][0] == modname):
        return
    names = ", ".join(c[0] for c in copies)
    if len(copies) > 1:
        note = f"module {modname} is loaded under {len(copies)} names ({names}); each copy holds its own state, so the column is the sum of the copies"
    else:
        note = f"module {modname} was read under the name {names} (the same code loaded under another name)"
    if note not in limitations:
        limitations.append(note)


def _merge_records(recs):
    """One record from the records of one holder in several copies of its module: the numbers add up.
    A copy that could not be read keeps its error, so the sum is a partial one and says so."""
    if len(recs) == 1:
        return recs[0]
    out = dict(recs[0])
    for key in ("size", "reachable", "bytes"):
        vals = [r.get(key) for r in recs if r.get(key) is not None]
        out[key] = sum(vals) if vals else None
    err = next((r["error"] for r in recs if r.get("error")), None)
    if err is None and any(r.get(k) is None for r in recs for k in ("size", "reachable", "bytes")):
        err = "walk stopped: a copy of the module could not be read"
    out["error"] = err
    return out


def _is_stdlib_instance(value):
    root = (getattr(type(value), "__module__", "") or "").split(".")[0]
    return root in getattr(sys, "stdlib_module_names", frozenset()) or root == "builtins"


def _module_probes(probe_id, modname, mod, deadline):
    """The probes of a module's containers, and whether the deadline stopped the walk."""
    out = []
    cut = False
    items = list(vars(mod).items())
    for name, value in items:
        if len(out) >= _MODULE_NAME_CAP:
            break
        if time.monotonic() > deadline:
            cut = True
            break
        if name.startswith("__") and name.endswith("__"):
            continue
        path = f"{modname}.{name}"
        if isinstance(value, _SKIP_TYPES + (types.FunctionType,)):
            if isinstance(value, type) and getattr(value, "__module__", None) in (modname, getattr(mod, "__name__", None)):
                got, class_cut = _class_probes(probe_id, modname, value, deadline)
                out.extend(got)
                cut = cut or class_cut
            continue
        if isinstance(value, _CONTAINERS) or _is_cache(value):
            out.append(_record(probe_id, name, path, value))
        elif not isinstance(value, (str, bytes, int, float, complex, bool, tuple, frozenset, type(None))) and not _is_stdlib_instance(value):
            rec = _record(probe_id, name, path, value)
            if rec["reachable"] is not None and rec["reachable"] > 1:
                out.append(rec)
    return out, cut


def _class_probes(probe_id, modname, cls, deadline):
    """Class-level containers and lru_cache wrappers (e.g. a memoised method) of a module's own classes."""
    out = []
    for attr, value in list(vars(cls).items()):
        if time.monotonic() > deadline:
            return out, True
        if attr.startswith("__") and attr.endswith("__"):
            continue
        if isinstance(value, _CONTAINERS) or _is_cache(value):
            out.append(_record(probe_id, f"{cls.__qualname__}.{attr}", f"{modname}.{cls.__qualname__}.{attr}", value))
    return out, False


def _resolve(root, dotted):
    obj = root
    for part in dotted.split("."):
        obj = getattr(obj, part)
    return obj


class _PathFailed(Exception):
    """An attribute path that could not be walked: `part` is the name that failed."""

    def __init__(self, part, cause):
        super().__init__(part)
        self.part = part
        self.cause = cause


def _resolve_path(root, dotted):
    """`_resolve`, naming the part that failed (`_PathFailed`)."""
    obj = root
    for part in str(dotted).split("."):
        try:
            obj = getattr(obj, part)
        except BaseException as exc:
            raise _PathFailed(part, exc) from None
    return obj


def _normalise_kind(raw):
    return str(raw or "").replace("_", "").replace("-", "").lower()

# ---------------------------------------------------------------------------------------------
# instance probes
# ---------------------------------------------------------------------------------------------

_instance_specs_cache = None
_fallback_specs_cache = None
_instance_state = {}  # path -> {"freeze": freeze count at the last read, "seen": instances were found, "tainted": objects were frozen after that}
_fallback_used = {}  # path of a dotted py-attr probe -> whether the last checkpoint read it from the live instances
_SIZED_BASES = (dict, list, set, frozenset, tuple, bytearray, collections.deque, str, bytes)
_MISSING = object()


def _instance_deadline_s():
    raw = _env("DLA_INSTANCE_SECS")
    try:
        return float(raw) if raw is not None else 10.0
    except ValueError:
        return 10.0


def _instance_specs():
    """The `py-instance` targets of probes.json, read once: `(probe id, module, qualname, attr)`."""
    global _instance_specs_cache
    if _instance_specs_cache is not None:
        return _instance_specs_cache
    found = []
    path = _env("DLA_HARNESS_PROBES")
    if path is not None:
        try:
            with open(path, encoding="utf-8") as fh:
                specs = json.load(fh)
            if isinstance(specs, dict):
                specs = specs.get("probes", [])
            for spec in specs:
                target = spec.get("target") if isinstance(spec.get("target"), dict) else spec
                if _normalise_kind(target.get("kind")) == "pyinstance":
                    found.append((spec.get("id"), target.get("module"), target.get("qualname"), target.get("attr")))
        except BaseException:
            found = []
    _instance_specs_cache = found
    return found


def _fallback_specs():
    """The dotted `py-attr` targets of probes.json, read once: `(probe id, module, parent qualname, last name)`.
    A class that does not hold the last name as a value may hold it on its instances (see
    `_declares_on_instances`). The tuple shape of `_instance_specs` is not changed."""
    global _fallback_specs_cache
    if _fallback_specs_cache is not None:
        return _fallback_specs_cache
    found = []
    path = _env("DLA_HARNESS_PROBES")
    if path is not None:
        try:
            with open(path, encoding="utf-8") as fh:
                specs = json.load(fh)
            if isinstance(specs, dict):
                specs = specs.get("probes", [])
            for spec in specs:
                target = spec.get("target") if isinstance(spec.get("target"), dict) else spec
                if _normalise_kind(target.get("kind")) != "pyattr":
                    continue
                qual = target.get("qualname")
                if isinstance(qual, str) and "." in qual:
                    parent, last = qual.rsplit(".", 1)
                    found.append((spec.get("id"), target.get("module"), parent, last))
        except BaseException:
            found = []
    _fallback_specs_cache = found
    return found


def _class_of(mod, qualname):
    """The class `qualname` names at the top of `mod`, found without running project code (a
    plain look at each `__dict__`: no `__getattr__`, no property). None when it is not a class."""
    obj = mod
    for part in str(qualname).split("."):
        table = getattr(obj, "__dict__", None)
        if not isinstance(table, (dict, types.MappingProxyType)):
            return None
        obj = table.get(part)
        if obj is None:
            return None
    return obj if isinstance(obj, type) else None


def _declares_on_instances(cls, attr):
    """Whether the class keeps `attr` on its instances rather than as a value of its own: a plain
    look at each class dictionary of the MRO (no `getattr`, no project code). True when
    (i) no class dictionary holds the name, or the first entry is a slot; or
    (ii) the first entry is None and a class of the MRO annotates the name (a dataclass
    `x: dict | None = None`: the class keeps the default, the instance holds the value).
    Never when the metaclass holds the name: the class reads it from there."""
    first = _MISSING
    annotated = False
    try:
        # A value its metaclass holds is read through the class (`cls.name` finds it; an instance does not).
        for meta in type(cls).__mro__:
            if meta is not type and meta is not object and attr in meta.__dict__:
                return False
        for klass in cls.__mro__:
            table = klass.__dict__
            if first is _MISSING:
                first = table.get(attr, _MISSING)
            for key in ("__annotations__", "__annotations_cache__"):
                notes = table.get(key)
                if isinstance(notes, dict) and attr in notes:
                    annotated = True
            # Python 3.14 keeps annotations lazy: the class holds only a function that makes them, and
            # reading it would run project code. Its presence counts as annotated (a wider read, never narrower).
            if "__annotate_func__" in table or "__annotate__" in table:
                annotated = True
    except BaseException:
        return False
    if first is _MISSING:
        return True
    if type(first) is types.MemberDescriptorType:
        return True  # a slot: the value is in the instance
    return first is None and annotated


def _with_subclasses(cls):
    out = {cls}
    todo = [cls]
    while todo:
        try:
            subs = type.__subclasses__(todo.pop())
        except BaseException:
            continue
        for sub in subs:
            if sub not in out:
                out.add(sub)
                todo.append(sub)
    return out


_PARTIAL_MARK = "partial read"  # the agent's words for a read that left instances out (the trend reads it)
_FROZEN_WHY = "objects are frozen (gc.freeze) and are not scanned, so an instance among them is not read; the sum may leave instances out"


def _probed_fallbacks():
    """The dotted `py-attr` targets that are read from instances now (their class is loaded and does
    not hold the name as a value)."""
    return [spec for spec in _fallback_specs() if _attr_on_instances(_find_modules(spec[1]), f"{spec[2]}.{spec[3]}")]


def _probed_classes():
    """`[(path, {id(type): type})]` of every probed class that is loaded: the `py-instance` targets,
    and the dotted `py-attr` targets whose class does not hold the name as a value. A class and
    its subclasses are listed. Never imports and never runs project code."""
    out = []
    for _pid, modname, qualname, attr in _instance_specs():
        classes = {}
        for _alias, mod in _find_modules(modname):
            cls = _class_of(mod, qualname)
            if cls is not None:
                for t in _with_subclasses(cls):
                    classes[id(t)] = t
        if classes:
            out.append((f"{modname}.{qualname}.{attr}", classes))
    for _pid, modname, parent, last in _fallback_specs():
        classes = {}
        for _alias, mod in _find_modules(modname):
            cls = _class_of(mod, parent)
            if cls is not None and _declares_on_instances(cls, last):
                for t in _with_subclasses(cls):
                    classes[id(t)] = t
        if classes:
            out.append((f"{modname}.{parent}.{last}", classes))
    return out


def _instance_index(objs, limitations):
    """The live instances of every probed class (and its subclasses), from the list of objects the
    checkpoint already built: `{id(type): [instances]}` and the bookkeeping the reads need. One
    pass of C-level calls over the list. None when no instance probe is listed."""
    if not (_instance_specs() or _fallback_specs()) or objs is None:
        return None
    wanted = {}
    for _path, classes in _probed_classes():
        wanted.update(classes)
    mark_phase(f"instance scan ({len(objs)} objects)")
    by_type = {}
    if wanted:
        flags = map(wanted.__contains__, map(id, map(type, objs)))
        for obj in itertools.compress(objs, flags):
            by_type.setdefault(id(type(obj)), []).append(obj)
    frozen = 0
    try:
        frozen = gc.get_freeze_count()
    except BaseException:
        pass
    _freeze_checkpoint(frozen)
    # No global limitation about frozen objects here: it would label every probe of the series. A
    # probe that a freeze may hide says so itself (`_instance_record`, `_freeze_hides`).
    return {"by_type": by_type, "types": wanted, "frozen": frozen, "scanned": len(objs)}


def _safe_len(value):
    """The length of a built-in container, by the type's own method (never the project's override)."""
    for base in _SIZED_BASES:
        if isinstance(value, base):
            return int(base.__len__(value))
    return None


def _read_instance_attr(obj, names):
    """The value of one attribute of one instance, read without running project code: a slot by
    its member descriptor, anything else from the instance's own `__dict__`. `(_MISSING, None)`
    when it is not set, `(_MISSING, "descriptor")` for a property or other data descriptor. A
    class-level default is not the instance's value and is never read."""
    tp = type(obj)
    for name in names:
        for klass in tp.__mro__:
            entry = klass.__dict__.get(name, _MISSING)
            if entry is _MISSING:
                continue
            if type(entry) is types.MemberDescriptorType:
                try:
                    return type(entry).__get__(entry, obj, tp), None
                except AttributeError:
                    return _MISSING, None
            if hasattr(type(entry), "__set__") or hasattr(type(entry), "__delete__"):
                return _MISSING, "descriptor"
            break
        try:
            table = object.__getattribute__(obj, "__dict__")  # builds the dict of an inline-values instance once
        except BaseException:
            continue
        if isinstance(table, dict):
            value = dict.get(table, name, _MISSING)
            if value is not _MISSING:
                return value, None
    return _MISSING, None


def _instance_record(probe_id, modname, qualname, attr, index, deadline, limitations, walk_deadline=None):
    path = f"{modname}.{qualname}.{attr}"
    base = {"id": probe_id, "name": f"{qualname}.{attr}", "path": path, "size": None, "reachable": None, "bytes": None, "instances": None, "max": None, "agg": "sum", "partial": None, "error": None}
    classes = {}
    for _alias, mod in _find_modules(modname):
        cls = _class_of(mod, qualname)
        if cls is not None:
            for t in _with_subclasses(cls):
                classes[id(t)] = t
    if not classes:
        base["error"] = f"attribute path failed: class {qualname} of {modname} cannot be found at module level (a class made inside a function has no import path): nothing measured"
        return base
    instances = []
    for tid in classes:
        instances.extend(index["by_type"].get(tid, ()))
    total = len(instances)
    frozen_now = index["frozen"]
    state = _instance_state.setdefault(path, {"freeze": frozen_now, "seen": False, "tainted": False})
    # Frozen objects hide this path only when an instance of its class existed at a freeze call, or
    # when that is not known (`_freeze_hides`). A freeze before any instance existed hides nothing.
    hidden = _freeze_hides(path, frozen_now)
    if frozen_now <= _freeze_floor():
        state["tainted"] = False  # everything was unfrozen (the floor is the interpreter's own): nothing is hidden
    elif hidden and state["seen"] and frozen_now > state["freeze"]:
        state["tainted"] = True  # objects were frozen after instances were first read: some may be hidden for good
    state["freeze"] = frozen_now
    if total:
        state["seen"] = True
    base["instances"] = float(total)
    if hidden:
        # Instances among the frozen objects are not scanned: a sum of the rest may leave some out.
        # It still shows growth; the verdict never reads it as flat (`partial read`).
        note = f"probe {path}: {_PARTIAL_MARK}: {_FROZEN_WHY}"
        if note not in limitations:
            limitations.append(note)
    if total == 0:
        if hidden:
            base["partial"] = True
            base["error"] = f"{_PARTIAL_MARK}: no instance of the class was found, and {frozen_now} objects are frozen (gc.freeze) and not scanned, so an instance may be among them: nothing measured"
        else:
            base["error"] = f"no live instance of {modname}.{qualname} at this checkpoint: nothing measured"
        return base
    names = [attr]
    if attr.startswith("__") and not attr.endswith("__"):
        names.insert(0, "_" + qualname.rsplit(".", 1)[-1].lstrip("_") + attr)
    values = []  # (size, value) of the instances that hold the attribute
    descriptor = False
    unsized = False
    nones = 0
    read = 0
    for obj in instances:
        if read % _INSTANCE_CHUNK == 0 and time.monotonic() > deadline:
            break
        read += 1
        value, why = _read_instance_attr(obj, names)
        if why == "descriptor":
            descriptor = True
        if value is _MISSING:
            continue
        if value is None:
            nones += 1  # an empty slot, not a value of another kind
            continue
        size = _safe_len(value)
        if size is None:
            unsized = True
            continue
        values.append((size, value))
    if read < total:
        base["partial"] = True
        base["error"] = f"{_PARTIAL_MARK}: instance read stopped after {_instance_deadline_s():g} s: {read} of {total} instances read; no sum is written because a partial sum would hide growth"
        return base
    if state["tainted"]:
        base["partial"] = True
        base["error"] = f"{_PARTIAL_MARK}: {total} live instances found, but {frozen_now} objects were frozen (gc.freeze) after instances were first read, so some may be hidden; no sum is written because a partial sum would hide growth"
        return base
    if not values:
        if descriptor:
            base["error"] = "could not read the field: the name is a property or descriptor, so it is not read (a probe never runs project code)"
        elif unsized:
            base["error"] = "could not read the field: the value is not a built-in container, so its length cannot be read without running project code"
        elif nones:
            base["error"] = f"could not read the field: {total} live instances found, the attribute is None in the ones that set it: nothing measured"
        else:
            base["error"] = f"could not read the field: {total} live instances found, none has the attribute set: nothing measured"
        return base
    if unsized:
        # A sum of the sized instances only: it may show growth, but a flat one says nothing.
        note = f"probe {path}: {_PARTIAL_MARK}: some instances hold a value that is not a built-in container; its length is not read, so the sum leaves them out"
        if note not in limitations:
            limitations.append(note)
    if descriptor:
        # Same as above: the instances behind a property are left out of the sum.
        note = f"probe {path}: {_PARTIAL_MARK}: some instances hold the field through a property or descriptor; their value is not read, so the sum leaves them out"
        if note not in limitations:
            limitations.append(note)
    base["size"] = float(sum(v[0] for v in values))
    base["instances"] = float(len(values))
    base["max"] = float(max(v[0] for v in values))
    top = sorted(values, key=lambda v: v[0], reverse=True)[:_INSTANCE_WALK_TOP]
    walk_until = time.monotonic() + _instance_deadline_s()
    if walk_deadline is not None:
        walk_until = min(walk_until, walk_deadline)  # one budget for the walks of all instance probes
    reachable, nbytes, truncated = walk(*[v[1] for v in top], deadline=walk_until)
    if truncated:
        if time.monotonic() > walk_until:
            base["error"] = f"walk stopped at the deadline after {_instance_deadline_s():g} s: reachable and bytes are not read"
        else:
            base["error"] = f"walk truncated at {_MAX_OBJECTS} objects"
    else:
        base["reachable"] = float(reachable)
        base["bytes"] = float(nbytes)
        if len(values) > _INSTANCE_WALK_TOP:
            note = f"probe {path}: reachable and bytes cover the {_INSTANCE_WALK_TOP} largest of {len(values)} instances"
            if note not in limitations:
                limitations.append(note)
    return base




def _attr_on_instances(copies, qualname):
    """Whether a dotted `py-attr` target is read from the live instances: its parent is a class (found
    without running project code) and that class does not hold the last name as a value
    (`_declares_on_instances`). A parent that cannot be found, or a middle part that fails, is read
    through the class as before and keeps its `attribute path failed` status."""
    if not isinstance(qualname, str) or "." not in qualname:
        return False
    parent, last = qualname.rsplit(".", 1)
    for _alias, copy in copies:
        cls = _class_of(copy, parent)
        if cls is not None and _declares_on_instances(cls, last):
            return True
    return False


def _read_copies(probe_id, name, path, copies, dotted):
    """The record of one holder, summed over every loaded copy of its module. A copy that lacks
    the holder is skipped while another has it; when none has it, the first failure is raised."""
    recs = []
    first_fail = None
    for _alias, copy in copies:
        try:
            value = _resolve_path(copy, dotted)
        except _PathFailed as exc:
            if first_fail is None:
                first_fail = exc
            continue
        recs.append(_record(probe_id, name, path, value))
    if not recs:
        raise first_fail
    return _merge_records(recs)


def _holder_status(path, rec):
    """The status line of a probe that read one holder: `ok`, or `partial read` when a limit cut
    the walk (the count it holds is then the cap, never a reading of the holder)."""
    error = rec.get("error") or ""
    if error.startswith(("walk truncated", "walk stopped")):
        return f"probe {path}: {_PARTIAL_MARK}: {error}, so the holder was not read to the end"
    return f"probe {path}: ok"


def _probes(limitations, instances=None):
    path = _env("DLA_HARNESS_PROBES")
    if path is None:
        return []
    try:
        with open(path, encoding="utf-8") as fh:
            specs = json.load(fh)
    except BaseException as exc:
        limitations.append(f"probes.json unreadable: {exc!r}")
        return []
    if isinstance(specs, dict):
        specs = specs.get("probes", [])
    out = []
    not_loaded = []
    statuses = []  # one `probe <path>: <status>` line per probe, outside the column cap
    deadline = time.monotonic() + _PROBE_DEADLINE_S
    instance_deadline = time.monotonic() + _instance_deadline_s()
    instance_walk_deadline = instance_deadline + _instance_deadline_s()  # the reads, then the walks, of all instance probes
    left = kill_left() if _deadline_on() else None
    if left is not None:
        # A read that would outlive the kill stops before it (`partial read`, no sum written).
        stop_by = time.monotonic() + max(left - _DEADLINE_SLACK, 0.0)
        instance_deadline = min(instance_deadline, stop_by)
        instance_walk_deadline = min(instance_walk_deadline, stop_by)
    instance_secs = 0.0  # what all the instance probes of this checkpoint took together
    for spec in specs:
        path = None
        try:
            probe_id = spec.get("id")
            target = spec.get("target") if isinstance(spec.get("target"), dict) else spec
            kind = _normalise_kind(target.get("kind"))
            if not kind.startswith("py"):
                continue  # another runtime's probe
            if kind not in ("pymodule", "pyglobal", "pyattr", "pyinstance"):
                note = f"probe {probe_id}: unknown probe kind {target.get('kind')!r} for this agent: nothing measured"
                if note not in limitations:
                    limitations.append(note)
                continue
            modname = target.get("module")
            path = str(modname)
            mark_phase(f"checkpoint: probe {probe_id} ({kind} {modname})")
            copies = _find_modules(modname)
            mod = copies[0][1] if copies else None
            if kind == "pyglobal":
                path = f"{modname}.{target.get('name')}"
            elif kind == "pyattr":
                path = f"{modname}.{target.get('qualname')}"
            elif kind == "pyinstance":
                path = f"{modname}.{target.get('qualname')}.{target.get('attr')}"
            if mod is None:
                if str(modname) not in not_loaded:
                    not_loaded.append(str(modname))
                # The error record says it: its limitation line is `probe <module>: module not loaded ...`.
                out.append(_record(probe_id, modname, str(modname), None, "module not loaded by the workload at this checkpoint (a probe never imports it)"))
                continue
            _copies_note(modname, copies, limitations)
            if kind == "pymodule":
                found = []
                walk_cut = False
                for _alias, copy in copies:
                    got, cut = _module_probes(probe_id, modname, copy, deadline)
                    found.extend(got)
                    walk_cut = walk_cut or cut
                if len(copies) > 1:
                    merged = {}
                    for rec in found:
                        merged.setdefault(rec.get("name"), []).append(rec)
                    found = [_merge_records(g) for g in merged.values()]
                out.extend(found)
                if walk_cut:
                    statuses.append(f"probe {path}: {_PARTIAL_MARK}: the walk stopped at the deadline after {_PROBE_DEADLINE_S:.0f} s, so the holder was not read to the end")
                elif found:
                    # A container whose own walk a limit cut counts the cap, not the container.
                    cut_rec = next((r for r in found if str(r.get("error") or "").startswith(("walk truncated", "walk stopped"))), None)
                    statuses.append(_holder_status(path, cut_rec if cut_rec is not None else {}))
                else:
                    statuses.append(f"probe {path}: loaded, no container (the module holds no container the probe reads)")
            elif kind == "pyglobal":
                name = target.get("name")
                rec = _read_copies(probe_id, name, path, copies, name)
                out.append(rec)
                statuses.append(_holder_status(path, rec))
            elif kind == "pyattr":
                qual = target.get("qualname")
                on_instances = _attr_on_instances(copies, qual)
                if on_instances:
                    if instances is None:
                        # The class does not hold the value, so a class read cannot answer.
                        rec = _record(probe_id, path, path, None, "instance index not built at this point: nothing measured")
                    else:
                        parent, last = qual.rsplit(".", 1)
                        t_inst = time.monotonic()
                        try:
                            rec = _instance_record(probe_id, modname, parent, last, instances, instance_deadline, limitations, instance_walk_deadline)
                        finally:
                            instance_secs += time.monotonic() - t_inst
                else:
                    rec = _read_copies(probe_id, qual, path, copies, qual)
                    statuses.append(_holder_status(path, rec))
                flipped = _fallback_used.get(path, on_instances) != on_instances
                _fallback_used[path] = on_instances
                if flipped:
                    note = f"probe {path}: {_PARTIAL_MARK}: the source of the reading changed between checkpoints (class value, live instances)"
                    if note not in limitations:
                        limitations.append(note)
                    rec["partial"] = True
                out.append(rec)
            elif kind == "pyinstance":
                if instances is None:
                    out.append(_record(probe_id, path, path, None, "instance index not built at this point: nothing measured"))
                else:
                    t_inst = time.monotonic()
                    try:
                        out.append(_instance_record(probe_id, modname, target.get("qualname"), target.get("attr"), instances, instance_deadline, limitations, instance_walk_deadline))
                    finally:
                        # A probe that raised took its time too.
                        instance_secs += time.monotonic() - t_inst
        except _PathFailed as exc:
            statuses.append(f"probe {path}: attribute path failed at {exc.part!r}: {type(exc.cause).__name__}: {str(exc.cause)[:120]}")
        except BaseException as exc:
            if path is not None:
                # Only `_PathFailed` is a failed path. A resource limit may not repeat on a rerun
                # (a partial read); any other fault is a read the probe could not make.
                if isinstance(exc, (MemoryError, RecursionError)):
                    statuses.append(f"probe {path}: {_PARTIAL_MARK}: {type(exc).__name__} stopped the read, so the holder was not read to the end")
                else:
                    statuses.append(f"probe {path}: could not read the field: {type(exc).__name__}: {str(exc)[:120]}")
            else:
                out.append({"id": spec.get("id") if isinstance(spec, dict) else None, "name": None, "path": None, "size": None, "reachable": None, "bytes": None, "error": repr(exc)})
    if instance_secs > 0.0:
        _deadline_note("instance", instance_secs)
    for line in statuses:
        if line not in limitations:
            limitations.append(line)
    if not_loaded:
        shown = ", ".join(not_loaded[:5]) + (f" and {len(not_loaded) - 5} more" if len(not_loaded) > 5 else "")
        limitations.append(
            f"{len(not_loaded)} probed module(s) were not loaded by the workload and were not imported, so they have no column: {shown}"
        )
    if time.monotonic() > deadline:
        limitations.append(f"probe walk stopped after {_PROBE_DEADLINE_S:.0f} s")
    return out


# ---------------------------------------------------------------------------------------------
# purge
# ---------------------------------------------------------------------------------------------


_libc = None
_trim_unavailable = None  # the reason malloc_trim cannot be used, found at start-up


def _malloc_trim():
    global _libc
    if _libc is None:
        import ctypes
        import ctypes.util

        _libc = ctypes.CDLL(ctypes.util.find_library("c") or "libc.so.6")
    return int(_libc.malloc_trim(0))


def _preload_trim():
    """Load ctypes and libc and call malloc_trim once at start-up, in every measured process.

    The first use maps libraries and binds the call; done at the purge it would show as
    resident memory (RSS and file-backed pages) that the purge reading "failed" to return.
    The purge is asked only of the process of the last point (`DLA_PURGE` is set for that
    one), so every process loads them: the points of a series then carry the same load and the
    last one does not stand above the others by it. `platform` is imported (and the C library
    looked up) here too: importing it between the two readings of the purge would show as the
    memory the purge failed to return.
    """
    global _trim_unavailable
    try:
        if sys.platform.startswith("linux"):
            import platform

            if platform.libc_ver()[0] != "glibc":
                _trim_unavailable = "malloc_trim needs glibc"
            else:
                _malloc_trim()
    except BaseException:
        pass


def _purge(kind, before_gc_os, own_os, limitations):
    purge = {"kind": kind}
    if kind == "gc":
        purge["before"] = before_gc_os
        purge["after"] = _os_values()
    elif kind in ("trim", "trim-native-heap"):
        # The checkpoint's own reading (the last point of the series), not a new one: reading
        # again after loading ctypes would put the cost of the load in `before`. The load is
        # done at start-up (`_preload_trim`).
        purge["before"] = dict(own_os)
        try:
            if _trim_unavailable:
                raise OSError(_trim_unavailable)
            if not sys.platform.startswith("linux"):
                raise OSError("malloc_trim needs glibc")
            purge["detail"] = f"malloc_trim(0) -> {_malloc_trim()}"
        except BaseException as exc:
            limitations.append(f"purge trim unavailable: {exc!r}")
        purge["after"] = _os_values()
    else:
        limitations.append(f"purge '{kind}' is not supported by the python agent")
    return purge


# ---------------------------------------------------------------------------------------------
# raw captures (DLA_CAPTURE): allocation stacks, type counters, thread/task/resource sites
# ---------------------------------------------------------------------------------------------
#
# Files go to DLA_CAPTURE_DIR/<pid>/ and are listed in the "captures" array of the record that
# triggered them. DLA_CAPTURE is a comma list of:
#   alloc     py-<n>.alloc.json    tracemalloc: live bytes by allocation stack (innermost first)
#             py-1.memray.json     memray: allocations still live at the end (see below)
#   histogram py-<n>.types.json    gc.get_objects() counts and shallow bytes by type name
#   nonheap   py-<n>.nonheap.json  threads, asyncio tasks and ResourceWarnings by creation site
#   heap      py-<n>.retain.json   who holds the live objects of the lines that grew (see "heap" below)
# Nothing here throws into the target: a failed capture becomes an entry with "error".
# memray runs only when it is importable by THIS interpreter (the target's) and DLA_PY_MEMRAY is
# not 0: the tracker starts at interpreter start-up, stops at the final record, and the helper
# dla_memray_leaks.py (run with this interpreter) turns the capture file into bounded JSON.
# DLA never reads the memray file itself.

_ALLOC_TOP_FIRST = 150
_ALLOC_TOP_LATER = 100
_ALLOC_TOP_SIZE = 50
_TYPES_TOP = 300
_GROUPS_CAP = 200
_FILE_BYTES_CAP = 4 << 20
_CAPTURE_ON = _ACTIVE and _CAPTURE_DIR is not None and bool(_CAPTURE_KINDS)
# DLA_TRACE_AFTER=1 (the runner sets it for a capture run of a test loop that asks for allocations):
# tracemalloc and memray start at `start_tracing()`, after the loop's warm-up round, not at import.
# None: not late. "pending": late and not started. "on": started.
_trace_state = (
    "pending"
    if _CAPTURE_ON and _env("DLA_TRACE_AFTER") == "1" and "alloc" in _CAPTURE_KINDS and "nonheap" not in _CAPTURE_KINDS
    else None
)  # the non-heap capture needs tracing from the first allocation: it keeps the start-up start
_traced_ckpts = 0  # checkpoints taken while tracing, late start only: the number of a dump point
_scope_text = None  # what the loop says about the files it ran (`scope`)
_cap_taken = 0  # checkpoints seen (driver mode)
_cap_seq = {"alloc": 0, "histogram": 0, "nonheap": 0, "heap": 0}
_cap_final = False
_cap_notes = []  # limitations found while starting the captures
if _CAPTURE_ON and _env("DLA_TRACE_AFTER") == "1" and _trace_state is None:
    _cap_notes.append("DLA_TRACE_AFTER was not used: tracing starts at start-up when the capture has no allocation profile or has the non-heap capture")
_tm_first = {}  # stack key -> size in the first allocation file
_rel_cache = {}
_source_cache = {}  # file name -> path in the source tree or None; the key None holds the resolved root
_memray = {"tracker": None, "bin": None, "error": None, "started": False, "stopped": False}
_resource = {"threads": False, "tasks_debug": False, "warnings": collections.Counter(), "warn_total": 0}


def _now_ms():
    return int(time.monotonic() * 1000)


def _project_rel(filename):
    """Path of a project file relative to DLA_PROJECT with '/' separators, else None."""
    if not filename or filename.startswith("<"):
        return None
    got = _rel_cache.get(filename, 0)
    if got != 0:
        return got
    root = _project_root()
    out = None
    if root is not None:
        low = filename.replace("\\", "/")
        if "/site-packages/" not in low and "/dist-packages/" not in low:
            real = os.path.realpath(filename)
            if real.startswith(root + os.sep):
                out = real[len(root) + 1 :].replace(os.sep, "/")
    if len(_rel_cache) < 20000:
        _rel_cache[filename] = out
    return out


def _shown_path(filename):
    """What a capture file says for a frame's file: project-relative, else the plain path."""
    return _project_rel(filename) or filename


def _is_thread_constructor(frame):
    """True when `frame` is an `__init__` running on a `threading.Thread` instance (a subclass
    constructor calling `super().__init__()`), not a plain class that makes a thread."""
    try:
        import threading

        return isinstance(frame.f_locals.get("self"), threading.Thread)
    except BaseException:
        return False


def _creation_site(skip):
    """`file:line` of the project frame that created something: the innermost project frame,
    except a Thread subclass `__init__` (that is not where the thread was made, its caller is).
    An `__init__` of any other class is where the object was made and is reported."""
    try:
        frame = sys._getframe(skip)
    except BaseException:
        return None
    fallback = None
    depth = 0
    while frame is not None and depth < 60:
        rel = _project_rel(frame.f_code.co_filename)
        if rel is not None:
            site = f"{rel}:{frame.f_lineno}"
            if frame.f_code.co_name != "__init__" or not _is_thread_constructor(frame):
                return site
            if fallback is None:
                fallback = site
        frame = frame.f_back
        depth += 1
    return fallback


def _entry(kind, role, path, ms, error=None):
    e = {"kind": kind, "role": role, "ms": ms}
    if path is not None:
        e["file"] = os.path.basename(path)
    if error is not None:
        e["error"] = error
    else:
        try:
            e["bytes"] = os.path.getsize(path)
        except BaseException:
            e["bytes"] = 0
    return e


def _capture_dir():
    path = os.path.join(_CAPTURE_DIR, str(os.getpid()))
    os.makedirs(path, exist_ok=True)
    return path


def _write_json(path, doc, list_key=None):
    """Writes `doc` as one line; halves `doc[list_key]` until the file fits the cap."""
    text = json.dumps(doc, separators=(",", ":"), default=str)
    while len(text) > _FILE_BYTES_CAP and list_key and doc.get(list_key):
        doc[list_key] = doc[list_key][: len(doc[list_key]) // 2]
        doc["truncated"] = True
        text = json.dumps(doc, separators=(",", ":"), default=str)
    # Written whole or not at all: a file that has its name is complete, so a process killed in
    # the middle of a write leaves no torn file (the runner lists a retention file of a killed
    # process only when it parses).
    tmp = path + ".tmp"
    try:
        with open(tmp, "w", encoding="utf-8") as fh:
            fh.write(text + "\n")
        os.replace(tmp, path)
    except BaseException:
        try:
            os.remove(tmp)  # a full disk leaves no half file the size count cannot see
        except OSError:
            pass
        raise


def _dump_here(seq, warmup, rounds, dumps):
    """Whether the checkpoint numbered `seq` takes the heavy captures (same rule as the JVM)."""
    total = warmup + rounds
    if total <= 0 or total <= dumps:
        return True
    first = max(warmup, 1)
    if seq == first or seq == total:
        return True
    interior = dumps - 2
    if interior <= 0 or seq < first or seq > total:
        return False
    return any(seq == first + round((total - first) * j / (interior + 1)) for j in range(1, interior + 1))


# ---- alloc: tracemalloc

def _capture_tracemalloc(out, directory, limitations):
    t0 = _now_ms()
    role = "tracemalloc live bytes by allocation stack"
    path = None
    try:
        import tracemalloc

        if not tracemalloc.is_tracing():
            raise RuntimeError("tracemalloc is not tracing")
        snap = tracemalloc.take_snapshot()
        stats = snap.statistics("traceback")
        del snap
        # Filtering happens here, on the grouped stacks: a tracemalloc Filter over every trace is slow.
        agent_prefix = os.path.realpath(_HERE) + os.sep
        own = {}

        def agent_frame(filename):
            got = own.get(filename)
            if got is None:
                got = not filename.startswith("<") and os.path.realpath(filename).startswith(agent_prefix)
                own[filename] = got
            return got

        skip_files = (tracemalloc.__file__, "<frozen importlib._bootstrap>", "<frozen importlib._bootstrap_external>", "<unknown>")
        stats = [
            st
            for st in stats
            if st.traceback[-1].filename not in skip_files
            and not any(agent_frame(f.filename) for f in st.traceback)
        ]

        def key_of(st):
            return "|".join(f"{f.filename}:{f.lineno}" for f in st.traceback)

        first = not _tm_first
        if first:
            # The baseline covers every stack, not only the ones written, so a stable stack
            # outside the first top-N is not counted as growth from zero later.
            for st in stats:
                _tm_first[key_of(st)] = st.size
            picked = stats[:_ALLOC_TOP_FIRST]
        else:
            grown = sorted(stats, key=lambda st: st.size - _tm_first.get(key_of(st), 0), reverse=True)[:_ALLOC_TOP_LATER]
            picked = list(grown)
            seen = {id(st) for st in grown}
            for st in stats[:_ALLOC_TOP_SIZE]:
                if id(st) not in seen:
                    picked.append(st)
        rows = []
        for st in picked:
            # tracemalloc lists the oldest frame first; the file says innermost first.
            frames = [[_shown_path(f.filename), f.lineno] for f in reversed(st.traceback)]
            rows.append({"size": st.size, "count": st.count, "frames": frames})
        current, peak = tracemalloc.get_traced_memory()
        _cap_seq["alloc"] += 1
        doc = {
            "dla_pyalloc": 1,
            "pid": os.getpid(),
            "t_ms": int((time.monotonic() - _T0) * 1000),
            "frames": tracemalloc.get_traceback_limit(),
            "traced": current,
            "traced_peak": peak,
            "stacks_total": len(stats),
            "stacks": rows,
        }
        path = os.path.join(directory, f"py-{_cap_seq['alloc']}.alloc.json")
        _write_json(path, doc, "stacks")
        out.append(_entry("alloc", role, path, _now_ms() - t0))
    except BaseException as exc:
        limitations.append(f"py alloc capture was not written: {exc!r}")
        out.append(_entry("alloc", role, None, _now_ms() - t0, repr(exc)))


# ---- alloc: memray

def _memray_wanted():
    return "alloc" in _CAPTURE_KINDS and _env("DLA_PY_MEMRAY") != "0"


def _start_memray():
    """Starts the memray tracker for the whole process when memray imports here."""
    if not (_CAPTURE_ON and _memray_wanted()) or _trace_state == "pending":
        return  # a late start (`start_tracing`) starts it after the warm-up
    try:
        if importlib.util.find_spec("memray") is None:
            _memray["error"] = "memray is not installed in this interpreter (" + (sys.executable or "python") + "); pip install memray there to add its live-at-exit report"
            return
        import memray

        try:
            _memray["site"] = os.path.dirname(os.path.dirname(os.path.realpath(memray.__file__)))
        except BaseException:
            pass
        directory = _capture_dir()
        path = os.path.join(directory, "memray.bin")
        try:
            os.remove(path)
        except OSError:
            pass
        tracker = memray.Tracker(path, native_traces=False, follow_fork=False)
        tracker.__enter__()
        _memray.update(tracker=tracker, bin=path, started=True)
    except BaseException as exc:
        _memray["error"] = f"memray could not start: {exc!r}"


def _stop_memray():
    """Stops the tracker at the start of the final record, so the agent's own work is not in it."""
    tracker = _memray["tracker"]
    if tracker is None:
        return
    _memray["tracker"] = None
    try:
        tracker.__exit__(None, None, None)
        _memray["stopped"] = True
    except BaseException as exc:
        _memray["error"] = f"memray tracker did not stop cleanly: {exc!r}"


def _finish_memray(out, directory, limitations):
    t0 = _now_ms()
    role = "memray allocations still live at the end"
    if not _memray["stopped"]:
        if _memray["error"]:
            out.append(_entry("alloc", role, None, 0, _memray["error"]))
        return
    binary = _memray["bin"]
    target = os.path.join(directory, "py-1.memray.json")
    helper = os.path.join(_HERE, "dla_memray_leaks.py")
    try:
        import subprocess

        if not os.path.isfile(helper):
            raise RuntimeError("dla_memray_leaks.py is missing next to the agent")
        env = {k: v for k, v in os.environ.items() if not k.startswith("DLA_HARNESS") and k != "PYTHONPATH"}
        done = subprocess.run(
            [sys.executable, "-I", helper, binary, target] + (["--site", _memray["site"]] if _memray.get("site") else []),
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
            timeout=180,
        )
        if done.returncode != 0:
            tail = done.stderr.decode("utf-8", "replace").strip().splitlines()[-1:] or ["no message"]
            raise RuntimeError(f"helper exit {done.returncode}: {tail[0][:200]}")
        out.append(_entry("alloc", role, target, _now_ms() - t0))
    except BaseException as exc:
        limitations.append(f"py memray capture was not written: {exc!r}")
        out.append(_entry("alloc", role, None, _now_ms() - t0, repr(exc)))
    finally:
        try:
            os.remove(binary)  # the raw memray file is large and private to memray
        except OSError:
            pass


# ---- histogram: type counters

def _capture_types(out, directory, types_full, count, limitations):
    t0 = _now_ms()
    role = "python object counts by type"
    try:
        _cap_seq["histogram"] += 1
        path = os.path.join(directory, f"py-{_cap_seq['histogram']}.types.json")
        doc = {
            "dla_pytypes": 1,
            "pid": os.getpid(),
            "t_ms": int((time.monotonic() - _T0) * 1000),
            "gc_objects": count,
            "types": types_full,
        }
        _write_json(path, doc, "types")
        out.append(_entry("histogram", role, path, _now_ms() - t0))
    except BaseException as exc:
        limitations.append(f"py types capture was not written: {exc!r}")
        out.append(_entry("histogram", role, None, _now_ms() - t0, repr(exc)))


# ---- nonheap: threads, tasks, resource warnings

_PATTERN_CAP = 80


def _thread_pattern(name):
    """A thread name with every digit run replaced by `*` (`Thread-3 (work)` is `Thread-* (work)`)."""
    name = str(name)[:_PATTERN_CAP]
    return _re.sub(r"\d+", "*", name) if _re is not None else name


def _install_thread_sites():
    """Remembers where each thread was created: Thread.__init__ stores the project frame."""
    try:
        orig = threading.Thread.__init__

        def init(self, *args, **kwargs):
            try:
                self._dla_site = _creation_site(2)
            except BaseException:
                pass
            orig(self, *args, **kwargs)

        init.__wrapped__ = orig
        threading.Thread.__init__ = init
        _resource["threads"] = True
    except BaseException as exc:
        _cap_notes.append(f"thread creation sites unavailable: {exc!r}")


def _install_asyncio_debug():
    """asyncio keeps the creation stack of each task only in debug mode: ask for it."""
    if os.environ.get("PYTHONASYNCIODEBUG"):
        _resource["tasks_debug"] = True
        return
    os.environ["PYTHONASYNCIODEBUG"] = "1"
    _resource["tasks_debug"] = True
    try:
        import logging

        # Debug mode reports slow callbacks on stderr; that is noise in a measured run.
        logging.getLogger("asyncio").setLevel(logging.ERROR)
    except BaseException:
        pass


def _warning_kind(message):
    """A stable, plain label for a ResourceWarning: digit runs (pids, ports) become `*`, and a
    message that is not plain words (it may carry a name, path or secret) is the category."""
    import re

    text = str(message).strip().split("<", 1)[0].strip()
    text = re.sub(r"\d+", "*", text)[:60].strip()
    if not re.fullmatch(r"[A-Za-z][A-Za-z *_]*", text):
        return "ResourceWarning"
    return text


_DETECT_LINES_PER_KEY = 20  # lines one (kind, site) prints in the detector pass
_DETECT_KEYS = 50  # distinct (kind, site) keys that print, at most
_detect_lines = {}  # (kind, site, at exit) -> lines printed
_detect_full = set()  # the `exiting` values whose key cap was reached (one overflow line each)


def _report_warning(kind, site, why):
    """The detector pass prints one line per unclosed object, at the project line that made it (the
    runner reads it from the log). `ResourceWarning: <kind> made at <file>:<line>`; with no project
    frame, `... made at no project frame (<why>)`, which holds no path and line; ` (alive at exit)` is
    added when the interpreter is shutting down (something held the object until then). At most
    `_DETECT_LINES_PER_KEY` lines per key and `_DETECT_KEYS` keys of each kind (collected, alive at exit), so
    `count` of a hit is a floor; one `dla agent:` line says when a kind reached its cap."""
    try:
        exiting = bool(sys.is_finalizing())
        key = (kind, site, exiting)
        seen = _detect_lines.get(key)
        if seen is None:
            # Each kind of hit (collected, alive at exit) has its own cap: collected hits must not use up the
            # keys of the held objects, which are the only ones that stay leads.
            if sum(1 for k in _detect_lines if k[2] == exiting) >= _DETECT_KEYS:
                if exiting not in _detect_full:
                    _detect_full.add(exiting)
                    stream = sys.stderr
                    if stream is not None:
                        kind_text = "alive at exit" if exiting else "collected"
                        stream.write(f"dla agent: detector lines for more than {_DETECT_KEYS} {kind_text} sites are not printed (cap reached)\n")
                return
            seen = 0
        if seen >= _DETECT_LINES_PER_KEY:
            return
        _detect_lines[key] = seen + 1
        where = site if site is not None else f"no project frame ({why})"
        line = f"ResourceWarning: {kind} made at {where}" + (" (alive at exit)" if exiting else "")
        stream = sys.stderr
        if stream is not None:
            stream.write(line + "\n")
    except BaseException:
        pass


def _install_resource_warnings(report=False):
    """Counts ResourceWarnings per allocation site (the warning's source object has a tracemalloc
    traceback). With `report` (the detector pass) each warning also prints one line, and the stock
    warning line is not printed."""
    try:
        import warnings

        # In front of the filters of the environment: a warning is passed on, not raised in the finalizer.
        warnings.simplefilter("always", ResourceWarning)

        def count(message, category, source):
            site = None
            why = "no allocation traceback"
            try:
                import tracemalloc

                tb = tracemalloc.get_object_traceback(source) if source is not None else None
                if tb is not None:
                    for frame in reversed(tb):  # newest first
                        rel = _project_rel(frame.filename)
                        if rel is not None:
                            site = f"{rel}:{frame.lineno}"
                            break
                    if site is None:
                        # `total_nframe` of a traceback of one object is not always set: a traceback as
                        # long as the limit with no project frame in it was cut (the outermost frame of a
                        # run is the script, which is in the project, unless it was cut off).
                        total = getattr(tb, "total_nframe", None)
                        if total is None:
                            total = len(tb) + (1 if len(tb) >= tracemalloc.get_traceback_limit() else 0)
                        if total > len(tb):
                            why = f"frames cut at {len(tb)}"
                        else:
                            why = f"no project frame in the last {len(tb)} frames"
            except BaseException:
                pass
            kind = _warning_kind(message)
            _resource["warn_total"] += 1
            if len(_resource["warnings"]) < 500:
                _resource["warnings"][(kind, site)] += 1
            if report:
                _report_warning(kind, site, why)

        orig_impl = getattr(warnings, "_showwarnmsg_impl", None)
        if orig_impl is not None:

            def impl(msg):
                if issubclass(msg.category, ResourceWarning):
                    count(msg.message, msg.category, getattr(msg, "source", None))
                    return
                return orig_impl(msg)

            warnings._showwarnmsg_impl = impl
        else:
            orig_show = warnings.showwarning

            def show(message, category, filename, lineno, file=None, line=None, source=None):
                if issubclass(category, ResourceWarning):
                    count(message, category, source)
                    return
                return orig_show(message, category, filename, lineno, file, line)

            warnings.showwarning = show
            _cap_notes.append("ResourceWarning sites unavailable on this python (the warnings hook gets no source object)")
    except BaseException as exc:
        _cap_notes.append(f"ResourceWarning counting unavailable: {exc!r}")


def _task_rows(objs):
    asyncio = sys.modules.get("asyncio")
    task_type = getattr(asyncio, "Task", None) if asyncio is not None else None
    if task_type is None:
        return 0, []
    groups = collections.Counter()
    total = 0
    for obj in objs:
        if type(obj) is not task_type and not isinstance(obj, task_type):
            continue
        try:
            if obj.done():
                continue
            coro = obj.get_coro()
            name = getattr(coro, "__qualname__", None) or type(coro).__name__
            frame = getattr(coro, "cr_frame", None) or getattr(coro, "gi_frame", None)
            where = None
            if frame is not None:
                rel = _project_rel(frame.f_code.co_filename)
                where = f"{rel}:{frame.f_lineno}" if rel is not None else None
            site = None
            for fs in reversed(getattr(obj, "_source_traceback", None) or []):  # newest first
                rel = _project_rel(getattr(fs, "filename", None))
                if rel is not None:
                    site = f"{rel}:{fs.lineno}"
                    break
            total += 1
            groups[(name, where, site)] += 1
        except BaseException:
            continue
    rows = [{"coro": k[0], "frame": k[1], "site": k[2], "count": n} for k, n in groups.most_common(_GROUPS_CAP)]
    return total, rows


def _capture_resources(out, directory, x, objs, limitations):
    t0 = _now_ms()
    role = "threads, asyncio tasks and resource warnings by creation site"
    try:
        threads = [t for t in threading.enumerate() if not str(t.name).startswith("dla-")]
        tgroups = collections.Counter()
        for t in threads:
            tgroups[(_thread_pattern(t.name), getattr(t, "_dla_site", None))] += 1
        task_total, task_rows = _task_rows(objs)
        notes = [
            "a thread's site is the project frame that created it (not the frame it runs in)",
            "ResourceWarning counts are cumulative: a warning is raised when an unclosed object is collected",
        ]
        if not _resource["threads"]:
            notes.append("thread creation sites were not recorded")
        if not _resource["tasks_debug"]:
            notes.append("asyncio debug mode was off: tasks have no creation site")
        elif not task_rows:
            notes.append("no pending asyncio task at this point")
        _cap_seq["nonheap"] += 1
        path = os.path.join(directory, f"py-{_cap_seq['nonheap']}.nonheap.json")
        doc = {
            "dla_py_resources": 1,
            "pid": os.getpid(),
            "x": x,
            "t_ms": int((time.monotonic() - _T0) * 1000),
            "threads": {
                "total": len(threads),
                "groups": [{"pattern": k[0], "site": k[1], "count": n} for k, n in tgroups.most_common(_GROUPS_CAP)],
            },
            "tasks": {"total": task_total, "debug": _resource["tasks_debug"], "groups": task_rows},
            "resource_warnings": {
                "total": _resource["warn_total"],
                "groups": [
                    {"what": k[0], "site": k[1], "count": n} for k, n in _resource["warnings"].most_common(_GROUPS_CAP)
                ],
            },
            "limitations": notes,
        }
        _write_json(path, doc)
        out.append(_entry("nonheap", role, path, _now_ms() - t0))
    except BaseException as exc:
        limitations.append(f"py nonheap capture was not written: {exc!r}")
        out.append(_entry("nonheap", role, None, _now_ms() - t0, repr(exc)))


def _capture_now(phase, x, last, types_full, objs, limitations, counted=None):
    """Takes the captures due at this record; returns the entries for its "captures" array."""
    global _cap_taken, _cap_final
    out = []
    if not _CAPTURE_ON or _cap_final:
        return out
    driver = phase == "checkpoint"
    final = (not driver) or last
    here = True
    if driver and _trace_state == "pending":
        # The loop's warm-up (tracing starts after it): no capture, no dump point is counted.
        if last:
            limitations.append("no capture: tracemalloc had not started (the series ended at the warm-up)")
        else:
            limitations.append("tracemalloc starts after this checkpoint (warm-up): no capture is taken here")
        return out
    if driver:
        _cap_taken += 1
        if _trace_state == "on":
            # Dump points are numbered over the traced checkpoints only: the warm-up is not one.
            here = _dump_here(_traced_ckpts, 0, _int_env("DLA_ROUNDS", 0), _int_env("DLA_CAPTURE_DUMPS", 4))
        else:
            here = _dump_here(_cap_taken, _int_env("DLA_WARMUP", 0), _int_env("DLA_ROUNDS", 0), _int_env("DLA_CAPTURE_DUMPS", 4))
    try:
        directory = _capture_dir()
    except BaseException as exc:
        limitations.append(f"capture directory unusable: {exc!r}")
        return out
    for kind in sorted(_CAPTURE_KINDS):
        if kind not in ("alloc", "histogram", "nonheap", "heap") and final:
            limitations.append(f"--capture {kind} is not written by the python agent (alloc, histogram, nonheap and heap are)")
    # The retention walk is taken first at every final: it reuses the block counts of this record,
    # so the order costs nothing, and a kill later in the record then leaves the walk written.
    walked = False
    if "heap" in _CAPTURE_KINDS and final:
        _capture_heap(out, directory, objs, counted, final, limitations)
        walked = True
    if "alloc" in _CAPTURE_KINDS and (here or final) and _step_fits("alloc", "allocation profile", final, limitations):
        t_step = time.monotonic()
        _capture_tracemalloc(out, directory, limitations)
        _deadline_note("alloc", time.monotonic() - t_step)
    t_step = time.monotonic()
    took_other = False
    if "histogram" in _CAPTURE_KINDS and (here or final) and _step_fits("other", "type histogram", final, limitations):
        _capture_types(out, directory, types_full, len(objs), limitations)
        took_other = True
    if "nonheap" in _CAPTURE_KINDS and (here or final) and _step_fits("other", "non-heap capture", final, limitations):
        _capture_resources(out, directory, x, objs, limitations)
        took_other = True
    if took_other:
        _deadline_note("other", time.monotonic() - t_step)
    if "heap" in _CAPTURE_KINDS and (here or final) and not walked:
        _capture_heap(out, directory, objs, counted, final, limitations)
    if final:
        _cap_final = True
        if "alloc" in _CAPTURE_KINDS and _memray_wanted():
            _finish_memray(out, directory, limitations)
    return out


# ---------------------------------------------------------------------------------------------
# gc.freeze: objects moved to the permanent generation are never collected
# ---------------------------------------------------------------------------------------------

_freeze_lock = threading.Lock()  # not _lock: a dump holds that one for as long as a probe walk
_freeze = {"on": False, "called": False, "sites": {}, "hid": {}, "unknown": False, "covered": 0, "base": 0}
# sites: call site -> objects it froze. hid: probed path -> instances of its class alive at a freeze
# call. unknown: a freeze whose instances could not be counted. covered: the largest freeze count the
# wrapper has seen and not seen fall (a rise above it is a freeze the wrapper did not see).
_FREEZE_SCAN_SECS = 2.0  # the most time the count of instances at one freeze call may take
_FREEZE_SCAN_CHUNK = 200_000


def _freeze_count():
    try:
        return gc.get_freeze_count()
    except BaseException:
        return None


def _split_freeze(current):
    """`{site: share}` summing to `current`, each site in proportion to what it froze.
    Objects frozen earlier and since freed by reference counting leave the count, so a plain
    cumulative sum per site would exceed it."""
    sites = _freeze["sites"]
    total = sum(sites.values())
    if current is None or current <= 0 or total <= 0:
        return {site: 0 for site in sites}
    shares = {site: current * n // total for site, n in sites.items()}
    left = current - sum(shares.values())
    for site in sorted(sites, key=lambda k: (-(current * sites[k] % total), k))[:left]:
        shares[site] += 1
    return shares


def _freeze_hides(path, frozen_now):
    """Whether frozen objects may hide instances of the class of `path`: not when nothing is frozen;
    yes when an instance of the class was alive at a freeze call, or when that is not known (a failed
    or over-long count, another thread alive at the call, a freeze the wrapper did not see). A freeze
    before any instance existed hides nothing: instances made later are not among the frozen ones."""
    if not frozen_now:
        return False
    with _freeze_lock:
        return bool(_freeze["unknown"] or _freeze["hid"].get(path, 0) > 0)


def _freeze_checkpoint(frozen_now):
    """The freeze bookkeeping at one instance index: the count only ever lowers `covered` here, so a
    rise above it is a freeze the wrapper did not see (a call through the original function, a stale
    reference, or a freeze before the agent started). Nothing frozen: everything is scanned again."""
    try:
        with _freeze_lock:
            if frozen_now == 0:
                _freeze["hid"].clear()
                _freeze["unknown"] = False
                _freeze["covered"] = 0
                return
            _freeze["covered"] = min(_freeze["covered"], frozen_now)
            if frozen_now > max(_freeze["covered"], _freeze["base"]):
                _freeze["unknown"] = True
    except BaseException:
        pass


def _note_freeze_instances():
    """Called before the real `gc.freeze`: counts the instances of every probed class that are alive
    now (they are about to be frozen), per probed path. Any doubt sets `unknown`, which hides every path
    (today's behaviour): another live thread that is not the agent's (an instance could be made between
    this count and the freeze), a failed count, a count over its time. Never raises."""
    try:
        if not (_instance_specs() or _fallback_specs()):
            return
        probed = _probed_classes()
        if not probed:
            return  # no probed class is loaded: nothing probed can be frozen
        me = threading.current_thread()
        for thread in threading.enumerate():
            if thread is not me and not str(thread.name).startswith("dla-"):
                with _freeze_lock:
                    _freeze["unknown"] = True
                return
        wanted = {}
        for _path, classes in probed:
            wanted.update(classes)
        deadline = time.monotonic() + _FREEZE_SCAN_SECS
        counts = {}
        objs = gc.get_objects()
        for start in range(0, len(objs), _FREEZE_SCAN_CHUNK):
            if time.monotonic() > deadline:
                raise TimeoutError("the count of instances at a freeze call took too long")
            part = objs[start : start + _FREEZE_SCAN_CHUNK]
            flags = map(wanted.__contains__, map(id, map(type, part)))
            for obj in itertools.compress(part, flags):
                counts[id(type(obj))] = counts.get(id(type(obj)), 0) + 1
        del objs
        with _freeze_lock:
            for path, classes in probed:
                if _freeze["hid"].get(path, 0) > 0:
                    continue
                n = sum(counts.get(tid, 0) for tid in classes)
                if n > 0:
                    _freeze["hid"][path] = n
    except BaseException:
        try:
            with _freeze_lock:
                _freeze["unknown"] = True
        except BaseException:
            pass


def _install_stack_on_signal():
    """Print every thread's stack to stderr (the run's log) when the runner sends SIGQUIT before
    it stops a process that did not exit. The process goes on afterwards; the runner's kill follows."""
    try:
        import faulthandler
        import signal

        if hasattr(faulthandler, "register") and hasattr(signal, "SIGQUIT"):
            faulthandler.register(signal.SIGQUIT, file=sys.stderr, all_threads=True, chain=False)
    except BaseException:
        pass


def _install_gc_freeze():
    """Wraps gc.freeze and gc.unfreeze to attribute the frozen objects to the calling project
    frame. The bookkeeping never raises; the real call's own result and errors are the target's."""
    freeze = getattr(gc, "freeze", None)
    unfreeze = getattr(gc, "unfreeze", None)
    if freeze is None or _freeze_count() is None:
        return

    def dla_freeze(*args, **kwargs):
        before = None
        try:
            with _freeze_lock:
                before = _freeze_count()
                if before is not None:
                    # Rebase on what is still frozen, so the earlier sites keep their true share.
                    _freeze["sites"] = _split_freeze(before)
                    if before > max(_freeze["covered"], _freeze["base"]):
                        _freeze["unknown"] = True  # objects were frozen without this wrapper: not seen
        except BaseException:
            pass
        _note_freeze_instances()
        result = freeze(*args, **kwargs)
        try:
            with _freeze_lock:
                after = _freeze_count()
                _freeze["called"] = True
                if after is not None:
                    _freeze["covered"] = after
                if before is not None and after is not None:
                    try:
                        site = _creation_site(2) or "<non-project>"
                    except BaseException:
                        site = "<non-project>"  # the group is kept, only its site is lost
                    sites = _freeze["sites"]
                    sites[site] = sites.get(site, 0) + max(after - before, 0)
        except BaseException:
            pass
        return result

    def dla_unfreeze(*args, **kwargs):
        result = unfreeze(*args, **kwargs)
        try:
            with _freeze_lock:
                _freeze["covered"] = 0
                # Keep the sites so the group reads zero afterwards instead of vanishing.
                _freeze["sites"] = {site: 0 for site in _freeze["sites"]}
        except BaseException:
            pass
        return result

    dla_freeze.__name__ = "freeze"
    dla_unfreeze.__name__ = "unfreeze"
    gc.freeze = dla_freeze
    if unfreeze is not None:
        gc.unfreeze = dla_unfreeze
    _freeze["on"] = True


def _freeze_baseline():
    """At the agent's start: some interpreter builds keep objects of their own in the permanent
    generation from their start (and put them back at the next collection after gc.unfreeze). They
    are no instances of a probed class while none of the probed modules is loaded, since a class
    exists before its instances. That count is the floor (`base`): a count at or under it hides
    nothing. With a probed module already loaded the floor stays 0, so the count is a freeze the
    wrapper did not see. Never raises."""
    try:
        count = _freeze_count()
        if not count:
            return
        mods = {spec[1] for spec in _instance_specs()} | {spec[1] for spec in _fallback_specs()}
        if any(_find_modules(m) for m in mods):
            return
        with _freeze_lock:
            _freeze["base"] = count
            _freeze["covered"] = max(_freeze["covered"], count)
    except BaseException:
        pass


def _freeze_floor():
    """The count of frozen objects that hides nothing (`_freeze_baseline`)."""
    return _freeze["base"]


def _freeze_record(rec, limitations):
    """Adds the `py.gc_frozen` group (after any freeze call) and the limitation line (whenever
    the permanent generation holds objects, whoever put them there)."""
    count = _freeze_count()
    if _freeze["on"] and _freeze["called"]:
        with _freeze_lock:
            shares = _split_freeze(count)
        if shares:
            rec.setdefault("groups", {})["py.gc_frozen"] = shares
        elif count:
            limitations.append(
                "reduced record: gc.freeze was called but py.gc_frozen has no site to group by, so the column is missing"
            )
    if count and not _freeze["called"] and count <= _freeze["base"]:
        limitations.append(
            f"the interpreter keeps {count} objects of its own in the permanent generation (there before the agent started, when no probed module was loaded): py.gc_objects and the type counts exclude them"
        )
    elif count:
        limitations.append(
            f"gc.freeze moved {count} objects into the permanent generation: py.gc_objects and the type counts exclude them"
        )


# ---------------------------------------------------------------------------------------------
# py.blocks: live traced blocks per allocation site (driver mode)
# ---------------------------------------------------------------------------------------------
#
# At each checkpoint, after the forced collections, the live blocks tracemalloc traces are counted
# by site: the first frame, from the innermost outward, that lies in the project and is neither a
# test file nor a file of the harness (the agent, the driver). The record carries these counts as
# `group_counts: {"py.blocks": {site: blocks}}` and nothing is kept for the next checkpoint (but the
# file-name cache, which fills once), so the agent's own bookkeeping cannot read as growth. The
# series builder picks the sites that grew. At most _BLOCKS_SITES_CAP sites are written per record
# (the largest counts); a record that hit the bound lists `py.blocks` in `group_capped`.
#
# Order inside a checkpoint: the snapshot and the grouping run right after the two collections and
# BEFORE py.traced, py.traced_peak and the OS values are read, at every checkpoint alike. The
# snapshot's transient memory (freed at once, but the allocator keeps part of it) is then in every
# reading, the warm-up checkpoints' and the first measured one's included, so the first measured
# point is not cheaper than the later ones. The counts dict of the checkpoint lives until its
# record is written: it weighs the same on every point of a run whose number of sites is stable.

_BLOCKS_SITES_CAP = 5000  # sites kept per checkpoint (the largest counts), so memory stays bounded
_BLOCKS_TEST_DIRS = frozenset(("test", "tests", "__tests__", "__mocks__", "testing", "spec", "specs"))
_blocks = {"own": {}, "files": {}, "agent": {}}  # file name -> answer caches: they fill once
# The drivers the harness writes: the generic hook driver and the pytest loop (the project's own tests).
_DRIVER_FILES = ("dla_harness.py", "dla_pytest_loop.py")


def _is_test_rel(rel):
    """The rule `FileInfo.is_test` of the workload discovery applies to a Python file: a file under
    a test directory, `test_*` and `*_test`, `conftest.py`, and the entry files `setup.py` and
    `__main__.py`. `rel` is project-relative with '/' separators."""
    parts = rel.split("/")
    name = parts[-1]
    stem = name.rsplit(".", 1)[0] if "." in name else name
    return (
        any(d in _BLOCKS_TEST_DIRS for d in parts[:-1])
        or stem.startswith("test_")
        or stem.endswith("_test")
        or name == "conftest.py"
        or stem in ("setup", "__main__")
    )


def _harness_file(filename):
    """True for a file of the harness: the agent's directory (which also holds the driver the
    harness copied there) and the main script when it is a driver (`dla_harness.py`, or
    `dla_pytest_loop.py`, the loop over the project's own tests)."""
    got = _blocks["own"].get(filename)
    if got is None:
        real = os.path.realpath(filename)
        got = real.startswith(os.path.realpath(_HERE) + os.sep)
        if not got:
            main = getattr(sys.modules.get("__main__"), "__file__", None)
            got = bool(main) and os.path.basename(main) in _DRIVER_FILES and real == os.path.realpath(main)
        if len(_blocks["own"]) < 20000:
            _blocks["own"][filename] = got
    return got


def _source_rel(filename):
    """Path of a file of the project the scratch copy was made from (DLA_SOURCE_ROOT), relative to
    that project, else None. A library installed in editable mode runs from there, not from the
    copy; the copy keeps the project's layout, so the path names the same line in both. The run's
    own directory (.dla), the repository metadata and installed packages are not the project."""
    root = _env("DLA_SOURCE_ROOT")
    if root is None or not filename or filename.startswith("<"):
        return None
    got = _source_cache.get(filename, 0)
    if got != 0:
        return got
    out = None
    low = filename.replace("\\", "/")
    if "/site-packages/" not in low and "/dist-packages/" not in low:
        resolved = _source_cache.get(None)
        if resolved is None:
            resolved = _source_cache[None] = os.path.realpath(root)  # the root once
        real = os.path.realpath(filename)
        if real.startswith(resolved + os.sep):
            rel = real[len(resolved) + 1 :].replace(os.sep, "/")
            out = None if rel.split("/", 1)[0] in (".dla", ".git") else rel
    if len(_source_cache) < 20000:
        _source_cache[filename] = out
    return out


def _agent_made(filename):
    """True when `filename` is this file: a block whose innermost frame is here was made by the
    agent's own code (the line counter's numbers, the notes it keeps), not by the project line
    below it."""
    got = _blocks["agent"].get(filename)
    if got is None:
        got = (not filename.startswith("<")) and os.path.realpath(filename) == _AGENT_FILE
        if len(_blocks["agent"]) < 20000:
            _blocks["agent"][filename] = got
    return got


def _block_file(filename):
    """The project-relative path of `filename` when blocks made there count, else None."""
    rel = _project_rel(filename) or _source_rel(filename)
    if rel is None or _is_test_rel(rel) or _harness_file(filename):
        return None
    return rel


def _block_site(traceback):
    """The `file:line` site of a block: the first frame of its tracemalloc traceback, from the
    innermost outward, that lies in the project (see `_block_file`), else None. A block the agent
    made itself (`_agent_made` of its innermost frame) has no site."""
    files = _blocks["files"]  # file name -> counting path or None, kept across checkpoints
    # tracemalloc lists the oldest frame first; indexing is several times faster than `reversed()`
    last = len(traceback) - 1
    if last >= 0 and _agent_made(traceback[last].filename):
        return None
    for index in range(last, -1, -1):
        frame = traceback[index]
        name = frame.filename
        rel = files.get(name, 0)
        if rel == 0:
            rel = _block_file(name)
            if len(files) < 20000:
                files[name] = rel
        if rel is not None:
            return f"{rel}:{frame.lineno}"
    return None


def _count_blocks():
    """`{site: live traced blocks}` for the project's allocation sites right now."""
    import tracemalloc

    if not tracemalloc.is_tracing():
        raise RuntimeError("tracemalloc is not tracing")
    # The collector is off while the snapshot is grouped: it allocates millions of tuples, and
    # the collections they would trigger are the agent's own work, not the program's.
    was_on = gc.isenabled()
    gc.disable()
    try:
        snap = tracemalloc.take_snapshot()
        stats = snap.statistics("traceback")
        del snap
    finally:
        if was_on:
            gc.enable()
    counts = {}
    for st in stats:
        site = _block_site(st.traceback)
        if site is not None:
            counts[site] = counts.get(site, 0) + st.count
    capped = len(counts) > _BLOCKS_SITES_CAP
    if capped:
        counts = dict(sorted(counts.items(), key=lambda kv: (-kv[1], kv[0]))[:_BLOCKS_SITES_CAP])
    return counts, capped


def _blocks_checkpoint(limitations):
    """Counts the blocks now; returns `(counts, capped)`, or None with a limitation when it cannot."""
    try:
        import tracemalloc

        if tracemalloc.get_traceback_limit() == 1:
            limitations.append(
                "py.blocks sees only the innermost frame of a block (tracemalloc keeps 1 frame in a driver run): a block a library function allocates for project code has no site; DLA_TRACEMALLOC_FRAMES=<n> keeps n frames"
            )
    except BaseException:
        pass
    try:
        counts, capped = _count_blocks()
        if capped:
            limitations.append(
                f"py.blocks keeps the {_BLOCKS_SITES_CAP} sites with the most blocks at this checkpoint: a site below them has no reading here"
            )
        return counts, capped
    except BaseException as exc:
        limitations.append(f"reduced record: py.blocks could not be counted ({exc!r}), so the allocation-site columns are missing")
        return None


# ---------------------------------------------------------------------------------------------
# heap: who holds the live objects of the lines that grew (DLA_CAPTURE=heap)
# ---------------------------------------------------------------------------------------------
#
# py.blocks says WHERE the surviving objects were made. This capture says WHO keeps them. It runs
# at the last dump point of the process and writes `py-<n>.retain.json`:
#
#   1. Sites. The block count per site (the counting of py.blocks, the same functions) is kept at
#      the first dump point; at the last one the sites that grew are taken, largest growth first.
#      With one dump point only, the largest sites are taken and a limitation says so.
#   2. Objects. One pass over every object the collector tracks and every object such an object
#      refers to (and, through untracked containers such as tuples, the objects they refer to):
#      `tracemalloc.get_object_traceback` and the site rule of py.blocks say where each was made.
#      Per site a reservoir keeps a bounded number of them, spread over the whole pass.
#   3. Holders. The same pass builds the referrer relation (child id -> parents) once. From each
#      kept object a breadth first search toward a root runs on that relation. A root is the
#      `__dict__` of a module in sys.modules, a class dictionary, a frame that is running on a
#      thread or suspended in a generator or coroutine, or an object no tracked object refers to
#      (in that order of preference among roots at the same depth).
#   4. The chains of a site are grouped by signature and written. Values are not written unless
#      DLA_RAW_VALUES is set to a true value: a dict key is then shown as its type.
#
# Nothing built here survives the call (the relation of a large heap is large): the only thing
# kept between dump points is the block count per site of the first one. The agent's own frames
# (the ones of this file) are not part of the relation and cannot be a root. The collector is off
# while the pass runs: it allocates millions of containers and its collections are not the
# program's. Every number of a bound below is a constant here.

_HEAP_SITES_CAP = 12  # sites looked at
_HEAP_KEEP_PER_SITE = 40  # objects kept per site (a reservoir over the whole pass)
_HEAP_DEPTH = 40  # steps from a kept object to its root, at most
_HEAP_SECS = 60.0  # time bound of the whole capture (DLA_HEAP_SECS changes it)
_HEAP_SCAN_SHARE = 0.6  # share of the time bound the scan may use: the rest is for the walks, which always happen
_HEAP_WALK_NODES = 300_000  # objects one search may visit, so one object cannot use the time of all
_HEAP_LINK_SCAN = 200_000  # entries looked at to name how a container holds an object
_HEAP_TEXT_CAP = 80  # characters of any written text
_heap_base = {"counts": None}  # site -> blocks at the first dump point (no project object)
_HEAP_ATOMS = (str, int, float, bytes, bool, complex, type(None), range, bytearray)
_HEAP_GENS = (types.GeneratorType, types.CoroutineType, types.AsyncGeneratorType)
# Types whose objects hold other objects: the scan reads them before the rest, so that a scan the time
# bound stops has read the holders first (the leaves hold little).
_HEAP_CONTAINERS = frozenset((dict, list, tuple, set, frozenset, type, collections.deque, types.FrameType))
_HEAP_FIND_SHARE = 0.5  # share of the scan's time the first look at every object may use
_HEAP_NEAR_STEPS = 8  # holders of holders read first: how many steps from the objects found
_HEAP_NEAR_LEVEL = 5000  # objects whose holders one step looks for, at most
_HEAP_SITE_CACHE_CAP = 20_000  # distinct tracebacks whose site is remembered during one scan


def _heap_secs():
    raw = _env("DLA_HEAP_SECS")
    try:
        value = float(raw) if raw is not None else _HEAP_SECS
    except ValueError:
        return _HEAP_SECS
    return value if value > 0 else _HEAP_SECS


def _heap_raw_values():
    return (_env("DLA_RAW_VALUES") or "").strip().lower() in ("1", "true", "yes", "on")


def _heap_cut(text):
    text = str(text)
    return text if len(text) <= _HEAP_TEXT_CAP else text[:_HEAP_TEXT_CAP]


def _heap_type(obj):
    try:
        return _heap_cut(_type_name(type(obj)))
    except BaseException:
        return "?"


def _heap_path(filename):
    """The name of a file in a chain: relative to the project when it is a file of it, in the
    scratch copy or in the source tree it was copied from (the rule of the growing lines), else
    `<outside>/` and the file name, never an absolute path."""
    if filename.startswith("<"):
        return filename
    rel = _project_rel(filename) or _source_rel(filename)
    if rel is not None:
        return rel
    return "<outside>/" + (filename.replace("\\", "/").rsplit("/", 1)[-1] or "?")


_heap_places = {}  # (file name, line) -> the place written; bounded


def _heap_file_line(filename, line):
    key = (filename, line)
    got = _heap_places.get(key)
    if got is not None:
        return got
    got = _heap_file_line_uncached(filename, line)
    if len(_heap_places) < 50000:
        _heap_places[key] = got
    return got


def _heap_file_line_uncached(filename, line):
    shown = _heap_path(filename) if filename else "?"
    tail = f":{line}"
    if len(shown) + len(tail) > _HEAP_TEXT_CAP:
        shown = "..." + shown[len(shown) - (_HEAP_TEXT_CAP - len(tail) - 3) :]  # the line stays whole
    return shown + tail


def _heap_at(obj):
    """`file:line` of an object that has a place in code: a function, a frame, a traceback, a
    generator or coroutine, a bound method. None for the rest (an instance is named by its type)."""
    try:
        tp = type(obj)
        if issubclass(tp, types.MethodType):
            obj = obj.__func__
            tp = type(obj)
        if issubclass(tp, types.FunctionType):
            return _heap_file_line(obj.__code__.co_filename, obj.__code__.co_firstlineno)
        if issubclass(tp, types.FrameType):
            return _heap_file_line(obj.f_code.co_filename, obj.f_lineno)
        if issubclass(tp, types.TracebackType):
            return _heap_file_line(obj.tb_frame.f_code.co_filename, obj.tb_lineno)
        if issubclass(tp, _HEAP_GENS):
            code = getattr(obj, "gi_code", None) or getattr(obj, "cr_code", None) or getattr(obj, "ag_code", None)
            frame = getattr(obj, "gi_frame", None) or getattr(obj, "cr_frame", None) or getattr(obj, "ag_frame", None)
            line = frame.f_lineno if frame is not None else code.co_firstlineno
            return _heap_file_line(code.co_filename, line)
        if issubclass(tp, types.CodeType):
            return _heap_file_line(obj.co_filename, obj.co_firstlineno)
    except BaseException:
        pass
    return None


def _heap_dict_of(obj):
    """The `__dict__` of an instance when it has one, found without running the program's code."""
    try:
        got = object.__getattribute__(obj, "__dict__")
    except BaseException:
        return None
    return got if isinstance(got, dict) else None


def _heap_key_text(key, raw):
    """A dict key is a value: its type unless raw values are allowed."""
    if raw:
        try:
            return _heap_cut(repr(key))
        except BaseException:
            pass
    return "<" + _heap_type(key) + ">"


def _heap_link(parent, child, owner, raw, names=False):
    """How `parent` holds `child`, read cheaply, or None. `owner` is what holds `parent` (it
    tells an instance's `__dict__` from another dict: its keys are attribute names, not values).
    `names` says the keys of `parent` are names (a module or class dictionary). Never runs the
    program's code and never raises."""
    try:
        tp = type(parent)
        if issubclass(tp, dict):
            for count, (key, value) in enumerate(parent.items()):
                if count >= _HEAP_LINK_SCAN:
                    return None
                if value is child:
                    if isinstance(key, str) and (names or (owner is not None and _heap_dict_of(owner) is parent)):
                        return "." + _heap_cut(key)
                    return "[" + _heap_key_text(key, raw) + "]"
                if key is child:
                    return "[key]"
            return None
        if issubclass(tp, (list, tuple, collections.deque)):
            for count, value in enumerate(parent):
                if count >= _HEAP_LINK_SCAN:
                    return None
                if value is child:
                    return f"[{count}]"
            return None
        if issubclass(tp, (set, frozenset)):
            return "{member}"
        if issubclass(tp, types.TracebackType):
            if parent.tb_frame is child:
                return "tb_frame"
            if parent.tb_next is child:
                return "tb_next"
            return None
        if issubclass(tp, types.FrameType):
            if parent.f_back is child:
                return "f_back"
            for name, value in list(parent.f_locals.items()):
                if value is child:
                    return "f_locals." + _heap_cut(name)
            return None
        if issubclass(tp, types.CellType):
            return "cell_contents"
        if issubclass(tp, types.MethodType):
            return "__self__" if parent.__self__ is child else "__func__"
        if issubclass(tp, types.FunctionType):
            for index, cell in enumerate(parent.__closure__ or ()):
                if cell is child:
                    return f"__closure__[{index}]"
            for name in ("__defaults__", "__kwdefaults__", "__dict__", "__globals__"):
                if getattr(parent, name, None) is child:
                    return name
            return None
        if issubclass(tp, _HEAP_GENS):
            frame = getattr(parent, "gi_frame", None) or getattr(parent, "cr_frame", None) or getattr(parent, "ag_frame", None)
            if frame is child:
                return "frame"
            if frame is not None:
                for name, value in list(frame.f_locals.items()):
                    if value is child:
                        return "f_locals." + _heap_cut(name)
            return None
        if issubclass(tp, BaseException):
            for name in ("__traceback__", "__cause__", "__context__", "args"):
                if getattr(parent, name, None) is child:
                    return name
        table = _heap_dict_of(parent)
        if table is not None:
            if table is child:
                return "__dict__"
            for count, (key, value) in enumerate(table.items()):
                if count >= _HEAP_LINK_SCAN:
                    break
                if value is child and isinstance(key, str):
                    return "." + _heap_cut(key)
        for klass in tp.__mro__:
            slots = klass.__dict__.get("__slots__", ())
            for name in (slots,) if isinstance(slots, str) else slots:
                try:
                    if object.__getattribute__(parent, name) is child:
                        return "." + _heap_cut(name)
                except BaseException:
                    continue
    except BaseException:
        pass
    return None


def _raw_site(frames):
    """The site of a block from the raw frames `tracemalloc` keeps for it (innermost first, each
    `(file name, line)`): the same rule as `_block_site`, without a `Traceback` object."""
    files = _blocks["files"]
    if frames and _agent_made(frames[0][0]):
        return None
    for frame in frames:
        name = frame[0]
        rel = files.get(name, 0)
        if rel == 0:
            rel = _block_file(name)
            if len(files) < 20000:
                files[name] = rel
        if rel is not None:
            return f"{rel}:{frame[1]}"
    return None


def _site_finder():
    """`site_of(obj)`: the site of the block of `obj` (as `_block_site` says it), or None. The
    sites of the tracebacks already seen are remembered: a heap has few distinct allocation
    stacks and many objects, and looking a stack up in the project's files frame by frame was
    the larger part of the scan."""
    import tracemalloc

    raw = getattr(tracemalloc, "_get_object_traceback", None)
    try:
        # The raw frames are `((file name, line), ...)`, innermost first, in the interpreters this
        # was written for; anything else is read through the public function.
        probe = raw([0]) if raw is not None else None
        if not (isinstance(probe, tuple) and probe and isinstance(probe[0], tuple) and isinstance(probe[0][0], str)):
            raw = None
    except BaseException:
        raw = None
    if raw is None:
        get_tb = tracemalloc.get_object_traceback

        def slow(obj):
            tb = get_tb(obj)
            return None if tb is None else _block_site(tb)

        return slow
    seen = {}

    def site_of(obj):
        frames = raw(obj)
        if frames is None:
            return None
        site = seen.get(frames, 0)
        if site == 0:
            site = _raw_site(frames)
            if len(seen) < _HEAP_SITE_CACHE_CAP:
                seen[frames] = site
        return site

    return site_of


def _heap_scan(objs, extra, targets, deadline, in_agent, first_ids=()):
    """Finds the objects of the `targets` sites (reservoir per site) and builds the referrer
    relation. A first look at every tracked object finds the objects the capture is about (at most
    half of the time bound of the scan); the holders of what it found (`_heap_ancestors`) and the
    objects named by `first_ids` (the module dictionaries) are then read first, then the other
    containers, then the rest, so that a pass the time bound stops has read the holders. `extra`
    are frames running on threads: the interpreter makes their objects only when asked, so they
    are not in `objs`, and their locals have no other holder. Returns a dict of what it built;
    `timed_out` says the bound stopped the pass, `found_all` that the first look stopped early."""
    import random

    site_of = _site_finder()
    is_tracked = gc.is_tracked
    referents = gc.get_referents
    atoms = _HEAP_ATOMS
    rng = random.Random(20240601)
    first = {}  # child id -> first parent
    more = {}  # child id -> the other parents
    found = {site: [0, 0, 0, []] for site in targets}  # tracked, untracked, seen, kept
    hits = set()  # ids of the untracked objects found, so each counts once
    walked = set()  # ids of the untracked containers already looked into
    class_dicts = {}
    scanned = 0
    timed_out = False
    found_all = True

    def keep(site, obj, untracked):
        rec = found[site]
        rec[untracked] += 1
        rec[2] += 1
        if len(rec[3]) < _HEAP_KEEP_PER_SITE:
            rec[3].append(obj)
        else:
            slot = rng.randrange(rec[2])
            if slot < _HEAP_KEEP_PER_SITE:
                rec[3][slot] = obj

    def edge(child, parent):
        key = id(child)
        if first.get(key) is None:
            first[key] = parent
        else:
            other = more.get(key)
            if other is None:
                more[key] = [parent]
            else:
                other.append(parent)

    def untracked_walk(start):
        stack = [start]
        while stack:
            obj = stack.pop()
            site = site_of(obj)
            if site is not None and site in found and id(obj) not in hits:
                hits.add(id(obj))
                keep(site, obj, 1)
            tp = type(obj)
            if tp in _HEAP_ATOMS:
                continue
            if id(obj) in walked:
                continue
            walked.add(id(obj))
            for ref in referents(obj):
                if ref is tp or ref is None or ref is True or ref is False:
                    continue
                edge(ref, obj)
                if not is_tracked(ref):
                    stack.append(ref)

    def sources(near):
        for item in extra:
            yield item, False
        holders, rest = [], []
        for item in objs:
            if id(item) in near:
                yield item, True
            elif type(item) in _HEAP_CONTAINERS:
                holders.append(item)
            else:
                rest.append(item)
        for item in holders:
            yield item, True
        for item in rest:
            yield item, True

    # 1. Where the objects were made: one cheap look at every tracked object, before anything else, so
    # that the objects the capture is about are found whatever the rest of the pass can still do.
    began = time.monotonic()
    find_deadline = began + (deadline - began) * _HEAP_FIND_SHARE
    looked = 0
    for obj in objs:
        looked += 1
        if not looked & 255 and time.monotonic() > find_deadline:
            found_all = False
            break
        site = site_of(obj)
        if site is not None and site in found:
            keep(site, obj, 0)
    # 2. The holders of what was found, nearest first, are read first in the pass below.
    near = _heap_ancestors([o for rec in found.values() for o in rec[3]], objs, extra, found, began + (deadline - began) * 0.75)
    near.update(first_ids)

    for obj, counted in sources(near):
        scanned += 1
        if not scanned & 127 and time.monotonic() > deadline:
            timed_out = True
            break
        tp = type(obj)
        if tp is types.FrameType and in_agent(obj):
            continue
        refs = referents(obj)
        if not counted:
            # The collector visits the locals of a frame only after it has finished.
            try:
                refs = refs + list(obj.f_locals.values())
            except BaseException:
                pass
        if issubclass(tp, dict):
            # The collector does not visit the keys of a dict whose keys are all strings.
            try:
                refs = refs + [key for key in dict.keys(obj) if type(key) is str]
            except BaseException:
                pass
        if not refs:
            continue
        for ref in refs:
            if ref is tp or ref is None or ref is True or ref is False:
                continue
            key = id(ref)  # the relation: `edge` written out, this loop runs millions of times
            if first.get(key) is None:
                first[key] = obj
            else:
                other = more.get(key)
                if other is None:
                    more[key] = [obj]
                else:
                    other.append(obj)
            if type(ref) in atoms:
                site = site_of(ref)
                if site is not None and site in found and key not in hits:
                    hits.add(key)
                    keep(site, ref, 1)
            elif not is_tracked(ref):
                untracked_walk(ref)
        if issubclass(tp, type):
            try:
                names = list(obj.__dict__)
                for ref in refs:
                    if type(ref) is dict and len(ref) == len(names) and list(ref) == names:
                        class_dicts[id(ref)] = obj
                        break
            except BaseException:
                pass
    return {
        "first": first,
        "more": more,
        "found": found,
        "class_dicts": class_dicts,
        "scanned": scanned,
        "timed_out": timed_out,
        "found_all": found_all,
    }


def _heap_ancestors(seed, objs, extra, found, stop):
    """The ids of the objects that hold `seed`, of those that hold them and so on, a few steps and
    never many (`gc.get_referrers` looks at the whole heap once per step): where the holders of
    the objects the capture is about are, so that they are read first. The agent's own lists are
    left out. `stop` is a time on the monotonic clock after which no further step is taken."""
    mine = {id(objs), id(extra), id(seed), id(found)}
    mine.update(id(rec[3]) for rec in found.values())
    seen = {id(o) for o in seed}
    out = set()
    level = list(seed)
    mine.add(id(level))
    for _ in range(_HEAP_NEAR_STEPS):
        if not level or time.monotonic() > stop:
            break
        mine.add(id(level))
        try:
            holders = gc.get_referrers(*level[:_HEAP_NEAR_LEVEL])
        except BaseException:
            break
        level = []
        mine.add(id(level))
        mine.add(id(holders))
        for h in holders:
            key = id(h)
            if key in seen or key in mine or type(h) is types.FrameType:
                continue
            seen.add(key)
            out.add(key)
            level.append(h)
        holders = None
    return out


def _heap_roots(in_agent):
    """`(module dicts, live frames)`: id -> name for the `__dict__` of each module of sys.modules,
    id -> frame for each frame running on a thread (the agent's own frames left out)."""
    modules = {}
    for name, mod in list(sys.modules.items()):
        try:
            if isinstance(mod, types.ModuleType):
                modules.setdefault(id(mod.__dict__), str(name))
        except BaseException:
            continue
    frames = {}
    try:
        current = sys._current_frames()
        for top in list(current.values()):
            frame = top
            while frame is not None:
                if not in_agent(frame):
                    frames[id(frame)] = frame
                frame = frame.f_back
        current = None
        top = None
        frame = None
    except BaseException:
        pass
    return modules, frames


def _heap_walk(start, relation, roots, own, deadline):
    """Breadth first from `start` toward a root over the referrer relation. Returns
    `(status, path, root)`: `path` runs from `start` to the object the root holds, `root` is
    `(kind, thing)` with kind 'module-global', 'class-attribute', 'frame' or 'no-referrer'.
    status is 'ok', 'depth' (no root within the depth bound), 'none' (the holders end in cycles
    no root reaches), 'time' or 'nodes'.

    Every object on a path found is remembered with its way on (`known`, the fourth member of
    `relation`): a later search that reaches such an object does not walk on from it, it takes the
    rest of that path, so a long list every chain runs through (the traceback of an exception
    raised again and again) is walked once. Such an object counts at the depth it is reached at
    plus the steps it had left, and loses to a root found at a shallower level."""
    first, more, class_dicts, known = relation
    modules, frames = roots
    seen = {id(start)}
    pred = {id(start): None}
    lvl = {id(start): 0}
    level = [start]
    depth = 0
    visited = 0
    pending = []  # (total depth, root rank, node): a known object reached
    names = ("module-global", "class-attribute", "frame", "no-referrer")
    while level and depth < _HEAP_DEPTH:
        best = None
        following = []
        # A traceback held by the traceback before it (`tb_next`) is the same step of the chain as
        # that one (a run of tracebacks counts as one step), so such a holder joins this level.
        for node in level:  # `level` grows while it is walked
            visited += 1
            if visited > _HEAP_WALK_NODES:
                return "nodes", None, None, None
            if not visited & 127 and time.monotonic() > deadline:
                return "time", None, None, None
            key = id(node)
            memo = known.get(key)
            if memo is not None:
                total = depth + memo[1]
                if total < _HEAP_DEPTH:
                    pending.append((total, _HEAP_RANK[memo[2][0]], node))
                continue
            parent = first.get(key)
            if parent is None:
                if best is None or best[0] > 3:
                    best = (3, node, None)
                continue
            extra = more.get(key)
            usable = False
            for p in [parent] + extra if extra else (parent,):
                pid = id(p)
                if pid in own:
                    continue
                usable = True
                if pid in modules:
                    rank = 0
                elif pid in class_dicts:
                    rank = 1
                elif pid in frames or (type(p) in _HEAP_GENS and _heap_gen_live(p)):
                    rank = 2
                else:
                    if pid not in seen:
                        seen.add(pid)
                        pred[pid] = node
                        if type(p) is types.TracebackType and type(node) is types.TracebackType and p.tb_next is node:
                            level.append(p)
                            lvl[pid] = depth
                        else:
                            following.append(p)
                            lvl[pid] = depth + 1
                    continue
                if best is None or rank < best[0]:
                    best = (rank, node, p)
            if not usable and (best is None or best[0] > 3):
                best = (3, node, None)  # held by nothing but the agent's own objects
        here = [c for c in pending if c[0] == depth]
        memo_pick = min(here, key=lambda c: c[1]) if here else None
        if best is not None and (memo_pick is None or best[0] <= memo_pick[1]):
            path = []
            cur = best[1]
            while cur is not None:
                path.append(cur)
                cur = pred[id(cur)]
            path.reverse()  # the object first
            thing = best[2]
            if best[0] == 0:
                thing = (modules[id(thing)], thing)
            elif best[0] == 1:
                thing = (class_dicts[id(thing)], thing)
            root = (names[best[0]], thing)
            _heap_remember(path, lvl, depth, root, known, None)
            return "ok", path, root, None
        if memo_pick is None and pending and not following:
            memo_pick = min(pending, key=lambda c: (c[0], c[1]))
            depth = memo_pick[0]
        if memo_pick is not None:
            joint = memo_pick[2]
            path = []
            cur = pred[id(joint)]  # the objects before the known one
            while cur is not None:
                path.append(cur)
                cur = pred[id(cur)]
            path.reverse()
            root = known[id(joint)][2]
            _heap_remember(path, lvl, memo_pick[0], root, known, joint)
            return "ok", path, root, joint
        level = following
        depth += 1
    return ("depth" if level else "none"), None, None, None


_HEAP_RANK = {"module-global": 0, "class-attribute": 1, "frame": 2, "no-referrer": 3}


def _heap_remember(path, lvl, final, root, known, joint):
    """Records, for each object of `path` (the object first) not known yet, the object after it on
    the way to the root, the levels left, the root and, for a traceback followed by another one,
    the run of tracebacks it starts: `(count, last)`. `joint` is the known object the path ends
    at (the object after the last one), or None when the path ends at the root."""
    after = joint
    for node in reversed(path):
        key = id(node)
        run = None
        if after is not None and type(node) is types.TracebackType and type(after) is types.TracebackType:
            ahead = known[id(after)][3]
            mine = _heap_at(node)
            ahead_ats = ahead[2] if ahead else ((_heap_at(after),) if _heap_at(after) else ())
            run = (
                ahead[0] + 1 if ahead else 2,
                ahead[1] if ahead else after,
                _heap_ats(((mine,) if mine else ()) + ahead_ats),
            )
        if key not in known:
            known[key] = (after, max(final - lvl.get(key, 0), 0), root, run)
        after = node


_HEAP_ATS = 6  # distinct places a run of tracebacks lists, at most


def _heap_ats(places):
    """The distinct places of `places`, in the order met, at most `_HEAP_ATS` of them."""
    seen = []
    for place in places:
        if place not in seen:
            seen.append(place)
            if len(seen) == _HEAP_ATS:
                break
    return tuple(seen)


def _heap_add(items, first, second, count, last, ats=()):
    """Adds a run (`count` objects from `first` to `last`; `second` is the one after `first`; `ats`
    the places the run names) to `items`, joined to the run before it when both are tracebacks."""
    if items:
        f0, s0, c0, l0, a0 = items[-1]
        if type(l0) is types.TracebackType and type(first) is types.TracebackType:
            items[-1] = (f0, s0 if c0 > 1 else first, c0 + count, last, _heap_ats(a0 + ats))
            return
    items.append((first, second, count, last, ats))


def _heap_items(path, joint, known):
    """The path as items `(first, second, count, last)`: a run of tracebacks is one item. The part
    after `joint` is read from the way that is remembered, a run at a time."""
    items = []
    for node in path:
        at = _heap_at(node) if type(node) is types.TracebackType else None
        _heap_add(items, node, None, 1, node, (at,) if at else ())
    node = joint
    while node is not None:
        after, _levels, _root, run = known[id(node)]
        if run:
            _heap_add(items, node, after, run[0], run[1], run[2])
            node = known[id(run[1])][0]
        else:
            at = _heap_at(node) if type(node) is types.TracebackType else None
            _heap_add(items, node, None, 1, node, (at,) if at else ())
            node = after
    return items


def _heap_gen_live(gen):
    try:
        return (getattr(gen, "gi_frame", None) or getattr(gen, "cr_frame", None) or getattr(gen, "ag_frame", None)) is not None
    except BaseException:
        return False


_TEST_RUNNER_TOPS = frozenset(("pytest", "_pytest", "unittest", "pluggy", "nose", "nose2", "doctest"))


def _is_test_code_rel(rel):
    """True for a project-relative path that is test code: a directory named `test` or `tests`, a
    file `test_*.py`, `*_test.py` or `conftest.py`."""
    parts = rel.split("/")
    name = parts[-1]
    stem = name.rsplit(".", 1)[0] if "." in name else name
    return (
        any(d in ("test", "tests") for d in parts[:-1])
        or stem.startswith("test_")
        or stem.endswith("_test")
        or name == "conftest.py"
    )


def _holder_of(modname):
    """Whose a root is, by the module that holds it: "project" (a module of a project source file
    that is not test code), "tests" (the driver module `__main__` or the harness's own, a module of
    a test runner, a file of test code), None when it is neither (a library, the standard library).
    Never raises."""
    try:
        name = str(modname)
        top = name.split(".")[0]
        if name == "__main__" or top in _TEST_RUNNER_TOPS or top in ("dla_harness", "dla_pytest_loop", "sitecustomize"):
            return "tests"
        mod = sys.modules.get(name)
        filename = getattr(mod, "__file__", None) if mod is not None else None
        if not filename:
            return None
        if _harness_file(filename):
            return "tests"
        rel = _project_rel(filename) or _source_rel(filename)
        if rel is None:
            return None
        return "tests" if _is_test_code_rel(rel) else "project"
    except BaseException:
        return None


def _heap_chain(items, root, raw):
    """`(root dict, steps)` for one path (items of `_heap_items`, the object first), as written."""
    kind, thing = root
    holder = None
    named = False
    rootd = {"kind": kind}
    if kind == "module-global":
        name, holder = thing
        named = True
        rootd["module"] = _heap_cut(name)
        of = _holder_of(name)
        if of is not None:
            rootd["of"] = of
    elif kind == "class-attribute":
        cls, holder = thing
        named = True
        rootd["class"] = _heap_cut(_type_name(cls))
        of = _holder_of(getattr(cls, "__module__", None))
        if of is not None:
            rootd["of"] = of
    elif kind == "frame":
        holder = thing
        code = getattr(thing, "f_code", None) or getattr(thing, "gi_code", None) or getattr(thing, "cr_code", None)
        rootd["function"] = _heap_cut(getattr(code, "co_name", "?"))
        rootd["at"] = _heap_at(thing) or "?"
    last = items[-1][3]
    if kind in ("module-global", "class-attribute"):
        via = _heap_link(holder, last, None, raw, names=True)
        rootd["key" if kind == "module-global" else "attribute"] = via[1:] if via and via.startswith(".") else via
    steps = []
    count = len(items)
    for i, (first, _second, run, end, ats) in enumerate(items):
        if i + 1 < count:
            ahead = items[i + 1]
            owner = ahead[1] if ahead[2] > 1 else (items[i + 2][0] if i + 2 < count else None)
            via = _heap_link(ahead[0], end, owner, raw)
        elif holder is not None:
            via = _heap_link(holder, end, None, raw, names=named)
        else:
            via = None
        step = {"type": _heap_type(first)}
        if via is not None:
            step["via"] = via
        at = _heap_at(first)
        if at is not None:
            step["at"] = at
        if run > 1:
            step["repeat"] = run  # a run of tracebacks is one step with a count
            if ats:
                step["ats"] = list(ats)  # the places the run names, the first is `at`
        steps.append(step)
    return rootd, steps


def _heap_signature(rootd, steps):
    """What makes two chains the same: the types, the links and the root. Indexes and dict keys
    inside brackets, the lines and the length of a run of tracebacks are left out."""
    parts = []
    for step in steps:
        via = step.get("via")
        if via is not None and via.startswith("[") and via != "[key]":
            via = "[]"
        parts.append((step["type"], via))
    return (tuple(parts), tuple(sorted(rootd.items())) if rootd["kind"] != "frame" else ("frame", rootd.get("function")))


def _heap_groups(kept, relation, roots, own, deadline, raw, tally, partial=False):
    """The chains of one site grouped by signature, largest first. `tally` counts what was not done.
    With `partial` the relation was read in part only (the time bound stopped the scan): an object
    that no holder was read for is not known to have none, so such a search is counted in
    `tally["partial"]` and writes no chain."""
    groups = {}
    for obj in kept:
        if time.monotonic() > deadline:
            tally["timed_out"] += 1
            continue
        status, path, root, joint = _heap_walk(obj, relation, roots, own, deadline)
        if partial and (status == "none" or (status == "ok" and root[0] == "no-referrer")):
            tally["partial"] += 1
            continue
        if status == "ok":
            rootd, steps = _heap_chain(_heap_items(path, joint, relation[3]), root, raw)
            path = None
        else:
            if status in ("time", "nodes"):
                tally["timed_out" if status == "time" else "nodes"] += 1
                continue
            tally[status] += 1
            rootd, steps = {"kind": "depth-limit" if status == "depth" else "no-root"}, [{"type": _heap_type(obj)}]
        sig = _heap_signature(rootd, steps)
        got = groups.get(sig)
        if got is None:
            groups[sig] = {"count": 1, "root": rootd, "steps": steps}
        else:
            got["count"] += 1
            for mine, other in zip(got["steps"], steps):
                if other.get("repeat", 1) > mine.get("repeat", 1):
                    mine["repeat"] = other["repeat"]
                    if "ats" in other:
                        mine["ats"] = other["ats"]
    return sorted(groups.values(), key=lambda g: (-g["count"], json.dumps(g["steps"], default=str)))


def _heap_pick_sites(first, last):
    """`([(site, blocks_first, blocks_last)], single)`: the sites that grew between the two counts,
    largest growth first; with no first count (one dump point), the largest sites."""
    if first is None:
        rows = [(site, None, n) for site, n in last.items() if n > 0]
        rows.sort(key=lambda r: (-r[2], r[0]))
    else:
        rows = [(site, first.get(site, 0), n) for site, n in last.items() if n > first.get(site, 0)]
        rows.sort(key=lambda r: (-(r[2] - r[1]), r[0]))
    return rows[:_HEAP_SITES_CAP]


def _capture_heap(out, directory, objs, counted, final, limitations):
    t0 = _now_ms()
    role = "live objects of the lines that grew, and the chains of objects that hold them"
    path = None
    try:
        import tracemalloc

        if not tracemalloc.is_tracing():
            raise RuntimeError("tracemalloc is not tracing")
        counts = counted[0] if counted is not None else _count_blocks()[0]
        fresh = _heap_base["counts"] is None
        if fresh:
            _heap_base["counts"] = dict(counts)
        if not final:
            return
        base = None if fresh else _heap_base["counts"]
        bound, why = _walk_bound()
        t_walk = time.monotonic()
        doc = _heap_build(objs, base, counts, limitations, bound, why)
        _deadline_note("walk", time.monotonic() - t_walk)
        _cap_seq["heap"] += 1
        path = os.path.join(directory, f"py-{_cap_seq['heap']}.retain.json")
        _write_json(path, doc, "sites")
        out.append(_entry("heap", role, path, _now_ms() - t0))
    except BaseException as exc:
        limitations.append(f"py heap capture was not written: {exc!r}")
        out.append(_entry("heap", role, None, _now_ms() - t0, repr(exc)))
    finally:
        if final:
            _heap_base["counts"] = None


def _heap_build(objs, base, counts, limitations, bound=None, why=None):
    """The document of the file. Everything built here is local and gone when it returns. `bound`
    replaces the time bound (`DLA_HEAP_SECS`) when the time limit leaves less; `why` says so."""
    import tracemalloc

    started = time.monotonic()
    secs = _heap_secs() if bound is None else bound
    deadline = started + secs
    scan_deadline = started + secs * _HEAP_SCAN_SHARE
    raw = _heap_raw_values()
    notes = []
    picked = _heap_pick_sites(base, counts)
    if base is None:
        notes.append(
            "there was one dump point only, so no growth could be computed: these are the largest sites at that point (blocks_first is null)"
        )
    elif not picked:
        notes.append("no site grew between the first and the last dump point" + (f"; {_scope_text}" if _scope_text else ""))
    if tracemalloc.get_traceback_limit() == 1:
        notes.append(
            "tracemalloc keeps 1 frame per block: an object that a library function allocates for project code has no site and is not found (DLA_TRACEMALLOC_FRAMES=<n> keeps n frames)"
        )
    notes.append(
        "an object is attributed to the line that allocated its own block; the buffers of a list or a dict (made on the line that grew them) are blocks of the site but not objects"
    )
    notes.append(
        "objects are found when the collector tracks them or when a tracked object, or an untracked container reached from one, refers to them"
    )
    if gc.get_freeze_count():
        notes.append("objects moved to the permanent generation by gc.freeze are neither scanned nor walked")
    if not raw:
        notes.append("values are not written: a dict key is shown as its type (DLA_RAW_VALUES=1 allows raw values)")
    sites = []
    walk = {"kept": 0, "walked": 0, "not_walked": 0, "deadline_cut": 0, "scanned": 0, "of": len(objs), "bound_secs": secs}
    if why:
        walk["bound_why"] = why
        notes.append(
            f"the time limit left {secs:g} s for the walk (the bound is {_heap_secs():g} s): the walk is cut short by the deadline, so a kept object may have no chain"
        )
    if picked:
        was_on = gc.isenabled()
        gc.disable()
        own_file = os.path.realpath(__file__)
        file_of = {}

        def in_agent(frame):
            name = frame.f_code.co_filename
            got = file_of.get(name)
            if got is None:
                got = file_of[name] = (not name.startswith("<")) and os.path.realpath(name) == own_file
            return got

        scan = relation = roots = None
        try:
            targets = {row[0] for row in picked}
            roots = _heap_roots(in_agent)
            scan = _heap_scan(objs, list(roots[1].values()), targets, scan_deadline, in_agent, set(roots[0]))
            partial = scan["timed_out"]
            known = {}
            relation = (scan["first"], scan["more"], scan["class_dicts"], known)
            own = {id(scan), id(scan["first"]), id(scan["more"]), id(scan["found"]), id(objs), id(roots), id(relation), id(notes), id(known)}
            tally = {"timed_out": 0, "nodes": 0, "depth": 0, "none": 0, "partial": 0}
            walk["scanned"] = scan["scanned"]
            walk["of"] = len(objs)
            if not scan["found_all"]:
                notes.append(
                    f"the time bound ({secs:g} s) stopped the first look at the tracked objects: the objects found for the lines that grew are the ones it had reached"
                )
            if partial:
                notes.append(
                    f"the time bound ({secs:g} s) stopped the scan after {scan['scanned']} of {len(objs)} tracked objects (its share is {_HEAP_SCAN_SHARE:.0%} of the bound): the counts are partial and the chains were searched in the part of the heap that was read"
                )
            for at, (site, before, after) in enumerate(picked):
                tracked, untracked, seen, kept = scan["found"][site]
                entry = {
                    "site": site,
                    "blocks_first": before,
                    "blocks_last": after,
                    "found_tracked": tracked,
                    "found_untracked": untracked,
                    "kept": len(kept),
                }
                if seen == 0:
                    entry["note"] = (
                        "no object was found for this site: the blocks do not belong to an object any Python container refers to, so native code holds them or a reference was lost there"
                    )
                # The lines are walked in the order of their growth, each with an equal share of the
                # time that is left, so that the first objects of every line are walked.
                now = time.monotonic()
                share = now + max(0.0, deadline - now) / (len(picked) - at)
                mine = {"timed_out": 0, "nodes": 0, "depth": 0, "none": 0, "partial": 0}
                entry["chains"] = _heap_groups(kept, relation, roots, own, min(deadline, share), raw, mine, partial)
                not_walked = mine["timed_out"] + mine["nodes"] + mine["partial"]
                entry["walked"] = len(kept) - not_walked
                entry["not_walked"] = not_walked
                walk["kept"] += len(kept)
                walk["walked"] += entry["walked"]
                walk["not_walked"] += not_walked
                # Of those, the objects the time bound stopped (not the node cap): the only ones a
                # longer time limit can change.
                walk["deadline_cut"] = walk.get("deadline_cut", 0) + mine["timed_out"] + mine["partial"]
                for key, n in mine.items():
                    tally[key] += n
                sites.append(entry)
            for key, text in (
                ("partial", "{} kept objects were not walked: the scan stopped before it had read what holds them"),
                ("timed_out", "the time bound ({}s) stopped the walk: {} kept objects have no chain"),
                ("nodes", "a search stopped at {} visited objects: {} kept objects have no chain"),
                ("depth", "no root within {} steps for {} kept objects (written with root kind depth-limit)"),
                ("none", "{} kept objects are held only by objects that no root reaches (written with root kind no-root)"),
            ):
                if tally[key]:
                    if key == "timed_out":
                        notes.append(text.format(f"{secs:g} ", tally[key]))
                    elif key == "nodes":
                        notes.append(text.format(_HEAP_WALK_NODES, tally[key]))
                    elif key == "depth":
                        notes.append(text.format(_HEAP_DEPTH, tally[key]))
                    else:
                        notes.append(text.format(tally[key]))
        finally:
            scan = relation = roots = None  # the relation of a large heap is large: free it first
            _heap_places.clear()
            if was_on:
                gc.enable()
    return {
        "dla_pyretain": 1,
        "frames": tracemalloc.get_traceback_limit(),
        "sites": sites,
        "walk": walk,
        "limitations": notes,
    }


# ---------------------------------------------------------------------------------------------
# dumping
# ---------------------------------------------------------------------------------------------


# ---------------------------------------------------------------------------------------------
# the time limit: the last checkpoint and the retention record are taken before the kill
# ---------------------------------------------------------------------------------------------
#
# `dla harness run` sets DLA_KILL_AT (epoch seconds) for a capture run: when it kills the process.
# Only the process knows what a checkpoint costs (a block count, one snapshot of every traced
# block, grows with the heap), so it measures the parts of a checkpoint and of a round. Before a
# checkpoint, when the time to the kill would not hold this checkpoint, one more round and a full
# last checkpoint, this checkpoint is made the last one and the series ends (`checkpoint` returns
# True). Never at the first checkpoint: the walk needs its block counts as a base. The last
# checkpoint takes the retention walk first, with a bound that fits the time left, then the other
# captures that fit; a step left out is said in the record. Without DLA_KILL_AT nothing here acts.

_DEADLINE_MARGIN = 1.25  # every cost is read at this share above what was measured
_INSTANCE_GROWTH = 4.0  # the last checkpoint reads up to this many times the dearest instance read so far
_DEADLINE_SLACK = 5.0  # seconds always kept back
_DEADLINE_WALK_MIN = 10.0  # shortest bound the walk is given
_deadline = {
    "block": 0.0, "alloc": 0.0, "other": 0.0, "probe": 0.0, "walk": 0.0, "ckpt": 0.0, "instance": 0.0,
    "traced": 0, "rounds": [], "round_end": None, "stopped": None,
}
_series_end_pending = None


def _kill_at():
    raw = _env("DLA_KILL_AT")
    try:
        value = float(raw) if raw is not None else None
    except ValueError:
        return None
    return value if value is not None and value == value and value > 0 else None


def _deadline_on():
    return _CAPTURE_ON and _kill_at() is not None


def kill_left():
    """Seconds until the runner kills the process, or None when it did not say."""
    at = _kill_at()
    return None if at is None or not _CAPTURE_ON else at - time.time()


def _deadline_note(name, secs):
    """Remembers the dearest reading of a part of a checkpoint and the traced bytes then."""
    if not _deadline_on() or _trace_state == "pending":
        return  # an untraced warm-up says nothing of a traced checkpoint
    if secs > _deadline[name]:
        _deadline[name] = secs
        if name == "block":
            # The heap size goes with the dearest reading, so the scale of a later heap is read
            # against the heap that reading was taken at, not the latest one.
            traced = _traced()
            _deadline["traced"] = traced[0] if traced else 0


def _prior():
    """The first guess of one block count, in seconds (DLA_PROBE_PRIOR_SECS sets it and also keeps
    every later reading from falling under it, for tests)."""
    raw = _env("DLA_PROBE_PRIOR_SECS")
    try:
        return float(raw) if raw is not None else None
    except ValueError:
        return None


def _scale():
    """How much dearer a reading is now than when it was taken: traced bytes now over then."""
    traced = _traced()
    if not traced or not _deadline["traced"]:
        return 1.0
    return max(1.0, traced[0] / _deadline["traced"])


def _part(name):
    """The cost of one part of a checkpoint in seconds, with its margin and the growth of the heap."""
    forced = _prior()
    base = forced if forced is not None else 5.0
    priors = {"block": base, "alloc": 2 * base, "other": base / 2, "probe": 2.0 if forced is None else base / 2}
    got = _deadline[name]
    if forced is not None:
        got = max(got, priors[name])
    elif got <= 0:
        got = priors[name]
    return got * _DEADLINE_MARGIN * _scale()


def _probe_need():
    """The probe step of the LAST checkpoint, in seconds. It reads the most instances of the run, so no
    earlier reading is a ceiling for it: the instance step can take its read time and then the shared
    walk time (twice DLA_INSTANCE_SECS). An ordinary checkpoint keeps the measured `_part("probe")`."""
    need = _part("probe")
    if _instance_specs() or _probed_fallbacks():
        # The ceiling is twice DLA_INSTANCE_SECS. Once an instance read was measured, the last
        # checkpoint (which reads more instances) is forecast at a few times the dearest one, up
        # to that ceiling, so a cheap probe does not keep back the time of the ceiling.
        ceiling = 2.0 * _instance_deadline_s()
        seen = _deadline["instance"]
        secs = ceiling if seen <= 0 else min(ceiling, max(1.0, _INSTANCE_GROWTH * seen))
        need = max(need, secs * _DEADLINE_MARGIN * _scale())
    return need


def _walk_cost():
    """What the walk is expected to take: it grows with the heap as the block count does, up to its bound."""
    if "heap" not in _CAPTURE_KINDS:
        return 0.0
    return min(_heap_secs(), 4.0 * _part("block") + 2.0)


def _steps_need(with_walk):
    """Seconds the parts of a last checkpoint take after the block count."""
    need = _probe_need()
    if "alloc" in _CAPTURE_KINDS:
        need += _part("alloc")
    if "histogram" in _CAPTURE_KINDS or "nonheap" in _CAPTURE_KINDS:
        need += _part("other")
    if with_walk:
        need += _walk_cost()
    return need


def _final_need():
    """Seconds a full last checkpoint takes (the reading, every capture and the walk at its estimate)."""
    return _part("block") + _steps_need(True)


def _ckpt_cost():
    """What one ordinary checkpoint takes."""
    return max(_part("block") + _part("probe"), _deadline["ckpt"] * _DEADLINE_MARGIN)


def ckpt_secs():
    """What one ordinary checkpoint is expected to take; 0.0 when the runner gave no kill time."""
    return _ckpt_cost() if _deadline_on() else 0.0


def reserve_secs(checkpoints_left):
    """What a driver should keep for the checkpoints it has left, the last one in full; 0.0 when the
    runner gave no kill time."""
    if not _deadline_on():
        return 0.0
    ordinary = max(0, checkpoints_left - 1)
    return ordinary * _ckpt_cost() + _final_need() + _DEADLINE_SLACK


def _should_stop(left, this_cost, round_secs, final_need, seq, planned_last):
    """True when this checkpoint must be the last: the time to the kill would not hold it, one more
    round and a full last checkpoint. Never at the first checkpoint."""
    return seq >= 2 and not planned_last and left < this_cost + _DEADLINE_MARGIN * round_secs + final_need


def _deadline_decide(x):
    """The `series_end` of this checkpoint when it must be the last one, else None."""
    if not _deadline_on():
        return None
    try:
        if _trace_state == "pending":
            return None  # nothing was measured at a warm-up checkpoint: it is never the last
        left = kill_left()
        rounds = _deadline["rounds"]
        round_secs = max(rounds) if rounds else 0.0
        need = _final_need()
        # The number of this checkpoint among the traced ones: the series never ends at the first.
        seq = _traced_ckpts if _trace_state == "on" else _checkpoint_count
        if not _should_stop(left, _ckpt_cost(), round_secs, need, seq, False):
            return None
        return {
            "why": "deadline",
            "round": _checkpoint_count,
            "planned": _int_env("DLA_WARMUP", 0) + _int_env("DLA_ROUNDS", 0),
            "left_secs": round(left, 1),
            "need_secs": round(need, 1),
        }
    except BaseException:
        return None


def _walk_bound():
    """`(bound, why)` for the walk of the last checkpoint: the bound the time left allows, between
    10 s and DLA_HEAP_SECS; `why` is "deadline" when the time limit made it shorter."""
    full = _heap_secs()
    if not _deadline_on():
        return full, None
    left = kill_left()
    rest = _probe_need() + _DEADLINE_SLACK + max(_DEADLINE_SLACK, 0.02 * max(left, 0.0))
    if "alloc" in _CAPTURE_KINDS:
        rest += _part("alloc")
    if "histogram" in _CAPTURE_KINDS or "nonheap" in _CAPTURE_KINDS:
        rest += _part("other")
    bound = max(min(_DEADLINE_WALK_MIN, full), min(full, left - rest))
    return bound, ("deadline" if bound < full else None)


def _step_fits(name, text, final, limitations):
    """Whether a capture step of the last checkpoint fits the time left; says so when it is left out."""
    if not final or not _deadline_on():
        return True
    left = kill_left()
    need = _part(name)
    keep = _probe_need() + _DEADLINE_SLACK
    if need <= left - keep:
        return True
    limitations.append(
        f"the {text} of the last round was not taken: it needs about {need:.0f} s and {max(left, 0.0):.0f} s were left before the time limit; the retention record was taken first"
    )
    return False


def _clear_interpreter_caches():
    """Empties the interpreter's own caches (the type attribute cache keeps a reference to the
    name string of every attribute lookup, and a name built at run time is a new string each
    time), so that a block it holds is not counted as held by the program. Never raises. When
    the interpreter has no call for it, a limitation line says so, once per process."""
    try:
        clear = getattr(sys, "_clear_internal_caches", None)  # 3.13 and later
        if clear is None:
            clear = getattr(sys, "_clear_type_cache", None)  # before 3.13 (deprecated after)
        if clear is not None:
            clear()
            return
    except BaseException:
        pass
    note(
        "the interpreter's attribute cache could not be emptied: lines that build attribute names at run time can show live blocks that the program does not hold"
    )


def _build(phase, x, last):
    limitations = []
    tick = phase == "tick"
    t_build = time.monotonic()
    if not tick:
        mark_phase(f"{phase} record at x={x}: reading the process")
    rec = {
        "dla_harness": 1,
        "phase": phase,
        "pid": os.getpid(),
        "argv": list(getattr(sys, "orig_argv", None) or sys.argv),
        "exe": sys.executable,
        "runtime": "python",
        "x": x,
        "t_ms": int((time.monotonic() - _T0) * 1000),
        "gc_forced": not tick,
    }
    if _CAPTURE_ON and not tick and (phase == "exit" or last):
        _stop_memray()
    purge = _env("DLA_PURGE")
    want_purge = last and not tick and purge not in (None, "none")
    pre = None
    os_before_gc = None
    if not tick:
        pre = {}
        traced = _traced()
        if traced is not None:
            pre["py.traced"] = traced[0]
        pre["py.gc_objects"] = len(gc.get_objects())
        os_now = _os_values()
        if "os.rss" in os_now:
            pre["os.rss"] = os_now["os.rss"]
        os_before_gc = os_now
        gc.collect()
        gc.collect()
        _clear_interpreter_caches()
    values = {}
    # The blocks are counted before any figure of this record is read (see "py.blocks").
    counted = None
    if phase == "checkpoint":
        if _traced() is None:
            limitations.append("tracemalloc not tracing: the py.blocks columns are unavailable")
        else:
            counted = _blocks_checkpoint(limitations)
        _deadline_note("block", time.monotonic() - t_build)
    traced = _traced()
    if traced is not None:
        values["py.traced"] = traced[0]
        values["py.traced_peak"] = traced[1]
    else:
        limitations.append("tracemalloc not tracing: py.traced unavailable")
    # A tick runs on the agent's own thread, so it never walks the heap: gc.get_objects() holds a
    # list that refers to objects another thread is building, and that thread's resize of a tuple
    # then fails ("bad argument to internal function"). A tick carries no py.gc_objects.
    objs = None if tick else gc.get_objects()
    if objs is not None:
        values["py.gc_objects"] = len(objs)
    values["py.gc_collections"] = sum(s.get("collections", 0) for s in gc.get_stats())
    os_own = _os_values()
    values.update(os_own)
    rec["values"] = values
    if counted is not None:
        rec["group_counts"] = {"py.blocks": counted[0]}
        if counted[1]:
            rec["group_capped"] = ["py.blocks"]
    if pre is not None:
        rec["values_pre_gc"] = pre
    if want_purge:
        rec["purge"] = _purge(purge, os_before_gc, os_own, limitations)
    if not tick:
        types_full = _types_top(objs, _TYPES_TOP if _CAPTURE_ON and "histogram" in _CAPTURE_KINDS else 20)
        rec["types"] = types_full[:20]
        if _CAPTURE_ON:
            mark_phase(f"{phase} record at x={x}: raw captures")
            captures = _capture_now(phase, x, last, types_full, objs, limitations, counted)
            if captures:
                rec["captures"] = captures
        t_probe = time.monotonic()  # the forecast of the last checkpoint counts the instance index too
        instances = None
        left = kill_left() if _deadline_on() else None
        if left is not None and left < _probe_need() + _DEADLINE_SLACK and (_instance_specs() or _probed_fallbacks()):
            # The index is a C-level pass that cannot be stopped: with no time for the probe step, a
            # kill inside it would take the row. The probes say "instance index not built".
            limitations.append(
                f"instance probes were not read at this checkpoint: {max(left, 0.0):.0f} s were left before the time limit"
            )
        else:
            instances = _instance_index(objs, limitations)
        del objs, types_full
        mark_phase(f"{phase} record at x={x}: probes")
        rec["probes"] = _probes(limitations, instances)
        if phase == "checkpoint":
            _deadline_note("probe", time.monotonic() - t_probe)
        instances = None
        if _lines["on"]:
            rec["line_counts"] = dict(_lines["counts"])
        elif _lines["note"]:
            limitations.append(_lines["note"])
        # A driver writes no `exit` record, so its last checkpoint carries the section, and so do
        # the first, second, fourth, eighth... (a driver cut off by its timeout never writes the
        # last one). The harness takes the union of all of them.
        if phase == "exit" or (phase == "checkpoint" and (last or bin(_checkpoint_count).count("1") == 1)):
            if _coverage_on:
                rec["coverage"] = {"kind": "functions", "items": sorted(_coverage)}
                if len(_coverage) >= _COVERAGE_CAP:
                    limitations.append(f"coverage capped at {_COVERAGE_CAP} functions")
            else:
                limitations.append("function coverage unavailable (sys.monitoring needs Python 3.12+)")
    try:
        _freeze_record(rec, limitations)
    except BaseException as exc:
        limitations.append(f"reduced record: py.gc_frozen could not be read: {exc!r}")
    if _chain_error:
        limitations.append(_chain_error)
    limitations.extend(_cap_notes)
    limitations.append("py.traced counts only allocations made after tracemalloc started (interpreter start-up excluded)")
    if phase == "checkpoint" and _series_end_pending is not None:
        rec["last"] = True
        rec["series_end"] = _series_end_pending
    rec["limitations"] = limitations
    return rec


def dump(phase="exit", x=None, last=True):
    """Write one record to DLA_HARNESS_OUT. Never raises."""
    out = _env("DLA_HARNESS_OUT")
    if out is None:
        return
    with _lock:
        try:
            rec = _build(phase, x, last)
        except BaseException as exc:
            rec = {"dla_harness": 1, "phase": phase, "pid": os.getpid(), "runtime": "python", "x": x, "limitations": [f"dump failed: {exc!r}"]}
        try:
            line = json.dumps(rec, separators=(",", ":"), default=str) + "\n"
            parent = os.path.dirname(out)
            if parent:
                os.makedirs(parent, exist_ok=True)
            fd = os.open(out, os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o644)
            try:
                os.write(fd, line.encode("utf-8"))
            finally:
                os.close(fd)
        except BaseException:
            pass


def checkpoint(x, last=False):
    """Driver entry: write a checkpoint record; x is the number of units completed. Returns True when
    the series should end here: the time limit leaves no room for another round and the last
    checkpoint (this one was then written as the last, with the retention record first). A driver
    that ignores the value is safe: no further record is written after a stop."""
    global _checkpoint_written, _checkpoint_count, _series_end_pending, _traced_ckpts
    _checkpoint_written = True
    if _deadline["stopped"] is not None:
        return True
    _checkpoint_count += 1
    pending = _trace_state == "pending"
    if _trace_state == "on":
        _traced_ckpts += 1
    t_start = time.monotonic()
    if _deadline["round_end"] is not None:  # none while the warm-up is pending: its end is no round end
        _deadline["rounds"].append(t_start - _deadline["round_end"])
    stop = None if last else _deadline_decide(x)
    _series_end_pending = stop
    try:
        dump("checkpoint", x, last or stop is not None)
    finally:
        _series_end_pending = None
    took = time.monotonic() - t_start
    if stop is not None:
        _deadline["stopped"] = stop
    elif not last and not pending:
        _deadline["ckpt"] = max(_deadline["ckpt"], took)
    # The warm-up's end is no round end: the first traced round is timed from `start_tracing()`.
    _deadline["round_end"] = None if pending else time.monotonic()
    return stop is not None


def start_tracing():
    """Late start (`DLA_TRACE_AFTER=1`): starts tracemalloc and memray now, after the warm-up round the
    loop has just checkpointed. Idempotent; a run that did not ask for the late start is not changed.
    The deadline model forgets the untraced readings: they are far below what a traced checkpoint
    costs. Never raises."""
    global _trace_state
    if _trace_state != "pending":
        return
    try:
        _trace_state = "on"
        _start_tracemalloc()
        _start_memray()
        for name in ("block", "alloc", "other", "probe", "ckpt"):
            _deadline[name] = 0.0
        _deadline["traced"] = 0
        _deadline["rounds"] = []
        _deadline["round_end"] = time.monotonic()
        note(
            "tracemalloc started after the warm-up: py.traced, py.blocks and the capture files count blocks made after that point"
        )
    except BaseException:
        pass


def scope(text):
    """One sentence on what the capture covers (a loop that ran some of the test files says which). It
    is part of the retention file's note when no site grew. Never raises."""
    global _scope_text
    try:
        _scope_text = str(text)[:300]
    except BaseException:
        pass


def note(text):
    """A line for the limitations of every following record (a driver says what it changed)."""
    line = str(text)
    if line not in _cap_notes:
        _cap_notes.append(line)


def _exit_dump():
    try:
        if _checkpoint_written:
            return  # the driver owns its final record
        try:
            x = int(_env("DLA_ITER")) if _env("DLA_ITER") else None
        except ValueError:
            x = None
        dump("exit", x, True)
    except BaseException:
        pass


def _ticker(interval):
    while True:
        time.sleep(interval)
        try:
            dump("tick", None, False)
        except BaseException:
            pass


def _init():
    if not _ACTIVE:
        return
    mark_phase("start-up: the program's own code before its first hook or checkpoint (the imports of a driver, or the workload of a command)")
    _preload_trim()
    _start_tracemalloc()
    if _CAPTURE_ON and "nonheap" in _CAPTURE_KINDS:
        _install_thread_sites()
        _install_asyncio_debug()
        _install_resource_warnings()
    elif _env("DLA_DETECT") == "1":
        _install_resource_warnings(report=True)
    _start_memray()
    _start_coverage()
    _start_lines()
    _install_gc_freeze()
    _freeze_baseline()
    _install_stack_on_signal()
    atexit.register(_exit_dump)
    tick = _env("DLA_TICK_MS")
    if tick and tick.isdigit() and int(tick) > 0:
        thread = threading.Thread(target=_ticker, args=(int(tick) / 1000.0,), name="dla-tick", daemon=True)
        thread.start()


if __name__ != "__main__":
    try:
        _init()
    except BaseException:
        pass
    _chain_sitecustomize()
