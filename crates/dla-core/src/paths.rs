//! Where the plugin's data files and the downloaded analyzers live.
//!
//! Two directories matter:
//!
//! * the **data files** directory, `data/` of the plugin (detector tables, archetype
//!   tables), found by [`data_files_dir`];
//! * the **plugin data directory** (`$DLA_DATA_DIR`, the per-install writable directory
//!   `bin/dla` exports), whose `tools/` subdirectory holds analyzers installed by
//!   `dla install` ([`tools_dir`]). A sandboxed Claude Code session keeps that directory
//!   read-only, so [`resolve_tools_dirs`] falls back to `<project>/.dla/tools` there and
//!   lists every directory a reader must search.

use std::path::{Path, PathBuf};

use crate::error::{Refusal, codes};
use crate::state::DLA_DIR;

/// Environment variable holding the plugin root (exported by `bin/dla`).
pub const ENV_PLUGIN_ROOT: &str = "DLA_PLUGIN_ROOT";
/// Environment variable holding the plugin data directory (exported by `bin/dla`).
pub const ENV_DATA_DIR: &str = "DLA_DATA_DIR";
/// Environment variable naming the directory `dla install` puts analyzers in, when the
/// default under the plugin data directory is not the place.
pub const ENV_TOOLS_DIR: &str = "DLA_TOOLS_DIR";
/// Name of the subdirectory of the plugin data directory that holds installed analyzers.
pub const TOOLS_SUBDIR: &str = "tools";

fn env_nonempty(env: &dyn Fn(&str) -> Option<String>, name: &str) -> Option<PathBuf> {
    env(name)
        .filter(|v| !v.trim().is_empty())
        .map(PathBuf::from)
}

fn real_env(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// The `data/` directory of the git checkout that contains `exe` (development
/// builds run from `<checkout>/target/<profile>/dla`).
fn checkout_data_dir(exe: &Path) -> Option<PathBuf> {
    for dir in exe.ancestors().skip(1) {
        if dir.join(".git").exists() {
            let data = dir.join("data");
            return data.is_dir().then_some(data);
        }
    }
    None
}

fn no_data_dir(tried: &str) -> Refusal {
    Refusal::new(
        codes::NO_DATA_DIR,
        format!("cannot find the plugin data files ({tried})"),
        "the plugin data directory (detector tables)",
        "dla --data <dir> ... where <dir> is the plugin's data/ directory, or run through bin/dla so DLA_PLUGIN_ROOT is set",
    )
}

/// Resolves the plugin data files directory with explicit inputs (testable form of
/// [`data_files_dir`]): `flag` (`--data`), else `$DLA_PLUGIN_ROOT/data`, else the
/// `data/` directory of the git checkout enclosing `exe`, else a refusal that names
/// the `--data` flag. A directory given by `flag` or the environment must exist.
pub fn resolve_data_files_dir(
    flag: Option<&Path>,
    env: &dyn Fn(&str) -> Option<String>,
    exe: Option<&Path>,
) -> Result<PathBuf, Refusal> {
    if let Some(f) = flag {
        return if f.is_dir() {
            Ok(f.to_path_buf())
        } else {
            Err(Refusal::new(
                codes::NO_DATA_DIR,
                format!("--data {} is not a directory", crate::paths::to_slash(f)),
                "an existing plugin data directory",
                "dla --data <dir> ...",
            ))
        };
    }
    if let Some(root) = env_nonempty(env, ENV_PLUGIN_ROOT) {
        let d = root.join("data");
        if d.is_dir() {
            return Ok(d);
        }
    }
    if let Some(d) = exe.and_then(checkout_data_dir) {
        return Ok(d);
    }
    Err(no_data_dir(
        "no --data flag, no $DLA_PLUGIN_ROOT/data, and the executable is not inside a checkout with a data/ directory",
    ))
}

/// The plugin data files directory for this process (see [`resolve_data_files_dir`]).
pub fn data_files_dir(flag: Option<&Path>) -> Result<PathBuf, Refusal> {
    let exe = std::env::current_exe().ok();
    resolve_data_files_dir(flag, &real_env, exe.as_deref())
}

/// The plugin root with explicit inputs (testable form of [`plugin_root`]):
/// `$DLA_PLUGIN_ROOT`, else the git checkout enclosing `exe`.
pub fn resolve_plugin_root(
    env: &dyn Fn(&str) -> Option<String>,
    exe: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(root) = env_nonempty(env, ENV_PLUGIN_ROOT) {
        return Some(root);
    }
    exe?.ancestors()
        .skip(1)
        .find(|dir| dir.join(".git").exists())
        .map(Path::to_path_buf)
}

/// The plugin root for this process: `$DLA_PLUGIN_ROOT`, else the checkout the
/// executable lives in; `None` when neither is known.
pub fn plugin_root() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok();
    resolve_plugin_root(&real_env, exe.as_deref())
}

/// `$DLA_DATA_DIR/tools`; `None` when `$DLA_DATA_DIR` is unset or empty.
pub fn resolve_tools_dir(env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    env_nonempty(env, ENV_DATA_DIR).map(|d| d.join(TOOLS_SUBDIR))
}

/// Where `dla install` puts analyzers and where every reader looks for them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolsDirs {
    /// The directory `dla install` writes into; `None` when neither `$DLA_TOOLS_DIR` nor
    /// `$DLA_DATA_DIR` is set.
    pub install: Option<PathBuf>,
    /// Every directory a reader searches, in order. The install directory comes first
    /// when there is one.
    pub search: Vec<PathBuf>,
    /// One sentence for the user when the install directory is not the default.
    pub note: Option<String>,
}

/// `<project>/.dla/tools`, where tools go when the plugin data directory is read-only.
pub fn project_tools_dir(project: &Path) -> PathBuf {
    project.join(DLA_DIR).join(TOOLS_SUBDIR)
}

fn push_unique(list: &mut Vec<PathBuf>, dir: PathBuf) {
    if !list.contains(&dir) {
        list.push(dir);
    }
}

/// Resolves the tools directories with explicit inputs (testable form of [`tools_dirs`]).
///
/// * `$DLA_TOOLS_DIR` (non-empty) is the install directory; the default under
///   `$DLA_DATA_DIR` is still searched when it exists.
/// * Else the install directory is `$DLA_DATA_DIR/tools` when `writable` says it is. The
///   project's `.dla/tools` is searched too when it exists, so tools installed in a
///   sandboxed session stay visible once the sandbox is off.
/// * Else, when the project is known, the install directory is `<project>/.dla/tools`
///   and `note` says why. The default is searched when it exists, so tools installed
///   outside the sandbox stay visible. A sandboxed Claude Code session keeps the plugin
///   data directory read-only even when the sandbox settings list it as writable, which
///   is why DLA falls back to the project, where a session may write.
/// * With no `$DLA_DATA_DIR` and no `$DLA_TOOLS_DIR` there is no install directory and
///   nothing to search.
pub fn resolve_tools_dirs(
    env: &dyn Fn(&str) -> Option<String>,
    project: Option<&Path>,
    writable: &dyn Fn(&Path) -> bool,
) -> ToolsDirs {
    let primary = resolve_tools_dir(env);
    // Made absolute here because the paths reach child processes that run in another
    // working directory (the harness agent runs in the scratch copy).
    let explicit = env_nonempty(env, ENV_TOOLS_DIR).map(|d| std::path::absolute(&d).unwrap_or(d));
    if let Some(explicit) = explicit {
        let mut search = vec![explicit.clone()];
        if let Some(p) = primary
            && p != explicit
            && p.exists()
        {
            push_unique(&mut search, p);
        }
        return ToolsDirs {
            install: Some(explicit),
            search,
            note: None,
        };
    }
    let Some(primary) = primary else {
        return ToolsDirs::default();
    };
    let fallback = project.map(project_tools_dir);
    if writable(&primary) {
        let mut search = vec![primary.clone()];
        if let Some(f) = fallback
            && f.exists()
        {
            push_unique(&mut search, f);
        }
        return ToolsDirs {
            install: Some(primary),
            search,
            note: None,
        };
    }
    let Some(fallback) = fallback else {
        // Nothing better to offer: the install reports the read-only directory itself.
        return ToolsDirs {
            install: Some(primary.clone()),
            search: vec![primary],
            note: None,
        };
    };
    let mut search = vec![fallback.clone()];
    if primary.exists() {
        push_unique(&mut search, primary.clone());
    }
    ToolsDirs {
        install: Some(fallback),
        search,
        note: Some(format!(
            "the plugin data directory ({}) is not writable here (a sandboxed Claude Code session keeps its configuration directory read-only), so tools go to the project's {DLA_DIR}/{TOOLS_SUBDIR} and serve only this project",
            to_slash(&primary)
        )),
    }
}

/// True when files can be created in `dir` (created if missing): a small probe file is
/// written and removed. Permission bits alone say nothing under a sandbox or as root.
pub fn dir_is_writable(dir: &Path) -> bool {
    std::fs::create_dir_all(dir).is_ok() && probe_write(dir)
}

/// Like [`dir_is_writable`] but never creates `dir`: a missing directory is not writable.
/// Readers use it so that looking for tools leaves nothing behind.
pub fn existing_dir_is_writable(dir: &Path) -> bool {
    dir.is_dir() && probe_write(dir)
}

fn probe_write(dir: &Path) -> bool {
    static PROBES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = PROBES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let probe = dir.join(format!(".dla-write-probe-{}-{n}", std::process::id()));
    if std::fs::write(&probe, b"").is_err() {
        return false;
    }
    std::fs::remove_file(&probe).is_ok()
}

/// The tools directories for this process; `project` is the project under analysis, when
/// the caller knows it.
pub fn tools_dirs(project: Option<&Path>) -> ToolsDirs {
    resolve_tools_dirs(&real_env, project, &dir_is_writable)
}

/// The directories a reader searches for installed tools. Same result as
/// [`tools_dirs`]`.search` for every directory that exists, but nothing is created: a
/// command that only looks for tools does not make `$DLA_DATA_DIR/tools`.
pub fn tools_search(project: Option<&Path>) -> Vec<PathBuf> {
    resolve_tools_dirs(&real_env, project, &existing_dir_is_writable).search
}

/// The analyzer tools directory for this process: the default `$DLA_DATA_DIR/tools`, or
/// `$DLA_TOOLS_DIR` when set. A caller that knows the project should use
/// [`tools_dirs`] instead, which also covers the read-only fallback.
pub fn tools_dir() -> Option<PathBuf> {
    let env = &real_env;
    env_nonempty(env, ENV_TOOLS_DIR).or_else(|| resolve_tools_dir(env))
}

/// Renders `s` with `/` separators (the form every recorded path takes, whatever the OS).
pub fn slash(s: &str) -> String {
    s.replace('\\', "/")
}

/// Renders `path` as a `/`-separated string. Use for every path written to the ledger,
/// evidence, coverage, census, workload or probe output; keep [`Path`] for arguments
/// passed to child processes.
pub fn to_slash(path: &Path) -> String {
    slash(&path.to_string_lossy())
}

/// `path` relative to `root`, `/`-separated, or `None` when `path` is not under `root`.
pub fn rel_slash(root: &Path, path: &Path) -> Option<String> {
    path.strip_prefix(root).ok().map(to_slash)
}

/// True for build logic: a Gradle build, settings, init or applied script (`*.gradle.kts`,
/// `*.gradle`, anywhere) or anything under a `buildSrc` directory (at any depth). It runs in
/// the build tool's process at build time, not in the process a run measures, so it is
/// neither a candidate nor an entry point. A `*.main.kts` script is not build logic.
/// `rel` is a project-relative path; `\` and `/` both separate components.
pub fn is_build_logic(rel: &str) -> bool {
    let rel = slash(rel);
    let mut parts = rel.split('/').filter(|p| !p.is_empty()).peekable();
    while let Some(part) = parts.next() {
        if parts.peek().is_some() {
            if part == "buildSrc" {
                return true;
            }
        } else {
            return part.ends_with(".gradle.kts") || part.ends_with(".gradle");
        }
    }
    false
}

/// `path` without the verbatim prefix `canonicalize` adds on Windows (`\\?\C:\x` becomes
/// `C:\x`, `\\?\UNC\host\share` becomes `\\host\share`); other paths are returned as they
/// are. Use it on a canonical path passed to a child process: Java rejects the `?` in a
/// verbatim path ("Illegal character [?] in path"), for example in
/// `-XX:StartFlightRecording=filename=`.
pub fn plain(path: PathBuf) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    match s.strip_prefix(r"\\?\") {
        Some(rest) => PathBuf::from(rest),
        None => path,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
        let v: Vec<(String, String)> = pairs
            .iter()
            .map(|(a, b)| ((*a).to_owned(), (*b).to_owned()))
            .collect();
        move |k| v.iter().find(|(a, _)| a == k).map(|(_, b)| b.clone())
    }

    #[test]
    fn build_logic_is_gradle_scripts_and_build_src() {
        for yes in [
            "build.gradle.kts",
            "settings.gradle.kts",
            "docker.gradle.kts",
            "build.gradle",
            "svc/build.gradle.kts",
            "gradle/x.gradle.kts",
            "buildSrc/src/main/kotlin/A.kt",
            "a/buildSrc/b.kt",
            "buildSrc\\src\\A.kt",
        ] {
            assert!(is_build_logic(yes), "{yes} is build logic");
        }
        for no in [
            "src/main/kotlin/A.kt",
            "scripts/tool.main.kts",
            "src/buildSrcX/A.kt",
            "src/gradle.kt",
            "buildSrc",
            "notes.gradle.kts.txt",
            "",
        ] {
            assert!(!is_build_logic(no), "{no} is not build logic");
        }
    }

    #[test]
    fn flag_wins_over_plugin_root_and_checkout() {
        let t = tempfile::tempdir().unwrap();
        let flag = t.path().join("flagdata");
        let root = t.path().join("root");
        std::fs::create_dir_all(&flag).unwrap();
        std::fs::create_dir_all(root.join("data")).unwrap();
        let env = env_of(&[(ENV_PLUGIN_ROOT, root.to_str().unwrap())]);
        let got = resolve_data_files_dir(Some(&flag), &env, None).unwrap();
        assert_eq!(got, flag);
    }

    #[test]
    fn missing_flag_directory_is_refused() {
        let t = tempfile::tempdir().unwrap();
        let env = env_of(&[]);
        let err = resolve_data_files_dir(Some(&t.path().join("nope")), &env, None).unwrap_err();
        assert_eq!(err.code, codes::NO_DATA_DIR);
        assert!(err.message.contains("--data"));
    }

    #[test]
    fn plugin_root_data_is_used_without_a_flag() {
        let t = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(t.path().join("data")).unwrap();
        let env = env_of(&[(ENV_PLUGIN_ROOT, t.path().to_str().unwrap())]);
        let got = resolve_data_files_dir(None, &env, None).unwrap();
        assert_eq!(got, t.path().join("data"));
    }

    #[test]
    fn dev_fallback_finds_the_enclosing_checkout() {
        let t = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(t.path().join(".git")).unwrap();
        std::fs::create_dir_all(t.path().join("data")).unwrap();
        std::fs::create_dir_all(t.path().join("target/debug")).unwrap();
        let exe = t.path().join("target/debug/dla");
        let env = env_of(&[(ENV_PLUGIN_ROOT, "")]);
        let got = resolve_data_files_dir(None, &env, Some(&exe)).unwrap();
        assert_eq!(got, t.path().join("data"));
    }

    #[test]
    fn nothing_found_names_the_flag() {
        let t = tempfile::tempdir().unwrap();
        let exe = t.path().join("bin/dla");
        let env = env_of(&[]);
        let err = resolve_data_files_dir(None, &env, Some(&exe)).unwrap_err();
        assert_eq!(err.code, codes::NO_DATA_DIR);
        assert!(err.fix.contains("--data"));
    }

    #[test]
    fn tools_dir_is_under_the_plugin_data_dir() {
        let env = env_of(&[(ENV_DATA_DIR, "/x/data")]);
        assert_eq!(
            resolve_tools_dir(&env),
            Some(Path::new("/x/data").join("tools"))
        );
        assert_eq!(resolve_tools_dir(&env_of(&[])), None);
        assert_eq!(resolve_tools_dir(&env_of(&[(ENV_DATA_DIR, " ")])), None);
    }

    fn dirs(pairs: &[(&str, &str)], project: Option<&Path>, writable: bool) -> ToolsDirs {
        resolve_tools_dirs(&env_of(pairs), project, &|_| writable)
    }

    #[test]
    fn tools_dir_override_wins_and_the_default_stays_searched_when_it_exists() {
        let t = tempfile::tempdir().unwrap();
        let data = t.path().join("data");
        std::fs::create_dir_all(data.join("tools")).unwrap();
        let over = t.path().join("over");
        let pairs = [
            (ENV_DATA_DIR, data.to_str().unwrap()),
            (ENV_TOOLS_DIR, over.to_str().unwrap()),
        ];
        // The override wins even when the default is writable.
        let got = dirs(&pairs, Some(Path::new("/proj")), true);
        assert_eq!(got.install, Some(over.clone()));
        assert_eq!(got.search, vec![over.clone(), data.join("tools")]);
        assert_eq!(got.note, None);
        // A default that does not exist is not searched.
        let t2 = tempfile::tempdir().unwrap();
        let pairs = [
            (
                ENV_DATA_DIR,
                t2.path().join("none").to_str().unwrap().to_owned(),
            ),
            (ENV_TOOLS_DIR, over.to_str().unwrap().to_owned()),
        ];
        let pairs: Vec<(&str, &str)> = pairs.iter().map(|(a, b)| (*a, b.as_str())).collect();
        assert_eq!(dirs(&pairs, None, true).search, vec![over.clone()]);
        // The override works without a plugin data directory.
        let got = dirs(&[(ENV_TOOLS_DIR, over.to_str().unwrap())], None, false);
        assert_eq!(got.install, Some(over.clone()));
        assert_eq!(got.search, vec![over.clone()]);
        // An override equal to the default is listed once.
        let same = data.join("tools");
        let got = dirs(
            &[
                (ENV_DATA_DIR, data.to_str().unwrap()),
                (ENV_TOOLS_DIR, same.to_str().unwrap()),
            ],
            None,
            true,
        );
        assert_eq!(got.search, vec![same]);
        // An empty override is no override.
        let got = dirs(
            &[(ENV_DATA_DIR, "/x/data"), (ENV_TOOLS_DIR, "  ")],
            None,
            true,
        );
        assert_eq!(got.install, Some(Path::new("/x/data").join("tools")));
    }

    #[test]
    fn a_relative_tools_dir_override_is_made_absolute() {
        let got = dirs(&[(ENV_TOOLS_DIR, "rel/tools")], None, true);
        let install = got.install.expect("an install directory");
        assert!(install.is_absolute(), "{install:?}");
        assert!(install.ends_with("rel/tools"), "{install:?}");
        assert_eq!(got.search, vec![install]);
    }

    #[test]
    fn a_writable_default_is_the_install_directory_and_the_project_fallback_is_searched_if_present()
    {
        let t = tempfile::tempdir().unwrap();
        let project = t.path().join("proj");
        let data = t.path().join("data");
        let pairs = [(ENV_DATA_DIR, data.to_str().unwrap())];
        let primary = data.join("tools");
        let got = dirs(&pairs, Some(&project), true);
        assert_eq!(got.install, Some(primary.clone()));
        assert_eq!(got.search, vec![primary.clone()]);
        assert_eq!(got.note, None);
        std::fs::create_dir_all(project.join(".dla/tools")).unwrap();
        let got = dirs(&pairs, Some(&project), true);
        assert_eq!(got.install, Some(primary.clone()));
        assert_eq!(got.search, vec![primary, project.join(".dla/tools")]);
        assert_eq!(got.note, None);
    }

    #[test]
    fn a_read_only_default_falls_back_to_the_project_and_says_so() {
        let t = tempfile::tempdir().unwrap();
        let project = t.path().join("proj");
        let data = t.path().join("data");
        let pairs = [(ENV_DATA_DIR, data.to_str().unwrap())];
        let primary = data.join("tools");
        let fallback = project.join(".dla").join("tools");
        let got = dirs(&pairs, Some(&project), false);
        assert_eq!(got.install, Some(fallback.clone()));
        // The default does not exist, so it is not searched.
        assert_eq!(got.search, vec![fallback.clone()]);
        let note = got.note.expect("a note");
        assert!(note.contains("not writable"), "{note}");
        assert!(note.contains("sandboxed"), "{note}");
        assert!(note.contains(".dla/tools"), "{note}");
        assert!(note.contains("only this project"), "{note}");
        // Tools installed earlier outside the sandbox stay visible.
        std::fs::create_dir_all(&primary).unwrap();
        let got = dirs(&pairs, Some(&project), false);
        assert_eq!(got.install, Some(fallback.clone()));
        assert_eq!(got.search, vec![fallback, primary]);
    }

    #[test]
    fn a_read_only_default_without_a_project_keeps_the_default() {
        let got = dirs(&[(ENV_DATA_DIR, "/x/data")], None, false);
        let primary = Path::new("/x/data").join("tools");
        assert_eq!(got.install, Some(primary.clone()));
        assert_eq!(got.search, vec![primary]);
        assert_eq!(got.note, None);
    }

    #[test]
    fn with_no_data_dir_and_no_override_there_is_no_install_directory() {
        let project = Path::new("/proj");
        for pairs in [vec![], vec![(ENV_DATA_DIR, " ")], vec![(ENV_TOOLS_DIR, "")]] {
            let got = dirs(&pairs, Some(project), true);
            assert_eq!(got, ToolsDirs::default(), "{pairs:?}");
        }
    }

    #[test]
    fn the_write_probe_creates_the_directory_and_leaves_nothing_behind() {
        let t = tempfile::tempdir().unwrap();
        let d = t.path().join("a/b");
        assert!(dir_is_writable(&d));
        assert!(d.is_dir());
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 0);
    }

    #[test]
    fn the_write_probe_fails_below_a_regular_file() {
        // Root ignores permission bits, but nothing can be created below a file.
        let t = tempfile::tempdir().unwrap();
        let file = t.path().join("f");
        std::fs::write(&file, "x").unwrap();
        assert!(!dir_is_writable(&file.join("tools")));
    }

    #[test]
    fn slash_rewrites_backslashes() {
        assert_eq!(slash(r"src\main\A.java"), "src/main/A.java");
        assert_eq!(slash("already/fine"), "already/fine");
        assert_eq!(to_slash(Path::new(r"a\b/c")), "a/b/c");
    }

    #[test]
    fn plain_drops_the_verbatim_prefix_and_keeps_other_paths() {
        assert_eq!(
            plain(PathBuf::from(r"\\?\C:\Users\a\H1\out")),
            PathBuf::from(r"C:\Users\a\H1\out")
        );
        assert_eq!(
            plain(PathBuf::from(r"\\?\UNC\host\share\x")),
            PathBuf::from(r"\\host\share\x")
        );
        assert_eq!(
            plain(PathBuf::from("/tmp/x/out")),
            PathBuf::from("/tmp/x/out")
        );
        assert_eq!(
            plain(PathBuf::from(r"C:\already\plain")),
            PathBuf::from(r"C:\already\plain")
        );
    }

    #[test]
    fn rel_slash_is_relative_and_uses_forward_slashes() {
        let root = Path::new("proj");
        let file = root.join("src").join("lib").join("a.rs");
        assert_eq!(rel_slash(root, &file).as_deref(), Some("src/lib/a.rs"));
        assert_eq!(rel_slash(root, Path::new("other/a.rs")), None);
    }
}

#[cfg(test)]
mod root_tests {
    use super::*;

    #[test]
    fn plugin_root_prefers_the_environment_then_the_checkout() {
        let dir = tempfile::tempdir().unwrap();
        let checkout = dir.path().join("co");
        std::fs::create_dir_all(checkout.join(".git")).unwrap();
        std::fs::create_dir_all(checkout.join("target/debug")).unwrap();
        let exe = checkout.join("target/debug/dla");
        let none = |_: &str| None;
        assert_eq!(resolve_plugin_root(&none, Some(&exe)), Some(checkout));
        let set = |n: &str| (n == ENV_PLUGIN_ROOT).then(|| "/opt/dla".to_owned());
        assert_eq!(
            resolve_plugin_root(&set, Some(&exe)),
            Some(PathBuf::from("/opt/dla"))
        );
        let empty = |_: &str| Some("  ".to_owned());
        assert_eq!(resolve_plugin_root(&empty, Some(Path::new("/x/dla"))), None);
        assert_eq!(resolve_plugin_root(&none, None), None);
    }
}
