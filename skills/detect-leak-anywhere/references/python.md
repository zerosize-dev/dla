# Python

Worker name and runtime id: `python`. Facts from `harness/python/README.md` and `docs/VERIFY.md`.

Archetype rows (what to look for, how to confirm, how to rule out): read `references/python-archetypes.md` only after `dla gate check --stage classify` passes.

## Harness
- Command mode (3.8+; coverage needs 3.12+): `sitecustomize.py` first on `PYTHONPATH`, chain-
  imports the next `sitecustomize`, skips pip/venv/ensurepip/build runs, starts `tracemalloc` and,
  on 3.12+, a `sys.monitoring` coverage collector. Driver mode calls `checkpoint(units, last)` each
  round; fill the hooks. Every process runs with `PYTHONDONTWRITEBYTECODE=1` (a value the environment has
  is kept), so no point compiles what a later one loads from a cache and no `__pycache__` is written into
  the project. A pytest-memray variant is skipped unless `pytest_memray` imports (a
  recorded gap).
- What the dump measures (after `gc.collect()` twice): `py.traced`, `py.traced_peak`,
  `py.gc_objects`, `py.gc_collections`, the `os.*` set, top-20 types by count with
  `sys.getsizeof`, and probes of module-level containers, `lru_cache` wrappers (`currsize`) and
  class attributes (`PyModule`, `PyGlobal`, `PyAttr`; a module-level `lru_cache` function is a
  `PyGlobal`). A probe reads only modules the workload already imported and never imports one: a
  module that is not in `sys.modules` at the checkpoint has no column and a limitation line. A module loaded
  as `src.` + the probe's module name (`src.pkg.store` for `pkg.store`) is the same code: the probe reads every loaded copy and
  sums them, and a limitation says which names it read. A generated driver of a `src/` layout project appends
  `src` to `sys.path`: import the code by its plain path (`import pkg.store`). The agent
  writes its current phase to `<dump file>.phase` for a run killed at its timeout.
  `values_pre_gc` shows cyclic garbage waiting for the collector. The interpreter's internal caches
  are emptied too (`sys._clear_internal_caches()`, else `sys._clear_type_cache()`): its attribute cache
  keeps the name strings of lookups, so a line that builds attribute names at run time would show
  blocks the program does not hold.
- Frozen garbage: after a `gc.freeze()` call the record has `py.gc_frozen@<file:line>` (objects in the
  permanent generation, per call site; the shares sum to `gc.get_freeze_count()`), and a limitation line
  says that `py.gc_objects` and the type counts leave those objects out. Signature of the leak: `py.traced`
  keeps growing after the forced collection while `py.gc_objects` and the type counts stay flat or tiny,
  and `py.gc_frozen@site` grows with the work. The census lists a `gc.freeze()` inside a function
  (kind `gc-freeze`, holder cycle-only); a module-level call is the documented use before a fork and is
  not listed. The label is `UNCLASSIFIED` (no Python row names it). The fix: freeze once in the parent
  before the fork, or `gc.unfreeze()` and `gc.collect()` after the batch; deleting the per-batch call also
  works. The frozen count is a count, so the bytes growth is tied to the site through the group column.
- Allocation sites (driver runs only): at each checkpoint, after the forced collections, the agent counts
  the live blocks `tracemalloc` traces per site: the first frame, from the innermost outward, that lies
  in the project and is neither a test file nor a file of the harness. Every record carries its counts
  (the agent keeps nothing between checkpoints); `dla harness run` gives the column
  `py.blocks@<file:line>` (a count, region heap) to a site whose count at the last point is above its count at
  the first point after the warm-up, with a value at every point (0 where the record lacks the site); at most 12 sites, the
  largest growth first, and a limitation line says how many more grew. Sites that did not grow have no
  column. A column ties to the finding whose own site is that line and to no other, so a leaked object
  that nothing holds shows at the line that made it, for example the line of a Python function that calls
  into an extension module and never releases the reference it was given. By default tracemalloc keeps
  one frame in a driver run, so a block allocated inside a library function that project code called
  has no site (the limitation line says so); `DLA_TRACEMALLOC_FRAMES=<n>` keeps more, at the cost
  in `harness/python/README.md`. Command mode has no such columns. A library installed in editable mode
  runs from its source tree, not from the scratch copy; the agent counts the files of that tree too (the
  run's `.dla`, installed packages and the test files are never counted).
  A growing site that no finding names: `dla trend S<n>` prints `dla ledger add --origin growth-series
  --evidence E --site <file:line> --region heap --holder <kind>`. Choose the holder by reading the line: a
  container of the project that keeps the objects is `static/global`, `container-field` or
  `registration-table`; a line that calls into an extension module or a C function, with nothing in the
  program holding the result, is `native-handle/global-ref` (a reference count that is never released
  keeps a managed object alive, so the finding's region is heap; the archetype table lists `L-OWNERSHIP`
  for the heap too, but the python reference has no row for it, so `dla ledger label` asks for `--note`
  or `UNCLASSIFIED`). Then the route is
  the one of any finding: the non-leak sibling (`N-WARM`), `dla ledger test`, `dla alloc-test H --finding F`
  (it decides by the `py.blocks@` column of the finding's line, not by `py.traced`, which a unit that runs
  a test runner grows on its own), refute the loser, `dla ledger confirm`. The final gate lists a growing
  `py.blocks@` column that ties to no dispositioned finding, and `dla ledger resolve` refuses to close a
  finding whose column passed until an alloc-test is bound to it. After `dla alloc-test` favors leak,
  capture the stacks that lead to the line and the objects that hold it: run the `dla harness run H --mode <m>
  --capture alloc,heap` command it prints first, then the two `dla summarize` commands that run prints
  (`alloc-stack-diff` ties the stacks at the line to the finding, `heap-graph` names who holds the objects),
  then label, `dla bundle` and explain; `dla bundle` is refused with `stacks-not-captured` for a confirmed
  finding at such a line until that capture was made and every summarize command of it was run. The frame
  above the growing line shows who receives the object: for a callback or a wrapper object it is a function
  of an extension module, so read that module's source for the reference it keeps.
- Whose a holder is, and what a measured holder asks first: a holder of `--capture alloc,heap` says `of`. A holder
  "of the project" has a module global or a class attribute of a project source file that is not test code as its
  root; a holder "of the tests" is rooted in test code (the driver module `__main__` or the generated harness module,
  a file under a directory named `test` or `tests`, `test_*.py`, `*_test.py`, `conftest.py`) or in a module of the test
  runner. A holder of the project that keeps a growing line and that no finding has the owner of is the first thing to
  act on: `dla summarize heap-graph` prints it first (the `_attention` key, with the add command, even when you
  asked for another finding), the gate lists it before everything else, `dla run status` leads with it, and
  `dla harness gen --next` is refused with `measured-holder-first` until `dla ledger add ... --owner <owner> --site <line> --holder static/global
  --region heap` is run. Run that command as it is printed, before the next driver and before any alloc-test: one finding
  at the holder accounts for every line it keeps. A growing line that only a holder of the tests keeps is no finding of the project (the
  gate and `dla trend` say how many lines the test code holds): a driver that keeps what it makes in a list of its own measures itself. A series of
  growing `py.blocks@` lines that no capture explains has one gate item, the capture
  `dla harness run H --mode <m> --capture alloc,heap` and its two summarize commands, and the per-line add commands only
  for the lines the capture could not root.
- A line the unit does not execute proves nothing. Function coverage says that a function ran, not that one of its lines
  did: a line on a branch the unit does not take allocates nothing, so nothing stays, and that is no evidence against a leak
  at the line. The agent counts how often each target line ran (`line_counts`), and `dla alloc-test` says `non-leak` for a
  missing `py.blocks@` column only when the count of the line rose ("the line ran N times in this series and none of its
  blocks stayed"). When the function ran and the line did not, or the series has no count of the line, it says
  `inconclusive`, and its `next` names the harness whose series showed the growth: run the alloc-test there, or make the
  unit take the branch of the line. Never refute a leak with such a result.
- Who holds the objects of a growing line: a `py.blocks@<file:line>` column says where the surviving objects
  were made, not who keeps them, and in a loop over the project's tests several lines often grow because one
  holder keeps them all (a module-level object that stores an exception and raises that same object again keeps
  every raising frame and its locals through the growing traceback). The route is a growing line, then who
  holds it, then one finding at the holder. Run `dla harness run H --mode <m> --capture alloc,heap` as soon as a trend
  lists growing lines that no finding is at (the trend says so in `holders_hint`) and the two `dla summarize`
  commands that run prints (`alloc-stack-diff` for the stacks, `heap-graph` for the holders): one capture serves
  both, and a stack summary made before the finding was added counts for the finding once it exists in the bundle and for the capture offer; `dla ledger label` counts a stack only by its stated ties, so when it refuses for that, its fix is the summarize command of that capture with `--finding F`. Its record lists the holders: `static:<module>.<name>` is a module
  global or a class attribute (static/global), `stack:<function>@<file:line>` a function frame
  (blocked-stack), and a holder keyed by a bare `file:line` with `unreferenced` is held from native code or
  by a reference lost there. Each holder lists the lines it keeps (`sites`: it keeps at least a quarter of the
  objects sampled for the line; the others are `minor_sites` and tie nothing) with their block counts at the
  first and last dump (`first` is null for a file of one dump point), the types of the objects it keeps
  (`types`: the kept object of each chain and a step that repeats; the `py.type:<T>.count` columns of those
  types are the holder's too), the kept objects found and `path`, the chain with the most objects from a kept object to the
  holder (`via` is how the next step refers to it, `at` a place in code, `repeat` a run of the same step, `ats` the distinct places that run names).
  `next` prints the `dla ledger add ... --site <the place nearest the holder> --owner <module.name>` command
  for a holder that no finding names: add one finding there, and it accounts for every line the holder keeps
  (the final gate lists those lines as tied to that finding and no add command for them); then the route of
  the finding as above. When one holder keeps several of the lines, never add a finding per line. A line whose
  block growth is far larger than the objects found for it (under a tenth, for a growth of 20 blocks or more)
  also has the native entry, and a record that says `no_chain` (the command output says `no_chain_sites`) names
  the lines that have kept objects and no chain, with the reason (the time bound or another limit). A holder
  that is native (`unreferenced`: no Python container refers to the blocks, so the test runner, pytest or the
  tracer do not hold them) is explained by the extension function the line calls: read it for the reference
  it keeps, and add the finding at the line. The finding `next` proposes is never at a place outside the project: it is at the first step from the holder that names a project line, preferring a line the holder keeps that grew most, and `dla ledger add` warns when its `--owner` is a holder of a record and its `--site` is none of the lines that holder keeps. The bundle of a finding shows only the holder entries that hold its line
  or are owned by its owner (`other_holders` says how many were left out; an allocation-stack record is cut the same way to the stacks at the finding's line, `other_stacks`), and a retention record stands in for
  the stack only when such an entry has a chain: an `unreferenced` entry does not, so the stack summary is still
  required for a native line. Names of files are relative to the project in the copy and in the source tree of
  an editable install alike; a file outside the project is `<outside>/<name>`. Values are not written (a dict
  key is shown as its type) unless the run's consent allows raw values.
- A table at module level that the project fills at import time through a registration function (plugin
  modules call it, or a wrapper of it, at their top level), and that a driver grows by calling that function
  or its wrapper with new keys, is reported as grown by the registration function itself, not as reproduced
  through the public API; it is a leak only if run-time input reaches that call. Any hook driver whose unit calls the registration function (or a wrapper the census recorded) gives that reading, and `dla ledger confirm` refuses such a finding with `registration-only`; one entry-path harness whose unit does not call it decides both readings (it grows there: confirm; it stays flat: `dla alloc-test` favors non-leak, refute the finding and confirm an `N-INTENT` sibling).
- The project's own tests in a loop (`dla harness gen --lang python --pytest [--tests a,b]`): a leak that
  nothing holds (a reference an extension module never releases) has no static candidate and shows only as an
  allocation line that grows under a broad workload; the broadest workload a project has is its own tests.
  `dla census --lang python` writes the workload discovery result when the run has none and the project has
  test files, so no separate `dla workload discover` is needed. The harness runs every test file the workload discovery lists under the working directory that has the
  most of them (files under another directory are named in a gap line and left out), or the files and
  directories of `--tests` (no `file::test` ids), with `pytest.main` in one process, again and again; the
  driver is hookless (nothing to fill) and declares no target. A round is one run of the tests (step 1,
  1 warm-up and 8 measured runs, 1800 s). The project's addopts are cleared (`-o addopts=`) and
  the cache and xdist plugins are off, so the run stays in this process. After the first run it drops a
  file none of whose tests passed when another file had one (`dropped test file ...`), stops when no test
  passed (`DLA-PYTEST` line, exit 2) or no test was found (exit 3), drops the slowest files until the series fits
  the time limit and gives no point when one file alone does not fit. A run that pytest ends early (an exit code other than 0 and 1, or no test executed, from the second run on) is made again and is not a unit: at most 2 repeats per unit and 4 in the loop, then it counts as a dead unit and the summary line says `cut_units=`; a test file that fails to import costs its own tests only. It needs pytest in the harness
  interpreter (`python3` on PATH: `python3 -m pip install pytest`, or put the `bin` directory of a virtual
  environment that has pytest and the project first on PATH for the `dla` commands; without it the command
  is refused and the queue goes on with the driver batches) and the project importable in place:
  the scratch copy is made when the harness is generated and keeps the extension modules built in place
  (untracked `*.so`, `*.pyd` or `*.dylib` files next to Python sources), so build first
  (`python3 -m pip install -e .`, or `python3 setup.py build_ext --inplace`) and then generate; if
  the tests import the project from somewhere else the loop stops with a `DLA-PYTEST` line that says so.
  A run with `--capture` ends by itself within `DLA_COMMAND_SECS` (default 420 s, seven minutes): the loop is given what is left after about 10 s of start-up and the time the capture may take (`DLA_HEAP_SECS` plus 24 s for two profiles plus 15 s), cuts its rounds (not below 3, so its allocation profiles and the retention record are taken) and then drops the slowest test files to fit, and `_attention` says what was shortened. A plain loop runs up to its limit of 1800 s (30 minutes) per key mode, or `DLA_COMMAND_SECS` when that is set, and the tool may move it to the background: wait for it. Run `dla harness run <H>` for it as a plain foreground command with the tool's longest timeout. When the tool moves the command to the background because it runs long, wait for the notice that it ended and do other read-only work meanwhile. Never start it with the shell's `&` or `nohup` and never put it under `timeout`: a shell background job is killed when the command returns, and a cut run writes no series. A command that was cut anyway leaves its process running: `dla run stop` stops it and the run goes on (the next `dla harness run` of the same harness stops it at its start too, and says so in `_attention`); `dla run abort` ends the run for good, so it is never the answer to a cut command. A run made with `--capture` after a full series exists is for the capture: it does not print `SERIES TOO SHORT`, and its `_attention` names the two `dla summarize` commands that read it.
  Read its series with `dla trend`: the columns are the `py.blocks@<file:line>` sites that grew (test files
  and the harness never count), and a site no finding is at gets the `dla ledger add ... --site ...` command; the trend and the final gate name the lines largest growth first, so the first commands are for the lines that grow most.
  A finding made that way is decided with a small driver of its own, not with an alloc-test on the loop (which
  re-runs the whole suite per run): `dla harness gen --lang python --driver --probe F` with a unit that calls the
  function of that line, `dla harness run`, `dla trend`, `dla alloc-test` on that harness. The loop declares no
  candidate, so a candidate of the queue still needs its driver (hooks to fill). The alloc-test runs on a harness
  that targets the finding or measured it, never on another one (`harness-not-about`); a probe driver whose unit does not call the function of the line comes back inconclusive.
  `--tests` narrows the loop: it is for a loop that cannot run in full (it stopped with a `DLA-PYTEST` line) or for a second look at a part. The first step of the queue is the loop over all test files, and a narrowed loop does not replace it: the queue keeps naming the full loop, and the summary of a narrowed loop carries `pytest_hint` while the full loop has not run.
- Purges: `trim` (glibc `malloc_trim` through ctypes) and `gc`.
- Raw captures: `dla harness run H1 --capture histogram,alloc,nonheap,heap`. `histogram` writes
  `py-<n>.types.json` (300 types by instance count), `alloc` writes `py-<n>.alloc.json` (tracemalloc live
  bytes per stack, innermost frame first; frames: 10 with `alloc`, else 1) and `py-1.memray.json` when
  memray imports in the program's own interpreter (`DLA_PY_MEMRAY=0` leaves it out), `nonheap` writes
  `py-<n>.nonheap.json` (threads by name pattern and creation site, pending asyncio tasks, ResourceWarning
  sites), `heap` writes `py-1.retain.json` once, at the last dump point (the holder chains of the objects
  made at the lines that grew: summarize it with `heap-graph`; it costs time and memory in proportion to
  the objects the program tracks, `DLA_HEAP_SECS` bounds it (60 s; the scan gets 60 percent of it, then every named line gets an equal share of the rest for its walks, and the record counts the kept objects it walked and did not walk; the summary's `_attention` says `WALK CUT SHORT` and the remedy, a smaller driver for one of the named lines), and `harness/python/README.md` has the
  figures). Run the `dla summarize` commands the harness prints. A run with `alloc` or `heap` is for
  attribution, not for the trend: tracemalloc with several frames, memray and the chain search slow the
  points that take them.
- A capture run of a test loop runs the warm-up untraced, then traces three rounds of a smaller set of files (one
  per directory first, then the cheapest). The summary says `ran M of K test files`; when M is less than K, growth in the files it left out is
  not seen, and files dropped before tracing are counted separately. The first traced round is the base, so a cache that fills in it is not growth. The alloc files and
  `py.traced` count blocks made after tracing started. With fewer than three traced rounds the loop says so and
  no verdict is drawn.
- An unclosed object in the detector pass is sited at the line that made it: a warning before exit means the
  collector freed it (a missing close, not retained memory); a warning marked alive at exit means something held
  it until shutdown. A warning with no project frame has no site and leads nowhere.

A holder kept per thread (a `threading.local`, or a container filled in the `__init__` of a `threading.local` subclass) shows its growth only with units from several threads: the driver block says so for such a target, and the units must run on a `ThreadPoolExecutor` and on a new thread per unit that ends, not only on the caller's thread (a first pass on one thread leaves such a target pending for its second look).

## Census
- Native codec contexts are listed as kind `handle`, holder `native-handle/global-ref`, off-heap, like
  `mmap.mmap` and `sqlite3.connect`: constructors named `compressobj`, `decompressobj`, `BZ2Compressor`,
  `BZ2Decompressor`, `LZMACompressor`, `LZMADecompressor`, `ZstdCompressor`, `ZstdDecompressor` and `ZstdDict`
  (the name must end the callee; `zlib.crc32`, `zstd.compress` and `zstd.decompress` are not listed). The
  entry is where a native object is made, so it names the holder of a value a C extension fails to release
  on an error path (a rejected option, a bad dictionary); it does not say the leak exists.

## Attach backends
| Backend | Tier | Notes |
|---|---|---|
| `dla attach memray --pid <P> --op record [--duration 30s]` | 3 | allocation stacks, not contents; memray must be importable by the target's own interpreter (checked first, refused otherwise); gdb injection below 3.14; 4 s capture took 8.6 s wall on 3.13; the 3.14 `sys.remote_exec` path was not run |
| `dla sample --pid <P> --counters python-remote` | 2 | runs a small generated script in the target; needs Python 3.14 or later |

## Artifacts
- memray capture files and stats land under `attach/P<n>/`; the raw `.bin` is not read by any adapter.
  Harness captures are read by `dla summarize`: `py-tracemalloc` and `py-memray` (`alloc-stack-diff`) tie
  by the stack's first project frame; `py-retain` (`heap-graph`) ties a holder to the finding whose owner
  is the holder (`static:<module>.<name>`) or that is at a line the holder keeps, and the final gate then ties
  every `py.blocks@` column of the lines it keeps to that finding; `py-types` (`type-histogram-diff`) ties only when a growing type is
  the finding's accumulation class and never for built-in containers (a `py.type:*` count that ties to no finding has no residual route: it needs its own disposition); `py-resources` (`non-heap`) ties a
  thread or task group to the finding at the line that created it.
- memray missing in the target's interpreter is a coverage gap (`pip install memray` there); the
  tracemalloc capture still runs.

## Blind spots
- PyO3 boundaries (a `#[pymodule]` crate that Python imports) are detected and reported by `dla probe`,
  but the allocator shim measures JNI only: native growth under a PyO3 call shows as `os.rss_anon`.
- Cycles the collector has not run yet look like leaks; only a forced collection separates a
  pile-up from a surviving cycle.
- Only collector-tracked objects are visible: extension modules, native libraries and pymalloc
  pools returned late are outside object-graph tools.
- Allocation tracing slows the process and changes timing.
- A reference-count error in a C extension that leaks a Python object shows as a growing `py.blocks@`
  site, at the line that calls into the extension (driver runs). Memory the extension takes with `malloc`
  does not: only native growth shows it (`os.rss_anon`).
- Task and thread leaks in async code are visible only while the tasks can be enumerated.

## Instance attributes
- A holder that is an attribute of an object (`self._x = {}`; census kinds `instance-field` and `registry-field`)
  gets a probe of its own, `py-instance`: the agent finds the live instances of the class (and its subclasses)
  at each checkpoint itself. The driver tracks nothing and holds nothing: the object may be made by project
  code inside the entry path, and the probe still reads it. It works in the pytest loop and in command mode.
- A class-body name that the class does not hold as a value (a field its base class or a decorator moved to the
  instances, or an annotation with a default factory) is read from the live instances: a dotted `py-attr` probe
  whose class holds no value under the name takes the same read, with the same columns. A text or bytes field is
  read by its length. Fields that are a number, a flag or an enum are not listed: they hold one value. If the
  class later gets the name as a value (or loses it), the series changes its source and the sum reads
  `partial read` from then on.
- The column `probe:<module>.<Class>.<attr>` is the exact sum of the sizes over the live instances that hold
  the attribute. Its siblings are `.instances` (how many), `.max` (the largest one), `.reachable` and `.bytes`.
  Read the growth through them: a sum that grows while `.instances` is flat is one field that grew; a sum that
  follows `.instances` with a flat `.max` is the number of instances that grew, so look at what holds the
  instances, not at the field.
- A point with no sum has no value, never 0. No live instance at any checkpoint is `not_wired` (not measured; the code
  may have run): keep one instance of the class alive until the last checkpoint, built in setup or kept in the
  state the units share, then run the harness again; when the instance is one end of a connection, see
  "Connected pairs" below. A flat sum over a changing set of instances says so in the
  verdict; read the range of `.instances`.
- Limits: an object frozen with `gc.freeze` is not scanned, so an instance among them is missing. Objects frozen
  before any instance of the class existed hide nothing; a freeze while an instance was alive (or while another
  thread of the program was running) makes the read partial: when the freeze came before the first read, the sum is
  written with the line `partial read`, its growth counts, a flat sum is `not_wired` (not measured); when objects
  were frozen after instances were first read, no sum is written (a partial sum would hide growth); objects frozen with no instance found say
  `partial read` too (do not call `gc.freeze` after the driver builds instances); when some instances hold a value with
  no readable length, the sum of the others is written with `partial read` (growth counts, a flat sum is not
  measured), and when all of them do, no sum is written and the read is "could not read the field"; a class made inside a function has no module-level name and is not found; an
  attribute with the same name as a class attribute is read as the class attribute; an instance of a class
  whose objects the collector does not track (a `__slots__` class with only plain values) is not in the list;
  a property or other descriptor is not read, because a probe never runs project code; a read that takes more
  than `DLA_INSTANCE_SECS` (default 10) writes no sum.

## Connected pairs (holders on a session or connection object)
A holder on a session, connection or transport object (a dict of pending responses, a table of stream writers, a
manager of server instances, a per-request context variable) is reached only while two ends are connected. A
driver that calls registration methods directly never makes the object, so the target reads `not executed`.
1. Find how the project's own tests connect both ends: search `tests/` and `conftest.py` for a fixture or helper
   that makes a client and a server over in-memory streams. Read it and use it; do not write a transport.
2. In `setup`, build the pair once, do its start-up handshake, keep it in `_state` and keep it open to the last
   checkpoint (an instance probe needs the live object). Do not call `gc.freeze` after the pair is built: the
   thread that runs the pair is alive at that call, so the read turns partial (a freeze after instances were first read writes no sum).
3. In `unit(i, key)`, send one request through the pair; derive the id, name or payload from `key`.
4. Vary the connection with `dla_choice`: the long-lived pair, a short pair that is closed, a short pair that is
   dropped without a close. A holder that is added at connect and removed at close shows a miss only in the second
   and the third.
5. Async code: start ONE thread in `setup` with `daemon=True` that owns an event loop (`loop.run_forever`). Make one
   coroutine that enters the helper's `async with`, sets a ready event, then waits on a stop event (enter and exit
   stay in one task, which task groups and cancel scopes need). Each unit calls
   `asyncio.run_coroutine_threadsafe(coro, loop).result(timeout)` and catches `concurrent.futures.TimeoutError` (the builtin `TimeoutError` only from Python 3.11) (a request the server
   never answers is the point: it leaves its entry). A thread that is not a daemon keeps the process alive after
   the run, and the run is killed. Do not use `asyncio.run` per unit: the pair dies in every unit and the holder
   shows no growth.
6. A sync client or helper needs none of this.
7. A context variable is reached by a request that runs through the handler on the pair, not by calling the
   function that sets it.

```python
def setup():
    loop = asyncio.new_event_loop()
    threading.Thread(target=loop.run_forever, daemon=True).start()   # one daemon thread owns the loop
    ready = threading.Event()

    async def hold():
        async with pkg.connected() as session:          # enter and exit in one task
            _state["session"] = session
            _state["stop"] = asyncio.Event()
            ready.set()
            await _state["stop"].wait()                 # open to the last checkpoint

    _state["loop"] = loop
    _state["holder"] = asyncio.run_coroutine_threadsafe(hold(), loop)
    ready.wait(10)

def unit(i, key):
    try:
        asyncio.run_coroutine_threadsafe(_state["session"].request(key), _state["loop"]).result(0.01)
    except concurrent.futures.TimeoutError:
        pass                                             # the server never replies: the entry stays
```

## A capture run that ends its series early
- A capture run is given a time before it is killed, and the Python agent measures what its checkpoints cost.
  When the time left would not hold another round and the last checkpoint, the agent makes this checkpoint the
  last one, takes the retention walk first, and ends the series. The run says `SERIES STOPPED EARLY` and not
  `PROCESS CUT`: the series is short on purpose and its retention record is taken. A short series shows no flat
  line, so do not close a target as flat from it.
- The walk may have less than `DLA_HEAP_SECS` then: `dla summarize heap-graph` says `WALK CUT SHORT: the time
  limit left only S s for the walk`. Give the harness more time (`timeout_secs` in `harness.json`) or use a
  cheaper unit; do not read a kept object with no chain as a holder that does not exist.
- A killed capture run may still list a retention file the agent wrote whole before the kill. The run says
  "its round record was lost" for it. A torn file is never listed.

