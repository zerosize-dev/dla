//! C# rules: static collections that only grow, event handlers that are never removed,
//! and timers kept in a field and never disposed.
//!
//! The rules read the whole project at once ("nothing removes it" is a project-wide claim)
//! and skip test sources. They match members by name, like the other runtimes' rules.

use std::collections::{BTreeMap, HashSet};
use std::sync::LazyLock;

use dla_census::parse::tree_sitter::Node;
use dla_core::static_hit::StaticHit;
use regex::Regex;

use super::ast::{
    CallSite, UseIndex, ancestor, calls, child_of_kind, find_all, last_token, line, named_children,
    recv_tokens, removal_is_live, strip_groups, tokens, txt, walk,
};
use super::{RuleInfo, SrcFile, hit, is_test_path};

const UNBOUNDED: &str = "dotnet-unbounded-collection";
const EVENT: &str = "dotnet-event-no-unsubscribe";
const TIMER: &str = "dotnet-timer-no-dispose";

/// Rule table (mirrors the `backend = "dla"` rows of `data/detectors/dotnet.toml`).
pub const RULES: &[RuleInfo] = &[
    RuleInfo {
        rule: UNBOUNDED,
        archetype: "L-COLLECT",
        prior: 0.5,
    },
    RuleInfo {
        rule: EVENT,
        archetype: "L-REGISTER",
        prior: 0.4,
    },
    RuleInfo {
        rule: TIMER,
        archetype: "L-WORKER",
        prior: 0.45,
    },
];

static CONTAINER_TYPE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\b(Dictionary|ConcurrentDictionary|SortedDictionary|SortedList|List|HashSet|SortedSet|LinkedList|Queue|Stack|ConcurrentQueue|ConcurrentStack|ConcurrentBag|BlockingCollection|IDictionary|IList|ICollection|ISet|Collection|ObservableCollection|ArrayList|Hashtable)\b",
    )
    .expect("regex")
});

static EXCHANGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"Interlocked\.(?:Exchange|CompareExchange)\s*\(\s*ref\s+([\w.]+)").expect("regex")
});

static TIMER_WORD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(?:Periodic)?Timer\b").expect("regex"));

static BOUNDED_HINT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"ReadOnly|Immutable|Frozen|Weak|MemoryCache|ConditionalWeakTable|BoundedCapacity")
        .expect("regex")
});

static PRUNER_NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)evict|prune|trim|purge|clean|expire|remove|clear|sweep|compact|drain|trunc")
        .expect("regex")
});

const ADDS: [&str; 11] = [
    "Add",
    "TryAdd",
    "AddOrUpdate",
    "GetOrAdd",
    "AddRange",
    "Enqueue",
    "Push",
    "Insert",
    "AddFirst",
    "AddLast",
    "SetItem",
];

const REMOVES: [&str; 14] = [
    "Remove",
    "TryRemove",
    "RemoveAll",
    "RemoveAt",
    "RemoveRange",
    "RemoveWhere",
    "RemoveFirst",
    "RemoveLast",
    "Clear",
    "Dequeue",
    "TryDequeue",
    "Pop",
    "TryPop",
    "TryTake",
];

const DISPOSERS: [&str; 3] = ["Dispose", "DisposeAsync", "Close"];

const RUNTIME_FNS: [&str; 7] = [
    "method_declaration",
    "local_function_statement",
    "lambda_expression",
    "anonymous_method_expression",
    "accessor_declaration",
    "destructor_declaration",
    "global_statement",
];

fn has_modifier(n: Node<'_>, src: &str, word: &str) -> bool {
    named_children(n)
        .into_iter()
        .any(|c| c.kind() == "modifier" && txt(c, src).trim() == word)
}

/// The operator text of an assignment expression (`=`, `+=`, `-=`, ...).
fn operator<'s>(n: Node<'_>, src: &'s str) -> &'s str {
    let (Some(l), Some(r)) = (
        n.child_by_field_name("left"),
        n.child_by_field_name("right"),
    ) else {
        return "";
    };
    src.get(l.end_byte()..r.start_byte()).unwrap_or("").trim()
}

/// True when the node sits in code that can run many times: a method, lambda, accessor or
/// instance constructor, not a static constructor or a field initializer.
fn in_runtime_code(n: Node<'_>, src: &str) -> bool {
    let mut cur = n.parent();
    while let Some(p) = cur {
        if p.kind() == "constructor_declaration" {
            return !has_modifier(p, src, "static");
        }
        if RUNTIME_FNS.contains(&p.kind()) {
            return true;
        }
        cur = p.parent();
    }
    false
}

fn enclosing_fn<'t>(n: Node<'t>) -> Option<Node<'t>> {
    ancestor(
        n,
        &[
            "method_declaration",
            "constructor_declaration",
            "local_function_statement",
            "accessor_declaration",
            "destructor_declaration",
        ],
    )
}

fn unwrap_parens(mut n: Node<'_>) -> Node<'_> {
    while n.kind() == "parenthesized_expression" {
        match named_children(n).first() {
            Some(c) => n = *c,
            None => break,
        }
    }
    n
}

/// Name of the member a left-hand side or receiver expression names: the last identifier
/// (`Cache.ById` and `this.ById` both give `ById`).
fn member_name(n: Node<'_>, src: &str) -> String {
    last_token(&strip_groups(txt(n, src)))
}

/// Skips the element access part: `ById[key]` gives `ById`.
fn indexed_name(n: Node<'_>, src: &str) -> Option<String> {
    if n.kind() != "element_access_expression" {
        return None;
    }
    let e = n.child_by_field_name("expression")?;
    Some(member_name(e, src))
}

struct Decl {
    file: usize,
    name: String,
    line: u32,
    /// Name of the type that declares it.
    class: String,
}

/// Names of the types around `n`, innermost first.
fn enclosing_types(n: Node<'_>, src: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = n.parent();
    while let Some(p) = cur {
        if matches!(
            p.kind(),
            "class_declaration"
                | "struct_declaration"
                | "record_declaration"
                | "record_struct_declaration"
                | "interface_declaration"
        ) && let Some(name) = p.child_by_field_name("name")
        {
            out.push(txt(name, src).to_owned());
        }
        cur = p.parent();
    }
    out
}

/// True when `name` is a local variable or parameter of the member around `n`.
fn declared_locally(n: Node<'_>, src: &str, name: &str) -> bool {
    let Some(func) = enclosing_fn(n) else {
        return false;
    };
    find_all(func, &["variable_declarator", "parameter"])
        .into_iter()
        .any(|d| {
            d.child_by_field_name("name")
                .is_some_and(|x| txt(x, src) == name)
        })
}

fn unbounded_decls(idx: usize, f: &SrcFile, out: &mut Vec<Decl>) {
    let src = f.text.as_str();
    for node in find_all(
        f.tree.root_node(),
        &["field_declaration", "property_declaration"],
    ) {
        if !has_modifier(node, src, "static") {
            continue;
        }
        if node.kind() == "field_declaration" {
            let Some(vd) = child_of_kind(node, &["variable_declaration"]) else {
                continue;
            };
            let ty = vd.child_by_field_name("type").map_or("", |t| txt(t, src));
            for d in named_children(vd)
                .into_iter()
                .filter(|c| c.kind() == "variable_declarator")
            {
                let Some(name) = d.child_by_field_name("name") else {
                    continue;
                };
                let both = format!("{ty} {}", txt(d, src));
                if is_unbounded_container(&both) {
                    out.push(Decl {
                        file: idx,
                        name: txt(name, src).to_owned(),
                        line: line(d),
                        class: enclosing_types(d, src)
                            .into_iter()
                            .next()
                            .unwrap_or_default(),
                    });
                }
            }
        } else if let (Some(name), Some(ty), Some(_)) = (
            node.child_by_field_name("name"),
            node.child_by_field_name("type"),
            node.child_by_field_name("value"),
        ) && is_unbounded_container(&format!("{} {}", txt(ty, src), txt(node, src)))
        {
            out.push(Decl {
                file: idx,
                name: txt(name, src).to_owned(),
                line: line(node),
                class: enclosing_types(node, src)
                    .into_iter()
                    .next()
                    .unwrap_or_default(),
            });
        }
    }
}

fn is_unbounded_container(type_and_init: &str) -> bool {
    CONTAINER_TYPE.is_match(type_and_init) && !BOUNDED_HINT.is_match(type_and_init)
}

fn unbounded_collections(
    files: &[SrcFile],
    live: &[usize],
    calls_by_file: &[Vec<CallSite<'_>>],
    uses: &UseIndex,
) -> Vec<StaticHit> {
    let mut decls = Vec::new();
    for &i in live {
        unbounded_decls(i, &files[i], &mut decls);
    }
    if decls.is_empty() {
        return Vec::new();
    }
    let names: HashSet<&str> = decls.iter().map(|d| d.name.as_str()).collect();
    // The types that declare a static collection of each name.
    let mut classes: BTreeMap<&str, HashSet<&str>> = BTreeMap::new();
    for d in &decls {
        classes
            .entry(d.name.as_str())
            .or_default()
            .insert(d.class.as_str());
    }
    // A bare name (`Items.Add(x)`) names the static only inside its own type and only when
    // no local or parameter of that name hides it.
    let applies = |node: Node<'_>, src: &str, bare: bool, name: &str| -> bool {
        if !bare {
            return true;
        }
        if declared_locally(node, src, name) {
            return false;
        }
        let own = classes.get(name);
        enclosing_types(node, src)
            .iter()
            .any(|t| own.is_some_and(|c| c.contains(t.as_str())))
    };
    let mut adds: BTreeMap<String, usize> = BTreeMap::new();
    let mut removed: HashSet<String> = HashSet::new();
    let mut dead_removal: HashSet<String> = HashSet::new();
    for &i in live {
        let f = &files[i];
        let src = f.text.as_str();
        for c in &calls_by_file[i] {
            let toks = recv_tokens(&c.recv);
            if ADDS.contains(&c.name.as_str())
                && in_runtime_code(c.node, src)
                && let Some(last) = toks.last().filter(|l| names.contains(l.as_str()))
                && applies(c.node, src, toks.len() == 1 && !c.recv.contains('.'), last)
            {
                *adds.entry(last.clone()).or_default() += 1;
            }
            if REMOVES.contains(&c.name.as_str()) {
                let is_live = removal_is_live(f, c.node, uses);
                for t in &toks {
                    if names.contains(t.as_str()) {
                        if is_live {
                            removed.insert(t.clone());
                        } else {
                            dead_removal.insert(t.clone());
                        }
                    }
                }
            }
            if PRUNER_NAME.is_match(&c.name) {
                for a in &c.args {
                    let t = member_name(*a, src);
                    if names.contains(t.as_str()) {
                        removed.insert(t);
                    }
                }
            }
        }
        walk(f.tree.root_node(), &mut |n| {
            if n.kind() == "assignment_expression"
                && let Some(left) = n.child_by_field_name("left")
            {
                let op = operator(n, src);
                if let Some(name) = indexed_name(left, src) {
                    let bare = left
                        .child_by_field_name("expression")
                        .is_some_and(|e| e.kind() == "identifier");
                    if names.contains(name.as_str())
                        && op != "-="
                        && in_runtime_code(n, src)
                        && applies(n, src, bare, &name)
                    {
                        *adds.entry(name).or_default() += 1;
                    }
                } else if left.kind() == "identifier" || left.kind() == "member_access_expression" {
                    // A reset (`ById = new(...)`) in code that runs bounds the field.
                    let name = member_name(left, src);
                    if names.contains(name.as_str()) && op == "=" && in_runtime_code(n, src) {
                        if removal_is_live(f, n, uses) {
                            removed.insert(name);
                        } else {
                            dead_removal.insert(name);
                        }
                    }
                }
            }
            if n.kind() == "binary_expression"
                && let (Some(l), Some(r)) = (
                    n.child_by_field_name("left"),
                    n.child_by_field_name("right"),
                )
                && matches!(
                    src.get(l.end_byte()..r.start_byte()).unwrap_or("").trim(),
                    "<" | "<=" | ">" | ">="
                )
            {
                let t = txt(n, src);
                if t.contains(".Count") || t.contains(".Length") {
                    for tok in tokens(t) {
                        if names.contains(tok) {
                            removed.insert(tok.to_owned());
                        }
                    }
                }
            }
        });
    }
    let mut out = Vec::new();
    // One hit per field, even when `#if` branches declare it twice.
    let mut seen: HashSet<(usize, String)> = HashSet::new();
    for d in decls {
        if !seen.insert((d.file, d.name.clone())) {
            continue;
        }
        let n = adds.get(&d.name).copied().unwrap_or(0);
        if n > 0 && !removed.contains(&d.name) {
            let note = if dead_removal.contains(&d.name) {
                "; the only removal sits in a method that production code never calls"
            } else {
                ""
            };
            out.push(hit(
                UNBOUNDED,
                &files[d.file],
                d.line,
                format!(
                    "static collection `{}` is added to at {n} site(s) and nothing in the project removes from it, clears it or checks its size{note}",
                    d.name
                ),
            ));
        }
    }
    out
}

/// True when `name` is a local variable of `func` that starts as a `new` object.
fn is_local_new(func: Node<'_>, src: &str, name: &str) -> bool {
    find_all(func, &["variable_declarator"])
        .into_iter()
        .any(|d| {
            d.child_by_field_name("name")
                .is_some_and(|n| txt(n, src) == name)
                && txt(d, src).contains("new")
        })
}

fn event_handlers(files: &[SrcFile], live: &[usize], uses: &UseIndex) -> Vec<StaticHit> {
    let mut declared: HashSet<String> = HashSet::new();
    for &i in live {
        let src = files[i].text.as_str();
        for n in find_all(
            files[i].tree.root_node(),
            &["event_field_declaration", "event_declaration"],
        ) {
            if n.kind() == "event_declaration" {
                if let Some(name) = n.child_by_field_name("name") {
                    declared.insert(txt(name, src).to_owned());
                }
            } else {
                for d in find_all(n, &["variable_declarator"]) {
                    if let Some(name) = d.child_by_field_name("name") {
                        declared.insert(txt(name, src).to_owned());
                    }
                }
            }
        }
    }
    // Fields and properties that are not events (`public Action<int> Cb;`).
    let mut plain_members: HashSet<String> = HashSet::new();
    for &i in live {
        let src = files[i].text.as_str();
        for n in find_all(
            files[i].tree.root_node(),
            &["field_declaration", "property_declaration"],
        ) {
            if n.kind() == "property_declaration" {
                if let Some(name) = n.child_by_field_name("name") {
                    plain_members.insert(txt(name, src).to_owned());
                }
            } else {
                for d in find_all(n, &["variable_declarator"]) {
                    if let Some(name) = d.child_by_field_name("name") {
                        plain_members.insert(txt(name, src).to_owned());
                    }
                }
            }
        }
    }
    let mut unsubscribed: HashSet<String> = HashSet::new();
    for &i in live {
        let f = &files[i];
        let src = f.text.as_str();
        walk(f.tree.root_node(), &mut |n| {
            if n.kind() == "assignment_expression"
                && operator(n, src) == "-="
                && let Some(left) = n.child_by_field_name("left")
                && removal_is_live(f, n, uses)
            {
                unsubscribed.insert(member_name(left, src));
            }
        });
    }
    let mut out = Vec::new();
    for &i in live {
        let f = &files[i];
        let src = f.text.as_str();
        for n in find_all(f.tree.root_node(), &["assignment_expression"]) {
            if operator(n, src) != "+=" {
                continue;
            }
            let (Some(left), Some(right)) = (
                n.child_by_field_name("left"),
                n.child_by_field_name("right"),
            ) else {
                continue;
            };
            if left.kind() != "member_access_expression" {
                continue;
            }
            let right = unwrap_parens(right);
            let anon = matches!(
                right.kind(),
                "lambda_expression" | "anonymous_method_expression" | "object_creation_expression"
            );
            if !(anon || matches!(right.kind(), "identifier" | "member_access_expression")) {
                continue;
            }
            let name = left
                .child_by_field_name("name")
                .map(|x| last_token(&strip_groups(txt(x, src))))
                .unwrap_or_default();
            let known = declared.contains(&name);
            if !known && plain_members.contains(&name) {
                continue;
            }
            if name.is_empty() || !(known || anon && name.starts_with(char::is_uppercase)) {
                continue;
            }
            let recv = left
                .child_by_field_name("expression")
                .map_or(String::new(), |e| txt(e, src).trim().to_owned());
            if matches!(recv.as_str(), "this" | "base") || recv.is_empty() {
                continue;
            }
            let Some(func) = enclosing_fn(n) else {
                continue;
            };
            if func.kind() == "constructor_declaration" && has_modifier(func, src, "static") {
                continue;
            }
            let fname = func.child_by_field_name("name").map_or("", |x| txt(x, src));
            if fname == "Main" {
                continue;
            }
            let recv_last = last_token(&strip_groups(&recv));
            if is_local_new(func, src, &recv_last) {
                continue;
            }
            if unsubscribed.contains(&name) {
                continue;
            }
            out.push(hit(
                EVENT,
                f,
                line(n),
                format!(
                    "`{recv}.{name} +=` subscribes a handler and nothing in the project unsubscribes from `{name}` with `-=`"
                ),
            ));
        }
    }
    out
}

fn is_timer_type(ty: &str) -> bool {
    matches!(
        last_token(&strip_groups(ty)).as_str(),
        "Timer" | "PeriodicTimer"
    )
}

fn timers(
    files: &[SrcFile],
    live: &[usize],
    calls_by_file: &[Vec<CallSite<'_>>],
) -> Vec<StaticHit> {
    let mut fields: HashSet<String> = HashSet::new();
    // Declared type of each field, for `new(...)` without a type.
    let mut field_types: BTreeMap<String, String> = BTreeMap::new();
    for &i in live {
        let src = files[i].text.as_str();
        for n in find_all(
            files[i].tree.root_node(),
            &["variable_declarator", "property_declaration"],
        ) {
            let in_member = ancestor(
                n,
                &[
                    "method_declaration",
                    "constructor_declaration",
                    "local_function_statement",
                    "accessor_declaration",
                    "lambda_expression",
                ],
            )
            .is_some();
            if !in_member && let Some(name) = n.child_by_field_name("name") {
                fields.insert(txt(name, src).to_owned());
                let ty = if n.kind() == "property_declaration" {
                    n.child_by_field_name("type")
                } else {
                    n.parent().and_then(|vd| vd.child_by_field_name("type"))
                };
                if let Some(ty) = ty {
                    field_types.insert(txt(name, src).to_owned(), txt(ty, src).to_owned());
                }
            }
        }
    }
    // Names that something disposes: receivers of Dispose/Close, and fields iterated by a
    // loop whose body disposes.
    let mut disposed: HashSet<String> = HashSet::new();
    for &i in live {
        for c in &calls_by_file[i] {
            if DISPOSERS.contains(&c.name.as_str()) {
                disposed.extend(c.recv_all());
            }
        }
        let src = files[i].text.as_str();
        // `using (_t) { }` disposes the field; so does `Interlocked.Exchange(ref _t, null)?.Dispose()`.
        for u in find_all(files[i].tree.root_node(), &["using_statement"]) {
            for c in named_children(u) {
                if matches!(c.kind(), "identifier" | "member_access_expression") {
                    disposed.insert(member_name(c, src));
                }
            }
        }
        for e in find_all(
            files[i].tree.root_node(),
            &["conditional_access_expression", "invocation_expression"],
        ) {
            let t = txt(e, src);
            if (t.contains(".Dispose") || t.contains(".Close"))
                && let Some(c) = EXCHANGE.captures(t)
            {
                disposed.insert(last_token(&c[1]));
            }
        }
        for fe in find_all(files[i].tree.root_node(), &["foreach_statement"]) {
            let body = txt(fe, src);
            if (body.contains(".Dispose") || body.contains(".Close"))
                && let Some(r) = fe.child_by_field_name("right")
            {
                disposed.extend(recv_tokens(txt(r, src)));
            }
        }
    }
    let mut out = Vec::new();
    for &i in live {
        let f = &files[i];
        let src = f.text.as_str();
        for n in find_all(
            f.tree.root_node(),
            &[
                "object_creation_expression",
                "implicit_object_creation_expression",
            ],
        ) {
            let implicit = n.kind() == "implicit_object_creation_expression";
            if !implicit {
                let Some(ty) = n.child_by_field_name("type") else {
                    continue;
                };
                if !is_timer_type(txt(ty, src)) {
                    continue;
                }
            }
            let Some(holder) = timer_holder(n, src, &fields) else {
                continue;
            };
            // `new(...)` has no type of its own: the field it fills says what it makes.
            if implicit && !implicit_timer(n, src, &holder, &field_types) {
                continue;
            }
            if disposed.contains(&holder) {
                continue;
            }
            out.push(hit(
                TIMER,
                f,
                line(n),
                format!(
                    "a timer is kept in `{holder}` and nothing in the project disposes it; a live timer keeps its callback and target alive"
                ),
            ));
        }
    }
    out
}

/// True when a `new(...)` at `n` makes a timer, judged by the type it is stored in.
fn implicit_timer(
    n: Node<'_>,
    src: &str,
    holder: &str,
    field_types: &BTreeMap<String, String>,
) -> bool {
    let mut parent = n.parent();
    while let Some(p) = parent.filter(|p| p.kind() == "parenthesized_expression") {
        parent = p.parent();
    }
    let Some(parent) = parent else {
        return false;
    };
    match parent.kind() {
        "assignment_expression" => field_types.get(holder).is_some_and(|t| is_timer_type(t)),
        "variable_declarator" => parent
            .parent()
            .and_then(|vd| vd.child_by_field_name("type"))
            .is_some_and(|t| is_timer_type(txt(t, src))),
        "argument" => field_types
            .get(holder)
            .is_some_and(|t| TIMER_WORD.is_match(t)),
        _ => false,
    }
}

/// The field (or field collection) a timer created at `n` ends up in, if any.
fn timer_holder(n: Node<'_>, src: &str, fields: &HashSet<String>) -> Option<String> {
    let mut child = n;
    let mut parent = n.parent()?;
    while parent.kind() == "parenthesized_expression" {
        child = parent;
        parent = parent.parent()?;
    }
    let func = enclosing_fn(n);
    let static_ctor = func
        .is_some_and(|f| f.kind() == "constructor_declaration" && has_modifier(f, src, "static"));
    match parent.kind() {
        "assignment_expression" => {
            if static_ctor || parent.child_by_field_name("right") != Some(child) {
                return None;
            }
            let name = member_name(parent.child_by_field_name("left")?, src);
            fields.contains(&name).then_some(name)
        }
        "variable_declarator" => {
            let name = txt(parent.child_by_field_name("name")?, src).to_owned();
            match func {
                // A field initializer: one timer per object (a static field holds just one).
                None => {
                    let decl = ancestor(parent, &["field_declaration"])?;
                    (!has_modifier(decl, src, "static")).then_some(name)
                }
                // A local that is later stored in a field or a field collection.
                Some(func) => stored_in_field(func, src, &name, fields),
            }
        }
        "argument" => {
            let call = ancestor(parent, &["invocation_expression"])?;
            let f = call.child_by_field_name("function")?;
            let callee = member_name(f, src);
            if static_ctor || !ADDS.contains(&callee.as_str()) {
                return None;
            }
            let recv = f.child_by_field_name("expression")?;
            let holder = member_name(recv, src);
            fields.contains(&holder).then_some(holder)
        }
        _ => None,
    }
}

fn stored_in_field(
    func: Node<'_>,
    src: &str,
    local: &str,
    fields: &HashSet<String>,
) -> Option<String> {
    for a in find_all(func, &["assignment_expression"]) {
        let right = a.child_by_field_name("right")?;
        if txt(right, src).trim() == local {
            let name = member_name(a.child_by_field_name("left")?, src);
            if fields.contains(&name) {
                return Some(name);
            }
        }
    }
    for inv in find_all(func, &["invocation_expression"]) {
        let (Some(f), Some(args)) = (
            inv.child_by_field_name("function"),
            inv.child_by_field_name("arguments"),
        ) else {
            continue;
        };
        if f.kind() == "member_access_expression"
            && ADDS.contains(&member_name(f, src).as_str())
            && tokens(txt(args, src)).contains(&local)
            && let Some(recv) = f.child_by_field_name("expression")
        {
            let holder = member_name(recv, src);
            if fields.contains(&holder) {
                return Some(holder);
            }
        }
    }
    None
}

/// Runs the C# rules over the C# files. Test sources are skipped.
pub fn check(files: &[SrcFile]) -> Vec<StaticHit> {
    let live: Vec<usize> = (0..files.len())
        .filter(|&i| !is_test_path(&files[i].rel))
        .collect();
    let calls_by_file: Vec<Vec<CallSite<'_>>> = files
        .iter()
        .enumerate()
        .map(|(i, f)| {
            if live.contains(&i) {
                calls(f, f.tree.root_node())
            } else {
                Vec::new()
            }
        })
        .collect();
    let mut uses = UseIndex::build(files, &calls_by_file);
    // A method named as an event handler (`feed.Tick += Prune`) is used.
    for &i in &live {
        let src = files[i].text.as_str();
        for n in find_all(files[i].tree.root_node(), &["assignment_expression"]) {
            if let Some(r) = n.child_by_field_name("right") {
                uses.note_use(&member_name(r, src));
            }
        }
    }
    let mut hits = unbounded_collections(files, &live, &calls_by_file, &uses);
    hits.extend(event_handlers(files, &live, &uses));
    hits.extend(timers(files, &live, &calls_by_file));
    hits
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dla_rules::{parse_sources, sites};

    fn run(sources: &[(&str, &str)]) -> Vec<StaticHit> {
        check(&parse_sources(sources))
    }

    const CACHE: &str = "using System.Collections.Generic;\nnamespace Shop;\npublic static class OrderCache {\n    public static readonly Dictionary<string, Order> ById = new();\n    public static void Put(Order o) { ById[o.Id] = o; }\n}\n";

    #[test]
    fn static_dictionary_written_and_never_removed_is_flagged() {
        let hits = run(&[("src/OrderCache.cs", CACHE)]);
        assert_eq!(sites(&hits, UNBOUNDED), ["src/OrderCache.cs:4"]);
        for add in ["ById.Add(o.Id, o);", "ById.TryAdd(o.Id, o);"] {
            let src = CACHE.replace("ById[o.Id] = o;", add);
            let hits = run(&[("src/OrderCache.cs", &src)]);
            assert_eq!(sites(&hits, UNBOUNDED), ["src/OrderCache.cs:4"], "{add}");
        }
        let queue = "using System.Collections.Generic;\nclass Q {\n    static readonly Queue<int> Items = new Queue<int>();\n    public static void Push(int x) { Items.Enqueue(x); }\n}\n";
        assert_eq!(
            sites(&run(&[("src/Q.cs", queue)]), UNBOUNDED),
            ["src/Q.cs:3"]
        );
    }

    const CALLER: &str = "class Program { static void Main() { OrderCache.Put(null); } }\n";

    #[test]
    fn removal_clear_or_capacity_check_on_the_same_field_is_quiet() {
        for body in [
            "ById[o.Id] = o; if (ById.Count > 100) ById.Clear();",
            "ById[o.Id] = o; ById.Remove(o.Id);",
            "ById[o.Id] = o; if (ById.Count >= 1000) return;",
            "ById[o.Id] = o; ById = new();",
            "ById[o.Id] = o; Evict(ById);",
        ] {
            let src = CACHE.replace("ById[o.Id] = o;", body);
            // Something calls `Put`, so a removal inside it can run.
            let hits = run(&[("src/OrderCache.cs", &src), ("src/Program.cs", CALLER)]);
            assert!(sites(&hits, UNBOUNDED).is_empty(), "{body}");
        }
        // A different field's removal does not bound this one.
        let other = CACHE.replace("ById[o.Id] = o;", "ById[o.Id] = o; Other.Clear();");
        assert_eq!(
            sites(&run(&[("src/OrderCache.cs", &other)]), UNBOUNDED).len(),
            1
        );
    }

    #[test]
    fn removal_in_an_uncalled_method_does_not_count_but_a_called_one_does() {
        let dead = CACHE.replace(
            "}\n}\n",
            "}\n    static void Reset() { ById.Clear(); }\n}\n",
        );
        let hits = run(&[("src/OrderCache.cs", &dead)]);
        assert_eq!(sites(&hits, UNBOUNDED).len(), 1);
        assert!(hits[0].message.contains("never calls"));
        let called = dead.replace(
            "Reset() { ById.Clear(); }",
            "Reset() { ById.Clear(); }\n    public static void Tick() { Reset(); }",
        );
        assert!(sites(&run(&[("src/OrderCache.cs", &called)]), UNBOUNDED).is_empty());
        let handler = dead.replace(
            "Reset() { ById.Clear(); }",
            "Reset() { ById.Clear(); }\n    static OrderCache() { Clock.Tick += Reset; }",
        );
        assert!(sites(&run(&[("src/OrderCache.cs", &handler)]), UNBOUNDED).is_empty());
    }

    #[test]
    fn startup_only_writes_instance_fields_and_readonly_types_are_ignored() {
        let init = "using System.Collections.Generic;\nclass R {\n    static readonly Dictionary<string, int> Map = new() { { \"a\", 1 } };\n    static R() { Map.Add(\"b\", 2); }\n}\n";
        assert!(sites(&run(&[("src/R.cs", init)]), UNBOUNDED).is_empty());
        let inst = "using System.Collections.Generic;\nclass R {\n    readonly List<int> xs = new();\n    public void Put(int x) { xs.Add(x); }\n}\n";
        assert!(sites(&run(&[("src/R.cs", inst)]), UNBOUNDED).is_empty());
        let weak = CACHE.replace(
            "Dictionary<string, Order>",
            "ConditionalWeakTable<string, Order>",
        );
        assert!(sites(&run(&[("src/OrderCache.cs", &weak)]), UNBOUNDED).is_empty());
    }

    #[test]
    fn static_property_collection_is_flagged() {
        let src = "using System.Collections.Generic;\nclass R {\n    public static List<int> Seen { get; } = new();\n    public void Put(int x) { Seen.Add(x); }\n}\n";
        assert_eq!(sites(&run(&[("src/R.cs", src)]), UNBOUNDED), ["src/R.cs:3"]);
    }

    const FEED: &str = "namespace Shop;\npublic class Feed { public event System.EventHandler Tick; }\npublic class Sub {\n    private readonly Feed _feed;\n    public Sub(Feed feed) { _feed = feed; _feed.Tick += OnTick; }\n    void OnTick(object s, System.EventArgs e) { }\n}\n";

    #[test]
    fn event_subscription_without_unsubscribe_is_flagged() {
        let hits = run(&[("src/Sub.cs", FEED)]);
        assert_eq!(sites(&hits, EVENT), ["src/Sub.cs:5"]);
        let lambda = FEED.replace("_feed.Tick += OnTick;", "_feed.Tick += (s, e) => { };");
        assert_eq!(sites(&run(&[("src/Sub.cs", &lambda)]), EVENT).len(), 1);
    }

    #[test]
    fn unsubscribe_on_the_same_member_or_a_short_lived_publisher_is_quiet() {
        let with_unsub = FEED.replace(
            "void OnTick",
            "public void Dispose() { _feed.Tick -= OnTick; }\n    void OnTick",
        );
        assert!(sites(&run(&[("src/Sub.cs", &with_unsub)]), EVENT).is_empty());
        // An unsubscribe in another file counts too.
        let other = "class U { public void Off(Feed f) { f.Tick -= null; } }\nclass M { static void Main() { new U().Off(null); } }\n";
        assert!(sites(&run(&[("src/Sub.cs", FEED), ("src/U.cs", other)]), EVENT).is_empty());
        // `-=` on a different event does not.
        let different = FEED.replace(
            "void OnTick",
            "void Off() { _feed.Other -= OnTick; }\n    void OnTick",
        );
        assert_eq!(sites(&run(&[("src/Sub.cs", &different)]), EVENT).len(), 1);
        let local = "class P {\n    event System.EventHandler Tick;\n    void Run() { var f = new Feed(); f.Tick += OnTick; }\n    void OnTick(object s, System.EventArgs e) { }\n}\n";
        assert!(sites(&run(&[("src/P.cs", local)]), EVENT).is_empty());
        let numbers = "class P { int total; void Add(int x) { this.total += x; var o = new P(); o.total += x; } }\n";
        assert!(sites(&run(&[("src/P.cs", numbers)]), EVENT).is_empty());
    }

    const POLLER: &str = "using System.Threading;\nnamespace Jobs;\npublic class Job {\n    private Timer _timer;\n    public void Start() { _timer = new Timer(_ => Poll(), null, 0, 1000); }\n    void Poll() { }\n}\n";

    #[test]
    fn timer_kept_in_a_field_and_never_disposed_is_flagged() {
        let hits = run(&[("src/Job.cs", POLLER)]);
        assert_eq!(sites(&hits, TIMER), ["src/Job.cs:5"]);
        let init = "using System.Threading;\nclass J {\n    private readonly Timer _t = new System.Threading.Timer(_ => { }, null, 0, 5);\n}\n";
        assert_eq!(sites(&run(&[("src/J.cs", init)]), TIMER), ["src/J.cs:3"]);
        let list = "using System.Threading;\nusing System.Collections.Generic;\nclass J {\n    private readonly List<Timer> _all = new();\n    public void Add() { _all.Add(new Timer(_ => { }, null, 0, 5)); }\n    public void Add2() { var t = new Timer(_ => { }, null, 0, 5); _all.Add(t); }\n}\n";
        assert_eq!(
            sites(&run(&[("src/J.cs", list)]), TIMER),
            ["src/J.cs:5", "src/J.cs:6"]
        );
    }

    #[test]
    fn disposed_static_or_local_timers_are_quiet() {
        for dispose in [
            "public void Dispose() { _timer.Dispose(); }",
            "public void Dispose() { _timer?.Dispose(); }",
            "public void Stop() { _timer.Close(); }",
        ] {
            let src = POLLER.replace(
                "void Poll() { }",
                &format!("void Poll() {{ }}\n    {dispose}"),
            );
            assert!(
                sites(&run(&[("src/Job.cs", &src)]), TIMER).is_empty(),
                "{dispose}"
            );
        }
        let looped = "using System.Threading;\nusing System.Collections.Generic;\nclass J {\n    private readonly List<Timer> _all = new();\n    public void Add() { _all.Add(new Timer(_ => { }, null, 0, 5)); }\n    public void Stop() { foreach (var t in _all) t.Dispose(); }\n}\n";
        assert!(sites(&run(&[("src/J.cs", looped)]), TIMER).is_empty());
        let one = "using System.Threading;\nclass J {\n    private static readonly Timer T = new Timer(_ => { }, null, 0, 5);\n    static Timer U;\n    static J() { U = new Timer(_ => { }, null, 0, 5); }\n}\n";
        assert!(sites(&run(&[("src/J.cs", one)]), TIMER).is_empty());
        let local = "using System.Threading;\nclass J { void Go() { using var t = new Timer(_ => { }, null, 0, 5); } }\n";
        assert!(sites(&run(&[("src/J.cs", local)]), TIMER).is_empty());
    }

    #[test]
    fn a_local_or_other_class_field_of_the_same_name_is_not_the_static() {
        let h = run(&[(
            "A.cs",
            "using System.Collections.Generic;\npublic static class Names { static readonly List<string> Items = new() { \"a\" }; public static int N => Items.Count; }\npublic class Builder { public List<string> Run(string x){ var Items = new List<string>(); Items.Add(x); return Items; } }\npublic class Builder2 { readonly List<string> Items = new(); public void Run(string x){ Items.Add(x); } }\n",
        )]);
        assert!(sites(&h, UNBOUNDED).is_empty(), "{h:?}");
        // A qualified add still counts.
        let h = run(&[(
            "A.cs",
            "using System.Collections.Generic;\npublic static class Names { public static readonly List<string> Items = new(); }\npublic class B { public void Run(string x){ Names.Items.Add(x); } }\n",
        )]);
        assert_eq!(sites(&h, UNBOUNDED), ["A.cs:2"]);
    }

    #[test]
    fn target_typed_new_timer_in_a_field_is_flagged() {
        let h = run(&[(
            "A.cs",
            "using System.Threading;\npublic class C {\n Timer _t;\n public void Start(){ _t = new(_ => {}, null, 0, 1000); }\n}\n",
        )]);
        assert_eq!(sites(&h, TIMER), ["A.cs:4"]);
        let h = run(&[(
            "A.cs",
            "using System.Collections.Generic;\nusing System.Threading;\npublic class C {\n readonly List<Timer> keep = new();\n public void Start(){ keep.Add(new(_ => {}, null, 0, 1000)); }\n}\n",
        )]);
        assert_eq!(sites(&h, TIMER), ["A.cs:5"]);
        // A target-typed `new` of another type is not a timer.
        let h = run(&[(
            "A.cs",
            "using System.Collections.Generic;\npublic class C {\n List<int> _l;\n public void Start(){ _l = new(); }\n}\n",
        )]);
        assert!(sites(&h, TIMER).is_empty());
    }

    #[test]
    fn exchange_and_using_dispose_a_timer_field() {
        for dispose in [
            "Interlocked.Exchange(ref _t, null)?.Dispose();",
            "using (_t) { }",
        ] {
            let src = format!(
                "using System.Threading;\npublic class C {{\n Timer _t;\n public void Start(){{ _t = new Timer(_ => {{}}, null, 0, 1000); }}\n public void Stop(){{ {dispose} }}\n}}\n"
            );
            let h = run(&[("A.cs", src.as_str())]);
            assert!(sites(&h, TIMER).is_empty(), "{dispose}: {h:?}");
        }
    }

    #[test]
    fn a_field_declared_in_two_if_branches_gives_one_hit() {
        let h = run(&[(
            "A.cs",
            "using System.Collections.Generic;\npublic class C {\n#if DEBUG\n static readonly Dictionary<string,int> D = new();\n#else\n static readonly Dictionary<string,int> D = new(System.StringComparer.Ordinal);\n#endif\n public void P(string k){ D[k] = 1; }\n}\n",
        )]);
        assert_eq!(sites(&h, UNBOUNDED).len(), 1, "{h:?}");
    }

    #[test]
    fn a_delegate_field_is_not_an_event() {
        let h = run(&[(
            "A.cs",
            "using System;\npublic class Stats { public Action<int> Cb; }\npublic class U { public void Hook(Stats s){ s.Cb += x => {}; } }\n",
        )]);
        assert!(sites(&h, EVENT).is_empty(), "{h:?}");
    }

    #[test]
    fn test_sources_are_skipped_by_every_rule() {
        for (path, src) in [
            ("test/OrderCacheTests.cs", CACHE),
            ("src/Shop.Tests/SubTests.cs", FEED),
            ("tests/JobTest.cs", POLLER),
        ] {
            assert!(run(&[(path, src)]).is_empty(), "{path}");
        }
        // The same sources outside a test path do fire, and a removal in a test file
        // does not bound the production field.
        let removal = "class T { void F() { OrderCache.ById.Clear(); } }\n";
        let hits = run(&[
            ("src/OrderCache.cs", CACHE),
            ("src/Shop.Tests/CacheTests.cs", removal),
        ]);
        assert_eq!(sites(&hits, UNBOUNDED), ["src/OrderCache.cs:4"]);
    }

    #[test]
    fn rules_table_has_the_three_rules() {
        let ids: Vec<&str> = RULES.iter().map(|r| r.rule).collect();
        assert_eq!(ids, [UNBOUNDED, EVENT, TIMER]);
    }
}
