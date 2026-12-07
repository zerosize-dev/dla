//! The targets of a harness: what `dla harness gen` prints for each finding a harness was
//! generated to reach, and the comment block it writes at the top of the driver.

use std::{
    fs,
    path::{Path, PathBuf},
};

use dla_census::parse::{
    Lang, parse,
    tree_sitter::{Node, Point},
};
use dla_core::{
    FindingId, Ledger,
    evidence::EvidenceKind,
    features::FeatureGap,
    harness::{ProbeSpec, ProbeTarget},
    toolctx::ToolCtx,
};
use serde_json::{Value, json};

use super::probes::{Asked, python_module};

/// How many writers and removers a target lists.
const SHOWN_SITES: usize = 3;

/// Node kinds that are a function or method.
const FUNCTIONS: &[&str] = &[
    "function_declaration",
    "method_declaration",
    "function_definition",
    "function_item",
    "method_definition",
    "constructor_declaration",
    "function_expression",
    "generator_function_declaration",
];

/// Node kinds that are a class-like body.
const CLASSES: &[&str] = &[
    "class_declaration",
    "class_definition",
    "class_specifier",
    "struct_specifier",
    "impl_item",
    "interface_declaration",
    "object_declaration",
];

/// What the generator prints about one target.
#[derive(Debug, Clone)]
pub struct Target {
    /// The finding.
    pub id: FindingId,
    /// `file:line`.
    pub site: String,
    /// Holder kind (`static/global`, `container-field`, ...) or the census kind.
    pub holder: String,
    /// The census kind (`cache-decorator`, ...), which picks the instruction.
    pub kind: String,
    /// The owner of the holder.
    pub owner: String,
    /// The rule's message, when a detector raised the finding.
    pub message: Option<String>,
    /// Up to three writers as `file:line (function)`, and how many there are.
    pub writers: (Vec<String>, usize),
    /// Up to three removers.
    pub removers: (Vec<String>, usize),
    /// What the probe reads; `None`: no probe.
    pub probe: Option<String>,
    /// One line of instruction by holder kind.
    pub instruction: String,
    /// One line when the key of the holder is the object a caller passes: what makes a
    /// fresh one in the driver's language (`None` when the census does not say so).
    pub key_note: Option<String>,
    /// `--next` added this target because it holds state of the same owner as this earlier
    /// target.
    pub sibling_of: Option<FindingId>,
    /// What an entry-path harness adds: the callers chain and where the key comes from.
    pub entry: Option<Entry>,
    /// Rust: the crate features that gate the module of the site (`#[cfg(feature = "x")]` on a
    /// `mod` declaration), read by [`feature_gate`]; `None` when no declaration gates it.
    pub feature_gate: Option<FeatureGate>,
    /// Rust: the features of the crate with gated sites (`#[cfg(feature = "x")]` inside
    /// functions and on items) that this harness build leaves off, set by
    /// [`add_feature_gaps`](super::feature_sites::add_feature_gaps).
    pub feature_gaps: Vec<FeatureGap>,
    /// Rust: the command that generates the harness again with those features on.
    pub feature_command: String,
    /// The lines of the block for the writer lines that did not run in an earlier harness, set by
    /// [`add_writer_gaps`]: what the unit must do, then per line its text, its count and the
    /// lines above it that decide whether it runs. Empty for a target none was missed for.
    pub writer_gap: Vec<String>,
    /// The harness whose run read the target `writer_not_executed` (empty when none did).
    pub writer_gap_in: String,
    /// The set-up hold of the target ([`dla_core::queue::setup_hold_sentence`]) with the set-up
    /// function of the skeleton it points at: the first line under the target's own, so it is
    /// read before anything else. Empty when no earlier harness held it.
    pub setup_hold: String,
    /// The holder is kept per thread (see `dla_core::census::HolderFacts::thread_keyed`): it
    /// grows with the number of distinct threads or thread lifetimes the units come from.
    pub thread_keyed: bool,
    /// The first site (`file:line`) that adds to the holder; empty when the census reads none.
    pub adder: String,
    /// The lines under the target about the endings of an object's life that skip a remover,
    /// set by [`add_ways_out`]: `skipped: ...`, `ends without a remover: ...` and
    /// `adder runs when: ...`, in that order, without indentation. Empty for a target none was
    /// computed for.
    pub ways_out: Vec<String>,
}

/// The crate features a Rust site lies behind, and whether the driver build enables them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeatureGate {
    /// The features named by the `#[cfg(feature = "..")]` attributes of the `mod` declarations
    /// from the crate root down to the site's module.
    pub features: Vec<String>,
    /// Every one of them is among the features the harness is built with.
    pub enabled: bool,
}

impl FeatureGate {
    /// `behind feature x: generate with --features x`, or what the build already does.
    pub fn text(&self) -> String {
        let list = self.features.join(",");
        let plural = if self.features.len() > 1 {
            "features"
        } else {
            "feature"
        };
        if self.enabled {
            format!(
                "behind {plural} {}: the driver is built with --features {list}",
                self.features.join(", ")
            )
        } else {
            format!(
                "behind {plural} {}: generate with --features {list} (this harness is built without {})",
                self.features.join(", "),
                if self.features.len() > 1 {
                    "them"
                } else {
                    "it"
                }
            )
        }
    }
}

/// The features that gate the module a Rust file belongs to, read with a plain line scan of
/// the `mod` declarations from the file up to the crate root (`lib.rs`, `main.rs`): a
/// `#[cfg(feature = "x")]` attribute on the line or lines right above `mod name;` names `x`,
/// and so does a declaration inside `cfg_x! { .. }` when the crate defines that macro with
/// `macro_rules!` and a `feature = "x"` attribute in its body (the habit of crates that wrap
/// their gated items). `file` is project-relative.
///
/// It does not see: a module declared with `#[path = ".."]`, in another macro or inline
/// (`mod name { .. }`), a gate on the item itself instead of its module, `cfg_attr`, a `not(..)`
/// gate (skipped, not read as a requirement), a target-specific or platform gate, and a feature
/// another feature turns on. For `any(a, b)` it names the first, which is enough to enable.
pub fn feature_gate(project: &Path, file: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let mut current = Path::new(file).to_path_buf();
    for _ in 0..12 {
        let stem = current
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_owned();
        if stem == "lib" || stem == "main" {
            break;
        }
        let dir = current.parent().map(Path::to_path_buf).unwrap_or_default();
        let (name, decl_dir) = if stem == "mod" {
            (
                dir.file_name().and_then(|s| s.to_str()).map(str::to_owned),
                dir.parent().map(Path::to_path_buf).unwrap_or_default(),
            )
        } else {
            (Some(stem), dir.clone())
        };
        let Some(name) = name else { break };
        // Where `mod name;` can be written: the file of the directory that holds the module.
        let mut parents: Vec<PathBuf> = ["lib.rs", "main.rs", "mod.rs"]
            .iter()
            .map(|f| decl_dir.join(f))
            .collect();
        if let (Some(dn), Some(up)) = (
            decl_dir.file_name().and_then(|s| s.to_str()),
            decl_dir.parent(),
        ) {
            parents.push(up.join(format!("{dn}.rs")));
        }
        let root = crate_root(project, &current);
        let macro_features = |m: &str| -> Vec<String> {
            root.as_deref()
                .map(|r| macro_features(project, r, m))
                .unwrap_or_default()
        };
        let mut next = None;
        for p in parents {
            let Ok(text) = fs::read_to_string(project.join(&p)) else {
                continue;
            };
            if let Some(features) = mod_gate(&text, &name, &macro_features) {
                for f in features {
                    if !found.contains(&f) {
                        found.push(f);
                    }
                }
                next = Some(p);
                break;
            }
        }
        let Some(p) = next else { break };
        current = p;
    }
    found.sort();
    found
}

/// The directory of the nearest `lib.rs` or `main.rs` at or above `file`'s directory.
fn crate_root(project: &Path, file: &Path) -> Option<PathBuf> {
    let mut dir = file.parent()?.to_path_buf();
    loop {
        if project.join(&dir).join("lib.rs").is_file()
            || project.join(&dir).join("main.rs").is_file()
        {
            return Some(dir);
        }
        if !dir.pop() {
            return None;
        }
    }
}

/// The features a `cfg_x!` macro gates its items with: the first feature of each `#[cfg(..)]`
/// attribute in the body of `macro_rules! cfg_x`, found in the `.rs` files under `root`.
fn macro_features(project: &Path, root: &Path, name: &str) -> Vec<String> {
    let def = regex::Regex::new(&format!(r"macro_rules!\s+{}\b", regex::escape(name)));
    let (Ok(def), Ok(feature)) = (def, regex::Regex::new(r#"feature\s*=\s*"([^"]+)""#)) else {
        return Vec::new();
    };
    let mut stack = vec![project.join(root)];
    let mut seen = 0;
    while let Some(d) = stack.pop() {
        let Ok(rd) = fs::read_dir(&d) else { continue };
        for e in rd.filter_map(Result::ok) {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
                continue;
            }
            seen += 1;
            if seen > 500 || p.extension().and_then(|x| x.to_str()) != Some("rs") {
                continue;
            }
            let Ok(text) = fs::read_to_string(&p) else {
                continue;
            };
            let Some(at) = def.find(&text) else { continue };
            let mut out: Vec<String> = Vec::new();
            // The body of the macro: from its first `{` to the brace that closes it.
            let (mut depth, mut started) = (0i32, false);
            for line in text[at.end()..].lines().take(40) {
                let t = line.trim();
                if t.starts_with("#[cfg(") && !t.contains("not(") {
                    out.extend(feature.captures_iter(t).take(1).map(|c| c[1].to_owned()));
                }
                depth += i32::try_from(t.matches('{').count()).unwrap_or(0)
                    - i32::try_from(t.matches('}').count()).unwrap_or(0);
                started |= t.contains('{');
                if started && depth <= 0 {
                    break;
                }
            }
            out.dedup();
            return out;
        }
    }
    Vec::new()
}

/// The features of the `cfg` attributes right above `mod <name>;` in `text`, and of the
/// `cfg_x! { .. }` blocks around it (`macro_features` gives the features of a macro); `None`
/// when no such declaration is in it.
fn mod_gate(
    text: &str,
    name: &str,
    macro_features: &dyn Fn(&str) -> Vec<String>,
) -> Option<Vec<String>> {
    let decl = regex::Regex::new(&format!(
        r"^\s*(pub(\([^)]*\))?\s+)?mod\s+{}\s*;",
        regex::escape(name)
    ))
    .ok()?;
    let feature = regex::Regex::new(r#"feature\s*=\s*"([^"]+)""#).ok()?;
    let open = regex::Regex::new(r"^\s*(cfg_[a-z0-9_]+)!\s*\{").ok()?;
    let mut attrs: Vec<&str> = Vec::new();
    // `(brace depth after the opening line, macro name)` of the `cfg_x! {` blocks around.
    let mut blocks: Vec<(i32, String)> = Vec::new();
    let mut depth = 0i32;
    for line in text.lines() {
        let t = line.trim();
        let delta = i32::try_from(t.matches('{').count()).unwrap_or(0)
            - i32::try_from(t.matches('}').count()).unwrap_or(0);
        if let Some(c) = open.captures(line) {
            depth += delta;
            blocks.push((depth, c[1].to_owned()));
            attrs.clear();
            continue;
        }
        if t.starts_with("#[") {
            attrs.push(t);
            continue;
        }
        if t.starts_with("//") || t.is_empty() {
            continue;
        }
        if decl.is_match(line) {
            let mut out = Vec::new();
            for a in &attrs {
                if a.starts_with("#[cfg(") && !a.contains("not(") {
                    // `any(a, b)`: one is enough, the first is named; `all(..)`: every one.
                    let take = if a.contains("any(") { 1 } else { usize::MAX };
                    out.extend(feature.captures_iter(a).take(take).map(|c| c[1].to_owned()));
                }
            }
            for (_, m) in &blocks {
                out.extend(macro_features(m));
            }
            return Some(out);
        }
        attrs.clear();
        depth += delta;
        while blocks.last().is_some_and(|(d, _)| depth < *d) {
            blocks.pop();
        }
    }
    None
}

/// Sets the feature gate of each Rust target from the module of its site; `enabled` are the
/// features the harness build has.
pub fn add_feature_gates(project: &Path, targets: &mut [Target], enabled: &[String]) {
    for t in targets {
        let file = t.site.rsplit_once(':').map_or(t.site.as_str(), |(f, _)| f);
        if !file.ends_with(".rs") {
            continue;
        }
        let features = feature_gate(project, file);
        if !features.is_empty() {
            let on = features.iter().all(|f| enabled.contains(f));
            t.feature_gate = Some(FeatureGate {
                features,
                enabled: on,
            });
        }
    }
}

/// The `_attention` lines of `dla harness gen` for a Rust harness: one per feature that the build
/// leaves off and that has gated sites in the file of a target or in the crate's entry files
/// (`lib.rs`, `main.rs`). A line is short (the output bound cuts a longer one) and sends the
/// reader to the `regenerate` key, which holds the command whole.
pub fn feature_attention(targets: &[Target]) -> Vec<String> {
    let mut by_feature: std::collections::BTreeMap<String, (usize, FeatureGap)> =
        std::collections::BTreeMap::new();
    for t in targets {
        for g in t
            .gated_sites()
            .into_iter()
            .filter(|g| g.in_file > 0 || g.in_entry > 0)
        {
            by_feature
                .entry(g.feature.clone())
                .and_modify(|(n, _)| *n += 1)
                .or_insert((1, g));
        }
    }
    by_feature
        .into_iter()
        .map(|(f, (n, g))| {
            format!(
                "feature {f} is {}: {n} target{} ha{} code behind it (gated sites in the crate: {}); run the command under regenerate",
                if g.default_on {
                    "off in this build"
                } else {
                    "off by default"
                },
                if n == 1 { "" } else { "s" },
                if n == 1 { "s" } else { "ve" },
                g.in_crate
            )
        })
        .collect()
}

/// What `dla harness gen --entry` says about a target besides what every harness says.
#[derive(Debug, Clone, Default)]
pub struct Entry {
    /// The writer functions the callers chains start from (`Class.method`).
    pub writer_functions: Vec<String>,
    /// The lines of the callers chains and the key provenance, in the block.
    pub lines: Vec<String>,
}

/// The name of the function (`Class.method`) that encloses `file:line`, when the file parses.
fn enclosing_name(project: &Path, site: &str) -> Option<String> {
    let (file, line) = site.rsplit_once(':')?;
    let line: usize = line.trim().parse().ok()?;
    let lang = Lang::from_path(Path::new(file))?;
    let src = fs::read_to_string(project.join(file)).ok()?;
    let tree = parse(lang, &src).ok()?;
    let row = line.checked_sub(1)?;
    let text = src.lines().nth(row)?;
    let indent = text.len() - text.trim_start().len();
    // The range ends where the line does: a range that reaches past the end of the last
    // line of a function is not inside it.
    let mut node: Option<Node<'_>> = tree.root_node().descendant_for_point_range(
        Point {
            row,
            column: indent,
        },
        Point {
            row,
            column: text.trim_end().len().max(indent),
        },
    );
    let name_of = |n: Node<'_>| {
        n.child_by_field_name("name")
            .and_then(|c| c.utf8_text(src.as_bytes()).ok())
            .map(str::to_owned)
    };
    let mut func = None;
    while let Some(n) = node {
        if func.is_none() && FUNCTIONS.contains(&n.kind()) {
            func = name_of(n);
        } else if func.is_some() && CLASSES.contains(&n.kind()) {
            return name_of(n).map(|c| format!("{c}.{}", func.unwrap_or_default()));
        }
        node = n.parent();
    }
    func
}

fn sites(project: &Path, list: &[String]) -> (Vec<String>, usize) {
    let shown = list
        .iter()
        .take(SHOWN_SITES)
        .map(|s| match enclosing_name(project, s) {
            Some(f) => format!("{s} ({f})"),
            None => s.clone(),
        })
        .collect();
    (shown, list.len())
}

/// The message of the rule that raised the finding, from the static-hit evidence it cites
/// (the raw sweep file holds every hit).
fn rule_message(ctx: &ToolCtx, ledger: &Ledger, id: &FindingId) -> Option<String> {
    let f = ledger.finding(id)?;
    let site = f.site.as_deref()?;
    let (file, line) = site.rsplit_once(':')?;
    let line: u64 = line.parse().ok()?;
    for e in f.supports.iter().filter_map(|e| ledger.evidence_by_id(e)) {
        if e.kind != EvidenceKind::StaticHit {
            continue;
        }
        let Some(raw) = &e.raw else { continue };
        let Ok(text) = fs::read_to_string(ctx.run_dir.join(raw)) else {
            continue;
        };
        let Ok(doc) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        let hit = doc.get("hits").and_then(Value::as_array).and_then(|hits| {
            hits.iter().find(|h| {
                h.get("file").and_then(Value::as_str) == Some(file)
                    && h.get("line").and_then(Value::as_u64) == Some(line)
            })
        });
        if let Some(m) = hit.and_then(|h| h.get("message")).and_then(Value::as_str) {
            return Some(m.trim().to_owned());
        }
    }
    None
}

/// What the probe of a target reads, from the harness's probes.
fn probe_text(project: &Path, a: &Asked, probes: &[ProbeSpec]) -> Option<String> {
    let file = a.site.rsplit_once(':').map_or(a.site.as_str(), |(f, _)| f);
    let module = python_module(project, file);
    let own = probes
        .iter()
        .find(|p| p.finding.as_ref() == Some(&a.id))
        .or_else(|| {
            // A module probe that stands for several candidates carries no finding.
            probes.iter().find(|p| match &p.target {
                ProbeTarget::PyModule { module: m } => *m == module,
                ProbeTarget::NodeModule { file: f } => f == file,
                ProbeTarget::JvmClass { class } => a.owner.starts_with(&format!("{class}.")),
                _ => false,
            })
        })?;
    Some(match &own.target {
        ProbeTarget::PyGlobal { module, name } => {
            format!("size of {module}.{name} (cache_info().currsize or len)")
        }
        ProbeTarget::PyAttr { module, qualname } => {
            let mut text = format!("size of {module}.{qualname} (cache_info().currsize or len)");
            // A dotted name may be a field the class does not hold as a value: say what is read then.
            if let Some((_, class, _)) = own.target.instance_shape() {
                let short = class.rsplit('.').next().unwrap_or(class);
                text.push_str(&format!(
                    "; when the class does not hold that name as a value (a field its base class or decorator moved to the instances), the probe reads the field from the live instances of the class instead: keep one live instance of {short} until the last checkpoint"
                ));
            }
            text
        }
        ProbeTarget::PyInstance {
            module,
            qualname,
            attr,
        } => format!(
            "attribute {attr} of the live instances of {module}.{qualname}, summed over them at each checkpoint (the probe finds the instances itself and runs no project code): keep one live instance of {qualname} until the last checkpoint, built in setup or kept in the state the units share; if the project's tests make this object by connecting two ends, build the pair the same way in setup and send requests through it (references/python.md, Connected pairs)"
        ),
        ProbeTarget::PyModule { module } => {
            format!("size and reachable memory of the containers in module {module}")
        }
        ProbeTarget::NodeModule { file } => format!("the top-level bindings of {file}"),
        ProbeTarget::NodeBinding { file, name } => format!("{name} in {file}"),
        ProbeTarget::JvmStatic { class, field } => format!("static field {class}.{field}"),
        ProbeTarget::JvmClass { class } => format!("the static fields of {class}"),
        ProbeTarget::JvmInstance { class, field } => format!(
            "instance field {class}.{field}, read on the live instances of {class} that a walk finds from the static fields of the project's classes, the thread-local values and this class's fields: keep the object that owns it in a static field of this class"
        ),
        ProbeTarget::DotnetStatic { type_name, field } => {
            format!(
                "static field {type_name}.{field}, read by reflection (its size, count or length)"
            )
        }
        ProbeTarget::DotnetClass { type_name } => {
            format!("the static fields of {type_name}, read by reflection")
        }
        ProbeTarget::DotnetInstance { type_name } => format!(
            "instance fields of {type_name}: not read by a probe (not supported for dotnet: instance probes need a heap walk; use the heap capture)"
        ),
        ProbeTarget::GoVar { package_dir, name } => {
            format!("package variable {package_dir}.{name}")
        }
        ProbeTarget::GoField {
            package_dir,
            type_name,
            field,
        } => format!(
            "length of field {field} of {type_name} (package {package_dir}), read by reflection from the objects you pass to dlaTrack: in dlaSetup write dlaTrack(<the {type_name} your setup built>)"
        ),
    })
}

/// The instruction line for a holder kind.
fn instruction(kind: &str, holder: &str, owner: &str, site: &str) -> String {
    if kind == "cache-decorator" {
        return format!(
            "call {} with arguments that differ for every unit (derive them from key)",
            if owner.is_empty() { site } else { owner }
        );
    }
    match holder {
        "static/global" | "container-field" => {
            "make every unit reach a writer so that it adds an entry whose key derives from the unit's key".to_owned()
        }
        "registration-table" => {
            "register through the public API once per unit, and release only what a normal caller of that API releases".to_owned()
        }
        _ => format!("make every unit run the code at {site}"),
    }
}

/// Added to the instruction of a registration on an object handed in from outside (a parameter,
/// a callback argument): it grows only when the object outlives the call.
pub const OUTER_RECEIVER: &str = "; the object registered on comes from outside the function, so the count grows only when the same object is used again: make the units share it the way a long-lived caller does (a reused connection, a pooled or shared object) and do not shorten its life (no per-unit close of it, no timeouts that defeat the reuse)";

/// What a target says when the census reads every writer of the holder as a start-up
/// registration (an initialiser, or called from one): calling the writer with new names grows
/// it and shows nothing about a caller.
const STARTUP_WRITERS: &str = " The census reads every writer of this holder as a start-up registration: reach the holder through a run-time entry (a request, a message, a connection), not by calling the registration function with new names.";

/// The general line printed once after the targets.
pub const GENERAL: &str = "use the project's public API the way a caller would; in fresh mode a unit must never reuse an earlier unit's key";

/// The line printed once in every driver block that is not an entry-path block, after the
/// targets: a unit that only takes paths that reach a remover adds and removes and shows no
/// growth, so some units must end the life of an object another way. The lines under a target
/// ([`add_ways_out`]) name such places.
pub const WAYS_OUT: &str = "a unit covers the life of the objects it touches (create, derive, use, end), and a unit that only takes paths that reach a remover adds and removes and shows no growth: in some units end the life another way (an error or refusal, a timeout, a cancel, an early return, a peer that goes away, an optional set-up step left out; the skipped, ends without a remover and adder runs when lines under a target name such places), chosen by key";

/// What a target line says when its key comes from the caller: the explanation itself is
/// printed once at the top of the block.
const KEY_POINTER: &str = "the key comes from the caller (a parameter of the writer): see \"Key objects\" above the targets";

/// The line of a target whose key comes from the caller (the census says the key of an insert
/// at the holder derives from a parameter): the holder grows only when each unit passes a key
/// it has not seen. A key compared by value is built from the unit's key; one compared by
/// identity must be a fresh object, and the line says what makes one in the driver's language.
pub fn key_note(
    rt: dla_core::runtime::Runtime,
    facts: &dla_core::census::HolderFacts,
) -> Option<String> {
    use dla_core::runtime::Runtime;
    if !facts.key_from_caller() {
        return None;
    }
    let fresh = match rt {
        Runtime::Jvm => {
            "`new`, or a lambda that captures a local of the unit; a method reference or a lambda that captures nothing is ONE object per call site for the whole run. If the library rejects those (it reads the structure of the object), make one with the platform's own factory, for example a serializable lambda created per unit with `LambdaMetafactory.altMetafactory`"
        }
        Runtime::Node | Runtime::Python => {
            "a function or object literal evaluated inside the unit is new each time; a module-level function or object is ONE object for the whole run"
        }
        Runtime::Go => {
            "a new pointer, or a value built from the key; a package-level func value is ONE object for the whole run"
        }
        Runtime::Rust => {
            "a new allocation per unit when the key is a pointer or an id taken from one; a `static` is ONE for the whole run"
        }
        Runtime::Native => "a new object allocated per unit, not one shared object",
        Runtime::Dotnet => {
            "`new`, or a lambda that captures a local of the unit; a static lambda or a method group is ONE object (one delegate) for the whole run"
        }
    };
    Some(format!(
        "the key comes from the caller (a parameter of the writer): the holder grows only when each unit passes a key it has not seen. A key compared by value (a string, a number, a value type): build it from the unit's key. A key compared by identity (a function, a lambda, a listener, a class, an object without its own equality) must be a fresh object per unit: {fresh}"
    ))
}

/// The class of a field path (`pkg.s.Sink._rows` is `Sink`): the last segment of the path without
/// its last segment; the whole path when it has no dot.
fn owner_class(owner: &str) -> &str {
    let class = owner.rsplit_once('.').map_or(owner, |(class, _)| class);
    class.rsplit('.').next().unwrap_or(class)
}

/// What a target whose holder is a field of a class the project's callers build is told: nothing
/// in the project builds the class at start-up, so the driver must build one the way a caller
/// does and keep it.
pub fn ordinary_owner_text(owner: &str) -> String {
    format!(
        "; instances of {} are built by the project's callers: build one in setup the way a caller does (its public constructor or factory, as the project's tests do), keep it for the whole run, and call the public method that reaches the writer with a new argument every unit",
        owner_class(owner)
    )
}

/// Describes every declared target of a harness.
pub fn describe(
    ctx: &ToolCtx,
    ledger: &Ledger,
    asked: &[Asked],
    probes: &[ProbeSpec],
    siblings: &std::collections::BTreeMap<FindingId, FindingId>,
    rt: dla_core::runtime::Runtime,
) -> Vec<Target> {
    asked
        .iter()
        .map(|a| {
            let f = ledger.finding(&a.id);
            let ann = ledger.annotation(&a.id);
            let holder = f
                .and_then(|f| f.holder)
                .map_or_else(|| a.kind.clone(), |h| h.to_string());
            let writers = ann.map_or_else(Vec::new, |a| a.writers.clone());
            let removers = ann.map_or_else(Vec::new, |a| a.removers.clone());
            let owner = f
                .and_then(|f| f.owner.clone())
                .filter(|o| !o.is_empty())
                .unwrap_or_else(|| a.owner.clone());
            Target {
                id: a.id.clone(),
                site: a.site.clone(),
                holder: holder.clone(),
                kind: a.kind.clone(),
                owner: owner.clone(),
                message: rule_message(ctx, ledger, &a.id),
                writers: sites(&ctx.project, &writers),
                removers: sites(&ctx.project, &removers),
                probe: probe_text(&ctx.project, a, probes),
                key_note: ann.and_then(|a| key_note(rt, &a.facts)),
                instruction: {
                    let mut text = instruction(&a.kind, &holder, &owner, &a.site);
                    if holder == "registration-table"
                        && ann.is_some_and(|a| {
                            a.facts.receiver == Some(dla_core::census::Receiver::Outer)
                        })
                    {
                        text.push_str(OUTER_RECEIVER);
                    }
                    if ann.is_some_and(|a| {
                        !a.facts.writer_sites.is_empty()
                            && a.facts.writer_sites.iter().all(|s| s.startup || s.init)
                    }) {
                        text.push_str(STARTUP_WRITERS);
                    }
                    if ann.is_some_and(|a| a.facts.owner_ordinary) {
                        text.push_str(&ordinary_owner_text(&owner));
                    }
                    text
                },
                sibling_of: siblings.get(&a.id).cloned(),
                entry: None,
                feature_gate: None,
                feature_gaps: Vec::new(),
                feature_command: String::new(),
                writer_gap: Vec::new(),
                writer_gap_in: String::new(),
                setup_hold: String::new(),
                thread_keyed: dla_core::census::thread_keyed(
                    f.and_then(|f| f.holder),
                    ann.map(|a| &a.facts),
                ),
                adder: ann
                    .and_then(|a| a.adding_writers().into_iter().next())
                    .unwrap_or_default(),
                ways_out: Vec::new(),
            }
        })
        .collect()
}

/// Adds, for each target that an earlier harness read `writer_not_executed` (its function ran
/// and the lines that add to its holder did not), the lines of the block that say which lines
/// did not run, how often they ran, and what above them decides whether they run. `misses` are
/// those earlier reads by finding.
pub fn add_writer_gaps(
    project: &Path,
    rt: dla_core::runtime::Runtime,
    targets: &mut [Target],
    misses: &std::collections::BTreeMap<FindingId, dla_core::queue::Miss>,
    holds: &std::collections::BTreeMap<FindingId, Vec<String>>,
) {
    for t in targets {
        let Some(m) = misses
            .get(&t.id)
            .filter(|m| m.verdict == dla_core::trend::Verdict::WriterNotExecuted)
        else {
            continue;
        };
        t.writer_gap_in = m.harness.clone();
        let mut lines = vec![format!(
            "the function ran in {} and the lines that add to the holder did not: {}",
            m.harness,
            dla_census::guards::INTRO
        )];
        for w in &m.writers {
            lines.extend(dla_census::guards::writer_lines(
                project, &w.file, w.line, w.count,
            ));
        }
        // Drivers with one set-up missed the lines: the unit alone cannot open a guard whose
        // state the set-up fixes.
        if let Some(harnesses) = holds.get(&t.id) {
            let guard = lines
                .iter()
                .find_map(|l| l.trim_start().strip_prefix("above it, "));
            // The first line of the target says what to change and where: the set-up function of
            // this runtime's skeleton (the `DLA-HOOK setup` marker), not the unit.
            let first = format!(
                "{} (the set-up function of this skeleton: {}, under the `DLA-HOOK setup` marker)",
                dla_core::queue::setup_hold_sentence(&t.id, harnesses, guard),
                setup_hook(rt)
            );
            t.setup_hold = first;
        }
        t.writer_gap = lines;
    }
}

/// The set-up function of the driver skeleton of `rt`, as its `DLA-HOOK setup` marker sits in it.
pub fn setup_hook(rt: dla_core::runtime::Runtime) -> &'static str {
    use dla_core::runtime::Runtime;
    match rt {
        Runtime::Python => "`def setup()` in dla_harness.py",
        Runtime::Node => "`async function setup()` in dla-harness.cjs",
        Runtime::Jvm => "`static void setup()` in DlaHarness.java",
        Runtime::Go => "`func dlaSetup()` in zz_dla_driver_test.go",
        Runtime::Rust => "`fn setup() -> State` in dla_harness.rs",
        Runtime::Native => "`static void setup(void)` in dla_harness.c",
        Runtime::Dotnet => "`static void Setup()` in DlaHarness.cs",
    }
}

/// How many targets of a block get the ways-out lines.
const WAYS_OUT_TARGETS: usize = 8;
/// The most remover sites read for `skipped:` and for the names of the removers.
const WAYS_OUT_REMOVERS: usize = 3;
/// The most `skipped:` lines of a target.
const MAX_SKIPPED: usize = 2;
/// The most `ends without a remover:` lines of a target.
const MAX_ENDS: usize = 3;
/// The most `adder runs when:` lines of a target.
const MAX_ADDER_GUARDS: usize = 2;
/// How many calls deep a function is followed to a remover.
const REACH_DEPTH: usize = 3;

/// `file`, `line` of a site written `file:line` or `file:line (function)`.
fn site_of(s: &str) -> Option<Site> {
    dla_core::ledger::site_parts(s.split(' ').next().unwrap_or_default())
}

/// A site as a project-relative file and a 1-based line.
type Site = (String, u32);

/// A guard line as the `adder runs when:` line shows it: no opening brace or colon at the end.
fn guard_text(t: &str) -> &str {
    t.trim_end_matches(['{', ':']).trim_end()
}

/// Adds to the first [`WAYS_OUT_TARGETS`] targets that have a writer the lines about the ways an
/// object's life can end without reaching a remover, in [`Target::ways_out`]:
/// - `skipped:` per remover (at most three removers, two lines in all): an early-exit `if`
///   before the remover line in its own function;
/// - `ends without a remover:` (Python, Go, Java, JavaScript, TypeScript): public functions of
///   the directories of the adder and the removers whose name has an ending word and that reach
///   no remover within three calls by name (at most three, the adder's file first);
/// - `adder runs when:` the guard lines above the adder (at most two), unless the target has
///   writer-gap lines that show them already.
///
/// A target with no remover gets the third kind only. The call index reads only the files of
/// those directories, and only when a target needs it.
pub fn add_ways_out(project: &Path, rt: dla_core::runtime::Runtime, targets: &mut [Target]) {
    use dla_census::callers::{self, Func, Index};
    use std::collections::BTreeSet;
    let picked: Vec<usize> = targets
        .iter()
        .enumerate()
        .filter(|(_, t)| t.writers.1 > 0)
        .map(|(i, _)| i)
        .take(WAYS_OUT_TARGETS)
        .collect();
    let sites_of = |t: &Target| -> (Option<Site>, Vec<Site>) {
        (
            site_of(&t.adder),
            t.removers
                .0
                .iter()
                .filter_map(|s| site_of(s))
                .take(WAYS_OUT_REMOVERS)
                .collect(),
        )
    };
    let readable = |file: &str| {
        dla_census::parse::Lang::from_path(Path::new(file)).is_some_and(callers::supported)
    };
    let mut dirs: BTreeSet<String> = BTreeSet::new();
    let mut need_index = false;
    for &i in &picked {
        let (adder, removers) = sites_of(&targets[i]);
        if removers.is_empty() {
            continue;
        }
        need_index |= removers.iter().any(|(f, _)| readable(f))
            || adder.as_ref().is_some_and(|(f, _)| readable(f));
        dirs.extend(
            adder
                .iter()
                .chain(removers.iter())
                .map(|(f, _)| callers::dir_of(f).to_owned()),
        );
    }
    let ix: Option<Index> = need_index.then(|| {
        let files = dla_census::walk::source_files(project, rt);
        Index::build_in(&files, &dirs)
    });
    for &i in &picked {
        let (adder, removers) = sites_of(&targets[i]);
        let mut out: Vec<String> = Vec::new();
        if !removers.is_empty() {
            'skipped: for (file, line) in &removers {
                for e in dla_census::guards::early_exits_of(project, file, *line) {
                    if out.len() >= MAX_SKIPPED {
                        break 'skipped;
                    }
                    let l = format!(
                        "skipped: the remover at {file}:{line} is not reached when `{}`{} (leaves at line {})",
                        e.condition,
                        if e.chained {
                            " and the branches above it did not run"
                        } else {
                            ""
                        },
                        e.leaves
                    );
                    if !out.contains(&l) {
                        out.push(l);
                    }
                }
            }
            if let Some(ix) = &ix
                && readable(&removers[0].0)
            {
                let mut names: BTreeSet<String> = BTreeSet::new();
                let mut remover_funcs: Vec<Func> = Vec::new();
                for (file, line) in &removers {
                    if let Some(f) = ix.function_at(file, *line as usize) {
                        names.insert(f.call_name());
                        remover_funcs.push(f);
                    }
                    names.extend(ix.call_names_on(file, *line as usize));
                }
                let own_dirs: BTreeSet<String> = adder
                    .iter()
                    .chain(removers.iter())
                    .map(|(f, _)| callers::dir_of(f).to_owned())
                    .collect();
                let adder_file = adder.as_ref().map(|(f, _)| f.as_str());
                let mut ends: Vec<Func> = ix
                    .functions_in(&own_dirs)
                    .into_iter()
                    .filter(|f| {
                        f.public
                            && dla_census::vocab::ending_word(
                                f.name.rsplit('.').next().unwrap_or(&f.name),
                            )
                            && !names.contains(&f.call_name())
                            && !remover_funcs
                                .iter()
                                .any(|r| r.file == f.file && r.line == f.line)
                            && !ix.reaches(f, &names, REACH_DEPTH)
                    })
                    .collect();
                ends.sort_by(|a, b| {
                    (
                        Some(a.file.as_str()) != adder_file,
                        &a.name,
                        &a.file,
                        a.line,
                    )
                        .cmp(&(
                            Some(b.file.as_str()) != adder_file,
                            &b.name,
                            &b.file,
                            b.line,
                        ))
                });
                ends.dedup_by(|a, b| a.file == b.file && a.line == b.line);
                out.extend(ends.iter().take(MAX_ENDS).map(|f| {
                    format!(
                        "ends without a remover: {} ({}:{}) (calls matched by name, {REACH_DEPTH} deep)",
                        f.name, f.file, f.line
                    )
                }));
            }
        }
        if let Some((file, line)) = &adder
            && targets[i].writer_gap.is_empty()
        {
            out.extend(
                dla_census::guards::guards_of(project, file, *line)
                    .into_iter()
                    .take(MAX_ADDER_GUARDS)
                    .map(|(n, t)| format!("adder runs when: {} (line {n})", guard_text(&t))),
            );
        }
        targets[i].ways_out = out;
    }
}

/// One short `_attention` entry per target that an earlier harness read `writer_not_executed`:
/// the output bound cuts an entry at 160 characters, so the lines themselves are in the block.
pub fn writer_attention(targets: &[Target]) -> Vec<String> {
    targets
        .iter()
        .filter(|t| !t.writer_gap.is_empty())
        .map(|t| {
            format!(
                "{} read writer_not_executed in {}: its writer lines never ran; the driver block lists them with the lines that decide",
                t.id, t.writer_gap_in
            )
        })
        .collect()
}

/// Adds what an entry-path harness says about each target: the callers chain of each writer
/// function (up to three hops, matched by name) and where the key comes from. Runtimes with
/// no syntax-tree reader of calls get a line that says "not computed".
pub fn add_entry_facts(project: &Path, rt: dla_core::runtime::Runtime, targets: &mut [Target]) {
    use dla_census::callers::{self, Func, Index};
    let files = dla_census::walk::source_files(project, rt);
    let readable = files.iter().any(|f| callers::supported(f.lang));
    let ix = if readable {
        Index::build(&files)
    } else {
        Index::default()
    };
    for t in targets {
        if !readable {
            t.entry = Some(Entry {
                writer_functions: Vec::new(),
                lines: vec![
                    format!(
                        "  callers: not computed (no reader of calls for {} sources)",
                        rt.as_str()
                    ),
                    "  key from: not computed".to_owned(),
                ],
            });
            continue;
        }
        // The writer functions: the decorated function of a cache decorator, then the
        // function around each listed writer line.
        let mut fns: Vec<(Func, Option<usize>, bool)> = Vec::new();
        let mut add = |f: Option<Func>, line: Option<usize>, all: bool| {
            if let Some(f) = f.filter(|f| f.name != "<module>")
                && !fns
                    .iter()
                    .any(|(g, _, _)| g.file == f.file && g.name == f.name)
            {
                fns.push((f, line, all));
            }
        };
        if t.kind == "cache-decorator"
            && let Some((file, line)) = t.site.rsplit_once(':')
            && let Ok(line) = line.parse::<usize>()
        {
            add(ix.function_at(file, line), None, true);
        }
        for w in &t.writers.0 {
            let at = w.split(' ').next().unwrap_or_default();
            if let Some((file, line)) = at.rsplit_once(':')
                && let Ok(line) = line.parse::<usize>()
            {
                add(ix.function_at(file, line), Some(line), false);
            }
        }
        let mut lines = Vec::new();
        let mut names = Vec::new();
        if fns.is_empty() {
            lines.push("  callers: no writer function was found to start from".to_owned());
            lines.push("  key from: not found".to_owned());
        }
        for (f, line, all) in &fns {
            names.push(f.name.clone());
            lines.push(format!("  writer function: {}", f.label()));
            lines.push(
                "    callers (matched by name; [public] marks a function a user of the project can call; \"referenced\" is a place that passes or stores it without calling it, shown when nothing calls it):"
                    .to_owned(),
            );
            let chain = ix.chain(&files, f);
            if chain.is_empty() {
                lines.push("      none found".to_owned());
            }
            for (i, hop) in chain.iter().enumerate() {
                let list: Vec<String> = hop
                    .callers
                    .iter()
                    .map(|c| {
                        format!(
                            "{}{} ({}:{}{})",
                            c.func.name,
                            if c.func.public { " [public]" } else { "" },
                            c.func.file,
                            c.line,
                            if c.by_reference { ", referenced" } else { "" }
                        )
                    })
                    .collect();
                let more = if hop.more > 0 {
                    format!(" and {} more", hop.more)
                } else {
                    String::new()
                };
                lines.push(format!("      hop {}: {}{more}", i + 1, list.join(", ")));
            }
            let p = ix.provenance(&files, f, *line, *all);
            if p.params.is_empty() {
                lines.push(format!(
                    "    key from: no parameter of {} (it is built from state the holder's owner keeps, a constant or a counter)",
                    f.name
                ));
            } else {
                let ps: Vec<String> = p.params.iter().map(|x| format!("`{x}`")).collect();
                lines.push(format!(
                    "    key from: parameter {} of {}",
                    ps.join(", "),
                    f.name
                ));
                if p.sites.is_empty() {
                    lines.push(
                        "      no call site found (it may be called through a variable or a framework: read the places above that mention it)"
                            .to_owned(),
                    );
                }
                for site in &p.sites {
                    let what = if site.passed.is_empty() {
                        "passes none of them by name or position".to_owned()
                    } else {
                        site.passed
                            .iter()
                            .map(|(k, v)| format!("{k} = {v}"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    };
                    lines.push(format!("      {} ({}): {what}", site.at, site.caller));
                    if !site.guards.is_empty() {
                        lines.push(format!(
                            "        the call happens only when: {}",
                            site.guards.join("; ")
                        ));
                    }
                    for (name, rhs) in &site.origins {
                        lines.push(format!("        {name} is set by: {}", rhs.join("; ")));
                    }
                }
                if p.more_sites > 0 {
                    lines.push(format!("      and {} more call sites", p.more_sites));
                }
            }
        }
        t.entry = Some(Entry {
            writer_functions: names,
            lines,
        });
    }
}

fn site_list(label: &str, s: &(Vec<String>, usize)) -> String {
    if s.0.is_empty() {
        return format!("{label}: none found");
    }
    let more = s.1.saturating_sub(s.0.len());
    let tail = if more > 0 {
        format!(" and {more} more")
    } else {
        String::new()
    };
    format!("{label}: {}{tail}", s.0.join(", "))
}

impl Target {
    /// The gaps the block names on a line of their own: the features whose gated sites lie in
    /// functions and on items, not the ones that gate the module (`feature_gate` says those).
    pub fn gated_sites(&self) -> Vec<FeatureGap> {
        self.feature_gaps
            .iter()
            .filter(|g| !g.by_module)
            .cloned()
            .collect()
    }

    /// The lines that describe the target, in the block and the text output.
    pub fn lines(&self) -> Vec<String> {
        let mut out = vec![format!(
            "{} at {}: holder {}{}",
            self.id,
            self.site,
            if self.holder.is_empty() {
                "unknown"
            } else {
                &self.holder
            },
            if self.owner.is_empty() {
                String::new()
            } else {
                format!(", owner {}", self.owner)
            }
        )];
        if let Some(s) = &self.sibling_of {
            out[0].push_str(&format!(" (sibling_of {s}: state of the same owner)"));
        }
        if !self.setup_hold.is_empty() {
            out.push(format!("  {}", self.setup_hold));
        }
        if let Some(m) = &self.message {
            out.push(format!("  rule: {m}"));
        }
        out.push(format!("  {}", site_list("writers", &self.writers)));
        out.push(format!("  {}", site_list("removers", &self.removers)));
        out.extend(self.ways_out.iter().map(|l| format!("  {l}")));
        for (i, l) in self.writer_gap.iter().enumerate() {
            out.push(if i == 0 {
                format!("  {l}")
            } else {
                format!("    {l}")
            });
        }
        if let Some(e) = &self.entry {
            out.extend(e.lines.iter().cloned());
        }
        if let Some(g) = &self.feature_gate {
            out.push(format!("  {}", g.text()));
        }
        let sites = self.gated_sites();
        if !sites.is_empty() {
            out.push(format!(
                "  {}",
                dla_core::features::lead(&sites, &self.feature_command)
            ));
        }
        if self.thread_keyed {
            // The explanation is printed once above the targets of the block.
            out.push(format!("  threads: {THREAD_POINTER}"));
        }
        if self.key_note.is_some() {
            // The explanation is printed once above the targets of the block.
            out.push(format!("  key: {KEY_POINTER}"));
        }
        out.push(match &self.probe {
            Some(p) => format!("  probe reads: {p}"),
            None => "  no probe: tied by allocation stacks or type counts".to_owned(),
        });
        out.push(format!(
            "  to do: {}",
            if self.entry.is_some() {
                ENTRY_INSTRUCTION
            } else {
                self.instruction.as_str()
            }
        ));
        out
    }

    /// The target as the `summary.targets` JSON.
    pub fn json(&self) -> Value {
        json!({
            "finding": self.id,
            "site": self.site,
            "holder": self.holder,
            "owner": self.owner,
            "rule": self.message,
            "writers": self.writers.0,
            "removers": self.removers.0,
            "probe": self.probe,
            "instruction": self.instruction,
            "sibling_of": self.sibling_of,
            "writer_functions": self.entry.as_ref().map(|e| &e.writer_functions),
            "writer_gap": (!self.writer_gap.is_empty()).then_some(&self.writer_gap),
            "ways_out": self.ways_out,
            "thread_keyed": self.thread_keyed.then_some(true),
            "feature_gate": self.feature_gate.as_ref().map(FeatureGate::text),
            "feature_sites": (!self.gated_sites().is_empty()).then(|| {
                dla_core::features::lead(&self.gated_sites(), &self.feature_command)
            }),
        })
    }
}

/// What each target of an entry-path harness is told to do.
const ENTRY_INSTRUCTION: &str =
    "reach it through the project's public entry points, with data a caller controls";

/// The rules of an entry-path unit, as printed in the block.
pub const ENTRY_RULES: [&str; 6] = [
    "Rules of an entry-path unit:",
    "- call only the project's public entry points (the functions, endpoints, commands or messages a user of the project calls), with the objects under test built once in setup",
    "- per unit vary only data that a caller or a remote peer controls (ids, names, paths, methods, headers, bodies, file names, message contents), including inputs the project rejects (unknown paths, unsupported methods, malformed input): error paths often build objects per call",
    "- never create new functions, classes, handlers, loggers or configuration per unit unless a real program does so per request, and if you do, say so in the varies line",
    "- a unit covers the life of the objects it touches: create, derive (also from derived objects), use, cancel or close, drop or release, and not always in the same order (vary it by key)",
    "- write one line in VARIES.txt next to the driver: what a caller varies per unit; dla harness run refuses the harness until it is written",
];

/// What a thread-keyed target's line says; the paragraph is printed once above the targets.
const THREAD_POINTER: &str = "this holder is kept per thread (see Threads above)";

/// The paragraph of the block about targets whose holder is kept per thread, once, above the
/// targets: the units have to come from many threads and from pooled threads, and the concrete
/// forms in the language of the driver.
pub fn thread_note(rt: dla_core::runtime::Runtime) -> String {
    use dla_core::runtime::Runtime;
    let forms = match rt {
        Runtime::Jvm => {
            "run units as tasks of the runtime's common fork-join pool, on an executor service with a few threads that live across units, and on a new thread per unit that ends (start it and join it)"
        }
        Runtime::Python => {
            "run units on a thread pool executor with a few threads that live across units, and on a new thread per unit that ends"
        }
        Runtime::Rust => {
            "run units on a new thread per unit (std::thread::spawn, joined), and on a small pool of threads that live across units"
        }
        Runtime::Node => {
            "run units in worker threads (a new worker per unit that ends, and a few workers that live across units) and in separate async contexts"
        }
        Runtime::Go => {
            "run units in goroutines, one per unit, and in a few goroutines that live across units"
        }
        Runtime::Native => {
            "run units on a new thread per unit that ends, and on a few threads that live across units"
        }
        Runtime::Dotnet => {
            "run units as tasks on the thread pool (Task.Run), on a few long-lived threads, and on a new Thread per unit that ends (start it and join it)"
        }
    };
    format!(
        "Threads: a target marked `threads:` below is kept per thread, so it grows with the number of distinct threads or thread lifetimes the units come from, and a unit on the caller's thread alone reads flat. The units must come from many threads and from pooled threads, not only from the caller's thread: {forms}."
    )
}

/// The line of a broad batch's block about targets whose code does not run, and the helper
/// that takes order and depth from the key.
pub fn broad_note(helper: &str) -> String {
    format!(
        "A target whose code does not run in this harness comes back in a small harness of its own; reach as many as one unit naturally can. The driver has {helper}(key, slot, n), choice number slot of n options taken from the key: let order and depth come from the key rather than from one fixed sequence."
    )
}

/// The lines of a focus harness's block, above its targets: what the harness is, what to do,
/// the way out for a target no driver can reach, and per target where it was missed and why.
pub fn focus_notes(
    missed: &std::collections::BTreeMap<FindingId, dla_core::queue::Miss>,
    asked: &[Asked],
) -> Vec<String> {
    let unwired = |m: &dla_core::queue::Miss| m.verdict == dla_core::trend::Verdict::NotWired;
    let mut out = Vec::new();
    // Targets whose probe read nothing come first: the fix depends on the cause.
    let cause_of = |m: &dla_core::queue::Miss| m.wiring_cause();
    if missed
        .values()
        .any(|m| unwired(m) && cause_of(m) == dla_core::harness::WiringCause::Untracked)
    {
        out.push(
            "Not wired: the probe of these targets read nothing in an earlier harness because no object of its type was tracked, so nothing was measured (not measured, not \"not reached\"). In dlaSetup call dlaTrack(<the object your setup built>) for each type named below, and feed that object with the unit: a tracked but empty object reads flat and proves nothing.".to_owned(),
        );
    }
    if missed
        .values()
        .any(|m| unwired(m) && cause_of(m) == dla_core::harness::WiringCause::NoInstance)
    {
        out.push(format!(
            "Not wired: the probe of some Python targets found no live instance of the class at any checkpoint, so nothing was measured (not measured, not \"not reached\"). In the driver, {}, and feed that instance with the unit.",
            dla_core::harness::WiringCause::NoInstance.advice()
        ));
    }
    if missed.values().any(|m| {
        unwired(m)
            && !matches!(
                cause_of(m),
                dla_core::harness::WiringCause::Untracked
                    | dla_core::harness::WiringCause::NoInstance
                    | dla_core::harness::WiringCause::Partial
                    | dla_core::harness::WiringCause::PathFailed
                    | dla_core::harness::WiringCause::Unrecorded
            )
    }) {
        out.push(
            "Not measured: the probe of some targets read nothing in an earlier harness and dlaTrack is not the fix (the probe cannot read a size of that field kind). Those targets need another reading (a site or a count column); do not add dlaTrack for them.".to_owned(),
        );
    }
    if missed
        .values()
        .any(|m| unwired(m) && cause_of(m) == dla_core::harness::WiringCause::Unrecorded)
    {
        out.push(format!(
            "Not measured: the probe of some targets read nothing in an earlier harness and no reason was recorded. {}; do not add dlaTrack for them.",
            dla_core::harness::WiringCause::Unrecorded.advice()
        ));
    }
    if missed
        .values()
        .any(|m| unwired(m) && cause_of(m) == dla_core::harness::WiringCause::PathFailed)
    {
        out.push(
            "Not measured: the tool could not resolve the holder's path of some targets in an earlier harness. Make this driver call the code of the holder's writers (named below); if the path still fails, the target settles as not measured. This is no dlaTrack fix.".to_owned(),
        );
    }
    if missed
        .values()
        .any(|m| unwired(m) && cause_of(m) == dla_core::harness::WiringCause::Partial)
    {
        out.push(
            "Not measured: the probe of some targets read only part of the holder in an earlier harness. If the time limit cut the read, make this driver cheaper (fewer or smaller units per round); if objects were frozen with gc.freeze while an instance of the class was alive, do not freeze after the driver builds instances (a freeze before any instance existed hides nothing). A part that still stays unread gives growth only, where a sum is written.".to_owned(),
        );
    }
    if missed.values().any(|m| !unwired(m)) {
        out.push(
        "Focus harness: these targets were declared in an earlier harness and their code did not run there. This harness exists for them alone. Call the writer function of each (named below) with a new key per unit. Build both ends of a connection in the driver the way the project's own tests do. env_unavailable on a finding is accepted only after a run of a harness that declared it failed (dla ledger resolve <F> --as unresolved --reason env_unavailable --remedy \"<what it needs>\"); a target your unit ran and whose code did not run is settled as not reached after this harness.".to_owned(),
        );
    }
    for a in asked {
        if let Some(m) = missed.get(&a.id) {
            if unwired(m) {
                out.push(format!(
                    "  {} was declared in {} and {}: {}",
                    a.id,
                    m.harness,
                    cause_of(m)
                        .not_measured()
                        .trim_start_matches("not measured: "),
                    m.detail
                ));
                continue;
            }
            out.push(format!(
                "  {} was declared in {} and read {}: {}",
                a.id,
                m.harness,
                m.verdict.as_str().replace('_', " "),
                m.detail
            ));
            if m.verdict == dla_core::trend::Verdict::WriterNotExecuted {
                out.push(format!(
                    "  {}: the function ran there, so reaching it is not enough: the lines that add to the holder must run (they are listed under the target below)",
                    a.id
                ));
            }
            // A flat reading that was read as a miss because the unit removed what it added.
            if m.detail.contains(dla_core::trend::UNDONE_TEXT)
                && let Some((adders, removers)) = dla_core::trend::counts_of(&m.detail)
            {
                out.push(format!(
                    "  {}: in {} every add was undone (adders {adders}, removers {removers}): take the lines under the target in some units",
                    a.id, m.harness
                ));
            }
        }
    }
    out
}

/// What a second look is told to vary, general to any project.
const SECOND_LOOK_TODOS: [&str; 5] = [
    "  - other call orders than the first driver's (do the steps in a different order, or in a different order per key)",
    "  - objects derived from derived objects, three deep where the API allows it (a child of a child, a clone of a clone)",
    "  - the failing and cancelling paths: cancel or close the parent before the child, drop an object before its work completes, fail half-way through",
    "  - overlapping lifetimes: start the next before the last one ended",
    "  - one long-lived object reused across units next to a fresh one per unit",
];

fn number_word(n: usize) -> String {
    match n {
        5 => "five".to_owned(),
        6 => "six".to_owned(),
        n => n.to_string(),
    }
}

/// The lines of a second-look harness's block, above its targets.
pub fn second_look_notes(
    missed: &std::collections::BTreeMap<FindingId, dla_core::queue::Miss>,
    asked: &[Asked],
    helper: &str,
    threads: bool,
) -> Vec<String> {
    let mut out = vec![
        "Second look: one flat run of one driver settled these targets (their code ran and no run showed their holder grow), and budget is left. A flat reading of one arbitrary unit says that unit does not leak; a leak that needs a sequence stays hidden. This harness needs a DIFFERENT driver: dla harness run refuses hooks equal to an earlier harness's, and a VARIES.txt line per target (what this driver does that the first did not).".to_owned(),
        "To vary, at least some of:".to_owned(),
    ];
    out.extend(SECOND_LOOK_TODOS.iter().map(|l| (*l).to_owned()));
    let slots = dla_core::harness::second_look_slots(threads);
    let names: Vec<&str> = slots.iter().map(|s| s.0).collect();
    out.push(format!(
        "Write the unit as CHOICES, not as one fixed sequence: a fixed sequence runs one case for every unit, and a leak that needs another order never shows. The unit hook below starts with {} slot variables taken from the key with {helper}(key, slot, n) ({}; each line says its options). Every slot variable must be used by the unit: a slot left out is a whole dimension of sequences never tried, and dla harness run refuses the harness. A slot that truly does not apply to the API of the targets is given up only by replacing its line with a comment `slot <name>: not applicable: <reason>` (at most {} of the {}{})",
        number_word(slots.len()),
        names.join(", "),
        dla_core::harness::SLOTS_GIVEN_UP_MAX,
        dla_core::harness::SECOND_LOOK_SLOTS.len(),
        if threads {
            "; the threads slot cannot be given up, because the holder is kept per thread and a unit that stays on the caller's thread reads flat"
        } else {
            ""
        }
    ));
    for a in asked {
        if let Some(m) = missed.get(&a.id) {
            let why = if m.detail == dla_core::queue::THREAD_REASON {
                format!(" ({})", m.detail)
            } else {
                String::new()
            };
            out.push(format!(
                "  {} was read flat in {}{why}: read the unit of that harness (harness/{}/driver) and do something else",
                a.id, m.harness, m.harness
            ));
        }
    }
    out
}

/// The comment block for a driver, above the first hook. `prefix` is the line comment
/// marker (`#` or `//`); `None` wraps each line in `/* */`.
pub fn block(harness: &str, targets: &[Target], prefix: Option<&str>) -> String {
    block_with(harness, targets, prefix, &[])
}

/// [`block`] with `notes`: lines about the driver itself (the Go package it is in), placed
/// right under the first line.
pub fn block_with(
    harness: &str,
    targets: &[Target],
    prefix: Option<&str>,
    notes: &[String],
) -> String {
    let entry = targets.iter().any(|t| t.entry.is_some());
    let mut lines = vec![if entry {
        format!(
            "Entry-path harness {harness}: show whether a caller of the project's public API can make new keys reach these holders (they grew when a driver fed them keys directly)"
        )
    } else {
        format!(
            "Targets of harness {harness}: make every unit reach these, with a new key per unit"
        )
    }];
    lines.extend(notes.iter().cloned());
    // The long explanation of a key the caller passes, once, not once per target.
    if let Some(k) = targets.iter().find_map(|t| t.key_note.as_deref()) {
        lines.push(format!(
            "Key objects (the targets marked `key:` below): {k}"
        ));
    }
    for t in targets {
        lines.extend(t.lines());
    }
    if entry {
        lines.extend(ENTRY_RULES.iter().map(|l| (*l).to_owned()));
    } else {
        lines.push(format!("In general: {GENERAL}"));
        lines.push(format!("Ways out: {WAYS_OUT}"));
    }
    lines
        .iter()
        .map(|l| match prefix {
            Some(p) => format!("{p} {l}").trim_end().to_owned(),
            None => format!("/* {} */", l.replace("*/", "* /")),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Writes the block above the first hook of the driver file `path` (the first line that
/// reads `DLA-HOOK <name>:` in a comment), with that line's indentation. Returns false when
/// the file has no such line.
pub fn write_block(path: &Path, harness: &str, targets: &[Target]) -> std::io::Result<bool> {
    write_block_with(path, harness, targets, &[])
}

/// [`write_block`] with the driver notes of [`block_with`].
pub fn write_block_with(
    path: &Path,
    harness: &str,
    targets: &[Target],
    notes: &[String],
) -> std::io::Result<bool> {
    let text = fs::read_to_string(path)?;
    let prefix = match path.extension().and_then(|e| e.to_str()) {
        Some("py") => Some("#"),
        Some("c") => None,
        _ => Some("//"),
    };
    let re = regex::Regex::new(r"DLA-HOOK [a-z]+:").expect("static regex");
    let mut at = None;
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        let t = line.trim_start();
        if re.is_match(line) && (t.starts_with('#') || t.starts_with("//") || t.starts_with("/*")) {
            at = Some((offset, line.len() - t.len()));
            break;
        }
        offset += line.len();
    }
    let Some((offset, indent)) = at else {
        return Ok(false);
    };
    let pad = &text[offset..offset + indent];
    let body: String = block_with(harness, targets, prefix, notes)
        .lines()
        .map(|l| format!("{pad}{l}\n"))
        .collect();
    let mut out = String::with_capacity(text.len() + body.len());
    out.push_str(&text[..offset]);
    out.push_str(&body);
    out.push_str(&text[offset..]);
    fs::write(path, out)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probe_of(target: ProbeTarget) -> Vec<ProbeSpec> {
        vec![ProbeSpec {
            id: "P1".into(),
            finding: Some("F1".parse().unwrap()),
            target,
            site: None,
        }]
    }

    fn asked_f1() -> Asked {
        Asked {
            id: "F1".parse().unwrap(),
            owner: "pkg.Model.rows".into(),
            kind: "field".into(),
            site: "pkg/m.py:3".into(),
        }
    }

    #[test]
    fn a_target_whose_unit_undid_every_add_is_told_to_take_a_way_out() {
        let mut missed = std::collections::BTreeMap::new();
        let undone = |verdict| dla_core::queue::Miss {
            harness: "H1".into(),
            verdict,
            detail: format!(
                "function Model.add at pkg/m.py:5 was executed; a line that adds to the holder ran; {}; {}",
                dla_core::trend::counts_text(10, 10),
                dla_core::trend::UNDONE_TEXT
            ),
            writers: Vec::new(),
        };
        missed.insert(
            "F1".parse().unwrap(),
            undone(dla_core::trend::Verdict::Executed),
        );
        let notes = focus_notes(&missed, &[asked_f1()]);
        assert!(
            notes.contains(
                &"  F1: in H1 every add was undone (adders 10, removers 10): take the lines under the target in some units".to_owned()
            ),
            "{notes:?}"
        );
        // A flat probe read the same way gets the note too.
        missed.insert(
            "F1".parse().unwrap(),
            undone(dla_core::trend::Verdict::Constant),
        );
        let notes = focus_notes(&missed, &[asked_f1()]);
        assert!(
            notes
                .iter()
                .any(|n| n.contains("every add was undone (adders 10, removers 10)")),
            "{notes:?}"
        );
        // Counts that were not undone say nothing of the kind.
        let mut plain = std::collections::BTreeMap::new();
        plain.insert(
            "F1".parse().unwrap(),
            dla_core::queue::Miss {
                harness: "H1".into(),
                verdict: dla_core::trend::Verdict::Constant,
                detail: format!("stayed 1; {}", dla_core::trend::counts_text(10, 3)),
                writers: Vec::new(),
            },
        );
        let notes = focus_notes(&plain, &[asked_f1()]);
        assert!(
            !notes.iter().any(|n| n.contains("every add was undone")),
            "{notes:?}"
        );
    }

    #[test]
    fn the_class_of_an_ordinary_owner_is_named_in_the_text_after_the_instruction() {
        assert_eq!(
            ordinary_owner_text("pkg.s.Sink._rows"),
            "; instances of Sink are built by the project's callers: build one in setup the way a caller does (its public constructor or factory, as the project's tests do), keep it for the whole run, and call the public method that reaches the writer with a new argument every unit"
        );
        assert_eq!(owner_class("Sink._rows"), "Sink");
        assert_eq!(owner_class("_rows"), "_rows");
        // A target whose facts say the owner is ordinary gets it; one without does not.
        let dir = tempfile::tempdir().unwrap();
        let mut ledger = dla_core::Ledger::create(dir.path()).unwrap();
        ledger
            .add_evidence(dla_core::NewEvidence {
                source: dla_core::evidence::Source::Repo {
                    commit: "c".into(),
                    path: None,
                },
                tool: dla_core::evidence::Tool {
                    name: "t".into(),
                    version: "1".into(),
                },
                authority: dla_core::evidence::Authority::Static,
                kind: dla_core::evidence::EvidenceKind::CensusHolder,
                result: serde_json::json!({}),
                raw: None,
                coverage: dla_core::evidence::EvidenceCoverage::default(),
                limitations: vec![],
                unknowns: vec![],
            })
            .unwrap();
        for (i, ordinary) in [(1, true), (2, false)] {
            let mut nf = dla_core::NewFinding::new(
                dla_core::Origin::parse("census").unwrap(),
                vec![dla_core::EvidenceId::new(1)],
            );
            nf.owner = Some(format!("pkg.s.Sink{i}._rows"));
            nf.site = Some("pkg/s.py:3".into());
            ledger.add_finding(nf).unwrap();
            ledger
                .annotate_record(dla_core::FindingAnnotation {
                    writers: vec!["pkg/s.py:9".into()],
                    facts: dla_core::census::HolderFacts {
                        owner_ordinary: ordinary,
                        ..Default::default()
                    },
                    ..dla_core::FindingAnnotation::new(dla_core::FindingId::new(i))
                })
                .unwrap();
        }
        let ctx = dla_core::toolctx::ToolCtx {
            project: dir.path().to_path_buf(),
            run_dir: dir.path().to_path_buf(),
            run_id: "r1".into(),
            source_commit: "abc".into(),
            data_flag: None,
            worker: None,
        };
        let asked: Vec<Asked> = (1..=2)
            .map(|i| Asked {
                id: dla_core::FindingId::new(i),
                owner: format!("pkg.s.Sink{i}._rows"),
                kind: "instance-field".into(),
                site: "pkg/s.py:3".into(),
            })
            .collect();
        let targets = describe(
            &ctx,
            &ledger,
            &asked,
            &[],
            &Default::default(),
            dla_core::runtime::Runtime::Python,
        );
        assert!(
            targets[0]
                .instruction
                .ends_with(&ordinary_owner_text("pkg.s.Sink1._rows")),
            "{}",
            targets[0].instruction
        );
        assert!(
            targets[0]
                .instruction
                .contains("instances of Sink1 are built by"),
            "{}",
            targets[0].instruction
        );
        assert!(
            !targets[1]
                .instruction
                .contains("built by the project's callers"),
            "{}",
            targets[1].instruction
        );
    }

    // What the probe of a target says it reads: a dotted `py-attr` says that a field its class
    // does not hold as a value is read from the live instances, and what that needs of the
    // driver; a plain global says nothing of the kind; an instance probe names the connected pair.
    #[test]
    fn the_probe_line_of_a_dotted_attribute_says_it_may_read_the_live_instances() {
        let dir = Path::new(".");
        let attr = probe_of(ProbeTarget::PyAttr {
            module: "pkg.m".into(),
            qualname: "Model.rows".into(),
        });
        let t = probe_text(dir, &asked_f1(), &attr).unwrap();
        assert!(
            t.starts_with("size of pkg.m.Model.rows (cache_info().currsize or len)")
                && t.contains("does not hold that name as a value")
                && t.contains("reads the field from the live instances of the class")
                && t.contains("keep one live instance of Model until the last checkpoint"),
            "{t}"
        );
        // A class attribute needs no instance: the plain line stays plain.
        let global = probe_of(ProbeTarget::PyGlobal {
            module: "pkg.m".into(),
            name: "CACHE".into(),
        });
        let t = probe_text(dir, &asked_f1(), &global).unwrap();
        assert!(!t.contains("live instance"), "{t}");
        let flat = probe_of(ProbeTarget::PyAttr {
            module: "pkg.m".into(),
            qualname: "CACHE".into(),
        });
        let t = probe_text(dir, &asked_f1(), &flat).unwrap();
        assert!(!t.contains("live instance"), "{t}");
        // The instance probe line teaches the connected pair, for Python only.
        let inst = probe_of(ProbeTarget::PyInstance {
            module: "pkg.m".into(),
            qualname: "Session".into(),
            attr: "pending".into(),
        });
        let t = probe_text(dir, &asked_f1(), &inst).unwrap();
        assert!(
            t.contains("connecting two ends")
                && t.contains("build the pair the same way in setup")
                && t.contains("Connected pairs"),
            "{t}"
        );
        let jvm = probe_of(ProbeTarget::JvmInstance {
            class: "org.acme.Session".into(),
            field: "pending".into(),
        });
        let t = probe_text(dir, &asked_f1(), &jvm).unwrap();
        assert!(
            !t.contains("python.md") && !t.contains("Connected pairs"),
            "{t}"
        );
    }

    // The focus note is shared by every runtime. It no longer sends a target "that needs a peer"
    // to `env_unavailable`: it says to build both ends, and that the reason on a finding is
    // accepted only after a failed run. The partial-read note names the freeze rule exactly.
    #[test]
    fn the_focus_notes_do_not_offer_env_unavailable_for_a_peer_and_name_the_freeze_rule() {
        let mut missed = std::collections::BTreeMap::new();
        missed.insert(
            "F1".parse().unwrap(),
            dla_core::queue::Miss {
                harness: "H1".into(),
                verdict: dla_core::trend::Verdict::Constant,
                detail: "the unit never reached it".into(),
                writers: Vec::new(),
            },
        );
        let n = focus_notes(&missed, &[asked_f1()]);
        let all = n.join("\n");
        assert!(!all.contains("a peer"), "{all}");
        assert!(
            all.contains(
                "env_unavailable on a finding is accepted only after a run of a harness that declared it failed"
            ) && all.contains("Build both ends of a connection in the driver"),
            "{all}"
        );
        assert!(!all.contains("python.md"), "{all}");
        // The partial-read note: a freeze before any instance existed hides nothing.
        let mut part = std::collections::BTreeMap::new();
        part.insert(
            "F1".parse().unwrap(),
            dla_core::queue::Miss {
                harness: "H1".into(),
                verdict: dla_core::trend::Verdict::NotWired,
                detail: format!(
                    "probe a.Reg._items {}: objects are frozen",
                    dla_core::harness::WIRING_PARTIAL_MARK
                ),
                writers: Vec::new(),
            },
        );
        let all = focus_notes(&part, &[asked_f1()]).join("\n");
        assert!(
            all.contains("while an instance of the class was alive")
                && all.contains("a freeze before any instance existed hides nothing")
                && !all.contains("do not freeze before the instances exist"),
            "{all}"
        );
    }

    #[test]
    fn a_target_whose_probe_was_never_wired_gets_the_wiring_note_not_the_focus_note() {
        let mut missed = std::collections::BTreeMap::new();
        missed.insert(
            "F1".parse().unwrap(),
            dla_core::queue::Miss {
                harness: "H1".into(),
                verdict: dla_core::trend::Verdict::NotWired,
                detail: format!(
                    "probe pkg.Cache.items was never wired: {}Cache",
                    dla_core::harness::GO_UNTRACKED_MARK
                ),
                writers: Vec::new(),
            },
        );
        let asked = [Asked {
            id: "F1".parse().unwrap(),
            owner: "pkg.Cache".into(),
            kind: "field".into(),
            site: "pkg/c.go:3".into(),
        }];
        let notes = focus_notes(&missed, &asked);
        assert!(notes[0].starts_with("Not wired:"), "{notes:?}");
        assert!(
            notes[0].contains("dlaTrack(") && notes[0].contains("reads flat"),
            "{notes:?}"
        );
        assert!(
            notes
                .iter()
                .any(|n| n.contains("F1 was declared in H1 and the probe was never wired")),
            "{notes:?}"
        );
        // A Python target with no live instance: keep one alive, never dlaTrack.
        let mut inst = missed.clone();
        inst.insert(
            "F1".parse().unwrap(),
            dla_core::queue::Miss {
                harness: "H1".into(),
                verdict: dla_core::trend::Verdict::NotWired,
                detail: format!(
                    "probe a.Reg._items found {}a.Reg",
                    dla_core::harness::PY_NO_INSTANCE_MARK
                ),
                writers: Vec::new(),
            },
        );
        let n = focus_notes(&inst, &asked);
        assert!(
            n.iter()
                .any(|x| x.contains("keep one instance of the class alive"))
                && !n
                    .iter()
                    .any(|x| x.contains("dlaTrack") || x.contains("another reading")),
            "{n:?}"
        );
        // A partial read is not a dlaTrack fix either, and the general sentence says so.
        let mut part = missed.clone();
        part.insert(
            "F1".parse().unwrap(),
            dla_core::queue::Miss {
                harness: "H1".into(),
                verdict: dla_core::trend::Verdict::NotWired,
                detail: format!(
                    "probe a.Reg._items {}: objects are frozen",
                    dla_core::harness::WIRING_PARTIAL_MARK
                ),
                writers: Vec::new(),
            },
        );
        let n = focus_notes(&part, &asked);
        assert!(
            n.iter()
                .any(|x| x.contains("cheaper") && x.contains("read only part of the holder"))
                && !n.iter().any(|x| x.contains("another reading")),
            "{n:?}"
        );
        // A failed path has its own note: a driver that calls the writers, never another reading.
        let mut pf = missed.clone();
        pf.insert(
            "F1".parse().unwrap(),
            dla_core::queue::Miss {
                harness: "H1".into(),
                verdict: dla_core::trend::Verdict::NotWired,
                detail: format!(
                    "probe a.Reg._items {}: no attribute",
                    dla_core::harness::WIRING_PATH_FAILED_MARK
                ),
                writers: Vec::new(),
            },
        );
        let n = focus_notes(&pf, &asked);
        assert!(
            n.iter().any(|x| x.contains("holder's path")
                && x.contains("call the code of the holder's writers")
                && x.contains("settles as not measured"))
                && !n.iter().any(|x| x.contains("another reading")),
            "{n:?}"
        );
        // No reason recorded has its own note, with the cause's own advice and no `another reading`.
        let mut unrec = missed.clone();
        unrec.insert(
            "F1".parse().unwrap(),
            dla_core::queue::Miss {
                harness: "H1".into(),
                verdict: dla_core::trend::Verdict::NotWired,
                detail: "probe a.Reg._items read nothing and no reason was recorded".into(),
                writers: Vec::new(),
            },
        );
        let n = focus_notes(&unrec, &asked);
        assert!(
            n.iter().any(|x| x.contains("no reason was recorded")
                && x.contains("read the limitations of the run"))
                && !n.iter().any(|x| x.contains("another reading")),
            "{n:?}"
        );
        // A field with no size is not a dlaTrack fix: its own note, and no Not wired note.
        missed.insert(
            "F1".parse().unwrap(),
            dla_core::queue::Miss {
                harness: "H1".into(),
                verdict: dla_core::trend::Verdict::NotWired,
                detail: "probe pkg.Cache.items could not read the field (type M has no length)"
                    .into(),
                writers: Vec::new(),
            },
        );
        let sized = focus_notes(&missed, &asked);
        assert!(
            !sized.iter().any(|n| n.starts_with("Not wired:")),
            "{sized:?}"
        );
        assert!(
            sized[0].contains("do not add dlaTrack") && sized[0].contains("count column"),
            "{sized:?}"
        );
        assert!(
            sized
                .iter()
                .any(|n| n.contains("the probe cannot read a size of that field kind")),
            "{sized:?}"
        );
        missed.insert(
            "F1".parse().unwrap(),
            dla_core::queue::Miss {
                harness: "H1".into(),
                verdict: dla_core::trend::Verdict::NotWired,
                detail: format!(
                    "probe pkg.Cache.items was never wired: {}Cache",
                    dla_core::harness::GO_UNTRACKED_MARK
                ),
                writers: Vec::new(),
            },
        );
        // No writer-call advice for a target nothing was measured for.
        assert!(
            !notes.iter().any(|n| n.starts_with("Focus harness")),
            "{notes:?}"
        );
        // A real miss next to it keeps the focus advice.
        missed.insert(
            "F2".parse().unwrap(),
            dla_core::queue::Miss {
                harness: "H1".into(),
                verdict: dla_core::trend::Verdict::NotExecuted,
                detail: "its code did not run".into(),
                writers: Vec::new(),
            },
        );
        let notes = focus_notes(&missed, &asked);
        assert!(
            notes.iter().any(|n| n.starts_with("Focus harness")),
            "{notes:?}"
        );
    }

    fn target() -> Target {
        Target {
            id: "F8".parse().unwrap(),
            site: "pkg/web_app.py:82".into(),
            holder: "static/global".into(),
            kind: "cache-decorator".into(),
            owner: "pkg.web_app._build".into(),
            message: Some("unbounded cache".into()),
            writers: (vec!["pkg/web_app.py:82 (_build)".into()], 1),
            removers: (vec![], 0),
            probe: Some("size of pkg.web_app._build (cache_info().currsize or len)".into()),
            instruction: instruction(
                "cache-decorator",
                "static/global",
                "pkg.web_app._build",
                "pkg/web_app.py:82",
            ),
            sibling_of: None,
            entry: None,
            feature_gate: None,
            feature_gaps: Vec::new(),
            feature_command: String::new(),
            writer_gap: Vec::new(),
            writer_gap_in: String::new(),
            setup_hold: String::new(),
            thread_keyed: false,
            key_note: None,
            adder: String::new(),
            ways_out: Vec::new(),
        }
    }

    #[test]
    fn the_block_goes_above_the_first_hook_with_its_indentation() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("dla_harness.py");
        fs::write(
            &p,
            "\"\"\"Fill the two DLA-HOOK bodies below.\"\"\"\n\ndef setup():\n    # DLA-HOOK setup: do it\n    raise X\n",
        )
        .unwrap();
        assert!(write_block(&p, "H2", &[target()]).unwrap());
        let text = fs::read_to_string(&p).unwrap();
        let hook = text.find("    # DLA-HOOK setup:").unwrap();
        let block = text.find("    # Targets of harness H2").unwrap();
        assert!(block < hook, "{text}");
        assert!(text.contains(
            "    # F8 at pkg/web_app.py:82: holder static/global, owner pkg.web_app._build\n"
        ));
        assert!(text.contains("call pkg.web_app._build with arguments that differ for every unit (derive them from key)"));
        assert!(text.contains("never reuse an earlier unit's key"));
        // This round replaces the `Also:` life line by the `Ways out:` line, printed once.
        assert!(text.contains(&format!("    # Ways out: {WAYS_OUT}\n")));
        assert!(text.contains("    # Ways out: a unit covers the life of the objects it touches (create, derive, use, end), and a unit that only takes paths that reach a remover adds and removes and shows no growth: in some units end the life another way"));
        assert!(!text.contains("# Also:"), "{text}");
        assert_eq!(text.matches("Ways out:").count(), 1, "{text}");
        assert!(text.starts_with("\"\"\"Fill"), "{text}");
    }

    #[test]
    fn a_thread_keyed_target_is_marked_and_the_paragraph_names_the_forms_of_each_runtime() {
        use dla_core::runtime::Runtime;
        let mut t = target();
        assert!(!t.lines().iter().any(|l| l.contains("threads:")));
        assert!(t.json()["thread_keyed"].is_null());
        t.thread_keyed = true;
        assert!(
            t.lines()
                .iter()
                .any(|l| l.starts_with("  threads: this holder is kept per thread"))
        );
        assert_eq!(t.json()["thread_keyed"], true);
        for (rt, forms) in [
            (
                Runtime::Jvm,
                &[
                    "common fork-join pool",
                    "executor service",
                    "new thread per unit",
                ][..],
            ),
            (
                Runtime::Python,
                &["thread pool executor", "new thread per unit"],
            ),
            (
                Runtime::Rust,
                &["std::thread::spawn", "small pool of threads"],
            ),
            (Runtime::Node, &["worker", "async contexts"]),
            (Runtime::Go, &["goroutines"]),
        ] {
            let note = thread_note(rt);
            assert!(note.contains("not only from the caller's thread"), "{note}");
            for f in forms {
                assert!(note.contains(f), "{rt:?}: {f}: {note}");
            }
        }
    }

    #[test]
    fn the_second_look_block_counts_six_slots_with_threads_and_five_without() {
        let missed = std::collections::BTreeMap::new();
        let five = second_look_notes(&missed, &[], "choice", false).join("\n");
        assert!(five.contains("starts with five slot variables"), "{five}");
        assert!(!five.contains("threads"), "{five}");
        let six = second_look_notes(&missed, &[], "choice", true).join("\n");
        assert!(six.contains("starts with six slot variables"), "{six}");
        assert!(
            six.contains("depth, ending, when, order, outcome, threads"),
            "{six}"
        );
        assert!(six.contains("the threads slot cannot be given up"), "{six}");
    }

    #[test]
    fn a_c_driver_gets_comment_pairs() {
        let b = block("H1", &[target()], None);
        assert!(
            b.lines()
                .all(|l| l.starts_with("/* ") && l.ends_with(" */")),
            "{b}"
        );
    }

    #[test]
    fn instructions_by_holder_kind() {
        assert!(
            instruction("cache-decorator", "static/global", "m.f", "a.py:1")
                .starts_with("call m.f with arguments")
        );
        assert!(
            instruction("", "container-field", "", "a.py:1")
                .starts_with("make every unit reach a writer")
        );
        assert!(
            instruction("", "static/global", "", "a.py:1")
                .starts_with("make every unit reach a writer")
        );
        assert!(
            instruction("", "registration-table", "", "a.py:1")
                .starts_with("register through the public API once per unit")
        );
        assert_eq!(
            instruction("", "thread-local", "", "a.py:9"),
            "make every unit run the code at a.py:9"
        );
    }

    #[test]
    fn the_enclosing_function_is_named_with_its_class() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("a.py"),
            "CACHE = {}\n\nclass C:\n    def put(self, k):\n        CACHE[k] = 1\n\ndef free(k):\n    CACHE[k] = 2\n",
        )
        .unwrap();
        assert_eq!(
            enclosing_name(dir.path(), "a.py:5").as_deref(),
            Some("C.put")
        );
        assert_eq!(
            enclosing_name(dir.path(), "a.py:8").as_deref(),
            Some("free")
        );
        assert_eq!(enclosing_name(dir.path(), "a.py:1"), None);
    }
    fn writer_target() -> Target {
        Target {
            id: "F3".parse().unwrap(),
            site: "a.py:1".into(),
            holder: "static/global".into(),
            kind: "container".into(),
            owner: "a.CACHE".into(),
            message: None,
            writers: (vec!["a.py:5 (C.put)".into()], 1),
            removers: (Vec::new(), 0),
            probe: None,
            instruction: "make every unit reach a writer".into(),
            sibling_of: None,
            entry: None,
            feature_gate: None,
            feature_gaps: Vec::new(),
            feature_command: String::new(),
            writer_gap: Vec::new(),
            writer_gap_in: String::new(),
            setup_hold: String::new(),
            thread_keyed: false,
            key_note: None,
            adder: String::new(),
            ways_out: Vec::new(),
        }
    }

    const TABLE_PY: &str = "class Table:\n    def add(self, k, v):\n        self._rows[k] = v\n\n    def close(self, k):\n        self._drop(k)\n\n    def refuse(self, k):\n        self._send()\n\n    def _drop(self, k):\n        del self._rows[k]\n\n    def _send(self):\n        pass\n";
    const TABLE_GO: &str = "package t\n\ntype Table struct{ rows map[string]int }\n\nfunc (t *Table) Add(k string) {\n\tt.rows[k] = 1\n}\n\nfunc (t *Table) Close(k string) {\n\tt.drop(k)\n}\n\nfunc (t *Table) Refuse(k string) {\n\tt.send()\n}\n\nfunc (t *Table) drop(k string) {\n\tdelete(t.rows, k)\n}\n\nfunc (t *Table) send() {}\n";
    const TABLE_JAVA: &str = "public class Table {\n    public void add(String k) { rows.put(k, 1); }\n    public void close(String k) { drop(k); }\n    public void refuse(String k) { send(); }\n    private void drop(String k) { rows.remove(k); }\n    private void send() { }\n}\n";

    /// A target whose adder is `adder` and whose removers are `removers` (all `file:line`).
    fn ways_target(adder: &str, removers: &[&str]) -> Target {
        let mut t = writer_target();
        t.adder = adder.to_owned();
        t.writers = (vec![format!("{adder} (add)")], 1);
        t.removers = (
            removers.iter().map(|r| format!("{r} (f)")).collect(),
            removers.len(),
        );
        t
    }

    fn ways_of(
        file: &str,
        text: &str,
        rt: dla_core::runtime::Runtime,
        adder: &str,
        removers: &[&str],
    ) -> Vec<String> {
        let dir = crate_tree(&[(file, text)]);
        let mut t = vec![ways_target(adder, removers)];
        add_ways_out(dir.path(), rt, &mut t);
        t.remove(0).ways_out
    }

    #[test]
    fn python_lists_the_ending_that_reaches_no_remover_and_not_the_ones_that_do() {
        let w = ways_of(
            "t.py",
            TABLE_PY,
            dla_core::runtime::Runtime::Python,
            "t.py:3",
            &["t.py:12"],
        );
        assert_eq!(
            w,
            ["ends without a remover: Table.refuse (t.py:8) (calls matched by name, 3 deep)"],
            "{w:?}"
        );
    }

    #[test]
    fn go_and_java_list_the_ending_that_reaches_no_remover() {
        let w = ways_of(
            "t.go",
            TABLE_GO,
            dla_core::runtime::Runtime::Go,
            "t.go:6",
            &["t.go:18"],
        );
        assert_eq!(
            w,
            ["ends without a remover: Table.Refuse (t.go:13) (calls matched by name, 3 deep)"],
            "{w:?}"
        );
        let w = ways_of(
            "Table.java",
            TABLE_JAVA,
            dla_core::runtime::Runtime::Jvm,
            "Table.java:2",
            &["Table.java:5"],
        );
        assert_eq!(
            w,
            ["ends without a remover: Table.refuse (Table.java:4) (calls matched by name, 3 deep)"],
            "{w:?}"
        );
    }

    #[test]
    fn an_ending_three_calls_from_a_remover_reaches_it_and_four_does_not() {
        let src = "class Table:\n    def add(self, k, v):\n        self._rows[k] = v\n\n    def abort(self, k):\n        self._a(k)\n\n    def _a(self, k):\n        self._b(k)\n\n    def _b(self, k):\n        self._drop(k)\n\n    def cancel(self, k):\n        self._c(k)\n\n    def _c(self, k):\n        self._a(k)\n\n    def _drop(self, k):\n        del self._rows[k]\n";
        let w = ways_of(
            "t.py",
            src,
            dla_core::runtime::Runtime::Python,
            "t.py:3",
            &["t.py:21"],
        );
        // abort -> _a -> _b -> _drop is three calls; cancel -> _c -> _a -> _b -> _drop is four.
        assert_eq!(
            w,
            ["ends without a remover: Table.cancel (t.py:14) (calls matched by name, 3 deep)"],
            "{w:?}"
        );
    }

    #[test]
    fn a_skipped_line_for_an_elif_says_the_branches_above_did_not_run() {
        let src = "class Table:\n    def add(self, k, v):\n        self._rows[k] = v\n\n    def release(self, k):\n        if self.a:\n            log()\n        elif self.closing:\n            return\n        del self._rows[k]\n";
        let w = ways_of(
            "t.py",
            src,
            dla_core::runtime::Runtime::Python,
            "t.py:3",
            &["t.py:10"],
        );
        assert_eq!(
            w,
            [
                "skipped: the remover at t.py:10 is not reached when `self.closing` and the branches above it did not run (leaves at line 9)"
            ],
            "{w:?}"
        );
    }

    #[test]
    fn a_remover_that_returns_early_gets_a_skipped_line_and_one_without_gets_none() {
        let src = "class Table:\n    def add(self, k, v):\n        self._rows[k] = v\n\n    def release(self, k):\n        if self.closing:\n            return\n        del self._rows[k]\n\n    def free(self, k):\n        del self._rows[k]\n";
        let w = ways_of(
            "t.py",
            src,
            dla_core::runtime::Runtime::Python,
            "t.py:3",
            &["t.py:8"],
        );
        assert_eq!(
            w,
            [
                "skipped: the remover at t.py:8 is not reached when `self.closing` (leaves at line 7)"
            ],
            "{w:?}"
        );
        let w = ways_of(
            "t.py",
            src,
            dla_core::runtime::Runtime::Python,
            "t.py:3",
            &["t.py:11"],
        );
        assert!(!w.iter().any(|l| l.starts_with("skipped:")), "{w:?}");
    }

    #[test]
    fn the_adders_file_comes_first_and_at_most_three_endings_and_two_skips_are_listed() {
        let table = "class Table:\n    def add(self, k, v):\n        self._rows[k] = v\n\n    def zap_fail(self):\n        pass\n\n    def stop(self):\n        pass\n\n    def timeout(self):\n        pass\n\n    def _fail(self):\n        pass\n\n    def _drop(self, k):\n        if a:\n            return\n        if b:\n            return\n        if c:\n            return\n        del self._rows[k]\n";
        let other = "def Abort_all():\n    pass\n\ndef Close_it():\n    pass\n";
        let dir = crate_tree(&[("s/t.py", table), ("s/o.py", other)]);
        let mut t = vec![ways_target("s/t.py:3", &["s/t.py:24"])];
        add_ways_out(dir.path(), dla_core::runtime::Runtime::Python, &mut t);
        let w = &t[0].ways_out;
        let ends: Vec<&str> = w
            .iter()
            .filter(|l| l.starts_with("ends without"))
            .map(|l| l.split(' ').nth(4).unwrap())
            .collect();
        // Three of the five (the private `_fail` is not one), the adder's file first.
        assert_eq!(
            ends,
            ["Table.stop", "Table.timeout", "Table.zap_fail"],
            "{w:?}"
        );
        // Two skipped lines of the three early exits, the nearest first.
        let skipped: Vec<&String> = w.iter().filter(|l| l.starts_with("skipped:")).collect();
        assert_eq!(skipped.len(), 2, "{w:?}");
        assert!(
            skipped[0].contains("`c`") && skipped[1].contains("`b`"),
            "{w:?}"
        );
    }

    #[test]
    fn at_most_two_guard_lines_of_the_adder_are_listed_nearest_first() {
        let src = "class Table:\n    def add(self, k, v):\n        if a:\n            if b:\n                if c:\n                    self._rows[k] = v\n";
        let dir = crate_tree(&[("t.py", src)]);
        let mut t = vec![ways_target("t.py:6", &[])];
        add_ways_out(dir.path(), dla_core::runtime::Runtime::Python, &mut t);
        assert_eq!(
            t[0].ways_out,
            [
                "adder runs when: if c (line 5)",
                "adder runs when: if b (line 4)"
            ]
        );
    }

    #[test]
    fn a_rust_target_gets_skipped_and_adder_runs_when_and_no_ends_line() {
        let src = "impl Q {\n    pub fn offer(&mut self, v: u32) {\n        if self.ready {\n            self.items.push(v);\n        }\n    }\n    pub fn take(&mut self) {\n        if self.draining {\n            return;\n        }\n        self.items.remove(0);\n    }\n    pub fn cancel(&mut self) {}\n}\n";
        let w = ways_of(
            "q.rs",
            src,
            dla_core::runtime::Runtime::Rust,
            "q.rs:4",
            &["q.rs:11"],
        );
        assert_eq!(
            w,
            [
                "skipped: the remover at q.rs:11 is not reached when `self.draining` (leaves at line 9)",
                "adder runs when: if self.ready (line 3)"
            ],
            "{w:?}"
        );
    }

    #[test]
    fn a_target_with_no_remover_gets_only_the_adder_lines_and_a_writer_gap_replaces_them() {
        let src = "class Table:\n    def add(self, k, v):\n        if self.open:\n            self._rows[k] = v\n\n    def close(self):\n        pass\n";
        let dir = crate_tree(&[("t.py", src)]);
        let mut t = vec![ways_target("t.py:4", &[]), ways_target("t.py:4", &[])];
        t[1].writer_gap = vec!["the function ran".to_owned()];
        add_ways_out(dir.path(), dla_core::runtime::Runtime::Python, &mut t);
        assert_eq!(t[0].ways_out, ["adder runs when: if self.open (line 3)"]);
        assert!(t[1].ways_out.is_empty(), "{:?}", t[1].ways_out);
    }

    #[test]
    fn only_the_first_eight_targets_with_a_writer_get_lines() {
        let src = "class Table:\n    def add(self, k, v):\n        if self.open:\n            self._rows[k] = v\n";
        let dir = crate_tree(&[("t.py", src)]);
        let mut t: Vec<Target> = (0..10).map(|_| ways_target("t.py:4", &[])).collect();
        // The first has no writer at all: it takes no place among the eight.
        t[0].writers = (Vec::new(), 0);
        add_ways_out(dir.path(), dla_core::runtime::Runtime::Python, &mut t);
        let got: Vec<bool> = t.iter().map(|x| !x.ways_out.is_empty()).collect();
        assert_eq!(
            got,
            [false, true, true, true, true, true, true, true, true, false]
        );
    }

    #[test]
    fn the_lines_stand_under_the_removers_line_and_the_block_has_one_ways_out_line() {
        let mut t = ways_target("t.py:3", &["t.py:12"]);
        t.ways_out = vec![
            "skipped: the remover at t.py:12 is not reached when `x` (leaves at line 11)"
                .to_owned(),
        ];
        let lines = t.lines();
        let at = lines
            .iter()
            .position(|l| l.starts_with("  removers:"))
            .unwrap();
        assert_eq!(
            lines[at + 1],
            "  skipped: the remover at t.py:12 is not reached when `x` (leaves at line 11)"
        );
        assert_eq!(t.json()["ways_out"], serde_json::json!(t.ways_out));
        let b = block("H1", &[t.clone(), t], Some("#"));
        assert_eq!(b.matches("# Ways out: a unit covers").count(), 1, "{b}");
        assert!(!b.contains("Also:"), "{b}");
    }

    #[test]
    fn an_entry_path_block_has_the_callers_the_key_and_the_rules_and_no_general_line() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("a.py"),
            "CACHE = {}\n\nclass C:\n    def put(self, k, v):\n        CACHE[k] = v\n\ndef serve(req):\n    return C().put(req.path, 1)\n",
        )
        .unwrap();
        let mut t = vec![writer_target()];
        add_entry_facts(dir.path(), dla_core::runtime::Runtime::Python, &mut t);
        assert_eq!(t[0].entry.as_ref().unwrap().writer_functions, ["C.put"]);
        let b = block("H5", &t, Some("#"));
        for want in [
            "# Entry-path harness H5:",
            "#   writer function: a.py:4 (C.put)",
            "#       hop 1: serve [public] (a.py:8)",
            "(matched by name",
            "#     key from: parameter `k`, `v` of C.put",
            "#       a.py:8 (serve): k = req.path, v = 1",
            "# Rules of an entry-path unit:",
            "#   to do: reach it through the project's public entry points, with data a caller controls",
        ] {
            assert!(b.contains(want), "{want}\n{b}");
        }
        assert!(!b.contains("In general:"), "{b}");
        assert!(
            b.contains("# - a unit covers the life of the objects it touches"),
            "{b}"
        );
        // A harness that is not entry-path keeps its block.
        let plain = block("H5", &[writer_target()], Some("#"));
        assert!(plain.contains("In general:") && !plain.contains("Rules of an entry-path unit"));
    }

    #[test]
    fn a_runtime_without_a_reader_of_calls_says_not_computed() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("lib.rs"), "fn put() {}\n").unwrap();
        let mut t = vec![writer_target()];
        add_entry_facts(dir.path(), dla_core::runtime::Runtime::Rust, &mut t);
        let lines = t[0].entry.as_ref().unwrap().lines.join("\n");
        assert!(lines.contains("callers: not computed"), "{lines}");
        assert!(lines.contains("key from: not computed"), "{lines}");
    }

    fn crate_tree(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (rel, text) in files {
            let p = dir.path().join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, text).unwrap();
        }
        dir
    }

    #[test]
    fn a_module_declared_behind_a_feature_names_it_down_the_tree() {
        let dir = crate_tree(&[
            (
                "src/lib.rs",
                "pub mod plain;

#[cfg(feature = \"rt\")]\n#[doc(hidden)]
pub mod task;

#[cfg(not(feature = \"rt\"))]
mod fallback;
#[cfg(all(feature = \"io\", unix))]
mod sys;
",
            ),
            (
                "src/plain.rs",
                "pub static A: u8 = 0;
",
            ),
            (
                "src/task/mod.rs",
                "#[cfg(feature = \"time\")]
mod pinned;
mod open;
",
            ),
            (
                "src/task/pinned.rs",
                "pub static B: u8 = 0;
",
            ),
            (
                "src/task/open.rs",
                "pub static C: u8 = 0;
",
            ),
            (
                "src/fallback.rs",
                "pub static D: u8 = 0;
",
            ),
            (
                "src/sys.rs",
                "pub static E: u8 = 0;
",
            ),
            (
                "src/bin/tool.rs",
                "fn main() {}
",
            ),
        ]);
        let gate = |f: &str| feature_gate(dir.path(), f);
        assert!(gate("src/plain.rs").is_empty());
        assert_eq!(gate("src/task/mod.rs"), ["rt"]);
        // Two declarations down: the features of both, sorted.
        assert_eq!(gate("src/task/pinned.rs"), ["rt", "time"]);
        assert_eq!(gate("src/task/open.rs"), ["rt"]);
        // A `not(..)` gate is not read as a requirement; `all(..)` names its feature.
        assert!(gate("src/fallback.rs").is_empty());
        assert_eq!(gate("src/sys.rs"), ["io"]);
        // A file nothing declares (a binary) has no gate.
        assert!(gate("src/bin/tool.rs").is_empty());
        assert!(gate("src/lib.rs").is_empty());
    }

    #[test]
    fn a_module_inside_a_cfg_macro_block_is_gated_by_the_macro_features() {
        let dir = crate_tree(&[
            (
                "src/lib.rs",
                "mod cfg;\n\ncfg_rt! {\n    pub mod context;\n    pub mod task;\n}\n\ncfg_time! {\n    pub mod time;\n}\n\npub mod sync;\n",
            ),
            (
                "src/cfg.rs",
                "macro_rules! cfg_rt {\n    ($($item:item)*) => {\n        $(\n            #[cfg(feature = \"rt\")]\n            #[cfg_attr(docsrs, doc(cfg(feature = \"rt\")))]\n            $item\n        )*\n    }\n}\n\nmacro_rules! cfg_time {\n    ($($item:item)*) => {\n        $(\n            #[cfg(feature = \"time\")]\n            $item\n        )*\n    }\n}\n",
            ),
            ("src/task/spawn_pinned.rs", "pub static A: u8 = 0;\n"),
            ("src/task/mod.rs", "mod spawn_pinned;\n"),
            ("src/sync.rs", "pub static B: u8 = 0;\n"),
            ("src/time.rs", "pub static C: u8 = 0;\n"),
        ]);
        assert_eq!(feature_gate(dir.path(), "src/task/spawn_pinned.rs"), ["rt"]);
        assert_eq!(feature_gate(dir.path(), "src/time.rs"), ["time"]);
        assert!(feature_gate(dir.path(), "src/sync.rs").is_empty());
    }

    #[test]
    fn a_module_file_beside_its_parent_is_found_by_the_parent_name() {
        let dir = crate_tree(&[
            (
                "src/lib.rs",
                "#[cfg(feature = \"net\")]\nmod net;
",
            ),
            (
                "src/net.rs",
                "mod tcp;
",
            ),
            (
                "src/net/tcp.rs",
                "pub static T: u8 = 0;
",
            ),
        ]);
        assert_eq!(feature_gate(dir.path(), "src/net/tcp.rs"), ["net"]);
    }

    #[test]
    fn the_gate_line_says_what_to_generate_with_or_what_the_build_has() {
        let dir = crate_tree(&[
            (
                "src/lib.rs",
                "#[cfg(feature = \"rt\")]\nmod task;
",
            ),
            (
                "src/task.rs",
                "pub static A: u8 = 0;
",
            ),
        ]);
        let mut t = target();
        t.site = "src/task.rs:1".into();
        let mut list = [t];
        add_feature_gates(dir.path(), &mut list, &[]);
        let b = block("H1", &list, Some("//"));
        assert!(
            b.contains("//   behind feature rt: generate with --features rt (this harness is built without it)"),
            "{b}"
        );
        add_feature_gates(dir.path(), &mut list, &["rt".to_owned()]);
        let b = block("H1", &list, Some("//"));
        assert!(
            b.contains("//   behind feature rt: the driver is built with --features rt"),
            "{b}"
        );
        // A site that is not Rust is left alone.
        let mut py = target();
        py.site = "pkg/a.py:3".into();
        let mut list = [py];
        add_feature_gates(dir.path(), &mut list, &[]);
        assert!(list[0].feature_gate.is_none());
    }
    #[test]
    fn gated_sites_inside_functions_are_in_the_block_and_the_attention_until_the_feature_is_on() {
        use super::super::feature_sites::add_feature_gaps;
        let dir = crate_tree(&[
            (
                "Cargo.toml",
                "[package]\nname = \"t\"\n\n[features]\nenable = []\n",
            ),
            ("src/lib.rs", "mod span;\n"),
            (
                "src/span.rs",
                "pub static A: u8 = 0;\npub fn f() {\n    #[cfg(feature = \"enable\")]\n    {}\n}\n",
            ),
        ]);
        let mut t = target();
        t.site = "src/span.rs:1".into();
        let mut list = [t];
        let rec = add_feature_gaps(dir.path(), &mut list, &[], false, false, None);
        let b = block("H1", &list, Some("//"));
        assert!(
            b.contains("//   feature enable (1 gated site in src/span.rs, 1 in the crate) off by default and the harness is built without it, so the code behind it does not run in it: regenerate it with dla harness gen --lang rust --driver --features enable --probe F8"),
            "{b}"
        );
        assert_eq!(rec.gaps["F8"].len(), 1);
        let att = feature_attention(&list);
        assert_eq!(att.len(), 1, "{att:?}");
        assert!(
            att[0].starts_with("feature enable is off by default: 1 target has code behind it (gated sites in the crate: 1)"),
            "{att:?}"
        );
        assert!(list[0].json()["feature_sites"].as_str().is_some());
        // The feature on: nothing is said, nothing recorded.
        let rec = add_feature_gaps(
            dir.path(),
            &mut list,
            &["enable".to_owned()],
            false,
            false,
            None,
        );
        let b = block("H1", &list, Some("//"));
        assert!(!b.contains("feature enable"), "{b}");
        assert!(rec.gaps.is_empty());
        assert!(feature_attention(&list).is_empty());
        assert!(list[0].json()["feature_sites"].is_null());
    }

    #[test]
    fn the_command_repeats_the_workload_the_no_default_flag_and_the_features_already_on() {
        use super::super::feature_sites::add_feature_gaps;
        let dir = crate_tree(&[
            (
                "m/Cargo.toml",
                "[package]\nname = \"m\"\n\n[features]\nold = []\nenable = []\n",
            ),
            ("m/src/lib.rs", "#[cfg(feature = \"enable\")]\nfn a() {}\n"),
        ]);
        let mut t = target();
        t.site = "m/src/lib.rs:1".into();
        let mut list = [t];
        let rec = add_feature_gaps(
            dir.path(),
            &mut list,
            &["old".to_owned()],
            true,
            false,
            Some("rust:test:m/Cargo.toml"),
        );
        let want = "dla harness gen --lang rust --driver --workload rust:test:m/Cargo.toml --no-default-features --features old,enable --probe F8";
        assert_eq!(rec.command, want);
        assert_eq!(list[0].feature_command, want);
    }

    fn facts(
        param: bool,
        constant: bool,
        startup: bool,
        depth: u8,
    ) -> dla_core::census::HolderFacts {
        use dla_core::census::{HolderFacts, SiteFact, SiteKind};
        HolderFacts {
            writer_sites: vec![SiteFact {
                site: "a:1".into(),
                kind: SiteKind::Insert,
                depth,
                function: Some("of".into()),
                init: false,
                startup,
                startup_via: Vec::new(),
                param,
                constant,
                exported: false,
                thread_init: false,
            }],
            ..HolderFacts::default()
        }
    }

    #[test]
    fn a_key_the_caller_passes_gets_one_line_per_runtime_and_nothing_else_does() {
        use dla_core::runtime::Runtime;
        let f = facts(true, false, false, 0);
        for (rt, want) in [
            (Runtime::Jvm, "a lambda that captures a local of the unit"),
            (Runtime::Jvm, "LambdaMetafactory.altMetafactory"),
            (
                Runtime::Node,
                "a function or object literal evaluated inside the unit",
            ),
            (
                Runtime::Python,
                "a module-level function or object is ONE object",
            ),
            (Runtime::Go, "a package-level func value is ONE object"),
            (Runtime::Rust, "a new allocation per unit"),
        ] {
            let n = key_note(rt, &f).unwrap_or_default();
            assert!(n.contains(want), "{rt:?}: {n}");
            assert!(n.contains("the key comes from the caller"), "{n}");
            assert!(
                n.contains("A key compared by value") && n.contains("compared by identity"),
                "{n}"
            );
        }
        // The census does not say the key is a parameter, or it is a constant, or it is set
        // at start-up, or the insert is on an element: no line.
        for no in [
            facts(false, false, false, 0),
            facts(true, true, false, 0),
            facts(true, false, true, 0),
            facts(true, false, false, 1),
            dla_core::census::HolderFacts::default(),
        ] {
            assert!(key_note(Runtime::Jvm, &no).is_none(), "{no:?}");
        }
        // It is a line of the target block.
        let mut t = target();
        t.key_note = key_note(Runtime::Jvm, &f);
        let lines = t.lines();
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("  key: the key comes from the caller")),
            "{lines:?}"
        );
        assert!(target().lines().iter().all(|l| !l.starts_with("  key:")));
        // The long explanation is in the block once, however many targets have the line.
        let mut three = vec![t.clone(), t.clone(), t];
        three[1].id = "F9".parse().unwrap();
        three[2].id = "F10".parse().unwrap();
        let b = block("H1", &three, Some("//"));
        assert_eq!(b.matches("A key compared by identity").count(), 1, "{b}");
        assert_eq!(
            b.matches("  key: the key comes from the caller").count(),
            3,
            "{b}"
        );
        assert!(
            b.contains(
                "Key objects (the targets marked `key:` below): the key comes from the caller"
            ),
            "{b}"
        );
        assert!(
            !b.contains("LambdaMetafactory") || b.matches("LambdaMetafactory").count() == 1,
            "{b}"
        );
    }
}
