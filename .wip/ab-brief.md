# Round AB: a hung exit, coverage taken again, an unwired probe

Repository /home/user/dla on `main`. Build with
`export CARGO_PROFILE_DEV_DEBUG=line-tables-only CARGO_PROFILE_TEST_DEBUG=line-tables-only CARGO_INCREMENTAL=0`.
About 2.5 GB of disk is free and the shared `target/` is the only target dir: run only the test targets you touch
(the full suite runs in CI). No commit, push, stash, branch switch, worktree or `cargo clean`. No Claude or model
names anywhere. Never name a third-party project, library, package or its APIs in code, tests, comments or docs:
use synthetic names (pkg, Cache, Server). Every new test fails under a mutation of the new code: put a unique
marker, run the test, see it fail, restore, `touch` the file, check the marker count is 0. Plain short English in
code comments, limitation texts, refusal texts and docs. `skills/detect-leak-anywhere/SKILL.md` is at its
18432-byte cap: skill text goes to `skills/detect-leak-anywhere/references/*.md` (append a section; do not
rewrite a file). `docs/VERIFY.md` gets one row per change after the AA1 row, five cells like the Z and AA rows
(claim | `corrected` | what changed | the check | limits). Do not read any file named answer-key or anything under
the scratchpad's u106/. No web search.

## Why (measured on a real Go run, 2h25m wall)

- Driver processes wrote every planned checkpoint and then hung at exit (model-written cleanup waiting). Each
  waited out the flat 300 s per-mode timeout and was killed with no stack: about 3600 s (41% of the wall). The
  limitation said "did not finish ... the agent recorded no phase", so the model learned nothing and wrote the
  same hook shape twice more.
- The separate Go coverage process ran after every driver mode and every alloc-test, 193 times, 2047 s (23.5%),
  with no reuse while the driver digest was unchanged; the longer coverage re-run (100-201 s each) was taken again
  for the same driver and target.
- 38 of 57 recorded misses were `not_loaded`: a field probe whose type the driver never tracked (`dlaTrack`
  missing). The queue counted them as misses and settled the targets as "not reached" after two drivers, though
  no size was ever read.

## Change

The designs, with the critique of each, are in the scratchpad:
`u184/design-queue.json`, `u184/design-cover.json`, `u184/design-exit.json` (fields `design` and `critique`).
Follow the design AS CORRECTED by `critique.fixes_to_design` and `critique.problems`; where they differ, the
critique wins. Re-check every line number: the designs were read from the tree before you.

1. QUEUE, the NotWired part only (do NOT build the start-up-only settling; it is a later round). A not-loaded
   reading that comes from a probe with no tracked object is its own verdict `not_wired`, never a miss, never
   "not reached"; one wiring retry with a changed driver, then settled as unresolved not-wired; every consumer
   says "not measured: the probe was never wired, call dlaTrack(<T>)" (ledger_cmd close refusal, view.rs,
   gen.rs focus block, ledger_queue.rs, alloc_cmd.rs:1293 coverage fallback); `dla harness run` prints a first
   line `PROBE NOT WIRED` with the types when a listed probe had no tracked object. Check JVM, Python, Node and
   Rust probes for the same not-loaded path and treat them alike where they have it; say which you checked.
2. COVER: cache the separate coverage process (Go and Rust) per (driver digest, step, key mode) under
   `harness/<H>/cov`, reuse it in later runs and in alloc-test while the digest is unchanged, store
   `longer_asked = min(asked, did)`, run the longer process only when the current target's writer lines are still
   all zero and only once per (digest, units, target), label a re-emitted note as from an earlier run, keep every
   early-return limitation, do not skip `vendor/` in the stamp, add `--no-cover-cache`.
3. EXIT: finish-line rule (the planned checkpoint count is in the dump: give an exit grace, then stop; the series
   stays complete; limitation "all N rounds were written; the process did not exit after S s; its stack is in
   <log>"); a run cut before its last checkpoint keeps today's wording; before any kill on Unix ask the runtime
   for a stack (Go and JVM SIGQUIT to the group, Python faulthandler, Node report on signal), wait at most 3 s,
   then the old kill; Windows keeps the plain kill and says no stack was asked; compute slow_exit from the final
   env of the spec (shim preload, capture); skip the coverage process after a grace stop and say so; the grace
   knob `DLA_EXIT_GRACE_SECS` for tests; pace samples on the runner's wall clock. Open the log with
   `File::create` and append through a separate handle (never `append` with `truncate`).

Order: QUEUE, then COVER, then EXIT (both edit run.rs; exit edits the cover points last).

## Checks each builder runs

fmt; `cargo clippy -p <crates touched> --all-targets -- -D warnings`; the unit tests of the crates touched
(`--lib`); the integration targets touched (for example `-p dla-workload --test harness_run`,
`-p dla-cli --test queue --test writer_lines --test go_field_probe`); `cargo test -p dla-cli --test skill_text`;
`cargo run -q -p dla-cli -- schema --check` when a schema, verdict enum or code list changes (regenerate with
`cargo run -q -p dla-cli -- schema` and commit nothing). Report: files changed, what each change does, tests and
their mutations (seen failing), command results, anything not done.
