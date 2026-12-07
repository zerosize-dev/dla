//! C# workloads: test projects (`dotnet test`), console programs and web hosts.
//!
//! Projects are found from the project file text alone (nothing is built or run):
//! the `Sdk` attribute, `OutputType`, `IsTestProject` and the `PackageReference` names,
//! read from the project file and the nearest `Directory.Build.props`.
//!
//! * A test project is a test workload. Its framework decides whether the test loop
//!   can run it: xUnit 2 and xUnit 3 can; NUnit, MSTest and Microsoft.Testing.Platform
//!   only projects carry a `not supported for dotnet: ...` reason.
//! * An `Exe` project is a main workload; the web SDK makes it a dev server.
//!
//! A command is `dotnet run -c Release --project <csproj> --`, run from the project
//! root, so the iteration argument lands after `--`.

use std::{collections::BTreeSet, sync::LazyLock};

use dla_core::{runtime::Runtime, workload::WorkloadKind};
use regex::Regex;

use crate::model::{Raw, Scan, dir_of, join};

/// Test frameworks, as far as the test loop is concerned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Framework {
    XUnit2,
    XUnit3,
    NUnit,
    MsTest,
    /// Microsoft.Testing.Platform without a framework the loop knows.
    Mtp,
    /// A test project whose framework is not recognised.
    Other,
}

impl Framework {
    /// Name used in messages.
    pub fn name(self) -> &'static str {
        match self {
            Framework::XUnit2 => "xUnit 2",
            Framework::XUnit3 => "xUnit 3",
            Framework::NUnit => "NUnit",
            Framework::MsTest => "MSTest",
            Framework::Mtp => "Microsoft.Testing.Platform",
            Framework::Other => "this test framework",
        }
    }

    /// Whether the test loop runs this framework.
    pub fn supported(self) -> bool {
        matches!(self, Framework::XUnit2 | Framework::XUnit3)
    }

    /// The refusal text for an unsupported framework.
    pub fn refusal(self) -> String {
        format!(
            "{} {} loop (after 1.0)",
            dla_core::testloop::DOTNET_REFUSAL_PREFIX,
            self.name()
        )
    }
}

/// What the text of a project file says.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectInfo {
    pub sdk: String,
    pub output_type: String,
    pub assembly_name: Option<String>,
    pub is_test_project: bool,
    pub packages: BTreeSet<String>,
}

static SDK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"<Project\b[^>]*\bSdk\s*=\s*"([^"]+)""#).expect("static regex"));
static SDK_ELEMENT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"<Sdk\b[^>]*\bName\s*=\s*"([^"]+)""#).expect("static regex"));
static PACKAGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"<PackageReference\b[^>]*\b(?:Include|Update)\s*=\s*"([^"]+)""#)
        .expect("static regex")
});
static OUTPUT_TYPE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"<OutputType>\s*([^<\s]+)\s*</OutputType>").expect("static regex")
});
static ASSEMBLY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"<AssemblyName>\s*([^<$\s]+)\s*</AssemblyName>").expect("static regex")
});
static IS_TEST: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"<IsTestProject>\s*(?i:true)\s*</IsTestProject>").expect("static regex")
});

/// Reads the facts out of a project file; `props` is the text of the nearest
/// `Directory.Build.props`, whose package references apply too.
pub fn project_info(text: &str, props: &str) -> ProjectInfo {
    let mut sdk = SDK
        .captures(text)
        .map(|c| c[1].to_owned())
        .unwrap_or_default();
    if sdk.is_empty()
        && let Some(c) = SDK_ELEMENT.captures(text)
    {
        sdk = c[1].to_owned();
    }
    let mut packages: BTreeSet<String> = BTreeSet::new();
    for t in [text, props] {
        packages.extend(PACKAGE.captures_iter(t).map(|c| c[1].to_owned()));
    }
    ProjectInfo {
        sdk,
        output_type: OUTPUT_TYPE
            .captures(text)
            .or_else(|| OUTPUT_TYPE.captures(props))
            .map(|c| c[1].to_owned())
            .unwrap_or_default(),
        assembly_name: ASSEMBLY.captures(text).map(|c| c[1].to_owned()),
        is_test_project: IS_TEST.is_match(text) || IS_TEST.is_match(props),
        packages,
    }
}

/// The test framework of a project, or `None` when it is not a test project.
pub fn framework(info: &ProjectInfo) -> Option<Framework> {
    let has = |p: &str| info.packages.iter().any(|x| x.eq_ignore_ascii_case(p));
    let starts = |p: &str| {
        info.packages
            .iter()
            .any(|x| x.to_ascii_lowercase().starts_with(p))
    };
    if has("xunit.v3") || starts("xunit.v3.") {
        return Some(Framework::XUnit3);
    }
    if has("xunit") || has("xunit.core") {
        return Some(Framework::XUnit2);
    }
    if has("nunit") || has("nunit3testadapter") || has("nunit.testadapter") {
        return Some(Framework::NUnit);
    }
    if info.sdk.starts_with("MSTest.Sdk")
        || has("mstest")
        || has("mstest.testframework")
        || has("mstest.testadapter")
    {
        return Some(Framework::MsTest);
    }
    if starts("microsoft.testing.platform") || starts("microsoft.testing.extensions") {
        return Some(Framework::Mtp);
    }
    if info.is_test_project || has("microsoft.net.test.sdk") {
        return Some(Framework::Other);
    }
    None
}

/// Whether the project builds a program that can be run.
fn is_program(info: &ProjectInfo) -> bool {
    let out = info.output_type.to_ascii_lowercase();
    out == "exe" || out == "winexe" || info.sdk.starts_with("Microsoft.NET.Sdk.Web")
}

fn props_of(scan: &Scan, project_rel: &str) -> String {
    scan.nearest(project_rel, &["Directory.Build.props"])
        .and_then(|(d, n)| scan.read(&join(&d, &n)))
        .unwrap_or_default()
}

/// Project files (`*.csproj`) of the scan.
pub fn project_files(scan: &Scan) -> impl Iterator<Item = &String> {
    scan.all.iter().filter(|r| r.ends_with(".csproj"))
}

/// The refusal text for the test project `csproj`, when its framework is not supported.
pub fn refusal(scan: &Scan, csproj: &str) -> Option<String> {
    let text = scan.read(csproj)?;
    let info = project_info(&text, &props_of(scan, csproj));
    framework(&info)
        .filter(|f| !f.supported())
        .map(Framework::refusal)
}

pub fn discover(scan: &Scan) -> Vec<Raw> {
    let projects: Vec<String> = project_files(scan).cloned().collect();
    let dirs: BTreeSet<String> = projects.iter().map(|p| dir_of(p).to_owned()).collect();
    let mut out = Vec::new();
    for rel in &projects {
        let Some(text) = scan.read(rel) else { continue };
        let info = project_info(&text, &props_of(scan, rel));
        let dir = dir_of(rel);
        // The project's own sources: those whose nearest project is this one.
        let srcs: Vec<String> = scan
            .infos
            .values()
            .filter(|f| f.lang.runtime() == Runtime::Dotnet)
            .map(|f| f.rel.as_str())
            .filter(|r| owner_dir(&dirs, r) == dir)
            .map(str::to_owned)
            .collect();
        if framework(&info).is_some() {
            out.push(Raw {
                id: format!("dotnet:test:{rel}"),
                kind: WorkloadKind::Test,
                runtime: Runtime::Dotnet,
                command: format!("dotnet test {rel}"),
                cwd: ".".into(),
                file: rel.clone(),
                srcs,
                extra: Default::default(),
            });
        } else if is_program(&info) {
            let web = info.sdk.starts_with("Microsoft.NET.Sdk.Web");
            out.push(Raw {
                id: format!("dotnet:main:{rel}"),
                kind: if web {
                    WorkloadKind::DevServer
                } else {
                    WorkloadKind::Main
                },
                runtime: Runtime::Dotnet,
                command: format!("dotnet run -c Release --project {rel} --"),
                cwd: ".".into(),
                file: srcs
                    .iter()
                    .find(|s| s.rsplit('/').next() == Some("Program.cs"))
                    .or(srcs.first())
                    .cloned()
                    .unwrap_or_else(|| rel.clone()),
                srcs,
                extra: Default::default(),
            });
        }
    }
    out
}

/// Directory of the project file nearest above `rel` (`""` when none).
fn owner_dir<'a>(dirs: &'a BTreeSet<String>, rel: &str) -> &'a str {
    let mut d = dir_of(rel);
    loop {
        if let Some(found) = dirs.get(d) {
            return found;
        }
        if d.is_empty() {
            return "\0";
        }
        d = dir_of(d);
    }
}

// ---------------------------------------------------------------------------------------
// Facts of the installed toolchain and of a project, for `dla harness gen`
// ---------------------------------------------------------------------------------------

/// Runs `dotnet <args>` in `dir` and returns its stdout when it succeeds.
fn dotnet_output(dir: &std::path::Path, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new("dotnet")
        .args(args)
        .current_dir(dir)
        .env("DOTNET_CLI_TELEMETRY_OPTOUT", "1")
        .env("DOTNET_NOLOGO", "1")
        .env("DOTNET_SKIP_FIRST_TIME_EXPERIENCE", "1")
        .env("DOTNET_CLI_USE_MSBUILD_SERVER", "0")
        .env("MSBUILDDISABLENODEREUSE", "1")
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The major version of the newest installed SDK (`None` without `dotnet` or an SDK).
pub(crate) fn sdk_major(dir: &std::path::Path) -> Option<u32> {
    let text = dotnet_output(dir, &["--list-sdks"])?;
    dla_probe::dotnet_toolchain::parse_sdks(&text)
        .iter()
        .filter_map(|v| v.split('.').next()?.parse::<u32>().ok())
        .max()
}

/// What MSBuild says about a project.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Facts {
    pub assembly: Option<String>,
    /// `TargetFramework` or each of `TargetFrameworks`.
    pub frameworks: Vec<String>,
    pub output_type: String,
}

/// Reads `AssemblyName`, the target frameworks and `OutputType` of `csproj` (relative to
/// `dir`) with `dotnet msbuild -getProperty`; when that does not run, from the project text.
pub(crate) fn facts(dir: &std::path::Path, csproj: &str) -> Facts {
    let text = std::fs::read_to_string(dir.join(csproj)).unwrap_or_default();
    let from_text = || {
        let info = project_info(&text, "");
        Facts {
            assembly: info.assembly_name,
            frameworks: Vec::new(),
            output_type: info.output_type,
        }
    };
    let Some(out) = dotnet_output(
        dir,
        &[
            "msbuild",
            csproj,
            "-getProperty:AssemblyName,TargetFramework,TargetFrameworks,OutputType",
            "-nologo",
        ],
    ) else {
        return from_text();
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&out) else {
        return from_text();
    };
    let get = |k: &str| {
        v["Properties"][k]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let mut frameworks: Vec<String> = Vec::new();
    frameworks.extend(get("TargetFramework"));
    frameworks.extend(
        get("TargetFrameworks")
            .iter()
            .flat_map(|l| l.split(';'))
            .map(|f| f.trim().to_owned())
            .filter(|f| !f.is_empty()),
    );
    Facts {
        assembly: get("AssemblyName").or_else(|| stem_of(csproj)),
        frameworks,
        output_type: get("OutputType").unwrap_or_default(),
    }
}

fn stem_of(csproj: &str) -> Option<String> {
    let name = csproj.rsplit('/').next()?;
    Some(name.strip_suffix(".csproj").unwrap_or(name).to_owned())
}

/// The assembly name a project builds: `AssemblyName`, else the file's stem.
pub(crate) fn assembly_of_text(csproj: &str, text: &str) -> String {
    project_info(text, "")
        .assembly_name
        .or_else(|| stem_of(csproj))
        .unwrap_or_default()
}

/// The major version of a modern target framework (`net8.0`, `net6.0-windows`,
/// `netcoreapp3.1`); `None` for `netstandard` and the .NET Framework monikers.
fn tfm_major(tfm: &str) -> Option<u32> {
    let base = tfm.split('-').next()?;
    let rest = base
        .strip_prefix("netcoreapp")
        .or_else(|| base.strip_prefix("net"))?;
    let (major, minor) = rest.split_once('.')?;
    minor.parse::<u32>().ok()?;
    major.parse().ok()
}

/// Whether any of the frameworks is .NET Core or .NET 5 or newer.
pub(crate) fn has_modern(frameworks: &[String]) -> bool {
    frameworks.iter().any(|f| tfm_major(f).is_some())
}

/// The newest modern framework of the list.
pub(crate) fn newest_modern(frameworks: &[String]) -> Option<String> {
    frameworks
        .iter()
        .filter_map(|f| tfm_major(f).map(|m| (m, f)))
        .max()
        .map(|(_, f)| f.clone())
}

/// The framework a driver or loop project is built for: the newest modern framework of the
/// project, at least `net8.0`. It must not be newer than the installed SDK builds.
pub(crate) fn choose_tfm(frameworks: &[String], sdk: Option<u32>) -> Result<String, String> {
    let wanted = frameworks.iter().filter_map(|f| tfm_major(f)).max();
    let major = wanted.map_or(8, |m| m.max(8));
    match sdk {
        Some(s) if major > s => Err(format!(
            "the project targets net{major}.0 and the newest installed .NET SDK is {s}"
        )),
        _ => Ok(format!("net{major}.0")),
    }
}

/// The assembly name of the project file `name` in `dir`. The file's own literal name or its
/// stem is enough unless the name is an expression or a `Directory.Build.props` sets one;
/// then MSBuild is asked, as for the run command.
fn assembly_of_file(dir: &std::path::Path, name: &str, text: &str) -> String {
    let by_text = assembly_of_text(name, text);
    if project_info(text, "").assembly_name.is_some() {
        return by_text;
    }
    let props_set_it = || {
        dir.ancestors()
            .map(|d| d.join("Directory.Build.props"))
            .filter_map(|p| std::fs::read_to_string(p).ok())
            .any(|t| t.contains("AssemblyName"))
    };
    if text.contains("AssemblyName") || props_set_it() {
        facts(dir, name).assembly.unwrap_or(by_text)
    } else {
        by_text
    }
}

/// Assembly names of the projects of `root` that are not test projects, for function
/// coverage. `bin` and `obj` of a project are left out.
pub(crate) fn project_assemblies(root: &std::path::Path) -> Vec<String> {
    let mut found: BTreeSet<String> = BTreeSet::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        let entries: Vec<_> = rd.flatten().collect();
        let has_project = entries
            .iter()
            .any(|e| e.file_name().to_string_lossy().ends_with(".csproj"));
        for e in entries {
            let name = e.file_name().to_string_lossy().into_owned();
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                if matches!(name.as_str(), ".git" | "node_modules")
                    || (has_project && matches!(name.as_str(), "bin" | "obj"))
                {
                    continue;
                }
                stack.push(e.path());
            } else if name.ends_with(".csproj") {
                let Ok(text) = std::fs::read_to_string(e.path()) else {
                    continue;
                };
                let info = project_info(&text, "");
                if framework(&info).is_none() {
                    found.insert(assembly_of_file(&dir, &name, &text));
                }
            }
        }
    }
    found.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fw(text: &str) -> Option<Framework> {
        framework(&project_info(text, ""))
    }

    /// Lists the assemblies of a tree with one project; needs `dotnet`.
    fn assemblies_of(project: &str, props: Option<&str>) -> Option<Vec<String>> {
        let d = tempfile::tempdir().unwrap();
        sdk_major(d.path())?;
        std::fs::write(d.path().join("Shop.csproj"), project).unwrap();
        if let Some(p) = props {
            std::fs::write(d.path().join("Directory.Build.props"), p).unwrap();
        }
        Some(project_assemblies(d.path()))
    }

    #[test]
    fn an_assembly_name_that_is_an_expression_is_what_msbuild_says() {
        let expr = r#"<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><TargetFramework>net8.0</TargetFramework>
<AssemblyName>Acme.$(MSBuildProjectName)</AssemblyName></PropertyGroup></Project>"#;
        let Some(got) = assemblies_of(expr, None) else {
            eprintln!("skipped: no dotnet");
            return;
        };
        assert_eq!(got, ["Acme.Shop"]);
        let plain = r#"<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><TargetFramework>net8.0</TargetFramework></PropertyGroup></Project>"#;
        let props = "<Project><PropertyGroup><AssemblyName>Acme.$(MSBuildProjectName)</AssemblyName></PropertyGroup></Project>";
        assert_eq!(assemblies_of(plain, Some(props)).unwrap(), ["Acme.Shop"]);
        assert_eq!(assemblies_of(plain, None).unwrap(), ["Shop"]);
    }

    #[test]
    fn frameworks_come_from_package_names() {
        let v2 = r#"<Project Sdk="Microsoft.NET.Sdk"><ItemGroup>
<PackageReference Include="xunit" Version="2.9.3" /></ItemGroup></Project>"#;
        assert_eq!(fw(v2), Some(Framework::XUnit2));
        let v3 = r#"<Project Sdk="Microsoft.NET.Sdk"><OutputType>Exe</OutputType><ItemGroup>
<PackageReference Include="xunit.v3" Version="1.0.0" /></ItemGroup></Project>"#;
        assert_eq!(fw(v3), Some(Framework::XUnit3));
        let nunit = r#"<Project Sdk="Microsoft.NET.Sdk"><ItemGroup>
<PackageReference Include="NUnit" Version="4.0.0" /></ItemGroup></Project>"#;
        assert_eq!(fw(nunit), Some(Framework::NUnit));
        assert_eq!(
            fw(r#"<Project Sdk="MSTest.Sdk/3.6.0"></Project>"#),
            Some(Framework::MsTest)
        );
        assert_eq!(
            fw(
                r#"<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><IsTestProject>true</IsTestProject></PropertyGroup></Project>"#
            ),
            Some(Framework::Other)
        );
        assert_eq!(fw(r#"<Project Sdk="Microsoft.NET.Sdk"></Project>"#), None);
    }

    #[test]
    fn refusal_text_names_the_framework() {
        assert_eq!(
            Framework::NUnit.refusal(),
            "not supported for dotnet: NUnit loop (after 1.0)"
        );
        assert!(Framework::XUnit2.supported() && Framework::XUnit3.supported());
        assert!(!Framework::MsTest.supported());
    }

    #[test]
    fn props_packages_count() {
        let props =
            r#"<Project><ItemGroup><PackageReference Include="xunit" /></ItemGroup></Project>"#;
        let info = project_info(r#"<Project Sdk="Microsoft.NET.Sdk"></Project>"#, props);
        assert_eq!(framework(&info), Some(Framework::XUnit2));
    }

    #[test]
    fn the_driver_framework_is_the_newest_modern_one_and_at_least_net8() {
        let f = |l: &[&str]| l.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert_eq!(choose_tfm(&f(&["net6.0"]), Some(10)).unwrap(), "net8.0");
        assert_eq!(
            choose_tfm(&f(&["net8.0", "net10.0"]), Some(10)).unwrap(),
            "net10.0"
        );
        assert_eq!(
            choose_tfm(&f(&["netstandard2.0"]), Some(8)).unwrap(),
            "net8.0"
        );
        assert_eq!(choose_tfm(&[], None).unwrap(), "net8.0");
        assert_eq!(
            choose_tfm(&f(&["net6.0-windows"]), Some(8)).unwrap(),
            "net8.0"
        );
        assert!(choose_tfm(&f(&["net10.0"]), Some(8)).is_err());
    }

    #[test]
    fn assembly_name_defaults_to_the_file_stem() {
        assert_eq!(assembly_of_text("src/Shop.csproj", "<Project/>"), "Shop");
        assert_eq!(
            assembly_of_text(
                "src/Shop.csproj",
                "<Project><PropertyGroup><AssemblyName>Acme.Shop</AssemblyName></PropertyGroup></Project>"
            ),
            "Acme.Shop"
        );
    }

    #[test]
    fn programs_are_exe_or_web() {
        let exe = project_info(
            r#"<Project Sdk="Microsoft.NET.Sdk"><OutputType>Exe</OutputType></Project>"#,
            "",
        );
        assert!(is_program(&exe));
        let web = project_info(r#"<Project Sdk="Microsoft.NET.Sdk.Web"></Project>"#, "");
        assert!(is_program(&web));
        let lib = project_info(r#"<Project Sdk="Microsoft.NET.Sdk"></Project>"#, "");
        assert!(!is_program(&lib));
    }
}
