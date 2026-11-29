//! Code that runs only on another operating system than the census ran on.
//!
//! A holder in a file that cannot be loaded on this system, or in a branch that a platform test
//! turns off, is never filled here: measuring it here finds nothing, and the cause is the
//! system, not the code. The census marks such a holder with `other_os` and the ranking leaves
//! it out of the queue (see `dla_core::rank::unranked`).
//!
//! Only signals that the interpreter or the compiler itself acts on are read:
//!
//! - hard, Python: an import statement that is a direct child of the module (not in `try`,
//!   `if` or a function) of a module that exists on one system only;
//! - hard, Go: a file name suffix `_windows.go`, `_linux.go`, `_darwin.go` (with an optional
//!   architecture after it) and a `//go:build` line that is false on this system;
//! - branch, Python: the declaration lies in an `if`, `elif` or `else` whose test is on
//!   `sys.platform`, `os.name` or `platform.system()`; `else` and `elif` take the inverse of
//!   the tests before them and nested tests intersect.
//!
//! - path and guard, Python: a directory or file name that is a platform id (`win32`, `darwin`,
//!   `macos`, `linux`) and a top-level `if` whose test is true on that system only and whose
//!   body imports a module: the file is for that system (the stubs of its `else` only let it load).
//!
//! A path word such as `win32` marks nothing by itself, a test the reader does not know turns
//! nothing off, and a system that is not Linux, macOS or Windows is never marked.

use std::collections::BTreeMap;

use dla_core::census::{CensusEntry, OtherOs};
use regex::Regex;

use crate::{
    ast::text,
    model::SourceFile,
    parse::{
        Lang, parse,
        tree_sitter::{Node, Point},
    },
};

const WIN: u8 = 1;
const LIN: u8 = 2;
const MAC: u8 = 4;
const ALL: u8 = WIN | LIN | MAC;

fn bit_of(host: &str) -> Option<u8> {
    match host {
        "windows" => Some(WIN),
        "linux" => Some(LIN),
        "macos" => Some(MAC),
        _ => None,
    }
}

fn names_of(set: u8) -> Vec<String> {
    [(WIN, "windows"), (LIN, "linux"), (MAC, "macos")]
        .iter()
        .filter(|(b, _)| set & b != 0)
        .map(|(_, n)| (*n).to_owned())
        .collect()
}

/// Marks the entries of `files` that the system this process runs on cannot run.
pub fn mark(entries: &mut [CensusEntry], files: &[SourceFile]) {
    mark_for(entries, files, std::env::consts::OS);
}

/// [`mark`] for the system `host` (`linux`, `macos`, `windows`; any other marks nothing).
pub fn mark_for(entries: &mut [CensusEntry], files: &[SourceFile], host: &str) {
    let Some(h) = bit_of(host) else {
        return;
    };
    let by_rel: BTreeMap<&str, &SourceFile> = files
        .iter()
        .filter(|f| matches!(f.lang, Lang::Python | Lang::Go))
        .map(|f| (f.rel.as_str(), f))
        .collect();
    let mut by_file: BTreeMap<&str, Vec<(usize, u32)>> = BTreeMap::new();
    for (i, e) in entries.iter().enumerate() {
        let Some((file, line)) = e.site.rsplit_once(':') else {
            continue;
        };
        if let (Some(f), Ok(line)) = (by_rel.get(file), line.parse::<u32>()) {
            by_file.entry(f.rel.as_str()).or_default().push((i, line));
        }
    }
    for (rel, sites) in by_file {
        let f = by_rel[rel];
        let whole = match f.lang {
            Lang::Python => python_file(f),
            _ => go_file(f),
        };
        for (i, line) in sites {
            // A whole-file signal that still runs here leaves the branch to be read.
            let found = match (&whole, f.lang) {
                (Some(w), _) if w.0 & h == 0 => Some(w.clone()),
                (_, Lang::Python) => python_branch(f, line),
                _ => None,
            };
            if let Some((only, signal)) = found
                && only & h == 0
            {
                entries[i].facts.other_os = Some(OtherOs {
                    only_on: if only == 0 {
                        vec!["another system".into()]
                    } else {
                        names_of(only)
                    },
                    host: host.to_owned(),
                    signal,
                });
            }
        }
    }
}

/// The systems that have the module, for the modules that exist on one kind of system only.
fn module_systems(m: &str) -> Option<u8> {
    match m {
        "msvcrt" | "winreg" | "_winapi" | "winsound" | "nt" | "msilib" => Some(WIN),
        "fcntl" | "termios" | "pwd" | "grp" | "resource" | "pty" | "tty" | "syslog" => {
            Some(LIN | MAC)
        }
        "_scproxy" => Some(MAC),
        _ => None,
    }
}

/// The signal that the whole Python file needs another system: an unguarded top-level import
/// of a module that exists there only.
fn python_file(f: &SourceFile) -> Option<(u8, String)> {
    let tree = parse(Lang::Python, &f.text).ok()?;
    let root = tree.root_node();
    let mut c = root.walk();
    for n in root.children(&mut c) {
        let mods: Vec<String> = match n.kind() {
            "import_statement" => {
                let mut w = n.walk();
                n.named_children(&mut w)
                    .filter_map(|x| match x.kind() {
                        "dotted_name" => Some(text(x, &f.text).to_owned()),
                        "aliased_import" => x
                            .child_by_field_name("name")
                            .map(|y| text(y, &f.text).to_owned()),
                        _ => None,
                    })
                    .collect()
            }
            "import_from_statement" => n
                .child_by_field_name("module_name")
                .filter(|m| m.kind() == "dotted_name")
                .map(|m| vec![text(m, &f.text).to_owned()])
                .unwrap_or_default(),
            _ => continue,
        };
        for m in mods {
            let root_name = m.split('.').next().unwrap_or("");
            if let Some(set) = module_systems(root_name) {
                return Some((
                    set,
                    format!("imports {root_name} at its top level in {}", f.rel),
                ));
            }
        }
    }
    path_and_guard(f, root)
}

/// The system a path segment names as a platform id. `windows`, `nt` and `posix` are left out:
/// they are words of other code too (a `windows` directory of a user interface).
fn path_system(seg: &str) -> Option<u8> {
    match seg {
        "win32" => Some(WIN),
        "darwin" | "macos" => Some(MAC),
        "linux" => Some(LIN),
        _ => None,
    }
}

/// Both signals agree: a directory or the file is named for one system, and a top-level `if`
/// that is true on that system only imports a module in its body.
fn path_and_guard(f: &SourceFile, root: Node<'_>) -> Option<(u8, String)> {
    let rel = f.rel.replace('\\', "/");
    let (seg, sys) = rel.split('/').find_map(|part| {
        let stem = part.strip_suffix(".py").unwrap_or(part);
        path_system(stem).map(|s| (stem.to_owned(), s))
    })?;
    let mut c = root.walk();
    for n in root.children(&mut c) {
        if n.kind() != "if_statement" {
            continue;
        }
        let Some(cond) = n.child_by_field_name("condition") else {
            continue;
        };
        let test = text(cond, &f.text);
        if eval_test(test) != Some(sys) {
            continue;
        }
        let Some(body) = n.child_by_field_name("consequence") else {
            continue;
        };
        let mut w = body.walk();
        let imports = body
            .named_children(&mut w)
            .any(|x| matches!(x.kind(), "import_statement" | "import_from_statement"));
        if imports {
            return Some((
                sys,
                format!(
                    "lives under {seg} and imports only under `if {}` in {}",
                    test.trim(),
                    f.rel
                ),
            ));
        }
    }
    None
}

/// The systems an `if` test is true on, when it is a test the reader knows.
fn eval_test(t: &str) -> Option<u8> {
    let t = unparen(t.trim());
    for (kw, union) in [(" or ", true), (" and ", false)] {
        let parts = split_top(t, kw);
        if parts.len() > 1 {
            let mut acc = if union { 0 } else { ALL };
            for p in parts {
                let s = eval_test(p)?;
                acc = if union { acc | s } else { acc & s };
            }
            return Some(acc);
        }
    }
    // `not` binds tighter than `and` and `or`: it takes the operand that follows it.
    if let Some(rest) = t.strip_prefix("not ") {
        return eval_test(rest).map(|s| ALL & !s);
    }
    static CMP: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    static STARTS: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    static IN: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let cmp = CMP.get_or_init(|| {
        Regex::new(
            r#"^(?:sys\.platform|os\.name|platform\.system\(\))\s*(==|!=)\s*['"]([\w-]+)['"]$"#,
        )
        .expect("static")
    });
    if let Some(c) = cmp.captures(t) {
        let s = system_of(&c[2])?;
        return Some(if &c[1] == "==" { s } else { ALL & !s });
    }
    let starts = STARTS.get_or_init(|| {
        Regex::new(r#"^sys\.platform\.startswith\(\s*['"]([\w-]+)['"]\s*\)$"#).expect("static")
    });
    if let Some(c) = starts.captures(t) {
        // `startswith(p)` is true on the systems whose platform name begins with `p`.
        let p = &c[1];
        let mut set = 0;
        for (name, bit) in [
            ("win32", WIN),
            ("cygwin", WIN),
            ("linux", LIN),
            ("darwin", MAC),
        ] {
            if p.len() >= 3 && name.starts_with(p) {
                set |= bit;
            }
        }
        return (set != 0).then_some(set);
    }
    let inn = IN.get_or_init(|| {
        Regex::new(
            r"^(?:sys\.platform|os\.name|platform\.system\(\))\s+(not\s+)?in\s*[(\[](.*)[)\]]$",
        )
        .expect("static")
    });
    if let Some(c) = inn.captures(t) {
        let mut acc = 0;
        for item in c[2].split(',').map(str::trim).filter(|s| !s.is_empty()) {
            acc |= system_of(item.trim_matches(['"', '\'']))?;
        }
        return Some(if c.get(1).is_some() { ALL & !acc } else { acc });
    }
    None
}

fn system_of(name: &str) -> Option<u8> {
    match name.to_ascii_lowercase().as_str() {
        // `cygwin` and `msys` are not native Windows: a test that names them is unknown, since
        // its inverse (`!=`, `not in`, an `else`) would run on native Windows.
        "win32" | "windows" | "nt" => Some(WIN),
        "linux" | "linux2" => Some(LIN),
        "darwin" | "macos" => Some(MAC),
        "posix" => Some(LIN | MAC),
        _ => None,
    }
}

fn unparen(mut t: &str) -> &str {
    while let Some(inner) = t.strip_prefix('(').and_then(|r| r.strip_suffix(')')) {
        // Only when the first bracket closes at the end.
        if !balanced(inner) {
            break;
        }
        t = inner.trim();
    }
    t
}

fn balanced(s: &str) -> bool {
    let mut d = 0i32;
    for c in s.chars() {
        match c {
            '(' | '[' => d += 1,
            ')' | ']' => d -= 1,
            _ => {}
        }
        if d < 0 {
            return false;
        }
    }
    d == 0
}

/// `t` cut at the top-level (outside brackets) occurrences of `kw`.
fn split_top<'a>(t: &'a str, kw: &str) -> Vec<&'a str> {
    let mut out = Vec::new();
    let (mut d, mut from) = (0i32, 0usize);
    let b = t.as_bytes();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'(' | b'[' => d += 1,
            b')' | b']' => d -= 1,
            _ if d == 0 && t[i..].starts_with(kw) => {
                out.push(&t[from..i]);
                i += kw.len();
                from = i;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    out.push(&t[from..]);
    out
}

/// The systems a Python declaration at `line` can run on, from the platform tests around it,
/// when they turn some system off.
fn python_branch(f: &SourceFile, line: u32) -> Option<(u8, String)> {
    static MARK: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let mark = MARK
        .get_or_init(|| Regex::new(r"sys\.platform|os\.name|platform\.system").expect("static"));
    if !mark.is_match(&f.text) {
        return None;
    }
    let tree = parse(Lang::Python, &f.text).ok()?;
    let row = usize::try_from(line.checked_sub(1)?).ok()?;
    let indent = f
        .text
        .lines()
        .nth(row)
        .map_or(0, |l| l.len() - l.trim_start().len());
    let p = Point::new(row, indent);
    let mut cur = tree.root_node().descendant_for_point_range(p, p)?;
    let mut allowed = ALL;
    let mut tests: Vec<String> = Vec::new();
    while let Some(parent) = cur.parent() {
        match (parent.kind(), cur.kind()) {
            ("if_statement" | "elif_clause", _)
                if parent.child_by_field_name("consequence") == Some(cur) =>
            {
                if let Some(c) = parent.child_by_field_name("condition") {
                    let t = text(c, &f.text);
                    if let Some(s) = eval_test(t) {
                        allowed &= s;
                        tests.push(t.trim().to_owned());
                    }
                }
            }
            ("if_statement", "elif_clause" | "else_clause") => {
                // The tests before this clause were all false.
                let mut earlier: Vec<Node<'_>> = Vec::new();
                if let Some(c) = parent.child_by_field_name("condition") {
                    earlier.push(c);
                }
                let mut w = parent.walk();
                for sib in parent.children_by_field_name("alternative", &mut w) {
                    if sib == cur {
                        break;
                    }
                    if let Some(c) = sib.child_by_field_name("condition") {
                        earlier.push(c);
                    }
                }
                for c in earlier {
                    let t = text(c, &f.text);
                    if let Some(s) = eval_test(t) {
                        allowed &= ALL & !s;
                        tests.push(format!("not ({})", t.trim()));
                    }
                }
            }
            _ => {}
        }
        cur = parent;
    }
    (allowed != ALL).then(|| {
        (
            allowed,
            format!("declared under {} in {}:{line}", tests.join(" and "), f.rel),
        )
    })
}

/// The signal that a whole Go file needs another system: its name or its build line.
fn go_file(f: &SourceFile) -> Option<(u8, String)> {
    let stem = f.rel.rsplit('/').next()?.strip_suffix(".go")?;
    let mut parts: Vec<&str> = stem.split('_').collect();
    if parts.len() > 1
        && matches!(
            parts[parts.len() - 1],
            "amd64"
                | "arm64"
                | "386"
                | "arm"
                | "riscv64"
                | "ppc64"
                | "ppc64le"
                | "s390x"
                | "wasm"
                | "mips"
                | "mipsle"
                | "mips64"
                | "mips64le"
                | "loong64"
        )
    {
        parts.pop();
    }
    if parts.len() > 1 {
        let os = parts[parts.len() - 1];
        let set = match os {
            "windows" => Some(WIN),
            "linux" => Some(LIN),
            "darwin" => Some(MAC),
            "freebsd" | "netbsd" | "openbsd" | "dragonfly" | "solaris" | "illumos" | "aix"
            | "plan9" | "js" | "wasip1" | "ios" | "android" => Some(0),
            _ => None,
        };
        if let Some(set) = set {
            return Some((set, format!("the file name ends in _{os}.go")));
        }
    }
    let line = f
        .text
        .lines()
        .take_while(|l| !l.trim_start().starts_with("package"))
        .find_map(|l| l.trim().strip_prefix("//go:build "))?;
    let mut set = 0;
    for h in [WIN, LIN, MAC] {
        if build_value(line, h) != Some(false) {
            set |= h;
        }
    }
    Some((set, format!("//go:build {}", line.trim())))
}

/// A `//go:build` expression on the system `h`; `None` for a tag the reader does not know.
fn build_value(expr: &str, h: u8) -> Option<bool> {
    let toks: Vec<String> = Regex::new(r"&&|\|\||!|\(|\)|[\w.]+")
        .expect("static")
        .find_iter(expr)
        .map(|m| m.as_str().to_owned())
        .collect();
    let mut at = 0;
    build_or(&toks, &mut at, h)
}

fn build_or(t: &[String], at: &mut usize, h: u8) -> Option<bool> {
    let mut v = build_and(t, at, h);
    while t.get(*at).is_some_and(|x| x == "||") {
        *at += 1;
        let r = build_and(t, at, h);
        v = match (v, r) {
            (Some(true), _) | (_, Some(true)) => Some(true),
            (Some(false), Some(false)) => Some(false),
            _ => None,
        };
    }
    v
}

fn build_and(t: &[String], at: &mut usize, h: u8) -> Option<bool> {
    let mut v = build_not(t, at, h);
    while t.get(*at).is_some_and(|x| x == "&&") {
        *at += 1;
        let r = build_not(t, at, h);
        v = match (v, r) {
            (Some(false), _) | (_, Some(false)) => Some(false),
            (Some(true), Some(true)) => Some(true),
            _ => None,
        };
    }
    v
}

fn build_not(t: &[String], at: &mut usize, h: u8) -> Option<bool> {
    let tok = t.get(*at)?;
    *at += 1;
    match tok.as_str() {
        "!" => build_not(t, at, h).map(|b| !b),
        "(" => {
            let v = build_or(t, at, h);
            if t.get(*at).is_some_and(|x| x == ")") {
                *at += 1;
            }
            v
        }
        "windows" => Some(h == WIN),
        "linux" => Some(h == LIN),
        "darwin" => Some(h == MAC),
        "unix" => Some(h != WIN),
        "freebsd" | "netbsd" | "openbsd" | "dragonfly" | "solaris" | "illumos" | "aix"
        | "plan9" | "js" | "wasip1" | "ios" | "android" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use dla_core::{census::HolderFacts, finding::Holder, finding::Region};

    use super::*;

    fn file(rel: &str, lang: Lang, text: &str) -> SourceFile {
        SourceFile {
            rel: rel.into(),
            text: text.into(),
            lang,
            is_test: false,
        }
    }

    fn entry(site: &str) -> CensusEntry {
        CensusEntry {
            kind: "module-global".into(),
            holder: Holder::StaticGlobal,
            region: Region::Heap,
            site: site.into(),
            owner: "pkg.x".into(),
            writers: Vec::new(),
            removers: Vec::new(),
            facts: HolderFacts::default(),
        }
    }

    /// The `other_os` of an entry at `site` after marking for `host`.
    fn mark_one(f: &SourceFile, line: u32, host: &str) -> Option<OtherOs> {
        let mut es = [entry(&format!("{}:{line}", f.rel))];
        mark_for(&mut es, std::slice::from_ref(f), host);
        es[0].facts.other_os.clone()
    }

    fn py(text: &str) -> SourceFile {
        file("src/pkg/win32/console.py", Lang::Python, text)
    }

    #[test]
    fn top_level_import_of_a_windows_module_marks_the_holder_on_linux() {
        let f = py("import os\nimport msvcrt\n_BUF = []\n");
        let m = mark_one(&f, 3, "linux").expect("marked");
        assert_eq!(m.only_on, ["windows"]);
        assert_eq!(m.host, "linux");
        assert!(
            m.signal.contains("msvcrt") && m.signal.contains("top level"),
            "{}",
            m.signal
        );
        // `from m import x` and an alias count as well; a dotted module is read by its root.
        for head in ["from msvcrt import getch\n", "import winreg as w\n"] {
            let f = py(&format!("{head}_BUF = []\n"));
            assert!(mark_one(&f, 2, "linux").is_some(), "{head}");
        }
        // Nothing marks the system the module exists on.
        assert!(mark_one(&f, 3, "windows").is_none());
    }

    #[test]
    fn a_guarded_import_is_not_foreign() {
        for body in [
            "try:\n    import msvcrt\nexcept ImportError:\n    msvcrt = None\n_BUF = []\n",
            "def getch():\n    import msvcrt\n    return msvcrt.getch()\n_BUF = []\n",
            "if TYPE_CHECKING:\n    import msvcrt\n_BUF = []\n",
        ] {
            let f = py(body);
            let line = u32::try_from(body.lines().count()).unwrap();
            assert!(mark_one(&f, line, "linux").is_none(), "{body}");
        }
    }

    #[test]
    fn branch_guard_and_its_else() {
        let src = "import sys\nif sys.platform == 'win32':\n    A = []\nelif sys.platform == 'darwin':\n    B = []\nelse:\n    C = []\nif sys.platform != 'win32':\n    D = []\nif os.name == 'nt' or sys.platform.startswith('cyg'):\n    E = []\nif not sys.platform.startswith('linux'):\n    F = []\nif sys.platform == 'win32':\n    if x:\n        G = []\n";
        let f = file("pkg/b.py", Lang::Python, src);
        let on = |line, host| mark_one(&f, line, host).is_some();
        // The `if` body is for windows only; the `elif` for macOS only; the `else` for the rest.
        assert!(on(3, "linux") && !on(3, "windows"));
        assert!(on(5, "linux") && on(5, "windows") && !on(5, "macos"));
        assert!(!on(7, "linux") && on(7, "windows") && on(7, "macos"));
        // `!=` is the inverse.
        assert!(!on(9, "linux") && on(9, "windows"));
        // `or` is a union, `not` an inverse.
        assert!(on(11, "linux") && !on(11, "windows"));
        assert!(!on(13, "windows") && on(13, "linux"));
        // Nested tests intersect: the inner test is unknown and turns nothing else off.
        assert!(on(16, "linux") && !on(16, "windows"));
    }

    #[test]
    fn not_takes_only_the_operand_that_follows_it() {
        // `(not A) or B` and `(not A) and B`, not `not (A or B)`.
        let src = "import sys\nif not sys.platform == 'win32' or sys.platform == 'linux':\n    A = []\nif not sys.platform == 'win32' and sys.platform != 'darwin':\n    B = []\nif not (sys.platform == 'win32' or sys.platform == 'linux'):\n    C = []\n";
        let f = file("pkg/n.py", Lang::Python, src);
        let on = |line, host| mark_one(&f, line, host).is_some();
        // Runs on linux and macOS.
        assert!(!on(3, "linux") && !on(3, "macos") && on(3, "windows"));
        // Runs on linux only.
        assert!(!on(5, "linux") && on(5, "macos") && on(5, "windows"));
        // A parenthesised group stays one operand: runs on macOS only.
        assert!(on(7, "linux") && !on(7, "macos") && on(7, "windows"));
    }

    #[test]
    fn cygwin_and_msys_are_not_native_windows() {
        // The inverse of a test on `cygwin` runs on native Windows, in `!=`, `not in` and `else`.
        let src = "import sys\nif sys.platform != 'cygwin':\n    A = []\nif sys.platform not in ('cygwin', 'msys'):\n    B = []\nif sys.platform == 'cygwin':\n    import ctypes\nelse:\n    C = []\n";
        let f = file("pkg/c.py", Lang::Python, src);
        for line in [3, 5, 9] {
            assert!(mark_one(&f, line, "windows").is_none(), "{line}");
        }
    }

    #[test]
    fn a_platform_branch_is_read_in_a_file_that_runs_here() {
        // `import fcntl` is for linux and macOS: it does not mark the file on linux, and the
        // branch for macOS in the same file still marks its holder there.
        let src =
            "import fcntl\nimport sys\n_ALL = []\nif sys.platform == 'darwin':\n    _MAC = []\n";
        let f = file("pkg/m.py", Lang::Python, src);
        let got = mark_one(&f, 5, "linux").expect("branch marked on linux");
        assert_eq!(got.only_on, ["macos"]);
        assert!(mark_one(&f, 3, "linux").is_none());
        assert!(mark_one(&f, 5, "macos").is_none());
        // A whole-file signal that excludes the host still wins.
        assert!(mark_one(&f, 3, "windows").is_some());
    }

    #[test]
    fn a_path_word_alone_is_not_enough() {
        // Portable code under `win32/` and a `windows` directory are not foreign.
        let f = file(
            "src/pkg/win32/util.py",
            Lang::Python,
            "import os\n_BUF = []\n",
        );
        assert!(mark_one(&f, 2, "linux").is_none());
        let f = file("ui/windows/main.py", Lang::Python, "_BUF = []\n");
        assert!(mark_one(&f, 1, "linux").is_none());
        // The same directory with a guarded foreign import is no signal either.
        let f = file(
            "src/pkg/win32/io.py",
            Lang::Python,
            "try:\n    import msvcrt\nexcept ImportError:\n    msvcrt = None\n_BUF = []\n",
        );
        assert!(mark_one(&f, 5, "linux").is_none());
    }

    #[test]
    fn a_platform_directory_with_a_guarded_import_for_that_system_marks_the_file() {
        let src = "import sys\nif sys.platform == 'win32':\n    import msvcrt\nelse:\n    msvcrt = None\n\n_BUF = []\n";
        let f = file("src/pkg/os/win32/util.py", Lang::Python, src);
        let got = mark_one(&f, 7, "linux").expect("marked on linux");
        assert_eq!(got.only_on, vec!["windows".to_owned()]);
        assert!(got.signal.contains("lives under win32"), "{}", got.signal);
        assert!(mark_one(&f, 7, "windows").is_none());
        // The file name is a path word too.
        let f = file(
            "src/pkg/darwin.py",
            Lang::Python,
            &src.replace("'win32'", "'darwin'"),
        );
        assert!(mark_one(&f, 7, "linux").is_some() && mark_one(&f, 7, "macos").is_none());
    }

    #[test]
    fn path_and_guard_must_name_the_same_system_and_the_guard_must_import() {
        // A guard for another system than the path names, a guard that only sets a value, a
        // `windows` directory (a word of user interfaces too) and a guard with no path word.
        let cases = [
            (
                "src/pkg/win32/util.py",
                "import sys\nif sys.platform == 'darwin':\n    import fcntl\n_BUF = []\n",
            ),
            (
                "src/pkg/win32/util.py",
                "import sys\nif sys.platform == 'win32':\n    SEP = '\\\\'\n_BUF = []\n",
            ),
            (
                "ui/windows/main.py",
                "import sys\nif sys.platform == 'win32':\n    import ctypes\n_BUF = []\n",
            ),
            (
                "pkg/util.py",
                "import sys\nif sys.platform == 'win32':\n    import ctypes\n_BUF = []\n",
            ),
        ];
        for (rel, src) in cases {
            let f = file(rel, Lang::Python, src);
            assert!(mark_one(&f, 4, "linux").is_none(), "{rel}: {src}");
        }
    }

    #[test]
    fn host_flips_the_answer() {
        let win = py("import msvcrt\n_BUF = []\n");
        let posix = file("pkg/p.py", Lang::Python, "import fcntl\n_BUF = []\n");
        assert!(mark_one(&win, 2, "linux").is_some());
        assert!(mark_one(&win, 2, "macos").is_some());
        assert!(mark_one(&win, 2, "windows").is_none());
        assert!(mark_one(&posix, 2, "windows").is_some());
        assert!(mark_one(&posix, 2, "linux").is_none());
        assert!(mark_one(&posix, 2, "macos").is_none());
        // A system that is none of the three is never marked.
        assert!(mark_one(&win, 2, "freebsd").is_none());
        assert_eq!(
            mark_one(&posix, 2, "windows").unwrap().only_on,
            ["linux", "macos"]
        );
    }

    #[test]
    fn an_unknown_condition_is_not_foreign() {
        let src = "import sys\nif IS_WINDOWS:\n    A = []\nif sys.platform == FOO:\n    B = []\nif sys.platform == 'beos':\n    C = []\nif sys.version_info >= (3, 9):\n    D = []\n";
        let f = file("pkg/u.py", Lang::Python, src);
        for line in [3, 5, 7, 9] {
            assert!(mark_one(&f, line, "linux").is_none(), "{line}");
        }
    }

    #[test]
    fn go_file_suffix_and_build_line() {
        let src = "package pkg\n\nvar cache = map[string]int{}\n";
        let name = |rel: &str| file(rel, Lang::Go, src);
        assert!(mark_one(&name("pkg/term_windows.go"), 3, "linux").is_some());
        assert!(mark_one(&name("pkg/term_windows_amd64.go"), 3, "linux").is_some());
        assert!(mark_one(&name("pkg/term_windows.go"), 3, "windows").is_none());
        assert!(mark_one(&name("pkg/term_linux.go"), 3, "windows").is_some());
        assert!(mark_one(&name("pkg/term_darwin.go"), 3, "macos").is_none());
        assert!(mark_one(&name("pkg/term.go"), 3, "linux").is_none());
        // A name that only ends in a system word as a whole is a plain name.
        assert!(mark_one(&name("pkg/windows.go"), 3, "linux").is_none());
        let tag = |expr: &str| {
            file(
                "pkg/t.go",
                Lang::Go,
                &format!("//go:build {expr}\n\npackage pkg\n\nvar cache = map[string]int{{}}\n"),
            )
        };
        let on = |expr: &str, host| mark_one(&tag(expr), 5, host).is_some();
        assert!(on("windows", "linux") && !on("windows", "windows"));
        assert!(!on("linux || darwin", "macos") && on("linux || darwin", "windows"));
        assert!(on("!linux", "linux") && !on("!linux", "windows"));
        assert!(on("unix && !darwin", "windows") && on("unix && !darwin", "macos"));
        // A tag the reader does not know turns nothing off.
        assert!(!on("cgo", "linux") && !on("windows && cgo", "windows"));
        assert!(on("windows && cgo", "linux"));
        assert!(!on("linux || cgo", "windows"));
        let m = mark_one(&tag("windows"), 5, "linux").unwrap();
        assert_eq!(m.only_on, ["windows"]);
    }
}
