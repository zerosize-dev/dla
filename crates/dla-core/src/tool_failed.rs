//! A capture the tool failed at twice with the current driver.
//!
//! `dla harness run --capture` leaves a run record, `harness/<H>/run-<first series>.json`, with
//! the driver digest, the exits, the limitation lines and the capture files the run wrote. A
//! capture item that was asked for twice with the same driver and wrote no file of a kind it
//! needs is parked: it stays in the final gate as `tool_failed` and is no longer asked for. A
//! later run that wrote a file, or a changed driver, asks again. Only run records are read:
//! nothing else is kept, so an older run or a merged worker run that has no record asks again.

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
    /// How many trailing runs of the current driver wrote no file.
    pub runs: usize,
    /// True when one of them was killed by the time limit (an exit with no code).
    pub cut: bool,
    /// The kinds the item needs, as asked.
    pub kinds: Vec<String>,
}

impl Failed {
    /// Why it failed, in a few words.
    pub fn cause(&self) -> &'static str {
        if self.cut {
            "cut at the time limit"
        } else {
            "ended by themselves"
        }
    }

    /// The sentence that names the failure.
    pub fn text(&self, harness: &str) -> String {
        if self.cut {
            format!(
                "the capture of {} wrote no file in {} runs of {harness} with the same driver (cut at the time limit: a driver pace problem the model can fix)",
                self.kinds.join(","),
                self.runs
            )
        } else {
            format!(
                "the capture of {} wrote no file in {} runs of {harness} that ended by themselves",
                self.kinds.join(","),
                self.runs
            )
        }
    }
}

/// What one run record says of a capture of the kinds an item needs.
struct Seen {
    digest: Option<String>,
    hung: bool,
    cut: bool,
    /// Needed kinds the run has the no-file line of.
    no_file: usize,
    /// True when the run wrote a file of a needed kind.
    wrote: bool,
    asked: bool,
}

fn read_record(path: &Path, needs: &[&str]) -> Option<Seen> {
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    let lines: Vec<&str> = doc
        .get("limitations")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let files: Vec<&str> = doc
        .get("captures")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|c| c.get("kind").and_then(Value::as_str))
        .collect();
    let no_file = needs
        .iter()
        .filter(|k| {
            let line = capture_no_file_line(k);
            lines.iter().any(|l| *l == line)
        })
        .count();
    let wrote = needs.iter().any(|k| files.contains(k));
    Some(Seen {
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
        asked: no_file > 0 || wrote,
    })
}

/// Whether the capture of `needs` (kinds such as `alloc`, `heap`) of `harness` failed twice with
/// its current driver: the newest runs that asked for a capture of those kinds, in the order of
/// their first series number (never by file time), all have the driver digest the harness has
/// now, have the no-file line of every needed kind and wrote no file of any. A run that wrote a
/// file ends the count; a run with another digest or none ends it too; a run whose driver hung
/// at its exit after all its rounds and a run that asked for no capture are skipped.
pub fn capture_failure(run_dir: &Path, harness: &str, needs: &[&str]) -> Option<Failed> {
    if needs.is_empty() {
        return None;
    }
    let current = driver_digest(run_dir, harness)?;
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
    let mut cut = false;
    for (_, path) in records.iter().rev().take(LOOK_AT) {
        let Some(seen) = read_record(path, needs) else {
            break;
        };
        if seen.digest.as_deref() != Some(current.as_str()) {
            break;
        }
        if seen.hung || !seen.asked {
            continue;
        }
        if seen.wrote || seen.no_file < needs.len() {
            break;
        }
        runs += 1;
        cut |= seen.cut;
    }
    (runs >= TWICE).then(|| Failed {
        runs,
        cut,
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
        dir
    }

    struct Rec<'a> {
        first: u32,
        digest: Option<String>,
        no_file: &'a [&'a str],
        files: &'a [&'a str],
        cut: bool,
        hung: bool,
    }

    fn rec<'a>(dir: &Path, first: u32, no_file: &'a [&'a str]) -> Rec<'a> {
        Rec {
            first,
            digest: driver_digest(dir, "H1"),
            no_file,
            files: &[],
            cut: false,
            hung: false,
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
        assert_eq!(capture_failure(dir.path(), "H1", &BOTH), None);
    }

    #[test]
    fn two_same_driver_runs_without_a_file_park_the_item() {
        let dir = run_with_driver("a");
        write(dir.path(), &rec(dir.path(), 1, &BOTH));
        let mut second = rec(dir.path(), 2, &BOTH);
        second.cut = true;
        write(dir.path(), &second);
        let f = capture_failure(dir.path(), "H1", &BOTH).unwrap();
        assert_eq!((f.runs, f.cut), (2, true));
        assert!(f.text("H1").contains("cut at the time limit"), "{f:?}");
        // Both runs ended by themselves: the cause says so.
        let mut second = rec(dir.path(), 2, &BOTH);
        second.cut = false;
        write(dir.path(), &second);
        write(dir.path(), &rec(dir.path(), 1, &BOTH));
        let f = capture_failure(dir.path(), "H1", &BOTH).unwrap();
        assert!(!f.cut);
        assert!(f.text("H1").contains("ended by themselves"), "{f:?}");
    }

    #[test]
    fn a_changed_driver_or_a_written_file_asks_again() {
        let dir = run_with_driver("a");
        write(dir.path(), &rec(dir.path(), 1, &BOTH));
        write(dir.path(), &rec(dir.path(), 2, &BOTH));
        assert!(capture_failure(dir.path(), "H1", &BOTH).is_some());
        // The model changed the driver: the runs are of another one.
        std::fs::write(dir.path().join("harness/H1/driver/driver.py"), "b").unwrap();
        assert_eq!(capture_failure(dir.path(), "H1", &BOTH), None);
        // A run of the new driver that wrote a file ends the count.
        let mut ok = rec(dir.path(), 3, &BOTH);
        ok.files = &["alloc"];
        write(dir.path(), &ok);
        assert_eq!(capture_failure(dir.path(), "H1", &BOTH), None);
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
        assert_eq!(capture_failure(dir.path(), "H1", &BOTH), None);
        // The failures after the file park the item.
        let mut ok = rec(dir.path(), 1, &BOTH);
        ok.files = &["alloc"];
        write(dir.path(), &ok);
        write(dir.path(), &rec(dir.path(), 2, &BOTH));
        write(dir.path(), &rec(dir.path(), 3, &BOTH));
        at(&p1, 9_000);
        assert!(capture_failure(dir.path(), "H1", &BOTH).is_some());
    }

    #[test]
    fn a_run_whose_exit_hung_after_all_its_rounds_is_not_counted() {
        let dir = run_with_driver("a");
        for n in [1, 2] {
            let mut r = rec(dir.path(), n, &BOTH);
            r.hung = true;
            write(dir.path(), &r);
        }
        assert_eq!(capture_failure(dir.path(), "H1", &BOTH), None);
        // It is skipped, not a break: a failure before and one after it still make two.
        let mut r = rec(dir.path(), 2, &BOTH);
        r.hung = true;
        write(dir.path(), &r);
        write(dir.path(), &rec(dir.path(), 1, &BOTH));
        write(dir.path(), &rec(dir.path(), 3, &BOTH));
        assert_eq!(capture_failure(dir.path(), "H1", &BOTH).unwrap().runs, 2);
    }

    #[test]
    fn a_run_with_no_digest_or_another_one_counts_nothing() {
        let dir = run_with_driver("a");
        write(dir.path(), &rec(dir.path(), 1, &BOTH));
        let mut old = rec(dir.path(), 2, &BOTH);
        old.digest = None;
        write(dir.path(), &old);
        assert_eq!(capture_failure(dir.path(), "H1", &BOTH), None);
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
        assert_eq!(capture_failure(dir.path(), "H1", &BOTH), None);
        // Heap failed twice and allocation was never asked: no file of its kind, no line for it.
        for n in [1, 2] {
            write(dir.path(), &rec(dir.path(), n, &["heap"]));
        }
        assert_eq!(capture_failure(dir.path(), "H1", &BOTH), None);
        // Both failed twice.
        for n in [1, 2] {
            write(dir.path(), &rec(dir.path(), n, &BOTH));
        }
        assert!(capture_failure(dir.path(), "H1", &BOTH).is_some());
        // An item that needs one kind (allocation stacks of a Rust harness) is parked by it.
        for n in [1, 2] {
            write(dir.path(), &rec(dir.path(), n, &["alloc"]));
        }
        assert!(capture_failure(dir.path(), "H1", &["alloc"]).is_some());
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
        let f = capture_failure(dir.path(), "H1", &["heap"]).unwrap();
        assert_eq!((f.runs, f.cut), (2, true));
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
        let seen = read_record(&p, &["heap"]).unwrap();
        assert_eq!((seen.no_file, seen.wrote, seen.asked), (1, false, true));
    }
}
