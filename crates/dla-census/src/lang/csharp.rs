//! C# holders.
//!
//! What is read, per file, from the syntax tree:
//!
//! - fields and auto-properties that can keep objects alive: static and instance collections,
//!   registries, stored delegates, timers and threads kept in a field, thread-locals;
//! - events (`event Action<T> Tick;`), the table that subscribers are added to;
//! - subscription sites (`feed.Tick += handler;`, one site per statement);
//! - timers and threads created with `new` (`new Timer(..)`, `new Thread(..)`), whether or not
//!   the result is kept.
//!
//! Owners are written `Ns.Type.Member` (`Ns.Outer.Inner.Method` for a site inside a method):
//! the namespace of a block or file-scoped declaration, the enclosing types by their source
//! names (no generic arity), and the member. A constructor is `.ctor` and a static one
//! `.cctor`, as the runtime names them.

use std::collections::HashSet;

use dla_core::finding::{Holder, Region};

use super::{Cx, assigned_name};
use crate::{
    ast::{self, ancestors, children_of, last_word, text, visit},
    model::{ProjectInfo, Raw, Scope},
    parse::tree_sitter::Node,
    vocab,
};

/// Node kinds that declare a type.
pub const CLASS_KINDS: &[&str] = &[
    "class_declaration",
    "struct_declaration",
    "interface_declaration",
    "record_declaration",
];

/// Node kinds that declare a method or a constructor.
pub const FN_KINDS: &[&str] = &[
    "method_declaration",
    "constructor_declaration",
    "local_function_statement",
];

/// Node kinds a site is attributed to by name (a method, a constructor, a property, an event).
const MEMBER_KINDS: &[&str] = &[
    "method_declaration",
    "constructor_declaration",
    "destructor_declaration",
    "operator_declaration",
    "property_declaration",
    "event_declaration",
    "indexer_declaration",
];

fn without_bom(src: &str) -> &str {
    src.strip_prefix('\u{feff}').unwrap_or(src)
}

/// The modifier words of a declaration (`public`, `static`, ...).
fn modifiers<'a>(n: Node<'_>, src: &'a str) -> Vec<&'a str> {
    let mut c = n.walk();
    n.children(&mut c)
        .filter(|m| m.kind() == "modifier")
        .map(|m| text(m, src).trim())
        .collect()
}

fn has(mods: &[&str], word: &str) -> bool {
    mods.contains(&word)
}

fn name_of<'a>(n: Node<'_>, src: &'a str) -> Option<&'a str> {
    n.child_by_field_name("name").map(|c| text(c, src).trim())
}

/// The dotted namespace around `n`: the block namespaces it sits in, outermost first, below a
/// file-scoped one.
fn namespace_of(n: Node<'_>, src: &str) -> String {
    let mut parts: Vec<String> = ancestors(n)
        .filter(|a| a.kind() == "namespace_declaration")
        .filter_map(|a| name_of(a, src).map(str::to_owned))
        .collect();
    parts.reverse();
    let mut root = n;
    while let Some(p) = root.parent() {
        root = p;
    }
    let mut c = root.walk();
    let scoped = root
        .children(&mut c)
        .find(|k| {
            k.kind() == "file_scoped_namespace_declaration" && k.start_byte() < n.start_byte()
        })
        .and_then(|k| name_of(k, src));
    if let Some(s) = scoped {
        parts.insert(0, s.to_owned());
    }
    parts.join(".")
}

/// The enclosing types of `n`, outermost first, by source name.
fn types_of(n: Node<'_>, src: &str) -> Vec<String> {
    let mut v: Vec<String> = ancestors(n)
        .filter(|a| CLASS_KINDS.contains(&a.kind()))
        .filter_map(|a| name_of(a, src).map(str::to_owned))
        .collect();
    v.reverse();
    v
}

/// The member that holds `n` (the outermost one: a local function or a lambda belongs to its
/// method), as `(name, first line, last line)`.
fn member_of(n: Node<'_>, src: &str) -> Option<(String, u32, u32)> {
    let m = ancestors(n)
        .filter(|a| MEMBER_KINDS.contains(&a.kind()))
        .last()?;
    let name = match m.kind() {
        "constructor_declaration" => {
            if has(&modifiers(m, src), "static") {
                ".cctor".to_owned()
            } else {
                ".ctor".to_owned()
            }
        }
        "destructor_declaration" => "Finalize".to_owned(),
        "operator_declaration" => "op".to_owned(),
        "indexer_declaration" => "Item".to_owned(),
        _ => name_of(m, src)?.to_owned(),
    };
    Some((name, ast::line(m), ast::end_line(m)))
}

/// `Ns.Outer.Inner` of a declaration, or with `.member` appended.
fn type_path(n: Node<'_>, src: &str) -> String {
    let mut parts = Vec::new();
    let ns = namespace_of(n, src);
    if !ns.is_empty() {
        parts.push(ns);
    }
    parts.extend(types_of(n, src));
    parts.join(".")
}

fn join(base: &str, rest: &str) -> String {
    if base.is_empty() {
        rest.to_owned()
    } else {
        format!("{base}.{rest}")
    }
}

fn owner_of(n: Node<'_>, src: &str, member: Option<&str>) -> String {
    let base = type_path(n, src);
    match (base.is_empty(), member) {
        (_, None) => base,
        (true, Some(m)) => m.to_owned(),
        (false, Some(m)) => format!("{base}.{m}"),
    }
}

/// Type names declared with a field of their own type.
/// The text with the closing braces a cut-off file lacks added at its end, when that makes it
/// parse; `None` when the file needs no repair or the repair does not help. The parser puts
/// the members of an unclosed class in no class, so their holders would be lost.
pub fn closed(src: &str) -> Option<String> {
    let mut depth = 0i64;
    for c in src.chars() {
        match c {
            '{' => depth += 1,
            '}' => depth -= 1,
            _ => {}
        }
    }
    if !(1..=64).contains(&depth) {
        return None;
    }
    let mut fixed = String::from(src);
    fixed.push('\n');
    fixed.push_str(&"}".repeat(depth as usize));
    let tree = crate::parse::parse(crate::parse::Lang::CSharp, &fixed).ok()?;
    (!tree.root_node().has_error()).then_some(fixed)
}

pub fn selfref(src: &str) -> Vec<String> {
    use crate::parse::{Lang, parse};
    let src = without_bom(src);
    let Ok(tree) = parse(Lang::CSharp, src) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    visit(tree.root_node(), &mut |n| {
        if !CLASS_KINDS.contains(&n.kind()) {
            return;
        }
        let (Some(name), Some(body)) = (name_of(n, src), n.child_by_field_name("body")) else {
            return;
        };
        for f in children_of(body, "field_declaration") {
            let ty = f
                .named_child((f.named_child_count().saturating_sub(1)) as u32)
                .and_then(|v| v.child_by_field_name("type"))
                .map(|t| text(t, src));
            if ty.and_then(ast::first_word) == Some(name) {
                out.push(name.to_owned());
            }
        }
    });
    out
}

/// The unqualified name of a type as written (`System.Collections.Generic.List<int>` gives
/// `List<int>`, `Dictionary<K, V>` is unchanged).
fn short_type(ty: &str) -> &str {
    let ty = ty.trim();
    let head_end = ty.find('<').unwrap_or(ty.len());
    let head = &ty[..head_end];
    let cut = head.rfind('.').map_or(0, |i| i + 1);
    &ty[cut..]
}

/// Whether a declared type is a collection of timers: an array of timers, or a generic
/// container whose element (the last type argument, so the value of a dictionary) is a
/// timer. The dump-side adapter uses the same rule for the type text of a heap path.
pub fn holds_timers(ty: &str) -> bool {
    let ty = ty.trim().trim_end_matches('?').trim();
    if let Some(elem) = ty.strip_suffix("[]") {
        return vocab::cs_timer().is_match(elem.trim().trim_end_matches('?'));
    }
    let Some(open) = ty.find('<') else {
        return false;
    };
    let Some(inner) = ty[open + 1..].strip_suffix('>') else {
        return false;
    };
    if !vocab::cs_container().is_match(short_type(&ty[..open])) {
        return false;
    }
    let mut depth = 0usize;
    let mut start = 0;
    for (i, c) in inner.char_indices() {
        match c {
            '<' | '[' => depth += 1,
            '>' | ']' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => start = i + 1,
            _ => {}
        }
    }
    vocab::cs_timer().is_match(inner[start..].trim().trim_end_matches('?'))
}

/// What a field or property is, from its declared type and name, or `None` when it cannot
/// keep a growing structure alive.
struct FieldSpec<'a> {
    ty: &'a str,
    name: &'a str,
    is_static: bool,
    class: &'a str,
    init: &'a str,
    thread_static: bool,
}

fn classify_field(f: &FieldSpec<'_>, info: &ProjectInfo) -> Option<(&'static str, Holder, Region)> {
    let ty = short_type(f.ty);
    if f.thread_static || vocab::cs_thread_local().is_match(ty) {
        return Some(("thread-local", Holder::ThreadLocal, Region::Heap));
    }
    if vocab::cs_scalar().is_match(ty) {
        return None;
    }
    if vocab::jvm_lockish_name().is_match(f.name) && !vocab::cs_container().is_match(ty) {
        return None;
    }
    let container = vocab::cs_container().is_match(ty);
    if vocab::cs_timer().is_match(f.ty.trim().trim_end_matches('?')) {
        return Some(("timer-field", Holder::RegistrationTable, Region::Heap));
    }
    // A collection of timers is a registration table: each timer in it is registered with
    // the runtime's timer queue and keeps its callback target alive until it is disposed.
    if holds_timers(f.ty) {
        return Some((
            if f.is_static {
                "static-registry"
            } else {
                "registry-field"
            },
            Holder::RegistrationTable,
            Region::Heap,
        ));
    }
    if vocab::cs_thread().is_match(f.ty.trim().trim_end_matches('?')) {
        return Some(("spawned-unit-field", Holder::BlockedStack, Region::NonHeap));
    }
    if vocab::cs_functional().is_match(ty) && !container {
        return Some((
            if f.is_static {
                "static-closure"
            } else {
                "closure-field"
            },
            Holder::ClosureContinuation,
            Region::Heap,
        ));
    }
    let registration =
        vocab::registration_name().is_match(f.name) || vocab::registration_name().is_match(ty);
    if registration && (container || f.is_static) {
        return Some((
            if f.is_static {
                "static-registry"
            } else {
                "registry-field"
            },
            Holder::RegistrationTable,
            Region::Heap,
        ));
    }
    let base = ast::first_word(ty).unwrap_or("");
    if f.is_static {
        return Some((
            if container {
                "static-container"
            } else {
                "static-field"
            },
            Holder::StaticGlobal,
            Region::Heap,
        ));
    }
    let selfref = info.selfref.contains(base);
    let made_here = f.init.trim_start().starts_with("new")
        && vocab::cs_container().is_match(short_type(
            f.init.trim_start().trim_start_matches("new").trim_start(),
        ));
    if container
        || made_here
        || (selfref && super::link_name(f.name))
        || (selfref && base == f.class)
    {
        return Some(("container-field", Holder::ContainerField, Region::Heap));
    }
    None
}

/// Private to its class: marked `private`, or with no accessibility word at all.
fn is_private(mods: &[&str]) -> bool {
    has(mods, "private")
        || !(has(mods, "public") || has(mods, "internal") || has(mods, "protected"))
}

/// Pushes the holder of one declared field or property.
#[allow(clippy::too_many_arguments)]
fn push_member(
    found: &mut Vec<Raw>,
    cx: &Cx<'_>,
    decl: Node<'_>,
    src: &str,
    name: &str,
    ty: &str,
    init: &str,
    mods: &[&str],
    line: u32,
) {
    let Some(class) = ancestors(decl).find(|a| CLASS_KINDS.contains(&a.kind())) else {
        return;
    };
    let in_interface = class.kind() == "interface_declaration";
    if has(mods, "const") || in_interface && !has(mods, "static") {
        return;
    }
    let is_static = has(mods, "static");
    let thread_static = {
        let mut c = decl.walk();
        decl.children(&mut c)
            .filter(|k| k.kind() == "attribute_list")
            .any(|k| text(k, src).contains("ThreadStatic"))
    };
    let class_name = name_of(class, src).unwrap_or("");
    let spec = FieldSpec {
        ty,
        name,
        is_static,
        class: class_name,
        init,
        thread_static,
    };
    let Some((kind, holder, region)) = classify_field(&spec, cx.info) else {
        return;
    };
    let owner = owner_of(decl, src, Some(name));
    let private = is_private(mods);
    let scope = if private && !is_static {
        Scope::File
    } else {
        Scope::Project
    };
    found.push(
        Raw::new(kind, holder, region, &cx.file.rel, line, owner).tracking(
            name,
            scope,
            !is_static && !private,
        ),
    );
}

/// The initial value of a declarator: the expression after its `=`.
fn declarator_value<'t>(d: Node<'t>) -> Option<Node<'t>> {
    let mut c = d.walk();
    let mut seen_eq = false;
    for k in d.children(&mut c) {
        if k.kind() == "=" {
            seen_eq = true;
        } else if seen_eq && k.is_named() {
            return Some(k);
        }
    }
    None
}

/// An auto-property (no accessor with a body) or a property with an initializer: it has a
/// backing field.
fn is_stored_property(p: Node<'_>) -> bool {
    let Some(acc) = p.child_by_field_name("accessors") else {
        return false;
    };
    let mut c = acc.walk();
    acc.named_children(&mut c)
        .filter(|a| a.kind() == "accessor_declaration")
        .all(|a| a.child_by_field_name("body").is_none())
}

/// True when the name of a handler or an event says a subscription.
fn handler_like(name: &str) -> bool {
    static R: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = R.get_or_init(|| {
        regex::Regex::new(r"^(?:On|Handle)[A-Z]|^[A-Z]\w*_[A-Z]\w*$").expect("static")
    });
    vocab::registration_name().is_match(name) || re.is_match(name)
}

/// True for `left += right` that adds a subscriber to an event.
fn is_subscription(left: Node<'_>, right: Node<'_>, src: &str, events: &HashSet<String>) -> bool {
    if !matches!(
        left.kind(),
        "identifier" | "member_access_expression" | "conditional_access_expression"
    ) {
        return false;
    }
    let event = last_word(text(left, src)).unwrap_or("");
    match right.kind() {
        "lambda_expression" | "anonymous_method_expression" => true,
        "object_creation_expression" | "implicit_object_creation_expression" => {
            events.contains(event) || handler_like(event)
        }
        "identifier" | "member_access_expression" => {
            let r = last_word(text(right, src)).unwrap_or("");
            events.contains(event) || handler_like(r)
        }
        _ => false,
    }
}

/// True when `name` is declared as a local variable or a parameter inside `scope`.
fn declared_in(scope: Node<'_>, name: &str, src: &str) -> bool {
    let mut found = false;
    visit(scope, &mut |n| {
        if found {
            return;
        }
        let hit = match n.kind() {
            "variable_declarator" | "parameter" => name_of(n, src),
            _ => None,
        };
        found = hit == Some(name);
    });
    found
}

/// The creation kinds read from `new T(..)`: the type's unqualified name decides.
fn creation_kind(ty: &str) -> Option<(&'static str, Holder, Region)> {
    let ty = ty.trim();
    if vocab::cs_timer().is_match(ty) {
        return Some(("timer", Holder::RegistrationTable, Region::Heap));
    }
    if vocab::cs_thread().is_match(ty) {
        return Some(("thread", Holder::BlockedStack, Region::NonHeap));
    }
    None
}

/// Finds the holders of one C# file.
pub fn holders(cx: &mut Cx<'_>, root: Node<'_>) {
    let src = without_bom(cx.src());
    let mut found: Vec<Raw> = Vec::new();
    // Events declared in this file: `x.Name += handler` names one of them.
    let mut events: HashSet<String> = HashSet::new();
    visit(root, &mut |n| match n.kind() {
        "event_field_declaration" => {
            for d in declarators(n) {
                if let Some(nm) = name_of(d, src) {
                    events.insert(nm.to_owned());
                }
            }
        }
        "event_declaration" => {
            if let Some(nm) = name_of(n, src) {
                events.insert(nm.to_owned());
            }
        }
        _ => {}
    });
    visit(root, &mut |n| match n.kind() {
        "field_declaration" => {
            let mods = modifiers(n, src);
            let Some(vd) = ast::child_of(n, "variable_declaration") else {
                return;
            };
            let ty = vd.child_by_field_name("type").map_or("", |t| text(t, src));
            for d in children_of(vd, "variable_declarator") {
                let Some(name) = name_of(d, src) else {
                    continue;
                };
                let init = declarator_value(d).map_or("", |v| text(v, src));
                push_member(&mut found, cx, n, src, name, ty, init, &mods, ast::line(d));
            }
        }
        "property_declaration" => {
            let mods = modifiers(n, src);
            if n.child_by_field_name("value")
                .is_some_and(|v| v.kind() == "arrow_expression_clause")
                || !is_stored_property(n)
            {
                return;
            }
            let (Some(name), Some(ty)) = (name_of(n, src), n.child_by_field_name("type")) else {
                return;
            };
            let init = n.child_by_field_name("value").map_or("", |v| text(v, src));
            push_member(
                &mut found,
                cx,
                n,
                src,
                name,
                text(ty, src),
                init,
                &mods,
                ast::line(n),
            );
        }
        "record_declaration" | "class_declaration" | "struct_declaration" => {
            // The positional parameters of a record are its properties.
            if n.kind() != "record_declaration" {
                return;
            }
            let Some(params) = ast::child_of(n, "parameter_list") else {
                return;
            };
            let class_name = name_of(n, src).unwrap_or("");
            for p in children_of(params, "parameter") {
                let (Some(name), Some(ty)) = (name_of(p, src), p.child_by_field_name("type"))
                else {
                    continue;
                };
                let spec = FieldSpec {
                    ty: text(ty, src),
                    name,
                    is_static: false,
                    class: class_name,
                    init: "",
                    thread_static: false,
                };
                let Some((kind, holder, region)) = classify_field(&spec, cx.info) else {
                    continue;
                };
                let owner = join(&type_path(n, src), &format!("{class_name}.{name}"));
                found.push(
                    Raw::new(kind, holder, region, &cx.file.rel, ast::line(p), owner).tracking(
                        name,
                        Scope::File,
                        true,
                    ),
                );
            }
        }
        "event_field_declaration" => {
            for d in declarators(n) {
                let Some(name) = name_of(d, src) else {
                    continue;
                };
                let owner = owner_of(n, src, Some(name));
                let kind = if has(&modifiers(n, src), "static") {
                    "static-event"
                } else {
                    "event-field"
                };
                found.push(
                    Raw::new(
                        kind,
                        Holder::RegistrationTable,
                        Region::Heap,
                        &cx.file.rel,
                        ast::line(d),
                        owner,
                    )
                    .tracking(name, Scope::Project, false),
                );
            }
        }
        "event_declaration" => {
            let Some(name) = name_of(n, src) else { return };
            let owner = owner_of(n, src, Some(name));
            let kind = if has(&modifiers(n, src), "static") {
                "static-event"
            } else {
                "event-field"
            };
            found.push(
                Raw::new(
                    kind,
                    Holder::RegistrationTable,
                    Region::Heap,
                    &cx.file.rel,
                    ast::line(n),
                    owner,
                )
                .tracking(name, Scope::Project, false),
            );
        }
        "assignment_expression" => {
            let op = n
                .child_by_field_name("operator")
                .map_or("", |o| text(o, src));
            if op != "+=" {
                return;
            }
            let (Some(left), Some(right)) = (
                n.child_by_field_name("left"),
                n.child_by_field_name("right"),
            ) else {
                return;
            };
            if !is_subscription(left, right, src, &events) {
                return;
            }
            let event = last_word(text(left, src)).unwrap_or("");
            let member = member_of(n, src);
            let owner = owner_of(n, src, member.as_ref().map(|m| m.0.as_str()));
            found.push(
                Raw::new(
                    "event-subscription",
                    Holder::RegistrationTable,
                    Region::Heap,
                    &cx.file.rel,
                    ast::line(n),
                    owner,
                )
                .tracking(event, Scope::Project, false),
            );
        }
        "object_creation_expression" => {
            let Some(ty) = n.child_by_field_name("type") else {
                return;
            };
            let Some((kind, holder, region)) = creation_kind(text(ty, src)) else {
                return;
            };
            // The creation that initialises a field is that field's holder (read above).
            if ancestors(n)
                .take(4)
                .any(|a| matches!(a.kind(), "field_declaration" | "property_declaration"))
                && member_of(n, src).is_none()
            {
                return;
            }
            let member = member_of(n, src);
            let owner = owner_of(n, src, member.as_ref().map(|m| m.0.as_str()));
            let mut raw = Raw::new(kind, holder, region, &cx.file.rel, ast::line(n), owner);
            if let Some((name, is_member)) = assigned_name(n, src) {
                let scope_node = ancestors(n).find(|a| MEMBER_KINDS.contains(&a.kind()));
                let local = !is_member && scope_node.is_some_and(|s| declared_in(s, &name, src));
                let scope = match (&member, local) {
                    (Some((_, a, b)), true) => Scope::Lines(*a, *b),
                    _ => Scope::Project,
                };
                raw = raw.tracking(&name, scope, false);
            }
            found.push(raw);
        }
        _ => {}
    });
    // One line can declare several members (`A { get; } = new(); B { get; } = new();`).
    let mut seen: HashSet<(u32, &'static str, String)> = HashSet::new();
    found.retain(|r| seen.insert((r.line, r.holder.as_str(), r.owner.clone())));
    cx.out.extend(found);
}

/// The declarators of an event field declaration.
fn declarators<'t>(n: Node<'t>) -> Vec<Node<'t>> {
    match ast::child_of(n, "variable_declaration") {
        Some(vd) => children_of(vd, "variable_declarator"),
        None => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::SourceFile,
        parse::{Lang, parse},
    };

    fn run(src: &str) -> Vec<Raw> {
        let f = SourceFile {
            rel: "src/A.cs".into(),
            text: src.into(),
            lang: Lang::CSharp,
            is_test: false,
        };
        let mut info = ProjectInfo::default();
        info.selfref.extend(selfref(src));
        let tree = parse(Lang::CSharp, src).unwrap();
        let mut cx = Cx::new(&f, &info);
        holders(&mut cx, tree.root_node());
        cx.out
    }

    fn at(r: &[Raw], line: u32) -> Vec<(&str, &str, &str)> {
        r.iter()
            .filter(|h| h.line == line)
            .map(|h| (h.kind.as_str(), h.holder.as_str(), h.owner.as_str()))
            .collect()
    }

    #[test]
    fn static_and_instance_collections_in_block_and_file_scoped_namespaces() {
        let block = run(
            "using System.Collections.Generic;\nnamespace Shop.Orders\n{\n    public class OrderCache\n    {\n        public static readonly Dictionary<string, Order> ById = new();\n        private static List<Order> _recent = new List<Order>();\n        private readonly HashSet<string> _seen = new();\n        public int Count;\n        private static readonly string Name = \"x\";\n        public Queue<Order> Pending { get; } = new();\n        public string Title { get; set; }\n        public int Next => _recent.Count;\n    }\n}\n",
        );
        assert_eq!(
            at(&block, 6),
            [(
                "static-container",
                "static/global",
                "Shop.Orders.OrderCache.ById"
            )]
        );
        assert_eq!(
            at(&block, 7),
            [(
                "static-container",
                "static/global",
                "Shop.Orders.OrderCache._recent"
            )]
        );
        assert_eq!(
            at(&block, 8),
            [(
                "container-field",
                "container-field",
                "Shop.Orders.OrderCache._seen"
            )]
        );
        assert!(at(&block, 9).is_empty() && at(&block, 10).is_empty());
        assert_eq!(
            at(&block, 11),
            [(
                "container-field",
                "container-field",
                "Shop.Orders.OrderCache.Pending"
            )]
        );
        assert!(at(&block, 12).is_empty() && at(&block, 13).is_empty());
        let scoped = run(
            "namespace Shop.Orders;\n\npublic static class Cache\n{\n    public static Dictionary<int, byte[]> Blobs = new();\n}\n",
        );
        assert_eq!(
            at(&scoped, 5),
            [(
                "static-container",
                "static/global",
                "Shop.Orders.Cache.Blobs"
            )]
        );
        assert_eq!(scoped[0].name.as_deref(), Some("Blobs"));
    }

    #[test]
    fn nested_generic_partial_and_record_types_get_dotted_owner_names() {
        let r = run(
            "namespace N;\npublic partial class Outer<T>\n{\n    public class Inner\n    {\n        static ConcurrentDictionary<T, int> Hits = new();\n    }\n    private static readonly List<T> All = new();\n}\npublic partial class Outer<T>\n{\n    static HashSet<T> More = new();\n}\npublic record Batch(string Id, List<Line> Lines);\nstruct Slot { static Stack<int> Free = new(); }\ninterface IBag { static abstract List<int> X { get; } }\n",
        );
        assert_eq!(at(&r, 6)[0].2, "N.Outer.Inner.Hits");
        assert_eq!(at(&r, 8)[0].2, "N.Outer.All");
        assert_eq!(at(&r, 12)[0].2, "N.Outer.More");
        assert_eq!(
            at(&r, 14),
            [("container-field", "container-field", "N.Batch.Lines")]
        );
        assert_eq!(at(&r, 15)[0].2, "N.Slot.Free");
    }

    #[test]
    fn events_and_subscriptions_with_the_namespace_type_and_method() {
        let r = run(
            "namespace Shop.Feed;\n\npublic class PriceFeed\n{\n    public event Action<decimal> Tick;\n    public static event EventHandler Closed;\n    public void Subscribe(PriceFeed feed, Action<decimal> handler)\n    {\n        feed.Tick += handler;\n        feed.Tick -= handler;\n        Tick += p => Console.WriteLine(p);\n        total += 5;\n        count += other.Count;\n        this.Closed += OnClosed;\n    }\n}\n",
        );
        assert_eq!(
            at(&r, 5),
            [(
                "event-field",
                "registration-table",
                "Shop.Feed.PriceFeed.Tick"
            )]
        );
        assert_eq!(
            at(&r, 6),
            [(
                "static-event",
                "registration-table",
                "Shop.Feed.PriceFeed.Closed"
            )]
        );
        assert_eq!(
            at(&r, 9),
            [(
                "event-subscription",
                "registration-table",
                "Shop.Feed.PriceFeed.Subscribe"
            )]
        );
        assert!(at(&r, 10).is_empty(), "-= is a remover, not a holder");
        assert_eq!(at(&r, 11).len(), 1);
        assert!(at(&r, 12).is_empty() && at(&r, 13).is_empty());
        assert_eq!(at(&r, 14).len(), 1);
        let sub = r.iter().find(|h| h.line == 9).unwrap();
        assert_eq!(sub.name.as_deref(), Some("Tick"));
    }

    #[test]
    fn timers_kept_in_a_field_or_created_in_a_method() {
        let r = run(
            "using System.Threading;\nnamespace P;\npublic class Poller\n{\n    private Timer _timer;\n    private static readonly System.Timers.Timer Shared = new System.Timers.Timer(100);\n    public void Start()\n    {\n        _timer = new Timer(Tick, null, 0, 1000);\n        var t = new Timer(Tick, null, 0, 10);\n        new Timer(Tick, null, 0, 10);\n        var th = new Thread(Run);\n    }\n}\n",
        );
        assert_eq!(
            at(&r, 5),
            [("timer-field", "registration-table", "P.Poller._timer")]
        );
        assert_eq!(at(&r, 6).len(), 1, "{r:?}");
        assert_eq!(at(&r, 6)[0].2, "P.Poller.Shared");
        let a = at(&r, 9);
        assert_eq!(a, [("timer", "registration-table", "P.Poller.Start")]);
        let kept = r.iter().find(|h| h.line == 9).unwrap();
        assert_eq!(kept.name.as_deref(), Some("_timer"));
        assert_eq!(kept.scope, Scope::Project);
        let local = r.iter().find(|h| h.line == 10).unwrap();
        assert_eq!(local.name.as_deref(), Some("t"));
        assert_eq!(local.scope, Scope::Lines(7, 13));
        assert_eq!(at(&r, 11).len(), 1);
        assert_eq!(at(&r, 12)[0].0, "thread");
    }

    #[test]
    fn a_collection_of_timers_is_a_registration_table() {
        let r = run(
            "using System.Threading;\nnamespace P;\npublic class Sched\n{\n    private readonly List<Timer> _timers = new();\n    private Timer[] _ring;\n    private readonly Dictionary<string, Timer> _byName = new();\n    private static readonly ConcurrentBag<System.Threading.Timer> Shared = new();\n    private readonly List<TimeSpan> _gaps = new();\n    private readonly List<TimerState> _states = new();\n    private readonly HashSet<System.Timers.Timer?> _maybe = new();\n}\nclass TimerState { }\n",
        );
        assert_eq!(
            at(&r, 5),
            [("registry-field", "registration-table", "P.Sched._timers")]
        );
        assert_eq!(
            at(&r, 6),
            [("registry-field", "registration-table", "P.Sched._ring")]
        );
        assert_eq!(
            at(&r, 7),
            [("registry-field", "registration-table", "P.Sched._byName")]
        );
        assert_eq!(
            at(&r, 8),
            [("static-registry", "registration-table", "P.Sched.Shared")]
        );
        assert_eq!(
            at(&r, 9),
            [("container-field", "container-field", "P.Sched._gaps")]
        );
        assert_eq!(
            at(&r, 10),
            [("container-field", "container-field", "P.Sched._states")]
        );
        assert_eq!(
            at(&r, 11),
            [("registry-field", "registration-table", "P.Sched._maybe")]
        );
    }

    #[test]
    fn a_byte_order_mark_changes_nothing() {
        let plain = "namespace N;\nclass A { static List<int> L = new(); }\n";
        let bom = format!("\u{feff}{plain}");
        let a = run(plain);
        let b = run(&bom);
        assert_eq!(a.len(), 1);
        assert_eq!(
            (a[0].line, a[0].owner.as_str()),
            (b[0].line, b[0].owner.as_str())
        );
    }

    #[test]
    fn scalars_locks_loggers_and_consts_are_not_holders() {
        let r = run(
            "class A\n{\n    const int Max = 5;\n    static readonly object Lock = new();\n    static ILogger<A> Log;\n    static int Counter;\n    static readonly Regex Re = new(\"x\");\n    [ThreadStatic] static List<int> Local;\n    static Action<int> Hook;\n    static Foo Singleton;\n}\n",
        );
        let got: Vec<(u32, &str)> = r.iter().map(|h| (h.line, h.kind.as_str())).collect();
        assert_eq!(
            got,
            [
                (8, "thread-local"),
                (9, "static-closure"),
                (10, "static-field")
            ]
        );
    }
}
