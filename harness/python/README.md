# Python agent and driver

| File | Role |
|---|---|
| `sitecustomize.py` | agent; must be first on `PYTHONPATH` (the harness directory) |
| `dla_memray_leaks.py` | helper that turns a memray capture into bounded JSON; run with the target's interpreter, written next to the agent |
| `dla_harness.py` | loop driver template |
| `dla_pytest_loop.py` | loop driver over the project's own tests (`dla harness gen --lang python --pytest`): no hooks |
| `test_dla_harness.py` | pytest-memray variant of the driver; skipped unless `pytest_memray` imports |

## Run

Command mode (python 3.8+; coverage needs 3.12+):

```
cd <scratch project root>
PYTHONPATH=<harness dir>[:<existing PYTHONPATH>] DLA_HARNESS_OUT=... python3 -m pkg.load --iterations N
```

`dla harness run` sets `PYTHONDONTWRITEBYTECODE=1` for every process it starts (a value the environment already has is kept): the first process of a harness would compile the agent and the project's modules and keep more objects alive than the later ones that load the cache, so the first point of a series would read high, and a library run from its source tree would get `__pycache__` written into the project.

The agent chain-imports the next `sitecustomize` found on `sys.path` (the project's, or the
system's), skips `pip`/`venv`/`ensurepip`/`build` runs, starts tracemalloc (`DLA_TRACEMALLOC_FRAMES` frames: 10 when `--capture alloc` or `nonheap` is asked for, else 1, in command and driver mode alike: see "Allocation sites" for the depth) and, on
3.12+, a `sys.monitoring` `PY_START` collector (each code object disables itself after its first
event). Coverage items look like `reports.builder:ReportBuilder.render@reports/builder.py:18`
and cover only files under `DLA_PROJECT`, plus files under `DLA_SOURCE_ROOT` (a package installed in editable mode runs from there), named by their path relative to it.

## What the dump records

- `values` after `gc.collect()` twice: `py.traced` (tracemalloc current bytes), `py.traced_peak`,
  `py.gc_objects` (`len(gc.get_objects())`), `py.gc_collections`, and the `os.*` values from
  `/proc/self/status`. `values_pre_gc` holds `py.traced`, `py.gc_objects`, `os.rss` read before
  the collection (this is how cyclic garbage waiting for the collector shows up).
- `types`: top 20 types by instance count with summed `sys.getsizeof`.
- `tick` records (`DLA_TICK_MS`, written by the agent's own thread every tick, `dla harness run` sets 100 ms) carry only what
  can be read without creating a reference to an object of the program: `py.traced` and `py.traced_peak` (counters of
  tracemalloc), `py.gc_collections` and the `os.*` values. A tick never calls `gc.get_objects`, `gc.get_referrers` or
  `gc.get_referents`, takes no tracemalloc snapshot and walks no dict of the program, so it has no `py.gc_objects`: the
  list `gc.get_objects` returns refers to objects another thread may be building, and that thread's resize of a tuple
  then fails with `SystemError: bad argument to internal function`. Checkpoint and exit records read the heap on the
  thread that took them.
- `group_counts`, in every checkpoint record of a driver run: `py.blocks`, the live blocks tracemalloc
  traces per allocation site, all counted sites (see "Allocation sites" below); `group_capped` names
  the counters a record cut at the bound of 5000 sites.
- `groups`, only after the target has called `gc.freeze()`: `py.gc_frozen`, objects in the
  permanent generation by the project call site that froze them (`{"journeys/worker.py:25": 26000}`).
  The agent wraps `gc.freeze` and `gc.unfreeze` (the real call and its errors are the target's; the
  bookkeeping never raises), attributes the rise of `gc.get_freeze_count()` to the innermost project
  frame of the caller (`<non-project>` when none), and writes each site's share of the current count
  in proportion to what it froze, so the shares sum to `gc.get_freeze_count()` (frozen objects freed
  by reference counting leave the count, so a cumulative sum would exceed it). `gc.unfreeze()` sets
  every share to zero; the sites stay in the record. Nothing is written when `freeze` was never
  called. Whenever the freeze count is above zero (whoever froze), a limitation line says that
  `py.gc_objects` and the type counts exclude those objects: the permanent generation is not in
  `gc.get_objects()`. An interpreter without `gc.freeze` or `gc.get_freeze_count` (before 3.7) is left alone.

### Allocation sites (`py.blocks@<file:line>`, driver runs)

At every checkpoint, after the two collections the record already forces, the agent takes a
tracemalloc snapshot, groups it by traceback and counts the live blocks per site. The site of a block
is the first frame, from the innermost outward, that lies in the project (under `DLA_PROJECT`, or under
`DLA_SOURCE_ROOT`, the project the scratch copy was made from, because a library installed in editable
mode runs from there and not from the copy; its `.dla` directory, `.git` and installed packages never
count) and is neither a test file nor a file of the harness (the agent's directory, the driver). A test
file follows the rule `dla workload discover` uses for Python (`FileInfo.is_test`): a file under a
directory named `test`, `tests`, `__tests__`, `__mocks__`, `testing`, `spec` or `specs`, `test_*.py`,
`*_test.py`, `conftest.py`, and the entry files `setup.py` and `__main__.py`.

The agent keeps nothing between checkpoints that grows with their number (only the file-name caches,
which fill once): every checkpoint record carries its own counts as
`group_counts: {"py.blocks": {"<file:line>": <blocks>}}`, at most 5000 sites (the largest counts; a record
that cut the list also has `group_capped: ["py.blocks"]` and a limitation line). `dla harness run` picks the
columns from the records of the whole run: a site is kept when its count at the last point that has counts
is above its count at the first such point after the warm-up (`DLA_WARMUP`); at most 12, the largest growth
first, and `N more allocation sites grew and have no column` says how many more. A kept site reads 0 at a
point whose record lists the counter without it; at a point cut at the bound it is left empty (not 0), a
site with no reading at the first or last point is not judged, and a limitation line says so. A process
cut before its last checkpoint is judged on the records it wrote (two points after the warm-up are
enough). In a process where tracemalloc is not tracing there are no columns and a limitation line. Command
mode and the other runtimes are unchanged.

Order inside a checkpoint: the two collections, then the snapshot and the grouping (with the collector
switched off meanwhile), then `py.traced`, `py.traced_peak` and the OS values. The snapshot's transient
memory is thus in every reading alike, the warm-up checkpoints' and the first measured one's included; read
before it, the first points would be cheaper than the later ones and the difference would read as growth.
The counts dict of a checkpoint lives until its record is written, the same size on every point of a run
whose number of sites is stable.

Depth. With one frame only the innermost frame of a block is known, so a block a library function
allocates for project code has no site. `DLA_TRACEMALLOC_FRAMES` sets the depth (a capture with `alloc`
keeps 10). The default of a driver run was chosen by measuring the time of the run at 1, 2, 4 and 8
frames, the deepest whose time is at most 1.25 times the time at one frame (milliseconds per unit,
fresh keys, 9 points, snapshot and grouping at every checkpoint included):

| Frames | 1 | 2 | 4 | 8 |
|---|---|---|---|---|
| one text-drawing call of an imaging library per unit (mean of 3 runs) | 0.66 | 0.94 (1.42x) | 1.26 (1.90x) | 2.38 (3.6x) |
| two test files of the project per unit (1 run) | 3313 | 4417 (1.33x) | 6133 (1.85x) | 10222 (3.1x) |
| snapshot and grouping, mean per checkpoint, first unit | 78 ms | 111 ms | 165 ms | 423 ms |
| snapshot and grouping, mean per checkpoint, second unit | 680 ms | 966 ms | 1302 ms | 3152 ms |

Both units exceed the bound at two frames, so a driver run keeps one frame and says so in a limitation
line (`py.blocks sees only the innermost frame of a block`).

### Reduced records

A full exit or checkpoint record always has `values_pre_gc`, `types`, `probes` and `limitations`.
`dla harness run` reads each point's record with a typed reader that, when a section cannot be read
(a value of the wrong type), drops the sections one by one until the record parses and keeps its
values; it remembers which it dropped, and a Python record that has `values_pre_gc` but lacks
`types`, `probes` or `limitations` counts as cut short the same way. Either gives the series a limitation
`reduced record: the record of point N lost ...`, the run output an `_attention` line
`REDUCED RECORD: ...`, and a target whose probe has no column reads `unknown` in `dla trend` (with the
command that measures again) instead of `not_loaded`. The agent also says `reduced record: ...` itself when
`gc.freeze` was called and `py.gc_frozen` could not be written (a failed site lookup keeps the group under
`<non-project>`; any other failure of that section is a limitation line).
- `probes`:
  - `PyModule`: every module-level name that is a container (list, dict, set, deque, mutable
    mapping/sequence/set), an `lru_cache`/`cache` wrapper (`size` = `cache_info().currsize`), or an
    instance of a non-stdlib type whose reachable count is above 1; plus, for classes defined in
    that module, class-level containers and cache wrappers, reported as `Class.attr` (this is how
    a memoised method is found).
  - `PyGlobal`: one named module-level value. `PyAttr`: dotted `qualname` resolved from the module
    (`ReportBuilder.category_totals`; an `lru_cache` gives `currsize`).
  - `PyInstance` (`py-instance`, `module`, `qualname`, `attr`): one attribute of the live instances of a
    class (and its subclasses), for a census `instance-field` or `registry-field` holder (`self._x = {}`).
    Nothing is wired and the driver holds nothing: at each checkpoint, after the forced collection and
    before the object list is dropped, one pass over the list the checkpoint already built finds the
    instances (a class is found by a plain look at the module and class dictionaries, never by `getattr`).
    The attribute is read without running project code: a slot by its member descriptor, anything else from
    the instance's own `__dict__` (reading it builds the dict of an instance that has inline values, once);
    a class-level default is not an instance value; a property or other data descriptor is said and not read;
    the value's length is the built-in container's own, never a project `__len__`. The record has
    `agg` `sum`: `size` is the exact sum over the instances that hold the attribute, `instances` how many,
    `max` the largest, and `reachable` and `bytes` come from one shared walk over the 2000 largest values
    (null when the walk was cut). Columns: `probe:<module>.<Class>.<attr>` and its `.instances`, `.max`,
    `.reachable`, `.bytes`. A point with no sum has no value for the column, never 0: no live instance
    (limitation `no live instance of <module>.<Class> at this checkpoint`; when an instance of the class
    existed at a `gc.freeze` call and none was found since, the line says `partial read: no instance of the
    class was found, and N objects are frozen ...` instead: a driver should not freeze after it builds
    instances), none holds the attribute, a
    property, a value with no length, a class not at module level, a read that passed `DLA_INSTANCE_SECS`
    (default 10 s: no sum is written, because a partial sum is the oldest instances and would read flat), or
    objects frozen by `gc.freeze` after instances were first read (some may be hidden for good). When frozen
    objects may hide instances of the class (see "Frozen objects" below), or when some instances hold a value
    that is not a built-in container or hold the field through a property or descriptor (a `None` is an empty slot, not such a value), the sum is still written but
    the limitation `probe <path>: partial read: ...` says it left instances out: growth of that sum counts, a
    flat one is `not_wired`. The walks of the
    values of all instance probes share one more `DLA_INSTANCE_SECS` after the reads; a walk that runs out
    leaves `reachable` and `bytes` empty. A module probe whose walk hit its deadline says `partial read`, never
    `attribute path failed`, even when it read a container before the cut. A global or class attribute whose
    walk hit the object cap says `partial read` too (never `ok`): the count at the cap is no reading of the
    holder, so the series leaves the reachable count out of the column at every point of that probe and writes the
    size of the holder instead (one measure for the whole column). A class that is not at module level (made inside a
    function, or bound later by code a driver did not call) says `attribute path failed: class ... cannot be found
    at module level`: it settles after one run only when the coverage of that run shows the holder's writer lines
    ran; otherwise a changed driver is asked once.
  - A dotted `PyAttr` whose class does not hold the name as a value (`Model.rows`, where a base class or a
    decorator moved the field to the instances) is read from the live instances, as a `PyInstance`. The agent
    decides at each checkpoint, by a plain look at the class dictionaries of the MRO (no `getattr`): the name is
    in none of them, or the first entry is a slot, or the first entry is `None` and a class of the MRO annotates
    the name (a dataclass `x: dict | None = None`: the class keeps the default and the instance the value). On
    Python 3.14, where annotations are lazy, a class dictionary that holds `__annotate_func__` (or `__annotate__`)
    counts as annotated, without running it. A name that the metaclass holds (other than `type` or `object`) is
    never read from instances: the class reads it from the metaclass. The
    column name and the status prefix do not change (`probe:<module>.<Class>.<field>`; one column per path). A
    class that holds the value (`shared = {}`) is read through the class as before, with an `ok` status and no
    `.instances` column; a path whose parent class cannot be found, or whose middle part fails, keeps
    `attribute path failed`. When the source of one column changes between checkpoints (the class later gets a
    value of its own, or loses it) the record is marked partial and the limitation `probe <path>: partial read: the
    source of the reading changed between checkpoints (class value, live instances)` says so: a flat reading is
    never written across two meanings. With no instance index at that checkpoint (see "The time limit" below)
    the probe says `instance index not built at this point: nothing measured`. A `str` or `bytes` field is read
    by its length (`str.__len__`, never a subclass's own); a number, a flag or an enum is not a container and
    says so.
  - Frozen objects. `gc.freeze` moves objects out of the list the instance scan reads. The agent wraps the call
    and, just before the real one, counts the live instances of every probed class that is loaded (the pass of
    one `gc.get_objects()`, at most 2 s). A path is hidden (`partial read`, objects frozen) only when an instance
    of its class was alive at a freeze call, or when that is not known: the count failed or ran out of time,
    another thread that is not the agent's (`dla-` names) was alive at the call (an instance could be made
    between the count and the freeze), or the freeze count at a checkpoint is above what the wrapper last saw
    (a call through the original function, a stale reference, or a freeze before the agent started; the count
    only ever lowers the bar, so a rise after objects died is still seen). A freeze before any instance of the
    class existed hides nothing: instances made later are not among the frozen ones, and the sum is read
    normally. When nothing is frozen any more everything is scanned again and the notes are cleared. Left
    open: a rise and a partial fall of the freeze count between two checkpoints is not seen, and an instance
    made on another thread in the few milliseconds of a freeze call is caught only by the thread rule.
    Freeze floor: some interpreter builds report a fixed freeze count (immortal objects of their own) from the
    start and put those objects back at the next collection after `gc.unfreeze()`. The agent takes the count at
    its start as the floor when no probed module is loaded yet, and a count at or under the floor hides nothing
    and clears the taint; the limitation says `the interpreter keeps N objects of its own in the permanent
    generation` instead of a freeze call. The same rules apply to a fallback (dotted `PyAttr`) path read from
    instances.
  - Time: the instance step of the LAST checkpoint is forecast at most at twice `DLA_INSTANCE_SECS` (the reads, then the
    shared walk time), and once an instance read was timed, at four times the dearest one so far (at least 1 s),
    so one cheap probe does not keep back the whole ceiling; an ordinary checkpoint keeps the measured probe time, so `reserve_secs` does not grow
    by that floor for every checkpoint left. A probe kind
    this agent does not know adds a limitation line.
  - `reachable`: iterative walk over `gc.get_referents` with an `id()` visited set, bounded at
    2,000,000 objects, `bytes` = sum of `sys.getsizeof`. Types, modules, code and frames are not
    followed; functions are followed only into their closure and defaults; bound methods into
    `__self__`; objects of `logging`, `threading`, `asyncio`, `concurrent`, `multiprocessing`,
    `socket`, `ssl` are counted but not followed.
  - A module in the probe that is the running `__main__` is found through `__main__.__spec__`.
  - A probe never imports. A module is read only when the workload has already imported it (it is in
    `sys.modules` when the checkpoint runs); importing runs the module's top level, which can start a
    server or block, and changes the state under measurement. A module that is not loaded gives a probe
    record with an `error` and no values (so no column) and one limitation line naming up to five such
    modules. A module-level `lru_cache` function is read as a `PyGlobal`: its `size` is `currsize`.
- `phase`: the agent writes what the process is doing to `<DLA_HARNESS_OUT>.phase` (one line, overwritten):
  `start-up: the program's own code before its first hook or checkpoint` (the imports of a driver, or the workload of a command) from the moment it loads, `hook setup` and
  `hook unit (round r of n ...)` from the driver (`sitecustomize.mark_phase`), and
  `checkpoint record at x=...: probes` with `checkpoint: probe P3 (pymodule m)` while a checkpoint reads a
  probe. `dla harness run` appends the last line to the note of a point it killed at its timeout.
- `purge`: `trim` calls `malloc_trim(0)` through ctypes (glibc only) and records `os.*` before and
  after, `before` being the record's own reading; ctypes and libc are loaded and `malloc_trim`
  called once at start-up in every process on Linux (the purge is asked only of the process of the
  last point), so the load does not show as memory the purge failed to return; `gc` records the
  `os.*` values before the forced collection and after it.
- `coverage`: `{"kind":"functions","items":[...]}` on 3.12+, else a limitation.
- `line_counts`, in every checkpoint and exit record of a process that was given `DLA_LINES` (a comma list of
  project-relative `file:line`: `dla harness run` names the sites of the findings the harness targets, and
  `dla alloc-test` adds the site of the finding it is about): `{"file:line": n}`, how often that LINE was executed since
  the process started (a line never executed is 0). Function coverage says only that a function ran; a line on a branch
  the unit does not take allocates nothing, so a count column that is absent from a series says nothing about that line
  unless the line ran. On 3.12 and newer the count comes from `sys.monitoring` LINE events set only on the code
  objects that hold a target line (one PY_START call per code object, once; the other lines of such a function disable
  themselves at their first event): about 0.6 microsecond for each execution of a target line and nothing for any other
  line or function (measured: a function with one target line, 11 ns more per call when the branch is not taken, 575 ns
  more when it is). Older interpreters use `sys.settrace`, asked once per frame and following only a frame whose code
  holds a target line (about 1.1 microsecond for every function call of the process and 0.8 microsecond for each line
  of a target function); `DLA_LINES_MODE=settrace` forces it on any version. A process that another tool already
  traces gets no counts and a limitation says so. With no `DLA_LINES` nothing is installed and no record has the key.

## Raw captures (`dla harness run --capture histogram,alloc,nonheap`)

The agent writes files into `DLA_CAPTURE_DIR/<pid>/` and lists them in the `captures` array of the
record that took them (kind, file, role, bytes, ms, or an `error`). Heavy captures are taken at the
same checkpoints as the JVM's (`DLA_CAPTURE_DUMPS`, default 4: the end of the warm-up, the last round
and rounds in between); command mode takes one set at exit. Nothing here raises into the target.

| `--capture` | File | `dla summarize` | Content |
|---|---|---|---|
| `alloc` | `py-<n>.alloc.json` | `alloc-stack-diff` (`py-tracemalloc`) | live bytes and blocks per allocation stack after a full collection, innermost frame first, as deep as `DLA_TRACEMALLOC_FRAMES`; the largest stacks plus, after the first file, those that grew most since it. Files in a project are written relative to `DLA_PROJECT`. The agent's own frames are left out. Never a pickle or a tracemalloc dump. |
| `alloc` | `py-1.memray.json` | `alloc-stack-diff` (`py-memray`) | allocations still live when the run ended, from memray, when memray imports in the target's interpreter; `DLA_PY_MEMRAY=0` leaves it out |
| `histogram` | `py-<n>.types.json` | `type-histogram-diff` (`py-types`) | the 300 types with the most instances in `gc.get_objects()`, with shallow `sys.getsizeof` bytes |
| `nonheap` | `py-<n>.nonheap.json` | `non-heap` (`py-resources`) | threads by name pattern (digit runs as `*`) and by creation site, pending asyncio tasks by coroutine, frame and creation site, ResourceWarnings by allocation site |
| `heap` | `py-<n>.retain.json` | `heap-graph` (`py-retain`) | who holds the live objects of the lines that grew (see "Who holds the objects" below); one file, at the last dump point |

memray: the tracker starts at interpreter start-up (only when `alloc` is captured and memray imports
here) and stops at the start of the final record, so the agent's own work is not in the report. The
helper `dla_memray_leaks.py` then runs with `sys.executable -I` (given `--site <dir>`, the directory memray was imported from, so a user-site or PYTHONPATH install is found) and writes `get_leaked_allocation_records`
(merged threads) plus `memray stats --json` figures as JSON; DLA never reads the memray file. If memray
is not installed in that interpreter, the `alloc` capture list carries an entry with an `error` that
says so and names `pip install memray`; the run records it as a coverage gap. guppy3 and objgraph are
not used.

Late start (`DLA_TRACE_AFTER=1`). A traced run of a slow test loop is many times slower than a plain one (one
suite took 27 s plain and 256 s traced), so `dla harness run` sets `DLA_TRACE_AFTER=1` for a capture of
allocations of a Python test loop (never with `nonheap`, which needs tracing from the first allocation, and never
for a driver) and the agent does not start tracemalloc or memray at import. The loop runs its warm-up round
untraced, takes the warm-up checkpoint, and calls `sitecustomize.start_tracing()`, which starts both (10 frames, as
a capture does; a second call changes nothing). Until then the state is `pending`: a checkpoint takes no capture
(the limitation `tracemalloc starts after this checkpoint (warm-up)`; a last checkpoint that is still pending says
`no capture: tracemalloc had not started`), its record has no `py.blocks` columns and says `tracemalloc not
tracing`, and the deadline model takes no reading from it. Dump points are numbered over the traced checkpoints
only (the first traced checkpoint is 1, `DLA_ROUNDS` is the number of traced rounds, which the loop keeps), so the
three profiles and the retention base are traced rounds, the base being the end of the first traced round (a cache
that fills in it is not growth). `start_tracing()` makes the deadline model forget the untraced readings (they are far
under what a traced checkpoint costs) and the series never ends at the first traced checkpoint. `py.traced`, the
`py.blocks` columns and the capture files count blocks made after tracing started. The loop says what ran with
`scope(text)`; the retention file's note `no site grew ...` carries it. `DLA_TRACE_SLOWDOWN` (default 10) is the
loop's guess of how many times slower traced runs are, until the first traced run is measured (the loop notes
the ratio when the plain time of the files is at least a second).

A run with `--capture alloc` is for attribution, not for the trend: tracemalloc with several frames and
memray add memory and time to the points that take them (the `os.rss` of those points is higher).

Who holds the objects (`--capture heap`): `py.blocks` says where the surviving objects were made, this says who
keeps them. The agent remembers the block count per site (the counting of `py.blocks`) at the first dump point; at the
last one it takes the sites that grew, largest growth first (with one dump point only, the largest sites, and a
limitation says so), finds the live objects made at those lines (`tracemalloc.get_object_traceback`, over every object
the collector tracks, every object such an object refers to and, through untracked containers like tuples, theirs),
builds the referrer relation once, and searches breadth first from a reservoir of the objects of each site toward a
root: the `__dict__` of a module in `sys.modules` (`module-global`), a class dictionary (`class-attribute`), a frame
running on a thread or suspended in a generator or coroutine (`frame`), or an object no tracked object refers to
(`no-referrer`: held from native code or by the interpreter); among roots at the same depth in that order. The file is
`{"dla_pyretain":1,"frames":N,"sites":[{"site","blocks_first","blocks_last","found_tracked","found_untracked","kept","note"?,"chains":[{"count","root","steps":[{"type","via"?,"at"?,"repeat"?}]}]}],"limitations":[...]}`.
A chain runs from the kept object to the root: `type` is `module.QualName`, `via` is how the NEXT step (the holder)
refers to this one (`.attr`, `[index]`, `["key"]`, `tb_frame`, `tb_next`, `__traceback__`, `f_locals.name`,
`__closure__[i]`, `__self__`), `at` is `file:line` of a function, frame or traceback, and a run of tracebacks is one
step with `repeat`. Chains with the same types, links and root are one group with a `count`. A site whose blocks grew
and for which no object was found says so in `note` (native code holds the blocks, or a reference was lost there).
Values are not written: a dict key is shown as its type unless `DLA_RAW_VALUES` is a true value (`1`, `true`, `yes`,
`on`); `dla harness run --capture heap` sets it to `1` when the run's consent allows raw values and leaves it unset
otherwise. A `module-global` or `class-attribute` root also says whose it is, `"of"`: `"project"` for a module of a project source file that is not test code, `"tests"` for the driver module (`__main__`, the harness's own), a module of a test runner (`pytest`, `unittest`...) and a file under a directory named `test` or `tests`, named `test_*.py` or `*_test.py` or `conftest.py`; a library or the standard library has no `of`. `dla summarize heap-graph` reads the file (`py-retain`): one holder per distinct root, with the lines it
keeps and the chain with the most objects. Bounds, all constants in the agent: 12 sites, 40 kept objects per site, 40 steps from the object to the root, and a time bound for the whole
capture of 60 s (`DLA_HEAP_SECS` changes it; checked between objects; what was not done is said in `limitations`). The scan looks first at every tracked object for the sites that grew (the objects the capture is about), reads the holders of what it found before the rest, and may use 60 percent of the bound; the walks of the kept objects then get the rest, every named line an equal share, so the first objects of each line are always walked. A scan the bound stops leaves a partial relation: a chain is written only when it reaches a root that was read, and the record says in `walk` (`kept`, `walked`, `not_walked`, `scanned`, `of`, `bound_secs`, and `walked` and `not_walked` for each site) how much was done. `dla summarize heap-graph` then says `WALK CUT SHORT` in `_attention`; a smaller driver for one of the named lines gives the walk time. Measured on a heap of 215,000 tracked objects (200,000 small lists kept by a module list, 4,000 objects of one growing line kept by a module dict) with ten frames per block: the scan took 21.6 s before and 6.1 s after (the site of a block is looked up once per distinct traceback, not frame by frame for every object); with a bound of 8 s the scan stopped after 81,280 objects and named no holder before, and names the holder of both lines after.
A step with `repeat` also lists the distinct places the run names (`ats`, at most 6, in the order met; `at` is the first). A walk that reaches an object whose way to a root is known already (every chain of a stored exception raised again and again runs through the same traceback list) stops there and takes the rest of that way, so the list is walked once; a run of tracebacks is kept as one item and rendered as one step. `at` names a file like the growing lines (relative to the project, in the copy and in the source tree of an editable install alike); a file outside the project is `<outside>/<file name>`. Everything the capture builds is freed before it returns.

Cost (measured on a shared 4-core machine, another job using some of the cores, Python 3.13 and 3.12, tracemalloc
tracing with 1 frame): about 17 s and about 110 MB (3.13) to 240 MB (3.12) of extra peak resident memory, 120 MB of
it traced by tracemalloc, for a heap of 892,000 tracked objects (about 1.5 million objects in all). The cost is
linear in the number of objects and dominated by tracemalloc (the same relation without tracing takes 0.6 s), so a
heap of several million objects reaches the time bound. It is taken once, at the last dump point: use it for
attribution after a trend shows a line that grows, not for the trend.

The detector pass (`DLA_DETECT=1`, set by `dla harness run` for the detector pass of a Python run and by
nothing else) keeps 10 tracemalloc frames (`DLA_TRACEMALLOC_FRAMES` still wins) and prints one line on stderr for
each unclosed object, at the project line that made it, so the runner sites the hit there and not at the library
line that freed the object:

    ResourceWarning: <kind> made at <file>:<line>
    ResourceWarning: <kind> made at <file>:<line> (alive at exit)
    ResourceWarning: <kind> made at no project frame (<why>)

`<kind>` is the stable label of the warning (`unclosed file`); `<file>` is relative to `DLA_PROJECT`. `<why>` is
`no allocation traceback` (the object was made before tracing, or tracing was off), `frames cut at <N>` (the
traceback had as many frames as the limit and none of them is a project frame) or `no project frame in the last <N>
frames`; that line holds no path and line. ` (alive at exit)` is added while the interpreter shuts down: something
kept the object until then, which is not a collected handle. The stock warning line is not printed. The pass
prints at most 20 lines for one (kind, site, exit) key and 50 keys of each kind (collected, alive at exit: a cap of
one kind never hides the other, and one `dla agent:` line says when a kind reached it), so a `count` the runner reads from these lines
is a floor (the nonheap capture counts all). The filter `always` for `ResourceWarning` goes in front of the
`PYTHONWARNINGS=error::ResourceWarning` the pass sets, so the warning is passed to the hook and not raised in the
finalizer. Limits: at shutdown the hook is reached only for objects held by the `__main__` module; an object held
by a global of another module is freed after the warnings machinery is gone and the stock line
`<sys>:0: ResourceWarning: ...` is printed instead, with no site. A test runner that resets the warning filters
for each test (pytest) can bypass the hook; the hit then keeps the library site. Cost: the 10 frames make an
allocation-heavy run several times slower, see the depth table above (8 frames: 3.1x to 3.6x); the detector pass is
one unmeasured run at the warm-up point and no measured series pays it.

Creation sites: with `nonheap` the agent wraps `threading.Thread.__init__` (the site is the innermost
project frame that is not an `__init__`), sets `PYTHONASYNCIODEBUG=1` so tasks keep their creation
stack (and quiets the `asyncio` logger), and counts `ResourceWarning`s through the warnings machinery
with the allocation traceback tracemalloc keeps for the object.

## Driver

`PYTHONPATH=<harness dir>:. python <harness dir>/dla_harness.py` from the scratch project root.
It imports `sitecustomize` (already loaded when the path is set) and calls
`checkpoint(units_done, last)` after every round; the agent then writes no `exit` record.
The `coverage` section then rides on the checkpoints (the first, second, fourth, eighth... and the last),
which the harness merges.

`test_dla_harness.py` imports the hooks from `dla_harness.py` and runs the measured units under
`@pytest.mark.limit_leaks("0B")` from pytest-memray, so the leaking call sites are reported by
pytest-memray; DLA keeps the test output as raw evidence. The standard-library driver is the
fallback, and the missing pytest-memray is a recorded coverage gap.

### The pytest loop (`dla_pytest_loop.py`)

`dla harness gen --lang python --pytest [--tests a,b]` writes a driver with nothing to fill. One unit is one
`pytest.main` of the selected test files in this process, run from the working directory of the tests with the
directory first on `sys.path` (and `<cwd>/src` when that directory holds a package or a module). A small plugin
counts, per test file, the tests that passed, failed and were skipped and the time they took. The arguments keep
the run quiet and in this process: `-o addopts=` (the project's own addopts may ask for parallel workers or a
coverage plugin), `-p no:cacheprovider`, `-p no:xdist`, `-q`, `--tb=short`, `--continue-on-collection-errors` (one test file that fails to import costs its own tests and not the whole run; the file is named once in a limitation) and `--rootdir <cwd>`; what pytest and
the tests print goes to a temporary file and only a bounded head of it reaches the harness log (the first run, and
the first later run with a failure). `SystemExit` of a test is caught. Rounds as the generic driver
(`DLA_WARMUP`, `DLA_ROUNDS`, `DLA_STEP`, a checkpoint after each round) with a step of at least 1; the default step is 1.

After the first run the driver:

1. checks where the code comes from: every top-level package or module the project defines (under the working
   directory or its `src/`) that the tests imported must lie under the scratch copy (`DLA_PROJECT`) or under
   the project it was made from (`DLA_SOURCE_ROOT`); otherwise it stops with exit code 3 and the `DLA-PYTEST the tests import
   <name> from <path>, which is outside the project: ...` line. The scratch copy is made when the harness is generated
   (`dla harness gen`), not at each run, and keeps the built extension modules (untracked `*.so`, `*.pyd` and
   `*.dylib` files in a directory that holds Python sources); build the project in place before generating;
2. drops a file none of whose tests passed when another file had a passing test (limitation `dropped test file
   <path>: none of its tests passed in the first run (first failure: ...)`); no test found stops with exit 3
   (also when every test was skipped), no test passed in any file stops with exit 2; a later run with failing tests is
   counted and its first failure recorded once; exit 2 also when no test passed in any run;
3. estimates the whole series (warm-up plus rounds) from the time of the first run and, when it does not fit
   `DLA_TIME_LIMIT_SECS` (margin 15 percent and 5 seconds; `dla harness run` sets it: for a plain loop the limit of the manifest (1800 s) or, when `DLA_COMMAND_SECS` is set, that less about 10 s of start-up; with `--capture` always `DLA_COMMAND_SECS`, default 420 s, less 10 s and the time the capture may take: `DLA_HEAP_SECS` plus 24 s for two profiles plus 15 s), lowers the step (not below 1), with `--capture` cuts the
   rounds first (not below 3, so that its allocation profiles and the retention record are taken; a plain loop never cuts its rounds) and drops the slowest
   files until it fits (the time the checkpoints took counts too: a capture's profiles are taken there; the note `the test loop cut its rounds from <n> to <m>` says it) (limitation `dropped test file <path>: it took <t> s of <unit> s per run and the series would
   not fit <limit> s`); when one file alone does not fit it stops with `the tests are too slow for a series` and exit 3,
   so the run reports no usable point. A reading of a single run holds the one-time costs (the imports), so this stop
   waits for the second run unless one run alone is over the budget. Timing restarts after a drop;
4. does not count a run that pytest ended early. From the second run on, when the exit code of `pytest.main` is neither 0
   (all passed) nor 1 (some tests failed), or the run executed no test (an error in a plugin, a `conftest.py` or the
   collection as a whole), the run is not a unit: a limitation says which run, the exit code and the first error
   line, and the same run is made again, at most 2 times for one unit and 4 times in the loop. After that the run
   counts as a dead unit, the last limitation and the summary line (`cut_units=`, `repeats=`) say how many units were
   cut, and the time the repeats took counts for the time fitting. The first run keeps the rules above.

A capture run that starts tracing late (`DLA_TRACE_AFTER=1`, see "Late start") runs the warm-up round untraced on
every file, then chooses the files once, and never changes them: `_pick_files` takes the cheapest file of each
directory first, then the cheapest of the rest, while three traced rounds of them, `DLA_TRACE_SLOWDOWN` times slower
and with a 30 percent margin, fit what is left of the time (always at least one file). The files that were left out
are in `pytest-files.json` as `dropped`; the note says `traced M of K test files` and the capture's `scope` says
`ran M of K test files`, where K counts the files still active when tracing starts. The scope adds `growth in the files it
left out is not seen` only when M is less than K, and `N more test file(s) were dropped before tracing` when the warm-up
or the collection already dropped some (each has its own note). The estimate of a unit restarts from the chosen files, and `fit` after the first
traced run lowers the step and cuts the rounds (not below the warm-up and three traced rounds; two once the first
traced checkpoint was timed, that is from round `PRE_ROUNDS + 2` on, when three do not fit; before that the forecast
of a traced checkpoint is only the agent's first guess. A note says `only N traced rounds fit: the capture rule needs 3`) but
never drops a file. A run without the late start keeps the rules above.

It records the files it runs in `pytest-files.json` next to the dump (the bundle of a finding lists them) and ends
with `DLA-PYTEST summary: units= tests_run= files= dropped= failed_units= first_failure=` on stderr (`cut_units=` and `repeats=` follow `failed_units=`). The driver file
counts as a harness file: its lines have no `py.blocks@` column.

### Placeholders

| Placeholder | Where | Meaning |
|---|---|---|
| `@@DLA_STEP@@` | `dla_harness.py`, `test_dla_harness.py` | units per round (default for `DLA_STEP`) |
| `@@DLA_WARMUP@@` | both | warm-up rounds (default for `DLA_WARMUP`) |
| `@@DLA_ROUNDS@@` | both | measured rounds (default for `DLA_ROUNDS`) |
| `@@DLA_REPEAT@@` | `dla_harness.py` | repeated key space size (default for `DLA_REPEAT`) |
| `@@DLA_TESTS@@` | `dla_pytest_loop.py` | the test files or directories to run, a Python list literal |

### Hooks

| Hook | Signature | Fill with |
|---|---|---|
| `DLA-HOOK setup` | `setup()` in `dla_harness.py` | import the project modules and build the objects under test; keep them in `_state` or module globals |
| `DLA-HOOK unit` | `unit(i, key)` in `dla_harness.py` | one unit of the workload for `key`; derive ids from `key` so a repeated key reproduces an earlier request |

The pytest variant has no hooks of its own; it reuses the two above.

Connected pairs. A holder on a session, connection or transport object exists only while two ends are connected,
so a unit that calls the registration methods directly never makes it. Build the pair once in `setup` the way the
project's own tests do, keep it open to the last checkpoint (an instance probe needs the live object), and send
one request per unit. Async code: one thread with `daemon=True` that owns an event loop (`loop.run_forever`), one
coroutine that enters the helper's `async with`, sets a ready event and waits on a stop event (enter and exit in one
task), and units that call `asyncio.run_coroutine_threadsafe(coro, loop).result(timeout)` and catch `concurrent.futures.TimeoutError` (the builtin `TimeoutError` only from Python 3.11).
`asyncio.run` per unit closes the pair in every unit and the holder shows no growth; a thread that is not a daemon
keeps the process alive after the run. Do not call `gc.freeze` after the pair is built. `test_agent_pair.py` runs
this shape on a synthetic `Session`: the sum of its pending table grows with the units while the one instance stays
alive, and the same table of a pair made and closed in each unit does not scale.

## The time limit of a capture run (`DLA_KILL_AT`)

A capture run kept being killed in its last round, so its retention record was never written. `dla harness run`
sets `DLA_KILL_AT` (epoch seconds: when it kills the process, never by hand) for every Python capture run, and
`DLA_TIME_LIMIT_SECS` (the driver's limit) is the timeout less a first guess for the last checkpoint: the
retention bound (`DLA_HEAP_SECS`), two allocation profiles and 15 s. The tool never cuts `DLA_ROUNDS` and never
lowers the kill time.

The agent measures what the parts of a checkpoint cost (the block count every checkpoint takes, the probes, the
allocation snapshot, the other captures, the walk) and what a round costs, and prices each one at 1.25 times the
dearest reading, scaled up by the traced bytes now over the traced bytes when it was read. Before a checkpoint,
when the time to the kill would not hold this checkpoint, one more round and a full last checkpoint, this
checkpoint becomes the last one and `checkpoint()` returns `True` (the generated drivers `break` on it). Never at
the first checkpoint: the walk needs its block counts as a base. The row carries `last` and `series_end` (`why`
`deadline`, `round`, `planned`, `left_secs`, `need_secs`). After a stop no further record is written, so a driver
that ignores the value is safe. The last checkpoint takes the retention walk first (it reuses the block counts,
so the order costs nothing), with a bound that fits the time left (at least 10 s, at most `DLA_HEAP_SECS`;
`walk.bound_why` is `deadline` when the limit made it shorter), then the allocation profile and the other captures
only if each fits; a step left out is named in the record's limitations. The retention file is written whole or
not at all (a temporary file and a rename), so `dla harness run` lists a retention file of a killed process when
it parses and holds the walk, even when its round row was lost.

The probe step cannot take the row with it. The instance index is one C-level pass that cannot be stopped, so when
the time to the kill is less than the probe step's forecast plus 5 s the index is skipped, the instance and
fallback probes say `instance index not built at this point`, and the limitation `instance probes were not read at
this checkpoint: <n> s were left before the time limit` says why. An instance read that would outlive the kill
stops 5 s before it (`partial read`, no sum written). Both hold for every run that has `DLA_KILL_AT`.

`DLA_PROBE_PRIOR_SECS` is a test knob: it sets the first guess of one block count and keeps later readings from
falling under it. Without `DLA_KILL_AT` none of this acts. Limits: a single snapshot longer than the time left at
the checkpoint before the last is still a kill; the walk is priced from the block count (four times it, at most
its bound); other runtimes are not guarded by the agent.

