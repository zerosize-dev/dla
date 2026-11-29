//! The cache of the separate coverage processes of a Go or Rust driver.
//!
//! A coverage process re-runs the driver for one step, built with coverage on, and takes
//! seconds to minutes. Its profile only depends on the driver, the step, the key mode, how the
//! harness was built and the sources of the scratch copy, so a later run of an unchanged
//! driver (and an alloc-test of it) reads the profile of the earlier one. The profile stays
//! where the coverage readers look for it (`cov/<label>.out`, `cov/<label>.rust.json`); a
//! sidecar `cov/<label>.key.json` records what it was taken for and the longer run that was
//! taken. The decision to run a longer process is made again from the cached counts for the
//! targets of the run at hand; only the units it was already taken at are remembered.

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Mutex,
};

use dla_core::harness::HarnessManifest;
use dla_core::runtime::Runtime;
use dla_core::series::KeyMode;
use dla_core::toolctx::ToolCtx;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{AGENT, lines, run::hash_dir};

/// The version of the sidecar file.
const VERSION: u32 = 1;

/// What a stored profile was taken for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct CoverKey {
    /// The digest of the driver directory.
    pub digest: String,
    /// The units of one step.
    pub step: u64,
    /// The key mode (`fresh`, `repeated`).
    pub mode: String,
    /// A hash of the build and run commands and of the agent files.
    pub build: String,
    /// A stamp of the source files of the scratch copy.
    pub work: String,
    /// The version line of the toolchain (`go version`, `rustc -V`).
    #[serde(default)]
    pub toolchain: String,
}

/// One longer run that finished (the audit trail of the sidecar).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct LongerRun {
    /// The units it was asked for.
    pub asked: u64,
    /// The units it did.
    pub did: u64,
    /// The findings whose writer lines had not run in one step.
    pub targets: Vec<String>,
}

/// The sidecar: the key, and what the stored profile counts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Cached {
    /// The version of this file format.
    pub dla_cover_cache: u32,
    /// What the profile was taken for.
    pub key: CoverKey,
    /// `go` or `rust`.
    pub runtime: String,
    /// The units the stored profile counts: the step, or the units the longer run did.
    pub units: u64,
    /// The units of the longest longer run that finished, `min(asked, did)`; 0 when none was
    /// taken. A later request for more units than this runs again.
    pub longer_asked: u64,
    /// The longer runs that finished.
    pub longer: Vec<LongerRun>,
    /// The longer runs that failed (`did` is 0). One is not tried again for the same units and
    /// targets while the key holds.
    #[serde(default)]
    pub failed: Vec<LongerRun>,
    /// The note the last longer run left in its run record.
    pub note: Option<String>,
}

impl Cached {
    /// A record for a profile of one step just taken.
    pub fn fresh(key: CoverKey, runtime: &str, step: u64) -> Self {
        Self {
            dla_cover_cache: VERSION,
            key,
            runtime: runtime.to_owned(),
            units: step,
            longer_asked: 0,
            longer: Vec::new(),
            failed: Vec::new(),
            note: None,
        }
    }

    /// Records a longer run that finished. A driver that lowered its step did fewer units than
    /// it was asked for: only those are remembered as taken, so a later request for more runs
    /// again.
    pub fn record_longer(&mut self, asked: u64, did: u64, targets: &[String], note: &str) {
        self.units = did;
        self.longer_asked = asked.min(did);
        self.longer.push(LongerRun {
            asked,
            did,
            targets: targets.to_vec(),
        });
        self.note = Some(note.to_owned());
    }
}

impl Cached {
    /// Records a longer run that failed, so that it is not tried again for the same units and
    /// targets.
    pub fn record_failed(&mut self, asked: u64, targets: &[String]) {
        if !self.has_failed(asked, targets) {
            self.failed.push(LongerRun {
                asked,
                did: 0,
                targets: targets.to_vec(),
            });
        }
    }

    /// Whether a longer run for `asked` units and these targets failed before.
    pub fn has_failed(&self, asked: u64, targets: &[String]) -> bool {
        self.failed
            .iter()
            .any(|f| f.asked == asked && f.targets == targets)
    }

    /// The units the last longer run was asked for (not capped by what it did).
    pub fn last_asked(&self) -> u64 {
        self.longer.last().map_or(self.longer_asked, |l| l.asked)
    }
}

/// What to do about a longer coverage run.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum LongerPlan {
    /// No target needs one.
    None,
    /// Take it.
    Run,
    /// A target needs one, but one was taken at `did` units (asked `asked`) and the line still
    /// counted 0: it is not taken again.
    Settled { did: u64, asked: u64 },
    /// A target needs one, but one for these units and targets failed in an earlier run: it is
    /// not tried again.
    Failed,
}

/// The plan for a longer run. `missed` is what [`super::run`]'s `longer_cover` found in the
/// counts at hand; `asked_units` the units this run asks; the others come from the sidecar.
pub(super) fn longer_plan(
    missed: &Option<Vec<String>>,
    asked_units: u64,
    cached_longer_asked: u64,
    cached_units: u64,
    failed_before: bool,
) -> LongerPlan {
    if missed.is_none() {
        LongerPlan::None
    } else if asked_units > cached_longer_asked {
        if failed_before {
            LongerPlan::Failed
        } else {
            LongerPlan::Run
        }
    } else {
        LongerPlan::Settled {
            did: cached_units,
            asked: cached_longer_asked,
        }
    }
}

fn fnv(h: &mut u64, bytes: &[u8]) {
    for b in bytes {
        *h ^= u64::from(*b);
        *h = h.wrapping_mul(0x0100_0000_01b3);
    }
}

/// The key of the coverage of `mode` for the harness at hand, or `None` when the harness has
/// no driver directory (nothing is then cached or reused).
pub(super) fn cover_key(
    ctx: &ToolCtx,
    manifest: &HarnessManifest,
    hdir: &Path,
    work: &Path,
    mode: KeyMode,
) -> Option<CoverKey> {
    let digest = dla_core::harness::driver_digest(&ctx.run_dir, &manifest.id)?;
    // No version line, no reuse: a changed toolchain could not be seen.
    let toolchain = toolchain_version(manifest.runtime, work)?;
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    fnv(
        &mut h,
        serde_json::to_string(&manifest.build)
            .unwrap_or_default()
            .as_bytes(),
    );
    fnv(&mut h, &[0]);
    fnv(
        &mut h,
        serde_json::to_string(&manifest.run)
            .unwrap_or_default()
            .as_bytes(),
    );
    fnv(&mut h, &[0]);
    fnv(&mut h, &hash_dir(&hdir.join(AGENT)).to_le_bytes());
    Some(CoverKey {
        digest,
        step: manifest.step,
        mode: mode.as_str().to_owned(),
        build: format!("{h:016x}"),
        work: work_stamp(work),
        toolchain,
    })
}

/// The version line of the toolchain that builds the driver, asked once per run for a scratch
/// copy. `None` when it cannot be read.
fn toolchain_version(runtime: Runtime, work: &Path) -> Option<String> {
    static SEEN: Mutex<Vec<(String, PathBuf, Option<String>)>> = Mutex::new(Vec::new());
    let name = runtime.as_str().to_owned();
    let mut seen = SEEN.lock().ok()?;
    if let Some((_, _, v)) = seen.iter().find(|(n, w, _)| *n == name && w == work) {
        return v.clone();
    }
    let (tool, arg) = match runtime {
        Runtime::Go => ("go", "version"),
        Runtime::Rust => ("rustc", "-V"),
        _ => return None,
    };
    let v = Command::new(tool)
        .arg(arg)
        .current_dir(work)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .filter(|s| !s.is_empty());
    seen.push((name, work.to_path_buf(), v.clone()));
    v
}

/// Directories the stamp does not walk: version control and dependency caches. `vendor/` is
/// walked: a Go module may vendor what the coverage covers. A `target` directory is skipped
/// only next to a `Cargo.toml` (it holds build output there).
const SKIPPED_DIRS: [&str; 3] = [".git", "node_modules", "cov-build"];
/// Extensions of the files the stamp reads.
const STAMPED: [&str; 13] = [
    "go", "rs", "mod", "sum", "toml", "lock", "work", "c", "h", "cc", "cpp", "s", "S",
];
/// Files the stamp reads by name.
const STAMPED_NAMES: [&str; 4] = [
    "build.rs",
    "rust-toolchain",
    "rust-toolchain.toml",
    "go.work.sum",
];
/// How many directory levels the stamp walks down.
const MAX_DEPTH: u32 = 32;

/// The largest file the stamp reads; a larger one counts by size and modification time.
const MAX_READ: u64 = 8 << 20;

/// A stamp of the source files under `work`: path, size and content (or, for a large file,
/// modification time) of each file of the kinds that decide what a coverage build covers. It
/// catches an edited scratch copy.
pub(super) fn work_stamp(work: &Path) -> String {
    let mut files: Vec<(String, u64, u128)> = Vec::new();
    let mut stack = vec![(work.to_path_buf(), 0u32)];
    while let Some((dir, depth)) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            let name = e.file_name().to_string_lossy().into_owned();
            if ft.is_dir() {
                let cargo_output = name == "target" && dir.join("Cargo.toml").is_file();
                if depth < MAX_DEPTH && !cargo_output && !SKIPPED_DIRS.contains(&name.as_str()) {
                    stack.push((e.path(), depth + 1));
                }
            } else if ft.is_file()
                && (STAMPED_NAMES.contains(&name.as_str())
                    || Path::new(&name)
                        .extension()
                        .and_then(|x| x.to_str())
                        .is_some_and(|x| STAMPED.contains(&x)))
            {
                let (len, mtime) = e.metadata().map_or((0, 0), |m| {
                    let t = m
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map_or(0, |d| d.as_nanos());
                    (m.len(), t)
                });
                // A file that is read again and again with the same text (the harness copies
                // its driver each run) keeps its stamp: a small file counts by its content, a
                // large one by its size and modification time.
                let fingerprint = if len <= MAX_READ {
                    let mut c: u64 = 0xcbf2_9ce4_8422_2325;
                    fnv(&mut c, &fs::read(e.path()).unwrap_or_default());
                    u128::from(c)
                } else {
                    mtime
                };
                let rel = e
                    .path()
                    .strip_prefix(work)
                    .unwrap_or(&e.path())
                    .to_string_lossy()
                    .into_owned();
                files.push((rel, len, fingerprint));
            }
        }
    }
    files.sort();
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for (rel, len, fingerprint) in files {
        fnv(&mut h, rel.as_bytes());
        fnv(&mut h, &[0]);
        fnv(&mut h, &len.to_le_bytes());
        fnv(&mut h, &fingerprint.to_le_bytes());
        fnv(&mut h, &[0xff]);
    }
    format!("{h:016x}")
}

fn sidecar(cov: &Path, label: &str) -> PathBuf {
    cov.join(format!("{label}.key.json"))
}

/// The sidecar of `label` when it was written for `key` and its profile is still there. The
/// error is the reason it is not used: empty when there is no sidecar, else a phrase that names
/// what differs.
pub(super) fn load(
    cov: &Path,
    label: &str,
    runtime: &str,
    key: &CoverKey,
) -> Result<Cached, String> {
    let Ok(text) = fs::read_to_string(sidecar(cov, label)) else {
        return Err(String::new());
    };
    let c: Cached = serde_json::from_str(&text)
        .ok()
        .filter(|c: &Cached| c.dla_cover_cache == VERSION && c.runtime == runtime)
        .ok_or_else(|| "its record could not be read".to_owned())?;
    let (a, b) = (&c.key, key);
    let differs = if a.digest != b.digest {
        "driver"
    } else if a.step != b.step {
        "step"
    } else if a.mode != b.mode {
        "key mode"
    } else if a.build != b.build {
        "build or agent files"
    } else if a.work != b.work {
        "source files"
    } else if a.toolchain != b.toolchain {
        "toolchain"
    } else {
        ""
    };
    if !differs.is_empty() {
        return Err(format!("the {differs} changed"));
    }
    let present = if runtime == "rust" {
        fs::read_to_string(cov.join(format!("{label}{}", super::cover::RUST_COVER_SUFFIX)))
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .is_some_and(|v| {
                v.get("functions").is_some_and(Value::is_array)
                    && v.get("lines").is_some_and(Value::is_array)
            })
    } else {
        fs::metadata(cov.join(format!("{label}.out"))).is_ok_and(|m| m.is_file() && m.len() > 0)
    };
    if !present {
        return Err("the stored profile is missing".to_owned());
    }
    Ok(c)
}

/// Writes the sidecar. A failure only means the coverage is taken again later.
pub(super) fn store(cov: &Path, label: &str, c: &Cached) {
    let path = sidecar(cov, label);
    let tmp = path.with_extension("json.tmp");
    let Ok(text) = serde_json::to_string(c) else {
        return;
    };
    if fs::write(&tmp, text).is_ok() && fs::rename(&tmp, &path).is_err() {
        let _ = fs::remove_file(&tmp);
    }
}

/// Removes the sidecar.
pub(super) fn clear(cov: &Path, label: &str) {
    let _ = fs::remove_file(sidecar(cov, label));
}

/// Whether every wanted `(file, line)` has an entry in the cached `lines` of a Rust profile. A
/// line the cache does not list cannot be read from it (it would read as not 0), so the
/// coverage is taken again.
pub(super) fn rust_lines_listed(cached_lines: &[Value], wanted: &[lines::Wanted]) -> bool {
    lines::dedupe(wanted).iter().all(|(f, l)| {
        cached_lines.iter().any(|e| {
            e.get("file").and_then(Value::as_str) == Some(f)
                && e.get("line").and_then(Value::as_u64) == Some(u64::from(*l))
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn key() -> CoverKey {
        CoverKey {
            digest: "d1".into(),
            step: 40,
            mode: "fresh".into(),
            build: "b1".into(),
            work: "w1".into(),
            toolchain: "t1".into(),
        }
    }

    fn go_dir(key: &CoverKey) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("p1-fresh-cover.out"), "mode: set\n").unwrap();
        store(
            dir.path(),
            "p1-fresh-cover",
            &Cached::fresh(key.clone(), "go", 40),
        );
        dir
    }

    #[test]
    fn a_cached_profile_is_loaded_only_when_every_key_field_matches() {
        let k = key();
        let dir = go_dir(&k);
        let cov = dir.path();
        let label = "p1-fresh-cover";
        assert!(load(cov, label, "go", &k).is_ok());
        let cases: [(CoverKey, &str); 6] = [
            (
                CoverKey {
                    digest: "d2".into(),
                    ..k.clone()
                },
                "driver",
            ),
            (
                CoverKey {
                    step: 41,
                    ..k.clone()
                },
                "step",
            ),
            (
                CoverKey {
                    mode: "repeated".into(),
                    ..k.clone()
                },
                "key mode",
            ),
            (
                CoverKey {
                    build: "b2".into(),
                    ..k.clone()
                },
                "build or agent files",
            ),
            (
                CoverKey {
                    work: "w2".into(),
                    ..k.clone()
                },
                "source files",
            ),
            (
                CoverKey {
                    toolchain: "t2".into(),
                    ..k.clone()
                },
                "toolchain",
            ),
        ];
        for (other, word) in cases {
            let why = load(cov, label, "go", &other).unwrap_err();
            assert!(why.contains(word), "{word}: {why}");
        }
        // Another runtime's record is not used.
        assert!(load(cov, label, "rust", &k).is_err());
        // The profile is gone or empty.
        fs::write(cov.join("p1-fresh-cover.out"), "").unwrap();
        assert_eq!(
            load(cov, label, "go", &k).unwrap_err(),
            "the stored profile is missing"
        );
        fs::remove_file(cov.join("p1-fresh-cover.out")).unwrap();
        assert_eq!(
            load(cov, label, "go", &k).unwrap_err(),
            "the stored profile is missing"
        );
        // A garbage record, and no record at all (silent).
        fs::write(cov.join("p1-fresh-cover.key.json"), "{nope").unwrap();
        assert!(!load(cov, label, "go", &k).unwrap_err().is_empty());
        clear(cov, label);
        assert_eq!(load(cov, label, "go", &k).unwrap_err(), "");
    }

    #[test]
    fn a_rust_profile_is_present_only_with_functions_and_lines() {
        let k = key();
        let dir = tempfile::tempdir().unwrap();
        let cov = dir.path();
        let label = "p1-fresh-cover";
        store(cov, label, &Cached::fresh(k.clone(), "rust", 40));
        let file = cov.join("p1-fresh-cover.rust.json");
        fs::write(&file, json!({"functions": [], "lines": []}).to_string()).unwrap();
        assert!(load(cov, label, "rust", &k).is_ok());
        fs::write(&file, json!({"functions": []}).to_string()).unwrap();
        assert_eq!(
            load(cov, label, "rust", &k).unwrap_err(),
            "the stored profile is missing"
        );
    }

    #[test]
    fn the_units_a_longer_run_was_asked_for_are_kept_beside_the_capped_ones() {
        let key = CoverKey {
            digest: "d".into(),
            step: 10,
            mode: "fresh".into(),
            build: "b".into(),
            work: "w".into(),
            toolchain: "t".into(),
        };
        let mut c = Cached::fresh(key, "go", 10);
        assert_eq!(c.last_asked(), 0);
        c.record_longer(30, 12, &[], "n");
        assert_eq!((c.longer_asked, c.last_asked()), (12, 30));
        c.record_longer(30, 40, &[], "n");
        assert_eq!((c.longer_asked, c.last_asked()), (30, 30));
    }

    #[test]
    fn the_longer_run_is_planned_once_per_asked_units_and_only_for_missed_targets() {
        let missed = Some(vec!["F1".to_owned()]);
        assert_eq!(longer_plan(&None, 3960, 0, 40, false), LongerPlan::None);
        assert_eq!(longer_plan(&missed, 3960, 0, 40, false), LongerPlan::Run);
        assert_eq!(
            longer_plan(&missed, 3960, 3960, 3960, false),
            LongerPlan::Settled {
                did: 3960,
                asked: 3960
            }
        );
        // A longer request is not satisfied by a shorter run.
        assert_eq!(
            longer_plan(&missed, 4400, 3960, 3960, false),
            LongerPlan::Run
        );
        assert_eq!(
            longer_plan(&missed, 3960, 8000, 8000, false),
            LongerPlan::Settled {
                did: 8000,
                asked: 8000
            }
        );
    }

    #[test]
    fn a_longer_run_the_driver_cut_short_is_remembered_at_the_units_it_did() {
        let mut c = Cached::fresh(key(), "go", 40);
        c.record_longer(3960, 1200, &["F1".to_owned()], "note");
        assert_eq!((c.units, c.longer_asked), (1200, 1200));
        assert_eq!(c.longer.len(), 1);
        let missed = Some(vec!["F1".to_owned()]);
        // The same request runs again: only 1200 units were done.
        assert_eq!(
            longer_plan(&missed, 3960, c.longer_asked, c.units, false),
            LongerPlan::Run
        );
        // A run that did all it was asked is remembered at what was asked.
        c.record_longer(3960, 3960, &["F1".to_owned()], "note");
        assert_eq!(c.longer_asked, 3960);
        assert_eq!(
            longer_plan(&missed, 3960, c.longer_asked, c.units, false),
            LongerPlan::Settled {
                did: 3960,
                asked: 3960
            }
        );
    }

    #[test]
    fn a_failed_longer_run_is_remembered_for_its_units_and_targets() {
        let mut c = Cached::fresh(key(), "go", 40);
        let t = vec!["F1".to_owned()];
        assert!(!c.has_failed(3960, &t));
        c.record_failed(3960, &t);
        c.record_failed(3960, &t);
        assert_eq!(c.failed.len(), 1);
        assert!(c.has_failed(3960, &t));
        assert!(!c.has_failed(4400, &t));
        assert!(!c.has_failed(3960, &["F2".to_owned()]));
        let missed = Some(t);
        assert_eq!(longer_plan(&missed, 3960, 0, 40, true), LongerPlan::Failed);
        assert_eq!(longer_plan(&missed, 3960, 0, 40, false), LongerPlan::Run);
        // It survives the sidecar.
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("p1-fresh-cover.out"), "mode: set\n").unwrap();
        store(dir.path(), "p1-fresh-cover", &c);
        let back = load(dir.path(), "p1-fresh-cover", "go", &key()).unwrap();
        assert!(back.has_failed(3960, &["F1".to_owned()]));
    }

    #[test]
    fn a_rust_cache_that_lacks_a_writer_line_is_not_enough() {
        let cached = [
            json!({"file": "src/a.rs", "line": 10, "count": 3}),
            json!({"file": "src/b.rs", "line": 20, "count": null, "why": "x"}),
        ];
        let w = |f: &str, l: u32| (f.to_owned(), l);
        assert!(rust_lines_listed(
            &cached,
            &[w("src/a.rs", 10), w("src/b.rs", 20)]
        ));
        assert!(!rust_lines_listed(
            &cached,
            &[w("src/a.rs", 10), w("src/a.rs", 11)]
        ));
        assert!(!rust_lines_listed(&cached, &[w("src/c.rs", 10)]));
        assert!(rust_lines_listed(&cached, &[]));
    }

    #[test]
    fn the_source_stamp_follows_edits_and_ignores_build_output() {
        let dir = tempfile::tempdir().unwrap();
        let w = dir.path();
        fs::write(w.join("a.go"), "package a\n").unwrap();
        fs::write(w.join("go.mod"), "module m\n").unwrap();
        let base = work_stamp(w);
        assert_eq!(base, work_stamp(w));
        // Output, version control and other kinds of file are not read.
        fs::write(w.join("Cargo.toml"), "[package]\n").unwrap();
        let base = work_stamp(w);
        fs::create_dir_all(w.join("target")).unwrap();
        fs::create_dir_all(w.join(".git")).unwrap();
        fs::write(w.join("target/x.go"), "x").unwrap();
        fs::write(w.join(".git/y.go"), "y").unwrap();
        fs::write(w.join("notes.txt"), "z").unwrap();
        assert_eq!(base, work_stamp(w));
        // The same text written again is not an edit.
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(w.join("a.go"), "package a\n").unwrap();
        assert_eq!(base, work_stamp(w));
        // An edit, a new file and a changed module file are.
        fs::write(w.join("a.go"), "package a // longer\n").unwrap();
        let edited = work_stamp(w);
        assert_ne!(base, edited);
        fs::write(w.join("b.go"), "package a\n").unwrap();
        let added = work_stamp(w);
        assert_ne!(edited, added);
        fs::write(w.join("go.mod"), "module other\n").unwrap();
        assert_ne!(added, work_stamp(w));
        // A `target` directory that is not Cargo output (no Cargo.toml beside it) is read.
        let sub = w.join("pkg");
        fs::create_dir_all(sub.join("target")).unwrap();
        let before = work_stamp(w);
        fs::write(sub.join("target/t.go"), "package target\n").unwrap();
        assert_ne!(before, work_stamp(w));
        // Native sources, the toolchain file and a deep package are read.
        for (name, text) in [
            ("glue.c", "int x;"),
            ("glue.h", "int y;"),
            ("a.cc", "1"),
            ("a.cpp", "2"),
            ("a.s", "3"),
            ("a.S", "4"),
            ("rust-toolchain", "1.80"),
            ("build.rs", "fn main() {}"),
            ("go.work.sum", "x"),
        ] {
            let before = work_stamp(w);
            fs::write(w.join(name), text).unwrap();
            assert_ne!(before, work_stamp(w), "{name}");
        }
        let mut deep = w.to_path_buf();
        for i in 0..20 {
            deep.push(format!("d{i}"));
        }
        fs::create_dir_all(&deep).unwrap();
        let before = work_stamp(w);
        fs::write(deep.join("deep.go"), "package d\n").unwrap();
        assert_ne!(before, work_stamp(w));
        // A vendored dependency is read.
        let before = work_stamp(w);
        fs::create_dir_all(w.join("vendor/dep")).unwrap();
        fs::write(w.join("vendor/dep/d.go"), "package dep\n").unwrap();
        assert_ne!(before, work_stamp(w));
    }
}
