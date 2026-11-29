# Round AC: Python holders the tool could not read, captures killed before their record, items that block forever

Repository /home/user/dla on `main`, after round AB (its changes are staged or committed: read them first with
`git diff --cached` or `git log -1 -p`). Build with
`export CARGO_PROFILE_DEV_DEBUG=line-tables-only CARGO_PROFILE_TEST_DEBUG=line-tables-only CARGO_INCREMENTAL=0`.
Disk is short (about 1.5 GB free) and the shared `target/` is the only target dir: run only the test targets you
touch (the full suite runs in CI). No commit, push, stash, branch switch, worktree or `cargo clean`. No Claude or
model names anywhere. Never name a third-party project, library, package or its APIs in code, tests, comments or
docs: synthetic names only (pkg, Cache, Server, Registry). Every new test fails under a mutation of the new code:
unique marker, run, see it fail, restore, `touch`, marker count 0. Plain short English in comments, limitation
texts, refusal texts and docs. `skills/detect-leak-anywhere/SKILL.md` is at its 18432-byte cap: skill text goes to
`skills/detect-leak-anywhere/references/*.md` (append a section). `docs/VERIFY.md` gets one five-cell row per change
after the last AB row (claim | `corrected` | what changed | the check | limits). Do not read any file named answer-key
or anything under the scratchpad's u106/. No web search.

## Why (measured on a blind real run of a Python library, 2h18m, stopped with 41 budget minutes left)

- 11 of the 13 targets the queue called "not reached" were never read: the probe failed and the tool printed "the
  workload never loaded that code", which was false. Five failed because the project uses a `src/` layout:
  `python_module` (crates/dla-workload/src/harness/probes.rs) drops `src`, the census owner keeps `src.`, the owner
  prefix is not stripped, and the probe asks the module for an attribute `src`. Any `src/` layout project loses every
  class-attribute probe this way, and module globals get no probe at all. Six were instance attributes
  (`self._x = {}`): Python has no probe for them.
- Every Python capture run was killed by the time limit inside its last round, so no retention record was ever
  written; eight open items waited on one forever.
- The stop hook kept asking for those captures and a size reading the probe cannot make; abort was refused; the
  agent stopped with budget left and 13 targets with no more work.

## Change

Designs, each with its critique, are in the scratchpad `u186/`: `notreached.json` (groups G1, G2, G3 and the
table), `design-pyfield.json`, `design-captime.json`, `design-stuck.json`, `design-pylines.json`,
`design-qowner.json` (fields `design` and `critique`). Follow each design AS CORRECTED by `critique.fixes_to_design`
and `critique.problems`; the critique wins. Re-check every line number: round AB moved code.

1. SRCPFX and PROBE STATUS (notreached.json G1a, G1c). One shared helper maps a Python census owner to its import
   path (module + qualname) for every layout: a `src/` layout without `src/__init__.py` drops `src` from both the
   module and the owner. Use it in `targets_for` and in every other place that compares a Python owner with a module
   or a dump column (find them: retention holder matching, owner resolution, key feeding, view, gen focus text). The
   Python agent writes a status for every probe, outside the column cap: ok, module not imported, module loaded but
   the attribute path failed (with the exception text), no container. The verdict reads it: no column is
   `not_loaded` only when the module was not imported; a failed path or a loaded module with no readable holder is
   round AB's `not_wired` (a tool fault or a holder kind the probe cannot read), then falls back to the coverage
   verdict as the JVM does; never a miss, never "not reached". Round AB made the cause an enum:
   `WiringCause` in crates/dla-core/src/harness.rs (`Untracked`, `NoSize`, `Unrecorded`, read by
   `WiringCause::of_detail` from a mark text, with `not_measured()` and `advice()`). Extend that enum with a
   Python cause (module loaded, attribute path failed; its own mark const, its `not_measured` and `advice` texts:
   the advice says the tool could not resolve the holder's path and names the failed part, it is no driver fix).
   Do not add a second enum or string checks in readers; every reader already goes through `of_detail`. Check each
   `match` on the enum (view.rs, queue.rs, verdicts.rs and others) and the queue's settle rule: the new cause is
   not measured, unresolved, and never settled as "never wired". Fix the AB design sentence "Python probes have no
   never-wired path" wherever it reached docs or comments. Check Node's no-column rule for the same hole and say
   what you found; fix it alike if it has it.
2. PYFIELD (design-pyfield.json): the automatic `py-instance` probe for instance attributes.
3. CAPTIME (design-captime.json): a capture run's final round and retention record are taken before the kill.
4. STUCK (design-stuck.json): a capture item the tool failed twice with the current driver is parked, stays in the
   final gate, and leaves the stop hook's demand list while other work can be measured.
Not in this round (round AD, later): PYLINES (design-pylines.json) and QOWNER (design-qowner.json). Do not build
them; keep the shared owner helper of change 1 reusable, since QOWNER needs it.

Order: 1, 2, 3, 4 (1 and 2 share the probe code; 3 builds on AB's exit rule).

## Checks each builder runs

fmt; `cargo clippy -p <crates touched> --all-targets -- -D warnings`; the unit tests of the crates touched (`--lib`);
the integration targets touched (for example `-p dla-workload --test harness_run`, `-p dla-cli --test queue
--test writer_lines`); any Python probe test target that exists for the agent code (find it); `cargo test -p dla-cli
--test skill_text`; `cargo run -q -p dla-cli -- schema --check` when a schema, verdict enum or code list changes
(regenerate with `cargo run -q -p dla-cli -- schema`; commit nothing). A Python probe change is checked on a small
synthetic `src/` layout package with a real interpreter, not only by unit tests. Report: files changed, what each
change does, tests and their mutations (seen failing), command results, anything not done.
