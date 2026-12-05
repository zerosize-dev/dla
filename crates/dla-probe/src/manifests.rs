//! Library versions from the project's manifests and lock files.
//!
//! Readers for pom.xml, build.gradle(.kts), go.mod, Cargo.lock, package-lock.json,
//! requirements*.txt, pyproject.toml, the `[[package]]` lock files of uv and
//! poetry, and the .NET project files (`*.csproj`, `Directory.Packages.props`,
//! `packages.lock.json`). Each yields `(name, version)` pairs; a version that a manifest does not
//! pin (a range, a property that cannot be resolved, a managed version) is `None`.
//! Everything read is bounded; a malformed file yields nothing.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Read,
    path::Path,
};

use dla_core::runtime::Runtime;
use regex::Regex;

use crate::scan::Tree;

/// Largest manifest read. Lock files are bigger than source files.
const MAX_MANIFEST_BYTES: u64 = 16 * 1024 * 1024;
/// Most libraries kept.
const MAX_LIBS: usize = 50_000;

/// One library a manifest names.
#[derive(Debug, Clone, PartialEq)]
pub struct Lib {
    /// Lowercase name: `group:artifact` (JVM), module path (Go), crate or package name.
    pub name: String,
    /// The pinned version, when the manifest pins one.
    pub version: Option<String>,
    /// Project-relative manifest.
    pub file: String,
}

/// Everything the manifests say.
#[derive(Debug, Default, Clone)]
pub struct Manifests {
    /// Libraries per runtime.
    pub libs: BTreeMap<Runtime, Vec<Lib>>,
    /// Runtimes with at least one manifest read.
    pub read: BTreeSet<Runtime>,
    /// Runtimes whose manifests list every dependency, transitive ones included
    /// (Cargo.lock, package-lock.json, uv.lock, poetry.lock).
    pub complete: BTreeSet<Runtime>,
}

fn basename(rel: &str) -> &str {
    rel.rsplit('/').next().unwrap_or(rel)
}

/// Reads `rel` under `root` when it is a regular file of at most `cap` bytes.
pub fn read_capped(root: &Path, rel: &str, cap: u64) -> Option<String> {
    let f = fs::File::open(root.join(rel)).ok()?;
    let md = f.metadata().ok()?;
    if !md.is_file() || md.len() > cap {
        return None;
    }
    let mut buf = Vec::new();
    f.take(cap).read_to_end(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

fn norm_py(name: &str) -> String {
    name.to_ascii_lowercase().replace(['_', '.'], "-")
}

fn re(p: &str) -> Regex {
    Regex::new(p).expect("static regex")
}

/// Reads every manifest of `runtimes` in `tree`.
pub fn read(tree: &Tree, runtimes: &[Runtime]) -> Manifests {
    let mut m = Manifests::default();
    let mut total = 0usize;
    for rel in &tree.files {
        if total >= MAX_LIBS {
            break;
        }
        let name = basename(rel);
        let lower = name.to_ascii_lowercase();
        let (rt, complete) = match name {
            "pom.xml" | "build.gradle" | "build.gradle.kts" => (Runtime::Jvm, false),
            "go.mod" => (Runtime::Go, false),
            "Cargo.lock" => (Runtime::Rust, true),
            "package-lock.json" => (Runtime::Node, true),
            "uv.lock" | "poetry.lock" => (Runtime::Python, true),
            "pyproject.toml" => (Runtime::Python, false),
            "Directory.Packages.props" => (Runtime::Dotnet, false),
            "packages.lock.json" => (Runtime::Dotnet, true),
            _ if lower.ends_with(".csproj") => (Runtime::Dotnet, false),
            _ if lower.starts_with("requirements") && lower.ends_with(".txt") => {
                (Runtime::Python, false)
            }
            _ => continue,
        };
        if !runtimes.contains(&rt) {
            continue;
        }
        let Some(text) = read_capped(&tree.root, rel, MAX_MANIFEST_BYTES) else {
            continue;
        };
        let libs = match name {
            "pom.xml" => pom(&text),
            "build.gradle" | "build.gradle.kts" => gradle(&text),
            "go.mod" => go_mod(&text),
            "Cargo.lock" => package_blocks(&text, false),
            "uv.lock" | "poetry.lock" => package_blocks(&text, true),
            "package-lock.json" => package_lock(&text),
            "pyproject.toml" => pyproject(&text),
            "Directory.Packages.props" => nuget_references(&text, "PackageVersion"),
            "packages.lock.json" => packages_lock(&text),
            _ if lower.ends_with(".csproj") => nuget_references(&text, "PackageReference"),
            _ => requirements(&text),
        };
        m.read.insert(rt);
        if complete {
            m.complete.insert(rt);
        }
        let dst = m.libs.entry(rt).or_default();
        for (name, version) in libs {
            total += 1;
            dst.push(Lib {
                name,
                version,
                file: rel.clone(),
            });
        }
    }
    // Central package management: a project's reference without a version takes the one
    // `Directory.Packages.props` pins.
    if let Some(libs) = m.libs.get_mut(&Runtime::Dotnet) {
        let central: BTreeMap<String, String> = libs
            .iter()
            .filter(|l| basename(&l.file) == "Directory.Packages.props")
            .filter_map(|l| Some((l.name.clone(), l.version.clone()?)))
            .collect();
        for l in libs.iter_mut().filter(|l| l.version.is_none()) {
            if let Some(v) = central.get(&l.name) {
                l.version = Some(v.clone());
            }
        }
    }
    m
}

fn clean_version(v: &str) -> Option<String> {
    let v = v.trim();
    // `$prop`, ranges, `{..}` and dynamic specs (`4.1.+`, `latest.release`) pin nothing.
    if v.is_empty() || v.contains(['$', '[', '(', '{', '+', '*']) || v.starts_with("latest") {
        None
    } else {
        Some(v.to_owned())
    }
}

/// pom.xml: `<dependency>` blocks and the parent, with `${property}` resolved from
/// `<properties>`.
pub fn pom(text: &str) -> Vec<(String, Option<String>)> {
    let props: BTreeMap<String, String> = re(r"<([\w.\-]+)>\s*([^<>\s][^<>]*?)\s*</[\w.\-]+>")
        .captures_iter(
            re(r"(?s)<properties>(.*?)</properties>")
                .captures(text)
                .and_then(|c| c.get(1))
                .map_or("", |m| m.as_str()),
        )
        .map(|c| (c[1].to_owned(), c[2].to_owned()))
        .collect();
    let tag = |block: &str, t: &str| -> Option<String> {
        let r = Regex::new(&format!(r"<{t}>\s*([^<]+?)\s*</{t}>")).ok()?;
        r.captures(block).map(|c| c[1].to_owned())
    };
    let resolve = |v: String| -> Option<String> {
        if let Some(name) = v.strip_prefix("${").and_then(|r| r.strip_suffix('}')) {
            props.get(name).and_then(|p| clean_version(p))
        } else {
            clean_version(&v)
        }
    };
    let mut out = Vec::new();
    let blocks = re(r"(?s)<(dependency|parent|plugin)>(.*?)</(?:dependency|parent|plugin)>");
    for c in blocks.captures_iter(text) {
        let b = &c[2];
        let (Some(g), Some(a)) = (tag(b, "groupId"), tag(b, "artifactId")) else {
            continue;
        };
        out.push((
            format!("{g}:{a}").to_ascii_lowercase(),
            tag(b, "version").and_then(resolve),
        ));
    }
    out
}

/// Gradle: `"group:artifact:version"` strings and the Spring Boot plugin.
pub fn gradle(text: &str) -> Vec<(String, Option<String>)> {
    let mut out = Vec::new();
    let dep = re(r#"['"]([A-Za-z][\w.\-]*\.[\w.\-]*):([\w.\-]+)(?::([^:'"@\s]+))?(?:@\w+)?['"]"#);
    for c in dep.captures_iter(text) {
        out.push((
            format!("{}:{}", &c[1], &c[2]).to_ascii_lowercase(),
            c.get(3).and_then(|v| clean_version(v.as_str())),
        ));
    }
    // Map notation: `group = "x", name = "y"[, version = "z"]`.
    let map = re(
        r#"group\s*[:=]\s*['"]([\w.\-]+)['"]\s*,\s*name\s*[:=]\s*['"]([\w.\-]+)['"](?:\s*,\s*version\s*[:=]\s*['"]([^'"]+)['"])?"#,
    );
    for c in map.captures_iter(text) {
        out.push((
            format!("{}:{}", &c[1], &c[2]).to_ascii_lowercase(),
            c.get(3).and_then(|v| clean_version(v.as_str())),
        ));
    }
    let plugin = re(
        r#"id\s*\(?\s*['"]org\.springframework\.boot['"]\s*\)?(?:\s*version\s*\(?\s*['"]([^'"]+)['"])?"#,
    );
    if let Some(c) = plugin.captures(text) {
        out.push((
            "org.springframework.boot:spring-boot-gradle-plugin".to_owned(),
            c.get(1).and_then(|v| clean_version(v.as_str())),
        ));
    }
    out
}

/// go.mod: `require` lines and blocks, with `replace` directives applied (a version
/// replacement gives the built version, a path replacement an unknown one). `exclude`,
/// `retract` and `tool` entries are not dependencies.
pub fn go_mod(text: &str) -> Vec<(String, Option<String>)> {
    let entry = re(r"^\s*([\w.\-]+\.[\w.\-/~]*)\s+(v[\w.\-+]+)");
    let repl = re(r"^\s*([\w.\-]+\.[\w.\-/~]*)(?:\s+v[\w.\-+]+)?\s*=>\s*(\S+)(?:\s+(v[\w.\-+]+))?");
    let mut reqs: Vec<(String, Option<String>)> = Vec::new();
    // module -> built version (None for a local path)
    let mut replaced: Vec<(String, Option<String>)> = Vec::new();
    let mut block: Option<&str> = None;
    for raw in text.lines() {
        let l = raw.split("//").next().unwrap_or("").trim();
        if l.is_empty() {
            continue;
        }
        if block.is_some() {
            if l == ")" {
                block = None;
                continue;
            }
        } else if let Some(kw) = [
            "require", "replace", "exclude", "retract", "tool", "godebug",
        ]
        .into_iter()
        .find(|k| {
            l.strip_prefix(k)
                .is_some_and(|r| r.starts_with(char::is_whitespace) || r.starts_with('('))
        }) {
            let rest = l[kw.len()..].trim();
            if rest == "(" {
                block = Some(kw);
                continue;
            }
            handle_go(kw, rest, &entry, &repl, &mut reqs, &mut replaced);
            continue;
        } else {
            continue;
        }
        if let Some(kw) = block {
            handle_go(kw, l, &entry, &repl, &mut reqs, &mut replaced);
        }
    }
    for (name, version) in &mut reqs {
        if let Some((_, to)) = replaced.iter().rev().find(|(m, _)| m == name) {
            *version = to.clone();
        }
    }
    reqs
}

fn handle_go(
    kw: &str,
    line: &str,
    entry: &Regex,
    repl: &Regex,
    reqs: &mut Vec<(String, Option<String>)>,
    replaced: &mut Vec<(String, Option<String>)>,
) {
    match kw {
        "require" => {
            if let Some(c) = entry.captures(line) {
                reqs.push((c[1].to_ascii_lowercase(), Some(c[2].to_owned())));
            }
        }
        "replace" => {
            if let Some(c) = repl.captures(line) {
                replaced.push((
                    c[1].to_ascii_lowercase(),
                    c.get(3).map(|v| v.as_str().to_owned()),
                ));
            }
        }
        _ => {}
    }
}

/// Cargo.lock, uv.lock and poetry.lock: `[[package]]` blocks with `name` and `version`.
pub fn package_blocks(text: &str, python: bool) -> Vec<(String, Option<String>)> {
    let name = re(r#"(?m)^name\s*=\s*"([^"]+)""#);
    let version = re(r#"(?m)^version\s*=\s*"([^"]+)""#);
    text.split("[[package]]")
        .skip(1)
        .filter_map(|blk| {
            let blk = blk.split("\n[").next().unwrap_or(blk);
            let n = name.captures(blk)?[1].to_owned();
            let n = if python { norm_py(&n) } else { n };
            Some((n, version.captures(blk).map(|c| c[1].to_owned())))
        })
        .collect()
}

/// package-lock.json: `packages` (lockfile v2/v3) or `dependencies` (v1).
pub fn package_lock(text: &str) -> Vec<(String, Option<String>)> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(text) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(pk) = v.get("packages").and_then(|p| p.as_object()) {
        for (k, e) in pk {
            let Some(idx) = k.rfind("node_modules/") else {
                continue;
            };
            let name = &k[idx + "node_modules/".len()..];
            out.push((
                name.to_ascii_lowercase(),
                e.get("version").and_then(|x| x.as_str()).map(str::to_owned),
            ));
        }
    } else if let Some(d) = v.get("dependencies").and_then(|p| p.as_object()) {
        fn walk(
            d: &serde_json::Map<String, serde_json::Value>,
            out: &mut Vec<(String, Option<String>)>,
            depth: usize,
        ) {
            for (k, e) in d {
                out.push((
                    k.to_ascii_lowercase(),
                    e.get("version").and_then(|x| x.as_str()).map(str::to_owned),
                ));
                if depth < 32
                    && let Some(n) = e.get("dependencies").and_then(|x| x.as_object())
                {
                    walk(n, out, depth + 1);
                }
            }
        }
        walk(d, &mut out, 0);
    }
    out
}

/// NuGet references: `<PackageReference Include="X" Version="1.2.3" />` (also the
/// `<Version>` child form), and `<PackageVersion ...>` in `Directory.Packages.props`. Names
/// are lowercase (NuGet ids are case-insensitive); a version given by a property or a range
/// pins nothing.
pub fn nuget_references(text: &str, tag: &str) -> Vec<(String, Option<String>)> {
    let block = re(&format!(r"(?s)<{tag}\b([^>]*?)(?:/>|>(.*?)</{tag}>)"));
    let include = re(r#"\bInclude\s*=\s*"([^"]+)""#);
    let version = re(r#"\bVersion\s*=\s*"([^"]+)""#);
    let version_override = re(r#"\bVersionOverride\s*=\s*"([^"]+)""#);
    let child = re(r"(?s)<Version(?:Override)?>\s*([^<]*?)\s*</Version(?:Override)?>");
    block
        .captures_iter(text)
        .filter_map(|c| {
            let attrs = c.get(1)?.as_str();
            let name = include.captures(attrs)?[1].to_ascii_lowercase();
            let v = version_override
                .captures(attrs)
                .or_else(|| version.captures(attrs))
                .map(|m| m[1].to_owned())
                .or_else(|| {
                    c.get(2)
                        .and_then(|b| child.captures(b.as_str()))
                        .map(|m| m[1].to_owned())
                })
                .and_then(|v| clean_version(&v));
            Some((name, v))
        })
        .collect()
}

/// packages.lock.json: every package of every framework, with the resolved version.
pub fn packages_lock(text: &str) -> Vec<(String, Option<String>)> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(text.trim_start_matches('\u{feff}'))
    else {
        return Vec::new();
    };
    let mut out: Vec<(String, Option<String>)> = Vec::new();
    let Some(frameworks) = v.get("dependencies").and_then(|d| d.as_object()) else {
        return out;
    };
    for pkgs in frameworks.values().filter_map(|f| f.as_object()) {
        for (name, e) in pkgs {
            let item = (
                name.to_ascii_lowercase(),
                e.get("resolved")
                    .and_then(|x| x.as_str())
                    .map(str::to_owned),
            );
            if !out.contains(&item) {
                out.push(item);
            }
        }
    }
    out
}

fn pep508(spec: &str) -> Option<(String, Option<String>)> {
    let r = re(r"^\s*([A-Za-z0-9][\w.\-]*)\s*(?:\[[^\]]*\])?\s*(?:(===|==)\s*([\w.\-*+!]+))?");
    let c = r.captures(spec)?;
    let version = c
        .get(3)
        .map(|v| v.as_str().to_owned())
        .filter(|v| !v.contains('*'));
    Some((norm_py(&c[1]), version))
}

/// requirements*.txt: only `==` pins give a version.
pub fn requirements(text: &str) -> Vec<(String, Option<String>)> {
    text.lines()
        .map(|l| l.split('#').next().unwrap_or(""))
        .filter(|l| !l.trim().is_empty() && !l.trim_start().starts_with('-'))
        .filter_map(pep508)
        .collect()
}

/// pyproject.toml: the `dependencies` arrays and the poetry tables.
pub fn pyproject(text: &str) -> Vec<(String, Option<String>)> {
    let mut out = Vec::new();
    let arr = re(r"(?s)\bdependencies\s*=\s*\[(.*?)\]");
    let item = re(r#"["']([^"']+)["']"#);
    for c in arr.captures_iter(text) {
        for i in item.captures_iter(&c[1]) {
            out.extend(pep508(&i[1]));
        }
    }
    let mut in_poetry = false;
    let kv = re(r#"^([A-Za-z0-9][\w.\-]*)\s*=\s*(?:"([^"]*)"|\{.*)"#);
    for l in text.lines() {
        let t = l.trim();
        if t.starts_with('[') {
            in_poetry = t.starts_with("[tool.poetry.") && t.contains("dependencies");
            continue;
        }
        if in_poetry && let Some(c) = kv.captures(t) {
            let n = norm_py(&c[1]);
            if n != "python" {
                let v = c
                    .get(2)
                    .map(|m| m.as_str())
                    .filter(|v| v.chars().all(|ch| ch.is_ascii_digit() || ch == '.'))
                    .and_then(clean_version);
                out.push((n, v));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find<'a>(v: &'a [(String, Option<String>)], n: &str) -> Option<&'a Option<String>> {
        v.iter().find(|(x, _)| x == n).map(|(_, v)| v)
    }

    #[test]
    fn nuget_references_in_projects_props_and_lock_files() {
        let csproj = r#"<Project Sdk="Microsoft.NET.Sdk">
  <ItemGroup>
    <PackageReference Include="Newtonsoft.Json" Version="13.0.3" />
    <PackageReference Include="Serilog"><Version>3.1.1</Version></PackageReference>
    <PackageReference Include="Central.Pkg" />
    <PackageReference Include="Ranged" Version="[1.0,2.0)" />
    <PackageReference Include="Prop" Version="$(PropVersion)" />
  </ItemGroup>
</Project>"#;
        let v = nuget_references(csproj, "PackageReference");
        assert_eq!(
            find(&v, "newtonsoft.json"),
            Some(&Some("13.0.3".to_owned()))
        );
        assert_eq!(find(&v, "serilog"), Some(&Some("3.1.1".to_owned())));
        for n in ["central.pkg", "ranged", "prop"] {
            assert_eq!(find(&v, n), Some(&None), "{n}");
        }
        let ovr = r#"<Project><ItemGroup><PackageReference Include="Baz" VersionOverride="5.0.0" /></ItemGroup></Project>"#;
        let v = nuget_references(ovr, "PackageReference");
        assert_eq!(find(&v, "baz"), Some(&Some("5.0.0".to_owned())));
        let props = r#"<Project><ItemGroup><PackageVersion Include="Central.Pkg" Version="2.5.0" /></ItemGroup></Project>"#;
        let v = nuget_references(props, "PackageVersion");
        assert_eq!(find(&v, "central.pkg"), Some(&Some("2.5.0".to_owned())));
        let lock = r#"{"version":1,"dependencies":{"net8.0":{"Newtonsoft.Json":{"type":"Direct","requested":"[13.0.3, )","resolved":"13.0.3"},"System.Memory":{"type":"Transitive","resolved":"4.5.5"}},"net10.0":{"Newtonsoft.Json":{"type":"Direct","resolved":"13.0.3"}}}}"#;
        let v = packages_lock(lock);
        assert_eq!(v.len(), 2);
        assert_eq!(find(&v, "system.memory"), Some(&Some("4.5.5".to_owned())));
        assert!(packages_lock("not json").is_empty());
    }

    #[test]
    fn read_fills_versions_from_central_package_management() {
        let d = tempfile::tempdir().unwrap();
        for (rel, body) in [
            (
                "App/App.csproj",
                r#"<Project><ItemGroup><PackageReference Include="Central.Pkg" /></ItemGroup></Project>"#,
            ),
            (
                "Directory.Packages.props",
                r#"<Project><ItemGroup><PackageVersion Include="Central.Pkg" Version="2.5.0" /></ItemGroup></Project>"#,
            ),
            ("App/Program.cs", "class P {}"),
        ] {
            let p = d.path().join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, body).unwrap();
        }
        let m = read(&Tree::walk(d.path()), &[Runtime::Dotnet]);
        assert!(m.read.contains(&Runtime::Dotnet));
        let libs = &m.libs[&Runtime::Dotnet];
        let from_proj = libs.iter().find(|l| l.file == "App/App.csproj").unwrap();
        assert_eq!(from_proj.version.as_deref(), Some("2.5.0"));
    }

    #[test]
    fn pom_resolves_properties() {
        let p = pom(
            r#"<project><parent><groupId>org.springframework.boot</groupId>
<artifactId>spring-boot-starter-parent</artifactId><version>3.2.1</version></parent>
<properties><netty.version>4.1.100.Final</netty.version></properties>
<dependencies><dependency><groupId>io.netty</groupId><artifactId>netty-all</artifactId>
<version>${netty.version}</version></dependency>
<dependency><groupId>a</groupId><artifactId>b</artifactId></dependency>
<dependency><groupId>c</groupId><artifactId>d</artifactId><version>${missing}</version></dependency>
</dependencies></project>"#,
        );
        assert_eq!(
            find(&p, "org.springframework.boot:spring-boot-starter-parent"),
            Some(&Some("3.2.1".to_owned()))
        );
        assert_eq!(
            find(&p, "io.netty:netty-all"),
            Some(&Some("4.1.100.Final".to_owned()))
        );
        assert_eq!(find(&p, "a:b"), Some(&None));
        assert_eq!(find(&p, "c:d"), Some(&None));
    }

    #[test]
    fn go_mod_applies_replace_and_skips_exclude() {
        let m = go_mod(
            "module x\ngo 1.22\nrequire github.com/a/b v1.0.0\nrequire (\n\tgithub.com/c/d v2.0.0\n\tgithub.com/e/f v3.0.0 // indirect\n)\n\
replace github.com/a/b => github.com/a/b v1.9.0\nreplace (\n\tgithub.com/c/d v2.0.0 => ./local\n)\n\
exclude (\n\tgithub.com/g/h v1.0.0\n)\nexclude github.com/i/j v1.0.0\n",
        );
        let get = |n: &str| m.iter().find(|(k, _)| k == n).map(|(_, v)| v.clone());
        assert_eq!(get("github.com/a/b"), Some(Some("v1.9.0".to_owned())));
        assert_eq!(get("github.com/c/d"), Some(None));
        assert_eq!(get("github.com/e/f"), Some(Some("v3.0.0".to_owned())));
        assert_eq!(get("github.com/g/h"), None);
        assert_eq!(get("github.com/i/j"), None);
    }

    #[test]
    fn dynamic_gradle_versions_are_unknown_and_map_notation_is_read() {
        let g = gradle(
            "implementation(\"io.netty:netty-all:4.1.+\")\nimplementation group: 'io.netty', name: 'netty-handler', version: '4.1.100.Final'\nplugins { id(\"org.springframework.boot\") }\n",
        );
        assert!(g.contains(&("io.netty:netty-all".to_owned(), None)));
        assert!(g.contains(&(
            "io.netty:netty-handler".to_owned(),
            Some("4.1.100.Final".to_owned())
        )));
        assert!(g.contains(&(
            "org.springframework.boot:spring-boot-gradle-plugin".to_owned(),
            None
        )));
    }

    #[test]
    fn gradle_go_cargo_node_python() {
        let g = gradle(
            "implementation(\"io.netty:netty-handler:4.1.50.Final\")\nid 'org.springframework.boot' version '3.1.0'\nruntimeOnly 'x.y:z'",
        );
        assert_eq!(
            find(&g, "io.netty:netty-handler"),
            Some(&Some("4.1.50.Final".to_owned()))
        );
        assert_eq!(
            find(&g, "org.springframework.boot:spring-boot-gradle-plugin"),
            Some(&Some("3.1.0".to_owned()))
        );
        assert_eq!(find(&g, "x.y:z"), Some(&None));

        let m = go_mod(
            "module example.com/m\n\ngo 1.21\n\nrequire (\n\tgithub.com/a/b v1.2.3 // indirect\n)\nrequire golang.org/x/sync v0.5.0\nreplace x.y/z v1 => ./z\n",
        );
        assert_eq!(find(&m, "github.com/a/b"), Some(&Some("v1.2.3".to_owned())));
        assert_eq!(
            find(&m, "golang.org/x/sync"),
            Some(&Some("v0.5.0".to_owned()))
        );
        assert_eq!(m.len(), 2);

        let c = package_blocks(
            "[[package]]\nname = \"serde\"\nversion = \"1.0.1\"\n\n[[package]]\nname = \"x\"\n",
            false,
        );
        assert_eq!(find(&c, "serde"), Some(&Some("1.0.1".to_owned())));
        assert_eq!(find(&c, "x"), Some(&None));

        let n = package_lock(
            r#"{"packages":{"":{"name":"p"},"node_modules/a/node_modules/@s/b":{"version":"2.0.0"}}}"#,
        );
        assert_eq!(find(&n, "@s/b"), Some(&Some("2.0.0".to_owned())));
        let n1 = package_lock(
            r#"{"dependencies":{"a":{"version":"1.0.0","dependencies":{"b":{"version":"2.0.0"}}}}}"#,
        );
        assert_eq!(n1.len(), 2);
        assert!(package_lock("not json").is_empty());

        let r = requirements(
            "Django==4.2.1  # c\nfoo_bar>=1.0\n-r other.txt\n\nrequests[security]==2.0\n",
        );
        assert_eq!(find(&r, "django"), Some(&Some("4.2.1".to_owned())));
        assert_eq!(find(&r, "foo-bar"), Some(&None));
        assert_eq!(find(&r, "requests"), Some(&Some("2.0".to_owned())));
        assert_eq!(r.len(), 3);

        let p = pyproject(
            "[project]\ndependencies = [\n \"httpx==0.27.0\",\n \"rich>=13\",\n]\n[tool.poetry.dependencies]\npython = \"^3.11\"\nflask = \"2.0.1\"\nattrs = \"^23\"\n",
        );
        assert_eq!(find(&p, "httpx"), Some(&Some("0.27.0".to_owned())));
        assert_eq!(find(&p, "rich"), Some(&None));
        assert_eq!(find(&p, "flask"), Some(&Some("2.0.1".to_owned())));
        assert_eq!(find(&p, "attrs"), Some(&None));
        assert_eq!(find(&p, "python"), None);
    }
}
