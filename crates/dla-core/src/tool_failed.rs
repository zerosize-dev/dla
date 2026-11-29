//! A capture the tool failed at twice with the current driver.
//!
//! `dla harness run --capture` leaves a run record, `harness/<H>/run-<first series>.json`, with
//! the driver digest, the exits, the limitation lines and the capture files the run wrote. A
//! capture item that was asked for twice with the same driver, the same mode and the same
//! `timeout_secs` and wrote no file of a kind it needs is parked: it stays in the final gate as
//! `tool_failed` and is no longer asked for. A later run that wrote a file, a changed driver, a
//! changed mode or a changed `timeout_secs` asks again. A run the run deadline cut short (its
//! record has a `partial` list) is no failure of the capture: a rerun with more time can change
//! it. Only run records are read: nothing else is kept, so an older run or a merged worker run
//! that has no record asks again.

use std::path::Path;

use serde_json::Value;

use crate::harness::{HarnessManifest, driver_digest};

/// How many trailing capture runs with the same driver and no file park an item.
pub const TWICE: usize = 2;

/// The newest run records read for one harness. A run that hung at its exit or asked for no
/// capture is skipped, so a few more than [`TWICE`] are looked at.
const LOOK_AT: usize = 8;

/// The limitation line a capture run writes for a kind it asked for and got no file of.
pub fn capture_no_file_line(kind: &str) -> String {
    format!("--capture {kind}: no file was written")
}

/// A capture the tool failed at twice with the current driver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failed {
    /// How many trailing runs of the current driver, mode and `timeout_secs` wrote no file.
    pub runs: usize,
    /// How many of them were killed by the time limit (an exit with no code).
    pub cut_runs: usize,
    /// The kinds the item needs, as asked.
    pub kinds: Vec<String>,
}

impl Failed {
    /// Why it failed, in a few words.
    pub fn cause(&self) -> &'static str {
        if self.cut_runs == 0 {
            "ended by themselves"
        } else if self.cut_runs >= self.runs {
            "cut at the time limit"
        } else {
            "some cut at the time limit, some ended by themselves"
        }
    }

    /// The sentence that names the failure and what was seen.
    pub fn text(&self, harness: &str) -> String {
        format!(
            "{} (a run made with a --timeout override is not counted)",
            self.what_was_seen(harness)
        )
    }

    fn what_was_seen(&self, harness: &str) -> String {
        let seen = self.cause();
        let kinds = self.kinds.join(",");
        let runs = self.runs;
        let same = "with the same driver, mode and timeout_secs";
        if self.cut_runs == 0 {
            format!(
                "the capture of {kinds} wrote no complete file in {runs} runs of {harness} that {seen} (a walk the time limit cut counts as none)"
            )
        } else if self.cut_runs >= self.runs {
            format!(
                "the capture of {kinds} wrote no complete file in {runs} runs of {harness} {same} ({seen}: a driver pace problem the model can fix, or a larger timeout_secs; a walk the time limit cut counts as none)"
            )
        } else {
            format!(
                "the capture of {kinds} wrote no complete file in {runs} runs of {harness} {same} ({seen}; a larger timeout_secs may let the cut ones finish)"
            )
        }
    }
}

/// What one run record says of a capture of the kinds an item needs.
struct Seen {
    digest: Option<String>,
    /// The `timeout_secs` the run was made with.
    timeout: Option<u64>,
    /// The run was made with a time limit other than the harness's own (`--timeout`): it is no
    /// run of the harness as it stands, so it never counts.
    overridden: bool,
    /// The key modes the run measured; a record with none is of no mode.
    modes: Vec<String>,
    /// The run deadline cut the run short, or a mode was not run: its record has a `partial`
    /// list.
    partial: bool,
    hung: bool,
    cut: bool,
    /// Needed kinds the run has the no-file line of.
    no_file: usize,
    /// True when the run wrote a file of a needed kind that is no cut walk.
    wrote: bool,
    /// The only files of a needed kind the run wrote are retention records whose walk the time
    /// limit cut: no capture, and the run counts as one that was cut at the time limit.
    walk_cut: bool,
    asked: bool,
}

/// True when the capture file at the run-relative `rel` is a retention record whose walk the time
/// limit cut (an agent record with `walk.bound_why` `deadline` that lost objects to the time
/// bound). Only a Python retention record (`*.retain.json`, the name the capture code uses) is
/// read; any other file, one that cannot be read, or a large one, is not read as cut. The gate and
/// the stop hook call this, so the byte cap is small.
fn is_cut_walk(run_dir: &Path, rel: &str) -> bool {
    const MAX_BYTES: u64 = 4 << 20;
    if !rel.ends_with(".retain.json") {
        return false;
    }
    let path = run_dir.join(rel);
    if !std::fs::metadata(&path).is_ok_and(|m| m.len() <= MAX_BYTES) {
        return false;
    }
    let Some(doc) = std::fs::read_to_string(&path)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
    else {
        return false;
    };
    let Some(w) = doc.get("walk") else {
        return false;
    };
    let n = |k: &str| w.get(k).and_then(Value::as_u64);
    w.get("bound_why").and_then(Value::as_str) == Some("deadline")
        && n("deadline_cut").or_else(|| n("not_walked")).unwrap_or(0) > 0
}

fn read_record(run_dir: &Path, path: &Path, needs: &[&str]) -> Option<Seen> {
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    let lines: Vec<&str> = doc
        .get("limitations")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let captures: Vec<&Value> = doc
        .get("captures")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .collect();
    // A needed kind counts as written when one of its files is not a cut walk; a kind whose
    // files are all cut walks counts as failed (as if the no-file line had been written).
    let kind_files = |k: &str| {
        captures
            .iter()
            .filter(|c| c.get("kind").and_then(Value::as_str) == Some(k))
            .collect::<Vec<_>>()
    };
    // Each kind is read once: its files are parsed at most once per call.
    let kinds: Vec<(&str, bool, bool)> = needs
        .iter()
        .map(|k| {
            let files = kind_files(k);
            let cut = !files.is_empty()
                && files.iter().all(|c| {
                    c.get("path")
                        .and_then(Value::as_str)
                        .is_some_and(|p| is_cut_walk(run_dir, p))
                });
            (*k, !files.is_empty(), cut)
        })
        .collect();
    let walk_cut = kinds.iter().any(|(_, _, cut)| *cut);
    let no_file = kinds
        .iter()
        .filter(|(k, _, cut)| {
            let line = capture_no_file_line(k);
            lines.iter().any(|l| *l == line) || *cut
        })
        .count();
    let wrote = kinds.iter().any(|(_, any, cut)| *any && !*cut);
    // The key modes the run measured (`fresh`, `repeated`); `mode` is the kind of harness.
    let modes: Vec<String> = doc
        .get("modes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|m| m.as_str().map(str::to_owned))
        .collect();
    Some(Seen {
        timeout: doc.get("timeout_secs").and_then(Value::as_u64),
        overridden: doc
            .get("timeout_override")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        modes,
        partial: doc
            .get("partial")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty()),
        digest: doc
            .get("driver_digest")
            .and_then(Value::as_str)
            .map(str::to_owned),
        hung: doc
            .get("hung_at_exit")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty()),
        cut: doc
            .get("exits")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .any(|e| e.get("code").is_none_or(Value::is_null)),
        no_file,
        wrote,
        walk_cut,
        asked: no_file > 0 || wrote,
    })
}

/// The `timeout_secs` of the harness as it is now.
fn current_timeout(run_dir: &Path, harness: &str) -> Option<u64> {
    let text = std::fs::read_to_string(HarnessManifest::path_in(run_dir, harness)).ok()?;
    serde_json::from_str::<Value>(&text)
        .ok()?
        .get("timeout_secs")?
        .as_u64()
}

/// Whether the capture of `needs` (kinds such as `alloc`, `heap`) of `harness` in `mode` failed
/// twice with its current driver and `timeout_secs`: the newest runs that asked for a capture of
/// those kinds, in the order of their first series number (never by file time), all have the
/// driver digest and the `timeout_secs` the harness has now, have the no-file line of every
/// needed kind and wrote no file of any. A run made with a `--timeout` override never counts (a
/// file it wrote still ends the count). A run that wrote a file ends the count; a run with
/// another digest or `timeout_secs`, or with none, ends it too; a run of another mode, a run
/// the run deadline cut short (its `partial` list is not empty; one that wrote a file still ends the count), a run whose driver hung at its
/// exit after all its rounds and a run that asked for no capture are skipped.
pub fn capture_failure(
    run_dir: &Path,
    harness: &str,
    mode: &str,
    needs: &[&str],
) -> Option<Failed> {
    if needs.is_empty() {
        return None;
    }
    let current = driver_digest(run_dir, harness)?;
    let timeout = current_timeout(run_dir, harness)?;
    let mut records: Vec<(u32, std::path::PathBuf)> =
        std::fs::read_dir(HarnessManifest::dir_in(run_dir, harness))
            .ok()?
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                let first = name.strip_prefix("run-")?.strip_suffix(".json")?;
                Some((crate::series::numbered('S', first)?, e.path()))
            })
            .collect();
    records.sort();
    let mut runs = 0;
    let mut cut_runs = 0;
    for (_, path) in records.iter().rev().take(LOOK_AT) {
        let Some(seen) = read_record(run_dir, path, needs) else {
            break;
        };
        if seen.digest.as_deref() != Some(current.as_str()) {
            break;
        }
        if seen.overridden {
            // A run made with another time limit says nothing of the harness as it stands: it does
            // not count, and it ends the count only by writing a file.
            if seen.wrote {
                break;
            }
            continue;
        }
        if seen.timeout != Some(timeout) {
            break;
        }
        if seen.partial && seen.wrote {
            // A cut run that still wrote a file shows the capture can work.
            break;
        }
        if seen.hung || seen.partial || !seen.asked || !seen.modes.iter().any(|m| m == mode) {
            continue;
        }
        if seen.wrote || seen.no_file < needs.len() {
            break;
        }
        runs += 1;
        cut_runs += usize::from(seen.cut || seen.walk_cut);
    }
    (runs >= TWICE).then(|| Failed {
        runs,
        cut_runs,
        kinds: needs.iter().map(|k| (*k).to_owned()).collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::{Duration, SystemTime};

    /// A run directory whose harness `H1` has a driver with `body`.
    fn run_with_driver(body: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let drv = dir.path().join("harness/H1/driver");
        std::fs::create_dir_all(&drv).unwrap();
        std::fs::write(drv.join("driver.py"), body).unwrap();
        std::fs::write(
            dir.path().join("harness/H1/harness.json"),
            json!({"timeout_secs": 600}).to_string(),
        )
        .unwrap();
        dir
    }

    struct Rec<'a> {
        first: u32,
        digest: Option<String>,
        no_file: &'a [&'a str],
        files: &'a [&'a str],
        cut: bool,
        hung: bool,
        mode: &'a str,
        partial: &'a [&'a str],
        timeout: u64,
        overridden: bool,
    }

    fn rec<'a>(dir: &Path, first: u32, no_file: &'a [&'a str]) -> Rec<'a> {
        Rec {
            first,
            digest: driver_digest(dir, "H1"),
            no_file,
            files: &[],
            cut: false,
            hung: false,
            mode: "fresh",
            partial: &[],
            timeout: 600,
            overridden: false,
        }
    }

    fn write(dir: &Path, r: &Rec<'_>) -> std::path::PathBuf {
        let doc = json!({
            "series": [format!("S{}", r.first)],
            "driver_digest": r.digest,
            "limitations": r.no_file.iter().map(|k| capture_no_file_line(k)).collect::<Vec<_>>(),
            "captures": r.files.iter().map(|k| json!({"kind": k})).collect::<Vec<_>>(),
            "exits": [{"label": "p1-fresh", "code": if r.cut { Value::Null } else { json!(0) }}],
            "hung_at_exit": if r.hung { json!(["p1-fresh"]) } else { json!([]) },
            "mode": "driver",
            "modes": [r.mode],
            "partial": r.partial,
            "timeout_secs": r.timeout,
            "timeout_override": r.overridden,
        });
        let path = dir.join(format!("harness/H1/run-S{}.json", r.first));
        std::fs::write(&path, doc.to_string()).unwrap();
        path
    }

    const BOTH: [&str; 2] = ["alloc", "heap"];

    #[test]
    fn one_failed_capture_run_parks_nothing() {
        let dir = run_with_driver("a");
        write(dir.path(), &rec(dir.path(), 1, &BOTH));
        assert_eq!(capture_failure(dir.path(), "H1", "fresh", &BOTH), None);
    }

    #[test]
    fn two_same_driver_runs_without_a_file_park_the_item() {
        let dir = run_with_driver("a");
        write(dir.path(), &rec(dir.path(), 1, &BOTH));
        let mut second = rec(dir.path(), 2, &BOTH);
        second.cut = true;
        write(dir.path(), &second);
        let f = capture_failure(dir.path(), "H1", "fresh", &BOTH).unwrap();
        assert_eq!((f.runs, f.cut_runs), (2, 1));
        assert!(f.text("H1").contains("some cut at the time limit"), "{f:?}");
        assert!(!f.text("H1").contains("pace problem"), "{f:?}");
        assert!(
            f.text("H1").contains("wrote no complete file")
                && f.text("H1")
                    .contains("a larger timeout_secs may let the cut ones finish"),
            "{f:?}"
        );
        // Both runs ended by themselves: the cause says so.
        let mut second = rec(dir.path(), 2, &BOTH);
        second.cut = false;
        write(dir.path(), &second);
        write(dir.path(), &rec(dir.path(), 1, &BOTH));
        let f = capture_failure(dir.path(), "H1", "fresh", &BOTH).unwrap();
        assert_eq!(f.cut_runs, 0);
        assert!(f.text("H1").contains("ended by themselves"), "{f:?}");
    }

    #[test]
    fn a_changed_driver_or_a_written_file_asks_again() {
        let dir = run_with_driver("a");
        write(dir.path(), &rec(dir.path(), 1, &BOTH));
        write(dir.path(), &rec(dir.path(), 2, &BOTH));
        assert!(capture_failure(dir.path(), "H1", "fresh", &BOTH).is_some());
        // The model changed the driver: the runs are of another one.
        std::fs::write(dir.path().join("harness/H1/driver/driver.py"), "b").unwrap();
        assert_eq!(capture_failure(dir.path(), "H1", "fresh", &BOTH), None);
        // A run of the new driver that wrote a file ends the count.
        let mut ok = rec(dir.path(), 3, &BOTH);
        ok.files = &["alloc"];
        write(dir.path(), &ok);
        assert_eq!(capture_failure(dir.path(), "H1", "fresh", &BOTH), None);
    }

    #[test]
    fn records_are_ordered_by_their_series_number_not_by_file_time() {
        let dir = run_with_driver("a");
        // S3 wrote a file; S1 and S2 did not. S3 is written first on disk, so by file time the
        // two failures are the newest.
        let mut ok = rec(dir.path(), 3, &BOTH);
        ok.files = &["alloc"];
        let p3 = write(dir.path(), &ok);
        let p1 = write(dir.path(), &rec(dir.path(), 1, &BOTH));
        let p2 = write(dir.path(), &rec(dir.path(), 2, &BOTH));
        let at = |p: &Path, secs: u64| {
            std::fs::File::options()
                .write(true)
                .open(p)
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(secs))
                .unwrap();
        };
        at(&p3, 1_000);
        at(&p1, 2_000);
        at(&p2, 3_000);
        assert_eq!(capture_failure(dir.path(), "H1", "fresh", &BOTH), None);
        // The failures after the file park the item.
        let mut ok = rec(dir.path(), 1, &BOTH);
        ok.files = &["alloc"];
        write(dir.path(), &ok);
        write(dir.path(), &rec(dir.path(), 2, &BOTH));
        write(dir.path(), &rec(dir.path(), 3, &BOTH));
        at(&p1, 9_000);
        assert!(capture_failure(dir.path(), "H1", "fresh", &BOTH).is_some());
    }

    #[test]
    fn a_run_whose_exit_hung_after_all_its_rounds_is_not_counted() {
        let dir = run_with_driver("a");
        for n in [1, 2] {
            let mut r = rec(dir.path(), n, &BOTH);
            r.hung = true;
            write(dir.path(), &r);
        }
        assert_eq!(capture_failure(dir.path(), "H1", "fresh", &BOTH), None);
        // It is skipped, not a break: a failure before and one after it still make two.
        let mut r = rec(dir.path(), 2, &BOTH);
        r.hung = true;
        write(dir.path(), &r);
        write(dir.path(), &rec(dir.path(), 1, &BOTH));
        write(dir.path(), &rec(dir.path(), 3, &BOTH));
        assert_eq!(
            capture_failure(dir.path(), "H1", "fresh", &BOTH)
                .unwrap()
                .runs,
            2
        );
    }

    #[test]
    fn a_run_with_no_digest_or_another_one_counts_nothing() {
        let dir = run_with_driver("a");
        write(dir.path(), &rec(dir.path(), 1, &BOTH));
        let mut old = rec(dir.path(), 2, &BOTH);
        old.digest = None;
        write(dir.path(), &old);
        assert_eq!(capture_failure(dir.path(), "H1", "fresh", &BOTH), None);
    }

    #[test]
    fn an_item_that_needs_both_kinds_is_parked_only_when_both_failed() {
        let dir = run_with_driver("a");
        // Heap failed twice, but an allocation file exists: the item stays live (its fix is to
        // summarize that file).
        for n in [1, 2] {
            let mut r = rec(dir.path(), n, &["heap"]);
            r.files = &["alloc"];
            write(dir.path(), &r);
        }
        assert_eq!(capture_failure(dir.path(), "H1", "fresh", &BOTH), None);
        // Heap failed twice and allocation was never asked: no file of its kind, no line for it.
        for n in [1, 2] {
            write(dir.path(), &rec(dir.path(), n, &["heap"]));
        }
        assert_eq!(capture_failure(dir.path(), "H1", "fresh", &BOTH), None);
        // Both failed twice.
        for n in [1, 2] {
            write(dir.path(), &rec(dir.path(), n, &BOTH));
        }
        assert!(capture_failure(dir.path(), "H1", "fresh", &BOTH).is_some());
        // An item that needs one kind (allocation stacks of a Rust harness) is parked by it.
        for n in [1, 2] {
            write(dir.path(), &rec(dir.path(), n, &["alloc"]));
        }
        assert!(capture_failure(dir.path(), "H1", "fresh", &["alloc"]).is_some());
    }

    #[test]
    fn a_heap_only_key_parks_whatever_the_allocation_capture_wrote() {
        let dir = run_with_driver("a");
        for n in [1, 2] {
            let mut r = rec(dir.path(), n, &["heap"]);
            r.files = &["alloc"];
            r.cut = true;
            write(dir.path(), &r);
        }
        let f = capture_failure(dir.path(), "H1", "fresh", &["heap"]).unwrap();
        assert_eq!((f.runs, f.cut_runs), (2, 2));
        assert!(f.text("H1").contains("(cut at the time limit:"), "{f:?}");
        assert_eq!(f.kinds, ["heap"]);
    }

    #[test]
    fn the_line_the_runner_writes_is_the_line_the_reader_looks_for() {
        assert_eq!(
            capture_no_file_line("heap"),
            "--capture heap: no file was written"
        );
        let dir = run_with_driver("a");
        let p = write(dir.path(), &rec(dir.path(), 1, &["heap"]));
        let seen = read_record(dir.path(), &p, &["heap"]).unwrap();
        assert_eq!((seen.no_file, seen.wrote, seen.asked), (1, false, true));
    }

    #[test]
    fn a_run_the_run_deadline_cut_short_is_no_failure_of_the_capture() {
        let dir = run_with_driver("a");
        for n in [1, 2] {
            let mut r = rec(dir.path(), n, &BOTH);
            r.cut = true;
            r.partial =
                &["point p1 did not finish: the limit was the time left before the run deadline"];
            write(dir.path(), &r);
        }
        assert_eq!(capture_failure(dir.path(), "H1", "fresh", &BOTH), None);
        // It is skipped, not a break: two plain failures around it still park the item.
        write(dir.path(), &rec(dir.path(), 1, &BOTH));
        write(dir.path(), &rec(dir.path(), 3, &BOTH));
        assert_eq!(
            capture_failure(dir.path(), "H1", "fresh", &BOTH)
                .unwrap()
                .runs,
            2
        );
    }

    #[test]
    fn a_cut_run_that_wrote_a_file_ends_the_count() {
        let dir = run_with_driver("a");
        for n in [1, 2] {
            write(dir.path(), &rec(dir.path(), n, &BOTH));
        }
        assert!(capture_failure(dir.path(), "H1", "fresh", &BOTH).is_some());
        let mut ok = rec(dir.path(), 3, &[]);
        ok.files = &["heap"];
        ok.partial =
            &["point p2 did not finish: the limit was the time left before the run deadline"];
        write(dir.path(), &ok);
        assert_eq!(capture_failure(dir.path(), "H1", "fresh", &BOTH), None);
    }

    /// Run `n` wrote one heap file whose retention walk is `walk` (a JSON object).
    fn write_heap_record(dir: &Path, n: u32, walk: Value) {
        let mut r = rec(dir, n, &[]);
        r.files = &["heap"];
        let path = write(dir, &r);
        let rel = format!("harness/H1/out/py-{n}.retain.json");
        std::fs::create_dir_all(dir.join("harness/H1/out")).unwrap();
        std::fs::write(dir.join(&rel), json!({"walk": walk}).to_string()).unwrap();
        let mut doc: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        doc["captures"][0]["path"] = json!(rel);
        std::fs::write(&path, doc.to_string()).unwrap();
    }

    #[test]
    fn a_retention_record_the_time_limit_cut_counts_as_a_failed_capture() {
        let dir = run_with_driver("a");
        let cut = json!({"bound_why": "deadline", "not_walked": 2, "deadline_cut": 2});
        for n in [1, 2] {
            write_heap_record(dir.path(), n, cut.clone());
        }
        let f = capture_failure(dir.path(), "H1", "fresh", &["heap"]).unwrap();
        assert_eq!((f.runs, f.cut_runs), (2, 2), "{f:?}");
        // A whole walk is a capture: it ends the count.
        write_heap_record(
            dir.path(),
            3,
            json!({"bound_why": "deadline", "not_walked": 4, "deadline_cut": 0}),
        );
        assert_eq!(capture_failure(dir.path(), "H1", "fresh", &["heap"]), None);
    }

    #[test]
    fn only_a_retention_record_of_a_small_size_is_read_as_a_cut_walk() {
        let dir = tempfile::tempdir().unwrap();
        let cut = json!({"walk": {"bound_why": "deadline", "not_walked": 2, "deadline_cut": 2}});
        let put = |name: &str, pad: usize| {
            let mut doc = cut.clone();
            doc["pad"] = json!("x".repeat(pad));
            std::fs::write(dir.path().join(name), doc.to_string()).unwrap();
        };
        put("py-1.retain.json", 0);
        put("py-2.retain.json", 5 << 20);
        put("heap-3.json", 0);
        assert!(is_cut_walk(dir.path(), "py-1.retain.json"));
        // Large, or not a retention record: never opened as one.
        assert!(!is_cut_walk(dir.path(), "py-2.retain.json"));
        assert!(!is_cut_walk(dir.path(), "heap-3.json"));
    }

    #[test]
    fn runs_of_another_mode_neither_park_nor_clear_the_item_of_a_mode() {
        let dir = run_with_driver("a");
        for n in [1, 2] {
            write(dir.path(), &rec(dir.path(), n, &BOTH));
        }
        assert!(capture_failure(dir.path(), "H1", "fresh", &BOTH).is_some());
        // The repeated mode was never tried.
        assert_eq!(capture_failure(dir.path(), "H1", "repeated", &BOTH), None);
        // A file written in the other mode does not end the count of this one.
        let mut ok = rec(dir.path(), 3, &BOTH);
        ok.mode = "repeated";
        ok.files = &["heap"];
        write(dir.path(), &ok);
        assert!(capture_failure(dir.path(), "H1", "fresh", &BOTH).is_some());
        assert_eq!(capture_failure(dir.path(), "H1", "repeated", &BOTH), None);
    }

    #[test]
    fn a_new_timeout_secs_asks_again() {
        let dir = run_with_driver("a");
        for n in [1, 2] {
            write(dir.path(), &rec(dir.path(), n, &BOTH));
        }
        assert!(capture_failure(dir.path(), "H1", "fresh", &BOTH).is_some());
        std::fs::write(
            dir.path().join("harness/H1/harness.json"),
            json!({"timeout_secs": 900}).to_string(),
        )
        .unwrap();
        assert_eq!(capture_failure(dir.path(), "H1", "fresh", &BOTH), None);
        // Two failed runs at the new limit park it again.
        for n in [3, 4] {
            let mut r = rec(dir.path(), n, &BOTH);
            r.timeout = 900;
            write(dir.path(), &r);
        }
        assert!(capture_failure(dir.path(), "H1", "fresh", &BOTH).is_some());
    }

    #[test]
    fn a_run_made_with_a_timeout_override_is_not_counted() {
        let dir = run_with_driver("a");
        // Two failed runs with `--timeout 1200` (the harness says 600): the record keeps the limit
        // the run had, which is never the harness's own, so they park nothing.
        for n in [1, 2] {
            let mut r = rec(dir.path(), n, &BOTH);
            r.timeout = 1200;
            r.overridden = true;
            write(dir.path(), &r);
        }
        assert_eq!(capture_failure(dir.path(), "H1", "fresh", &BOTH), None);
        // They are skipped, not a break: two plain failures around them park the item, and the
        // text says an override run is not counted.
        write(dir.path(), &rec(dir.path(), 3, &BOTH));
        assert_eq!(capture_failure(dir.path(), "H1", "fresh", &BOTH), None);
        write(dir.path(), &rec(dir.path(), 4, &BOTH));
        let f = capture_failure(dir.path(), "H1", "fresh", &BOTH).unwrap();
        assert_eq!(f.runs, 2);
        assert!(f.text("H1").contains("--timeout override is not counted"));
        // A newer override run does not end the count of the plain runs before it.
        let mut newer = rec(dir.path(), 5, &BOTH);
        newer.timeout = 1200;
        newer.overridden = true;
        write(dir.path(), &newer);
        assert_eq!(
            capture_failure(dir.path(), "H1", "fresh", &BOTH)
                .unwrap()
                .runs,
            2
        );
        // An override run that wrote a file ends the count.
        let mut ok = rec(dir.path(), 6, &BOTH);
        ok.timeout = 1200;
        ok.overridden = true;
        ok.files = &["heap"];
        write(dir.path(), &ok);
        assert_eq!(capture_failure(dir.path(), "H1", "fresh", &BOTH), None);
    }
}
