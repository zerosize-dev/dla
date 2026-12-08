//! The .NET facts DLA decides things by: the installed SDKs and runtimes, the `global.json`
//! that applies to the project and whether an installed SDK answers its pin, and the
//! diagnostic tools.
//!
//! A `global.json` that pins an SDK nothing installed satisfies makes every `dotnet`
//! command exit with code 155 (`dotnet --list-sdks` still works). A `rollForward` of `major`
//! or `latestMajor` lets the pin roll up to a newer SDK. SDK 8 cannot read `.slnx` solution
//! files. Everything but [`probe`] is a pure function of text and a list of SDK versions,
//! so the decisions are testable without .NET.

use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    time::Duration,
};

use dla_core::probe::{DotnetProbe, GlobalJson, ToolStatus};

use crate::{exec, registry};

/// The diagnostic tools the dynamic stages use.
pub const TOOLS: [&str; 4] = [
    "dotnet-gcdump",
    "dotnet-counters",
    "dotnet-dump",
    "dotnet-trace",
];
/// The install command named for a missing tool.
pub const INSTALL_HINT: &str = "dla install dotnet-diagnostics";
/// The exit code of every `dotnet` command when `global.json` pins a missing SDK.
pub const SDK_NOT_FOUND_EXIT: i32 = 155;

/// `(major, minor, patch)` of an SDK, and whether it is a prerelease.
type Ver = (u32, u32, u32, bool);

fn parse_ver(text: &str) -> Option<Ver> {
    let pre = text.contains('-');
    let core = text.split(['-', '+']).next()?;
    let mut it = core.split('.');
    let major = it.next()?.trim().parse().ok()?;
    let minor = it.next()?.trim().parse().ok()?;
    let patch = it.next()?.trim().parse().ok()?;
    Some((major, minor, patch, pre))
}

/// The versions of `dotnet --list-sdks` (`8.0.134 [/usr/lib/dotnet/sdk]`), in the order printed.
pub fn parse_sdks(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|l| l.split_whitespace().next())
        .filter(|v| parse_ver(v).is_some())
        .map(str::to_owned)
        .collect()
}

/// The runtimes of `dotnet --list-runtimes`: `Microsoft.NETCore.App 8.0.34`.
pub fn parse_runtimes(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            let name = it.next()?;
            let version = it.next()?;
            parse_ver(version)?;
            Some(format!("{name} {version}"))
        })
        .collect()
}

/// What a `global.json` says.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Pin {
    /// `sdk.version`.
    pub version: Option<String>,
    /// `sdk.rollForward`.
    pub roll_forward: Option<String>,
    /// `sdk.allowPrerelease` (true when absent).
    pub allow_prerelease: bool,
}

/// Removes `//` and `/* */` comments (which `dotnet` accepts in `global.json`) and commas
/// before a closing bracket, leaving strings alone.
fn strip_json_extras(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    let mut in_str = false;
    while i < chars.len() {
        let c = chars[i];
        if in_str {
            out.push(c);
            if c == '\\' && i + 1 < chars.len() {
                out.push(chars[i + 1]);
                i += 1;
            } else if c == '"' {
                in_str = false;
            }
        } else if c == '"' {
            in_str = true;
            out.push(c);
        } else if c == '/' && chars.get(i + 1) == Some(&'/') {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        } else if c == '/' && chars.get(i + 1) == Some(&'*') {
            i += 2;
            while i < chars.len() && !(chars[i] == '*' && chars.get(i + 1) == Some(&'/')) {
                i += 1;
            }
            i += 2;
            continue;
        } else if c == ',' {
            let next = chars[i + 1..].iter().find(|x| !x.is_whitespace()).copied();
            if !matches!(next, Some('}' | ']')) {
                out.push(c);
            }
        } else {
            out.push(c);
        }
        i += 1;
    }
    out
}

/// Reads the `sdk` section of a `global.json`. Invalid JSON gives `None`.
pub fn parse_global_json(text: &str) -> Option<Pin> {
    let clean = strip_json_extras(text.trim_start_matches('\u{feff}'));
    let v: serde_json::Value = serde_json::from_str(&clean).ok()?;
    let sdk = v.get("sdk");
    let get = |k: &str| {
        sdk.and_then(|s| s.get(k))
            .and_then(|x| x.as_str())
            .map(str::to_owned)
    };
    Some(Pin {
        version: get("version"),
        roll_forward: get("rollForward"),
        allow_prerelease: sdk
            .and_then(|s| s.get("allowPrerelease"))
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(true),
    })
}

#[derive(Clone, Copy)]
enum Scope {
    Band,
    Minor,
    Major,
    Any,
}

/// The SDK that answers a pin, as `dotnet` picks it. The policies (`latestPatch` when none
/// is given) look for the pinned version or a newer one inside a scope: the same feature
/// band (`patch`, `latestPatch`), then the same minor (`feature`, `latestFeature`), the
/// same major (`minor`, `latestMinor`) or any (`major`, `latestMajor`). The `latest...`
/// forms take the newest SDK of the widest scope; the others take the nearest scope that has
/// one, the lowest feature band in it, and its newest patch. `disable` wants the exact
/// version. `None` when no installed SDK answers, or the policy is unknown.
pub fn resolve(
    version: &str,
    roll_forward: Option<&str>,
    allow_prerelease: bool,
    installed: &[String],
) -> Option<String> {
    let want = parse_ver(version)?;
    let band = |v: &Ver| (v.0, v.1, v.2 / 100);
    let have: Vec<(Ver, &String)> = installed
        .iter()
        .filter_map(|s| parse_ver(s).map(|v| (v, s)))
        .filter(|(v, _)| allow_prerelease || !v.3)
        .filter(|(v, _)| (v.0, v.1, v.2) >= (want.0, want.1, want.2))
        .collect();
    let in_scope = |v: &Ver, s: Scope| match s {
        Scope::Band => band(v) == band(&want),
        Scope::Minor => (v.0, v.1) == (want.0, want.1),
        Scope::Major => v.0 == want.0,
        Scope::Any => true,
    };
    let newest = |s: Scope| {
        have.iter()
            .filter(|(v, _)| in_scope(v, s))
            .max_by_key(|(v, _)| (v.0, v.1, v.2, !v.3))
            .map(|(_, n)| (*n).clone())
    };
    // The lowest group (major, minor, feature band) in scope, then its newest patch.
    let nearest = |s: Scope| {
        let group = have
            .iter()
            .filter(|(v, _)| in_scope(v, s))
            .map(|(v, _)| band(v))
            .min()?;
        have.iter()
            .filter(|(v, _)| in_scope(v, s) && band(v) == group)
            .max_by_key(|(v, _)| (v.2, !v.3))
            .map(|(_, n)| (*n).clone())
    };
    let policy = roll_forward.unwrap_or("latestPatch").to_ascii_lowercase();
    match policy.as_str() {
        "disable" => have
            .iter()
            .find(|(v, _)| (v.0, v.1, v.2) == (want.0, want.1, want.2))
            .map(|(_, n)| (*n).clone()),
        "patch" => have
            .iter()
            .find(|(v, _)| (v.0, v.1, v.2) == (want.0, want.1, want.2))
            .map(|(_, n)| (*n).clone())
            .or_else(|| newest(Scope::Band)),
        "latestpatch" => newest(Scope::Band),
        "feature" => newest(Scope::Band).or_else(|| nearest(Scope::Minor)),
        "latestfeature" => newest(Scope::Minor),
        "minor" => newest(Scope::Band)
            .or_else(|| nearest(Scope::Minor))
            .or_else(|| nearest(Scope::Major)),
        "latestminor" => newest(Scope::Major),
        "major" => newest(Scope::Band)
            .or_else(|| nearest(Scope::Minor))
            .or_else(|| nearest(Scope::Major))
            .or_else(|| nearest(Scope::Any)),
        "latestmajor" => newest(Scope::Any),
        _ => None,
    }
}

/// The `global.json` that applies to a directory: the nearest one in it or above it.
pub fn find_global_json(dir: &Path) -> Option<PathBuf> {
    dir.ancestors()
        .map(|d| d.join("global.json"))
        .find(|p| p.is_file())
}

/// The facts a probe is built from.
#[derive(Debug, Clone, Default)]
pub struct Facts {
    /// False when no `dotnet` command was found or it did not run.
    pub dotnet_found: bool,
    /// Installed SDK versions.
    pub sdks: Vec<String>,
    /// Installed runtimes.
    pub runtimes: Vec<String>,
    /// The applying `global.json`: shown path and parsed content.
    pub global_json: Option<(String, Pin)>,
    /// True when the project holds a `.slnx` solution file.
    pub has_slnx: bool,
}

/// The probe from the facts (pure).
pub fn build_probe(f: &Facts, tools: Vec<ToolStatus>) -> DotnetProbe {
    let mut notes = Vec::new();
    if !f.dotnet_found {
        notes.push(
            "dotnet was not found on PATH: install the .NET SDK (8 or newer) to build and run C# projects".to_owned(),
        );
    } else if f.sdks.is_empty() {
        notes.push(
            "dotnet lists no SDK (only runtimes are installed): building needs an SDK".to_owned(),
        );
    }
    let mut resolved: Option<String> = None;
    let global_json = f.global_json.as_ref().map(|(path, pin)| {
        let resolves = match pin.version.as_deref() {
            // No pin: any SDK does. Without `dotnet` the pin cannot be checked.
            None => true,
            Some(v) if f.dotnet_found && !f.sdks.is_empty() => {
                resolved = resolve(v, pin.roll_forward.as_deref(), pin.allow_prerelease, &f.sdks);
                if resolved.is_none() {
                    notes.push(format!(
                        "{path} pins SDK {v} (rollForward {}) and no installed SDK ({}) answers it: every dotnet command exits with code {SDK_NOT_FOUND_EXIT}. Install that SDK, change the version, or set rollForward to major or latestMajor",
                        pin.roll_forward.as_deref().unwrap_or("latestPatch (the default)"),
                        f.sdks.join(", "),
                    ));
                }
                resolved.is_some()
            }
            Some(_) => true,
        };
        GlobalJson {
            path: path.clone(),
            sdk_version: pin.version.clone(),
            roll_forward: pin.roll_forward.clone(),
            resolves,
        }
    });
    if f.has_slnx {
        // The SDK that runs is the one the pin resolves to, else the newest installed.
        let used = resolved.clone().or_else(|| {
            f.sdks
                .iter()
                .filter_map(|s| parse_ver(s).map(|v| (v, s)))
                .max_by_key(|(v, _)| (v.0, v.1, v.2))
                .map(|(_, s)| s.clone())
        });
        if let Some(v) = used.as_deref().and_then(parse_ver)
            && v.0 < 9
        {
            notes.push(format!(
                "a .slnx solution file is present and SDK {} cannot read it (SDK 8 does not support .slnx): build the project files or use SDK 10",
                used.unwrap_or_default()
            ));
        }
    }
    DotnetProbe {
        sdks: f.sdks.clone(),
        runtimes: f.runtimes.clone(),
        global_json,
        tools,
        notes,
    }
}

fn tool_status(name: &str, tools_dirs: &[PathBuf], path_var: Option<&OsStr>) -> ToolStatus {
    // The tools dir keeps dotnet tools in `<dla tools>/dotnet/tools`.
    let in_tools_dir = tools_dirs.iter().find_map(|t| {
        let dir = t.join("dotnet").join("tools");
        registry::locate(name, std::slice::from_ref(t), None)
            .map(|f| f.path)
            .or_else(|| {
                let direct = dir.join(name);
                let exe = dir.join(format!("{name}.exe"));
                [direct, exe].into_iter().find(|p| p.is_file())
            })
    });
    let found = in_tools_dir.or_else(|| registry::locate(name, &[], path_var).map(|f| f.path));
    match found {
        Some(p) => ToolStatus {
            name: name.to_owned(),
            available: true,
            path: Some(p.to_string_lossy().replace('\\', "/")),
            install_hint: None,
        },
        None => ToolStatus {
            name: name.to_owned(),
            available: false,
            path: None,
            install_hint: Some(INSTALL_HINT.to_owned()),
        },
    }
}

/// Environment for every `dotnet` command the probe runs.
const ENV: [(&str, &str); 3] = [
    ("DOTNET_CLI_TELEMETRY_OPTOUT", "1"),
    ("DOTNET_NOLOGO", "1"),
    ("DOTNET_SKIP_FIRST_TIME_EXPERIENCE", "1"),
];

/// The full probe of the .NET toolchain for the project at `project`.
pub fn probe(
    project: &Path,
    has_slnx: bool,
    tools_dirs: &[PathBuf],
    path_var: Option<&OsStr>,
    timeout: Duration,
) -> DotnetProbe {
    let mut facts = Facts {
        has_slnx,
        ..Facts::default()
    };
    if let Some(found) = registry::locate("dotnet", &[], path_var) {
        let sdks = exec::run(&found.path, &["--list-sdks"], Some(project), &ENV, timeout);
        // A missing pin makes `dotnet --version` fail with 155, but listing still works.
        if sdks.spawn_error.is_none() && !sdks.timed_out {
            facts.dotnet_found = true;
            facts.sdks = parse_sdks(&sdks.text);
            let rts = exec::run(
                &found.path,
                &["--list-runtimes"],
                Some(project),
                &ENV,
                timeout,
            );
            facts.runtimes = parse_runtimes(&rts.text);
        }
    }
    let mut unreadable = None;
    if let Some(p) = find_global_json(project) {
        let shown = p
            .strip_prefix(project)
            .map_or_else(|_| p.clone(), Path::to_path_buf)
            .to_string_lossy()
            .replace('\\', "/");
        match std::fs::read_to_string(&p)
            .ok()
            .and_then(|t| parse_global_json(&t))
        {
            Some(pin) => facts.global_json = Some((shown, pin)),
            None => unreadable = Some(unreadable_note(&shown)),
        }
    }
    let tools = TOOLS
        .iter()
        .map(|n| tool_status(n, tools_dirs, path_var))
        .collect();
    let mut probe = build_probe(&facts, tools);
    probe.notes.extend(unreadable);
    probe
}

/// The note for a `global.json` that cannot be read as JSON.
pub fn unreadable_note(path: &str) -> String {
    format!(
        "{path} could not be read as JSON, so any SDK pin in it is not checked: dotnet may fail on it"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sdks(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn list_output_is_parsed() {
        let out = "8.0.134 [/usr/lib/dotnet/sdk]\n10.0.115 [/usr/lib/dotnet/sdk]\n";
        assert_eq!(parse_sdks(out), ["8.0.134", "10.0.115"]);
        let rt = "Microsoft.AspNetCore.App 8.0.34 [/x/shared/Microsoft.AspNetCore.App]\nMicrosoft.NETCore.App 10.0.15 [/x]\n";
        assert_eq!(
            parse_runtimes(rt),
            [
                "Microsoft.AspNetCore.App 8.0.34",
                "Microsoft.NETCore.App 10.0.15"
            ]
        );
        assert!(parse_sdks("The command could not be loaded").is_empty());
    }

    #[test]
    fn global_json_is_read_with_or_without_a_bom() {
        let p = parse_global_json(
            "\u{feff}{\"sdk\":{\"version\":\"9.0.100\",\"rollForward\":\"latestMajor\",\"allowPrerelease\":false}}",
        )
        .unwrap();
        assert_eq!(p.version.as_deref(), Some("9.0.100"));
        assert_eq!(p.roll_forward.as_deref(), Some("latestMajor"));
        assert!(!p.allow_prerelease);
        let none = parse_global_json("{\"msbuild-sdks\":{}}").unwrap();
        assert_eq!(none.version, None);
        assert!(none.allow_prerelease);
        assert!(parse_global_json("{ nope").is_none());
    }

    #[test]
    fn global_json_with_comments_and_trailing_commas_is_read() {
        let p = parse_global_json(
            "{\n // pin\n \"sdk\": { /* x */ \"version\": \"9.0.100\", \"note\": \"a // b, }\", }\n}",
        )
        .unwrap();
        assert_eq!(p.version.as_deref(), Some("9.0.100"));
        assert!(unreadable_note("global.json").contains("global.json"));
    }

    /// Checked by running SDK 8.0.134 and 10.0.115 with each pin.
    #[test]
    fn a_pin_to_an_uninstalled_sdk_does_not_resolve_unless_it_may_roll_to_a_new_major() {
        let have = sdks(&["8.0.134", "10.0.115"]);
        for policy in [
            None,
            Some("disable"),
            Some("patch"),
            Some("latestPatch"),
            Some("feature"),
            Some("latestFeature"),
            Some("minor"),
            Some("latestMinor"),
        ] {
            assert_eq!(resolve("9.0.100", policy, true, &have), None, "{policy:?}");
        }
        for policy in ["major", "latestMajor"] {
            assert_eq!(
                resolve("9.0.100", Some(policy), true, &have).as_deref(),
                Some("10.0.115"),
                "{policy}"
            );
        }
        assert_eq!(
            resolve("8.0.100", None, true, &have).as_deref(),
            Some("8.0.134")
        );
        assert_eq!(
            resolve("8.0.100", Some("latestFeature"), true, &have).as_deref(),
            Some("8.0.134")
        );
        // The pin never rolls down.
        assert_eq!(resolve("10.0.200", None, true, &have), None);
        assert_eq!(resolve("8.0.100", Some("disable"), true, &have), None);
        assert_eq!(
            resolve("8.0.134", Some("disable"), true, &have).as_deref(),
            Some("8.0.134")
        );
        assert_eq!(resolve("8.0.100", Some("bogus"), true, &have), None);
    }

    #[test]
    fn feature_minor_and_prerelease_rules() {
        let have = sdks(&["8.0.101", "8.0.304", "8.1.100", "9.0.100-rc.1"]);
        // The same band first, else the nearest higher one.
        assert_eq!(
            resolve("8.0.100", Some("feature"), true, &have).as_deref(),
            Some("8.0.101")
        );
        assert_eq!(
            resolve("8.0.200", Some("feature"), true, &have).as_deref(),
            Some("8.0.304")
        );
        assert_eq!(
            resolve("8.0.100", Some("latestFeature"), true, &have).as_deref(),
            Some("8.0.304")
        );
        assert_eq!(
            resolve("8.0.100", Some("latestMinor"), true, &have).as_deref(),
            Some("8.1.100")
        );
        assert_eq!(
            resolve("8.2.100", Some("major"), true, &have).as_deref(),
            Some("9.0.100-rc.1")
        );
        assert_eq!(resolve("8.2.100", Some("major"), false, &have), None);
    }

    fn facts(sdks_: &[&str], pin: Option<(&str, Option<&str>)>) -> Facts {
        Facts {
            dotnet_found: true,
            sdks: sdks(sdks_),
            runtimes: Vec::new(),
            global_json: pin.map(|(v, rf)| {
                (
                    "global.json".to_owned(),
                    Pin {
                        version: Some(v.to_owned()),
                        roll_forward: rf.map(str::to_owned),
                        allow_prerelease: true,
                    },
                )
            }),
            has_slnx: false,
        }
    }

    #[test]
    fn the_probe_reports_a_pin_nothing_answers_with_exit_155() {
        let p = build_probe(
            &facts(&["8.0.134", "10.0.115"], Some(("9.0.100", None))),
            Vec::new(),
        );
        let g = p.global_json.unwrap();
        assert!(!g.resolves);
        assert_eq!(g.sdk_version.as_deref(), Some("9.0.100"));
        assert!(p.notes.iter().any(|n| n.contains("155")), "{:?}", p.notes);
        let ok = build_probe(
            &facts(
                &["8.0.134", "10.0.115"],
                Some(("9.0.100", Some("latestMajor"))),
            ),
            Vec::new(),
        );
        assert!(ok.global_json.unwrap().resolves);
        assert!(ok.notes.is_empty());
    }

    #[test]
    fn a_missing_dotnet_is_reported_not_silent() {
        let p = build_probe(&Facts::default(), Vec::new());
        assert!(p.sdks.is_empty());
        assert!(p.notes[0].contains("dotnet was not found"));
        let no_sdk = Facts {
            dotnet_found: true,
            ..Facts::default()
        };
        assert!(build_probe(&no_sdk, Vec::new()).notes[0].contains("no SDK"));
    }

    #[test]
    fn slnx_with_sdk_8_is_noted_and_with_sdk_10_is_not() {
        let mut f = facts(&["8.0.134"], None);
        f.has_slnx = true;
        assert!(
            build_probe(&f, Vec::new())
                .notes
                .iter()
                .any(|n| n.contains(".slnx"))
        );
        f.sdks = sdks(&["8.0.134", "10.0.115"]);
        assert!(build_probe(&f, Vec::new()).notes.is_empty());
        // A pin to SDK 8 makes SDK 8 the one that runs.
        f.global_json = Some((
            "global.json".into(),
            Pin {
                version: Some("8.0.100".into()),
                roll_forward: None,
                allow_prerelease: true,
            },
        ));
        assert!(
            build_probe(&f, Vec::new())
                .notes
                .iter()
                .any(|n| n.contains(".slnx"))
        );
    }

    #[test]
    fn the_nearest_global_json_wins_and_a_missing_one_is_none() {
        let d = tempfile::tempdir().unwrap();
        let sub = d.path().join("a/b");
        std::fs::create_dir_all(&sub).unwrap();
        assert!(
            find_global_json(&sub).is_none_or(|p| !p.starts_with(d.path())),
            "nothing inside the temp dir"
        );
        std::fs::write(d.path().join("global.json"), "{}").unwrap();
        assert_eq!(find_global_json(&sub), Some(d.path().join("global.json")));
        std::fs::write(d.path().join("a/global.json"), "{}").unwrap();
        assert_eq!(find_global_json(&sub), Some(d.path().join("a/global.json")));
    }

    #[test]
    fn missing_tools_say_how_to_install_them() {
        let t = tool_status("dotnet-gcdump", &[], Some(OsStr::new("")));
        assert!(!t.available);
        assert_eq!(t.install_hint.as_deref(), Some(INSTALL_HINT));
    }
}
