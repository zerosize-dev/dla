//! File descriptor kinds for the `fd.<kind>` columns (Linux).
//!
//! Each `/proc/<pid>/fd/N` link target is classified:
//!
//! | Target | Column |
//! |---|---|
//! | `socket:[123]` | `fd.socket` |
//! | `pipe:[123]` | `fd.pipe` |
//! | `anon_inode:[eventfd]`, `[eventpoll]`, `[timerfd]` | `fd.eventfd`, `fd.eventpoll`, `fd.timerfd` (the inner name; `anon_inode:inotify` gives `fd.inotify`) |
//! | `/memfd:name (deleted)` | `fd.memfd` |
//! | `/tmp/x (deleted)` | `fd.deleted` |
//! | `/dev/...` | `fd.dev` |
//! | any other absolute path | `fd.file` |
//! | anything else | `fd.other` |
//!
//! The fixed kinds in [`BASE_KINDS`] are always reported (as 0 when none is open) so a series
//! has a value at every sample; other kinds appear when a descriptor of that kind exists. The
//! columns add up to `os.fds`. Both come from the one listing: `os.fds` is the number of
//! entries whose link was read, plus those that were unreadable (a limitation says so). An entry
//! that vanished between the listing and the read (a close-on-exec pipe closed at exec, say)
//! is left out of both. The classification itself is `dla_parsers::native::fd::classify`.

use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;

use super::OsSample;

/// Kinds reported at every sample.
pub(super) const BASE_KINDS: [&str; 8] = [
    "socket",
    "pipe",
    "file",
    "deleted",
    "dev",
    "eventfd",
    "eventpoll",
    "timerfd",
];

/// The kind of one link target (the classification lives in `dla_parsers::native::fd`).
pub(super) fn classify(target: &str) -> String {
    dla_parsers::native::fd::classify(target)
}

/// Records `os.fds` and the `fd.<kind>` columns from the results of reading each descriptor link of `pid`.
/// A link that vanished (the descriptor was closed meanwhile) is skipped; when links exist but
/// none can be read the columns are left out and the loss is explained.
pub(super) fn record(
    out: &mut OsSample,
    pid: u32,
    links: impl IntoIterator<Item = io::Result<PathBuf>>,
) {
    let mut counts: BTreeMap<String, u64> = BTreeMap::new();
    let (mut read, mut denied) = (0u64, 0u64);
    let mut first_error = None;
    for link in links {
        match link {
            Ok(target) => {
                read += 1;
                *counts
                    .entry(classify(&target.to_string_lossy()))
                    .or_insert(0) += 1;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                denied += 1;
                first_error.get_or_insert(e);
            }
        }
    }
    out.put("os.fds", read + denied);
    if read == 0 && denied > 0 {
        let why = first_error.map(|e| e.to_string()).unwrap_or_default();
        out.limit(format!(
            "fd.<kind>: /proc/{pid}/fd links unreadable ({why})"
        ));
        return;
    }
    if denied > 0 {
        out.limit(format!(
            "fd.<kind>: {denied} of {} links in /proc/{pid}/fd unreadable",
            read + denied
        ));
    }
    for kind in BASE_KINDS {
        counts.entry(kind.to_owned()).or_insert(0);
    }
    for (kind, n) in counts {
        out.put(&format!("fd.{kind}"), n);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The same table as dla-parsers/tests/native_fd.rs and native::fd.
    #[test]
    fn classification_table() {
        for (target, kind) in [
            ("socket:[48112]", "socket"),
            ("pipe:[9023]", "pipe"),
            ("anon_inode:[eventfd]", "eventfd"),
            ("anon_inode:[eventpoll]", "eventpoll"),
            ("anon_inode:[timerfd]", "timerfd"),
            ("anon_inode:[signalfd]", "signalfd"),
            ("anon_inode:inotify", "inotify"),
            ("anon_inode:bpf-map", "bpf_map"),
            ("anon_inode:", "anon_inode"),
            ("/memfd:jit (deleted)", "memfd"),
            ("/tmp/#682325 (deleted)", "deleted"),
            ("/dev/null", "dev"),
            ("/dev/pts/3", "dev"),
            ("/etc/hostname", "file"),
            ("/home/user/with space.txt", "file"),
            ("net:[4026531840]", "other"),
            ("", "other"),
        ] {
            assert_eq!(classify(target), kind, "{target}");
        }
    }

    // An entry that vanishes between the listing and the read is in neither os.fds nor a kind.
    #[test]
    fn os_fds_is_the_sum_of_the_kinds_when_an_entry_vanishes() {
        let ok = |s: &str| Ok(PathBuf::from(s));
        let mut out = OsSample::default();
        record(
            &mut out,
            1,
            [
                ok("pipe:[1]"),
                Err(io::ErrorKind::NotFound.into()),
                ok("socket:[2]"),
                Err(io::ErrorKind::NotFound.into()),
                ok("/dev/null"),
            ],
        );
        let sum: f64 = out
            .values
            .iter()
            .filter(|(k, _)| k.starts_with("fd."))
            .map(|(_, v)| v)
            .sum();
        assert_eq!(out.values["os.fds"], 3.0);
        assert_eq!(sum, out.values["os.fds"]);
    }

    #[test]
    fn record_counts_and_explains_losses() {
        let ok = |s: &str| Ok(PathBuf::from(s));
        let mut out = OsSample::default();
        record(
            &mut out,
            1,
            [
                ok("socket:[1]"),
                ok("socket:[2]"),
                ok("/etc/hostname"),
                Err(io::ErrorKind::NotFound.into()),
            ],
        );
        assert_eq!(out.values["fd.socket"], 2.0);
        assert_eq!(out.values["fd.file"], 1.0);
        assert_eq!(out.values["fd.pipe"], 0.0);
        assert!(out.limitations.is_empty());
        assert_eq!(out.values["os.fds"], 3.0);

        let mut out = OsSample::default();
        record(
            &mut out,
            7,
            [Err(io::ErrorKind::PermissionDenied.into()), ok("pipe:[3]")],
        );
        assert_eq!(out.values["fd.pipe"], 1.0);
        assert_eq!(out.values["os.fds"], 2.0);
        assert!(
            out.limitations[0].contains("1 of 2"),
            "{:?}",
            out.limitations
        );

        let mut out = OsSample::default();
        record(&mut out, 7, [Err(io::ErrorKind::PermissionDenied.into())]);
        assert!(out.values.keys().all(|k| !k.starts_with("fd.")));
        assert_eq!(out.values["os.fds"], 1.0);
        assert!(out.limitations[0].contains("unreadable"));

        // A process with no descriptors still reports zeros.
        let mut out = OsSample::default();
        record(&mut out, 7, []);
        assert_eq!(out.values["fd.socket"], 0.0);
        assert_eq!(out.values["os.fds"], 0.0);
    }
}
