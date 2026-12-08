# Brief: how often does dotnet-price-feed fail the dynamic acceptance locally?

Repo: /home/user/dla at commit dede5d0 (main). Read-only for you: do NOT edit, commit, stash or
reset anything in the repo, and never change anything under bench/fixtures/.

## Background
CI run 47951749505 (same code as the passing run 47935018422) failed `dotnet-price-feed` in
`dla-bench dynamic` on Linux and macOS: "leak L1 (src/Market/WatchSession.cs:19) is not
confirmed"; the decisions showed `heap-graph via dla-clrmd: gate fail, tied none`,
`summarize type-histogram-diff: not-enough-captures (input holds 1)` and
`alloc-stack-diff via dla-alloc-json: gate fail`. On macOS the log also had "the in-run heap dump
froze after Main returned (requested at N ms); the point ran again ..." and "no in-run histogram
capture was taken (the capture failed)". The question is how often it fails here, and why.

## Do
1. `cargo build -p dla-cli -p dla-bench` (shared target/, default dir).
2. Run, one at a time (never in parallel), 6 times:
   `DLA_EXPECT_DOTNET=1 env -u _JAVA_OPTIONS ./target/debug/dla-bench dynamic --dla-bin ./target/debug/dla --only dotnet-price-feed --keep-work --json /tmp/claude-0/s/534427872574/scratchpad/flake/run-<n>.json`
   (check `./target/debug/dla-bench dynamic --help` first for the exact flags and where
   `--keep-work` keeps the work directory and logs; adjust if a flag differs, and say so).
3. For each run record: pass/fail, the failure text, and the fixture's "decisions" lines.
4. For every failing run, dig into the kept work directory: the harness run records
   (`.dla/<run>/harness/H*/run-S*.json`, their `limitations` and `captures`), the summarize
   outputs, and find exactly which capture(s) failed or were missing and with what message.
   Also, for one passing run, list the same (captures per kind and per point) for comparison.
5. Delete the kept work directories when done (literal paths only, after looking at them; never
   `rm -rf "$VAR/..."`). Keep only the JSON summaries in the scratchpad flake/ dir.

## Rules
- Never kill processes by name; only PIDs you started. No more than one bench run at a time.
- No attribution anywhere. Don't touch the repo's files.
- Report: per-run table (pass/fail, duration, failure text), then for failures the exact failing
  captures and messages, and the comparison with a passing run. Be concrete; quote messages.
