//! Python holders.

use std::sync::OnceLock;

use dla_core::finding::{Holder, Region};
use regex::Regex;

use super::{CallRule, Cx, Table, class_path, dedupe, describe, join_owner, link_name, rules};
use crate::{
    ast::{ancestors, field_text, line, text, visit},
    model::{ProjectInfo, Raw, Scope},
    parse::{Lang, parse, tree_sitter::Node},
    vocab,
};

fn call_table() -> &'static [CallRule] {
    static T: Table = Table::new();
    T.get_or_init(|| {
        use Holder::*;
        use Region::*;
        rules(&[
            (r"(?:^|\.)(?:Thread|Timer|Process|ThreadPoolExecutor|ProcessPoolExecutor|Pool|Popen)$", "spawn", BlockedStack, NonHeap, true),
            (r"(?:^|\.)(?:create_task|ensure_future|run_in_executor|start_new_thread|call_later|call_at|call_soon|call_soon_threadsafe|run_coroutine_threadsafe)$", "async-task", BlockedStack, NonHeap, true),
            (r"^(?:signal\.signal|atexit\.register|weakref\.finalize)$|\.(?:addHandler|add_done_callback|add_signal_handler|add_listener|add_handler|add_observer|subscribe|register|register_\w+|on)$", "registration", RegistrationTable, Heap, false),
            (r"^(?:socket\.socket|sqlite3\.connect|urllib\.request\.urlopen|urlopen|mmap\.mmap|tempfile\.\w+|ctypes\.\w*CDLL|ctypes\.cdll\.LoadLibrary|psycopg2\.connect|zipfile\.ZipFile|tarfile\.open|asyncio\.open_connection|aiohttp\.ClientSession|requests\.Session|open|io\.open|os\.open|os\.popen)$|(?:^|\.)(?:compressobj|decompressobj|BZ2Compressor|BZ2Decompressor|LZMACompressor|LZMADecompressor|ZstdCompressor|ZstdDecompressor|ZstdDict)$", "handle", NativeHandleGlobalRef, OffHeap, true),
            (r"(?:^|\.)(?:local|ContextVar)$", "thread-local", ThreadLocal, Heap, true),
        ])
    })
}

fn container_call() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"(?:^|\.)(?:dict|list|set|deque|defaultdict|OrderedDict|Counter|ChainMap|WeakValueDictionary|WeakKeyDictionary|WeakSet|bytearray|array|Queue|SimpleQueue|LifoQueue|PriorityQueue|ExitStack|WeakMethod)(?:\.\w+)?$").expect("static")
    })
}

fn singleton_marker() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"(?i)singleton|\b(?:cls|type\(self\))\._instance\b|get_instance|\b_instance\s*=\s*None")
            .expect("static")
    })
}

/// Records which classes are plausibly process-lifetime (instantiated at module
/// level or from startup code, singleton-shaped) and which types each class holds.
pub fn collect(src: &str, info: &mut ProjectInfo) {
    let Ok(tree) = parse(Lang::Python, src) else {
        return;
    };
    visit(tree.root_node(), &mut |n| match n.kind() {
        "class_definition" => {
            let name = field_text(n, "name", src).unwrap_or("");
            if singleton_marker().is_match(text(n, src)) {
                info.longlived.insert(name.to_owned());
            }
        }
        "assignment" => {
            let (Some(l), Some(r)) = (
                n.child_by_field_name("left"),
                n.child_by_field_name("right"),
            ) else {
                return;
            };
            if !text(l, src).starts_with("self.") {
                return;
            }
            if let Some(c) = ancestors(n).find(|a| a.kind() == "class_definition") {
                let cname = field_text(c, "name", src).unwrap_or("");
                info.note_fields(cname, text(r, src));
            }
        }
        "function_definition" => {
            if super::entry_fn_name(field_text(n, "name", src).unwrap_or("")) {
                info.longlived.extend(super::caps_idents(text(n, src)));
            }
        }
        "call" if !ancestors(n).any(|a| a.kind() == "function_definition") => {
            if let Some(f) = n.child_by_field_name("function") {
                info.longlived.extend(super::caps_idents(text(f, src)));
            }
        }
        _ => {}
    });
}

fn cache_decorator() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"^@\s*(?:functools\.)?(?:lru_cache|cache|memoize|cached|ttl_cache|memoized)\b")
            .expect("static")
    })
}

fn handleish() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"(?i)(instance|singleton|current|conn|socket|server|client|pool|registry|cache)",
        )
        .expect("static")
    })
}

fn value_class(
    v: Node<'_>,
    src: &str,
    name: &str,
    module_level: bool,
    rebound: bool,
) -> Option<(&'static str, Holder)> {
    let registration = vocab::registration_name().is_match(name);
    let pick = |kind: &'static str, h: Holder| {
        if registration && h == Holder::StaticGlobal {
            (kind, Holder::RegistrationTable)
        } else {
            (kind, h)
        }
    };
    let upper = name
        .chars()
        .all(|c| c.is_uppercase() || c == '_' || c.is_ascii_digit());
    match v.kind() {
        "list" | "dictionary" | "set" => {
            (v.named_child_count() == 0 || !upper).then(|| pick("container", Holder::StaticGlobal))
        }
        "list_comprehension" | "dictionary_comprehension" | "set_comprehension" => {
            Some(pick("container", Holder::StaticGlobal))
        }
        "call" => {
            let f = field_text(v, "function", src).unwrap_or("");
            let base = f.rsplit('.').next().unwrap_or(f);
            if matches!(base, "local" | "ContextVar") {
                return Some(("thread-local", Holder::ThreadLocal));
            }
            if container_call().is_match(f) {
                return Some(pick("container", Holder::StaticGlobal));
            }
            let capital = base.chars().next().is_some_and(char::is_uppercase);
            let factory = base.starts_with("create_")
                || base.starts_with("make_")
                || base.starts_with("build_")
                || base.starts_with("get_or_create");
            if (capital || factory) && (module_level || container_name(base)) {
                return Some(pick("instance", Holder::StaticGlobal));
            }
            None
        }
        "lambda" => module_level.then_some(("closure", Holder::ClosureContinuation)),
        "none" => (link_name(name) || handleish().is_match(name) || rebound)
            .then_some(("pointer", Holder::StaticGlobal)),
        _ => None,
    }
}

/// A module-level name that some function rebinds through a `global` statement.
fn global_rebound(src: &str, name: &str) -> bool {
    Regex::new(&format!(
        r"(?m)^\s*global\s+(?:[\w, ]*\b){}\b",
        regex::escape(name)
    ))
    .is_ok_and(|r| r.is_match(src))
}

fn container_name(base: &str) -> bool {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"(?:Cache|Registry|Pool|Queue|List|Map|Set|Stack|Buffer|Store|Table|Index|Bus|Hub|Tracker|Memo|Log|History|Backlog)$").expect("static")
    })
    .is_match(base)
}

/// What a class-body annotation says of the name it declares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ann {
    /// `ClassVar[..]` or `Final[..]`: a class attribute, left to the value rule.
    ClassLevel,
    /// A collection: it can grow.
    Container,
    /// `str`, `bytes`, `tuple`: it grows only when something rebinds it to a longer value.
    Text,
    /// One value with no growth shape (a number, a flag, a time, a path, a callable).
    Scalar,
    /// Any other class name.
    Other,
}

/// The parts of `text` between top-level `sep` characters (brackets nest).
fn split_top(text: &str, sep: char) -> Vec<&str> {
    let mut out = Vec::new();
    let (mut depth, mut from) = (0i32, 0usize);
    for (i, c) in text.char_indices() {
        match c {
            '[' | '(' | '{' => depth += 1,
            ']' | ')' | '}' => depth -= 1,
            c if c == sep && depth == 0 => {
                out.push(&text[from..i]);
                from = i + c.len_utf8();
            }
            _ => {}
        }
    }
    out.push(&text[from..]);
    out
}

/// The last dotted segment of the name before the first `[`.
fn annotation_name(t: &str) -> &str {
    let head = t.split('[').next().unwrap_or(t).trim();
    head.rsplit('.').next().unwrap_or(head).trim()
}

/// The annotation without `Optional[..]`, `X | None`, `Union[X, None]` and `Annotated[X, ..]`.
fn strip_annotation(text: &str) -> &str {
    let mut t = text.trim().trim_matches(['"', '\'']).trim();
    for _ in 0..6 {
        let alts: Vec<&str> = split_top(t, '|')
            .into_iter()
            .map(str::trim)
            .filter(|p| *p != "None")
            .collect();
        if alts.len() == 1 && alts[0] != t {
            t = alts[0];
            continue;
        }
        let name = annotation_name(t);
        let inner = t
            .find('[')
            .and_then(|i| t.strip_suffix(']').map(|u| &u[i + 1..]));
        match (name, inner) {
            ("Optional" | "Annotated", Some(i)) => {
                t = split_top(i, ',')[0].trim();
            }
            ("Union", Some(i)) => {
                let Some(x) = split_top(i, ',')
                    .into_iter()
                    .map(str::trim)
                    .find(|p| *p != "None")
                else {
                    return t;
                };
                t = x;
            }
            _ => return t,
        }
    }
    t
}

/// The members of a union annotation (`A | B`, `Union[A, B]`, `Optional[A]`), nested ones
/// included; any other annotation is its own single member.
fn union_members<'a>(text: &'a str, out: &mut Vec<&'a str>, depth: u8) {
    let t = text.trim().trim_matches(['"', '\'']).trim();
    let alts = split_top(t, '|');
    let inner = t
        .find('[')
        .and_then(|i| t.strip_suffix(']').map(|u| &u[i + 1..]));
    if depth < 6 && alts.len() > 1 {
        for a in alts {
            union_members(a, out, depth + 1);
        }
    } else if depth < 6
        && let Some(i) = inner.filter(|_| matches!(annotation_name(t), "Union" | "Optional"))
    {
        for a in split_top(i, ',') {
            union_members(a, out, depth + 1);
        }
    } else {
        out.push(t);
    }
}

/// True for the name of a collection type.
fn container_type(name: &str) -> bool {
    matches!(
        name,
        "dict"
            | "list"
            | "set"
            | "deque"
            | "defaultdict"
            | "OrderedDict"
            | "Counter"
            | "ChainMap"
            | "Mapping"
            | "MutableMapping"
            | "Sequence"
            | "MutableSequence"
            | "MutableSet"
            | "Dict"
            | "List"
            | "Set"
            | "Deque"
            | "DefaultDict"
            | "Queue"
            | "SimpleQueue"
            | "bytearray"
            | "array"
    )
}

/// Classifies the annotation of a class-body name by its root type; a union is a collection
/// when any of its members is one.
fn annotation_holder(text: &str) -> Ann {
    let mut members = Vec::new();
    union_members(text, &mut members, 0);
    if members
        .iter()
        .any(|m| container_type(annotation_name(strip_annotation(m))))
    {
        return Ann::Container;
    }
    let t = strip_annotation(text);
    match annotation_name(t) {
        "ClassVar" | "Final" => Ann::ClassLevel,
        "str" | "bytes" | "tuple" | "Tuple" => Ann::Text,
        "int" | "float" | "bool" | "complex" | "Literal" | "datetime" | "date" | "time"
        | "timedelta" | "Path" | "PurePath" | "Callable" | "Any" | "None" | "NoneType"
        | "Decimal" => Ann::Scalar,
        _ => Ann::Other,
    }
}

/// The last dotted segment of a decorator (arguments stripped).
fn decorator_name(d: &str) -> &str {
    let t = d.trim().trim_start_matches('@').trim();
    let head = t.split('(').next().unwrap_or(t);
    head.rsplit('.').next().unwrap_or(head).trim()
}

/// What the class statement around a body says: `None` for a body that declares no
/// holders (a typed mapping, a named tuple, a protocol, an enum), else whether it carries a
/// dataclass-like decorator.
fn class_shape(c: Node<'_>, src: &str) -> Option<bool> {
    if let Some(sup) = c.child_by_field_name("superclasses") {
        let mut w = sup.walk();
        for b in sup.named_children(&mut w) {
            if vocab::non_field_base().is_match(annotation_name(text(b, src))) {
                return None;
            }
        }
    }
    let decorated = c.parent().filter(|p| p.kind() == "decorated_definition");
    Some(decorated.is_some_and(|p| {
        let mut w = p.walk();
        p.named_children(&mut w)
            .filter(|d| d.kind() == "decorator")
            .any(|d| vocab::dataclass_decorator().is_match(decorator_name(text(d, src))))
    }))
}

/// True when the file rebinds `.name` to something built from itself, or appends to it with
/// `+=`: a text or tuple field that grows.
fn grows_by_rebind(src: &str, name: &str) -> bool {
    let n = regex::escape(name);
    Regex::new(&format!(r"\.{n}\s*\+=|\.{n}\s*=[^=\n]*\.{n}\b")).is_ok_and(|r| r.is_match(src))
}

/// What to do with an annotated class-body name.
#[derive(Debug, PartialEq, Eq)]
enum Declared {
    /// Not a holder.
    Drop,
    /// An instance field the source is confident of.
    Field,
    /// A class attribute: the value rule decides.
    ClassAttr,
}

/// True for a `field(..)` or `Field(..)` call.
fn is_field_call(v: Node<'_>, src: &str) -> bool {
    v.kind() == "call"
        && matches!(
            field_text(v, "function", src)
                .unwrap_or("")
                .rsplit('.')
                .next(),
            Some("field" | "Field")
        )
}

/// A `field(..)` call whose default is a collection: `default_factory=list`, a lambda that
/// returns one, or a collection literal as `default`.
fn field_default_container(v: Node<'_>, src: &str) -> Option<(&'static str, Holder)> {
    static R: OnceLock<Regex> = OnceLock::new();
    let r = R.get_or_init(|| {
        Regex::new(r"(?:\bdefault_factory\s*=\s*(?:lambda\s*:\s*)?(?:[\w.]*\.)?(?:dict|list|set|deque|defaultdict|OrderedDict|Counter|ChainMap|WeakValueDictionary|WeakKeyDictionary|WeakSet|bytearray|array|Queue|SimpleQueue|LifoQueue|PriorityQueue)\b|\bdefault_factory\s*=\s*lambda\s*:\s*[\[{]|\bdefault\s*=\s*[\[{])").expect("static")
    });
    let args = field_text(v, "arguments", src)?;
    r.is_match(args)
        .then_some(("container", Holder::StaticGlobal))
}

fn declared(
    dataclass: bool,
    ann: &str,
    name: &str,
    value: Option<Node<'_>>,
    src: &str,
) -> Declared {
    // A `field(..)` call says nothing of the shape except by a collection as its default.
    let listed = value.and_then(|v| {
        if is_field_call(v, src) {
            field_default_container(v, src)
        } else {
            value_class(v, src, name, true, false)
        }
    });
    let field_call = value.is_some_and(|v| is_field_call(v, src));
    let shape = annotation_holder(ann);
    match shape {
        Ann::ClassLevel => return Declared::ClassAttr,
        Ann::Scalar => {
            return if listed.is_some_and(|(k, _)| k == "container") {
                if field_call {
                    Declared::Field
                } else {
                    Declared::ClassAttr
                }
            } else {
                Declared::Drop
            };
        }
        Ann::Text if listed.is_none() && !grows_by_rebind(src, name) => return Declared::Drop,
        Ann::Other if !(link_name(name) || listed.is_some_and(|(k, _)| k == "instance")) => {
            return Declared::Drop;
        }
        _ => {}
    }
    if value.is_none() || field_call || dataclass {
        Declared::Field
    } else {
        Declared::ClassAttr
    }
}

/// The attributes that a method other than `__init__` of class `c` grows: `self.<attr>.<adding
/// verb>(` (the verbs the census reads as writers) or `self.<attr>[..] =`.
fn grown_attrs(c: Node<'_>, src: &str) -> std::collections::HashSet<String> {
    static R: OnceLock<(Regex, Regex)> = OnceLock::new();
    let (call, assign) = R.get_or_init(|| {
        (
            Regex::new(&format!(
                r"\bself\s*\.\s*(\w+)\s*\.\s*(?:(?:{})\w*|(?:{}))\s*\(",
                crate::usage::W_PREFIX,
                crate::usage::W_EXACT
            ))
            .expect("static"),
            Regex::new(r"\bself\s*\.\s*(\w+)\s*\[[^\]\n]*\]\s*=[^=]").expect("static"),
        )
    });
    let mut out = std::collections::HashSet::new();
    visit(c, &mut |f| {
        if f.kind() != "function_definition"
            || field_text(f, "name", src) == Some("__init__")
            || ancestors(f)
                .find(|a| a.kind() == "class_definition")
                .map(|a| a.id())
                != Some(c.id())
        {
            return;
        }
        let body = text(f, src);
        for re in [call, assign] {
            out.extend(re.captures_iter(body).map(|m| m[1].to_owned()));
        }
    });
    out
}

/// Enumerates the holders of one Python file.
pub fn holders(cx: &mut Cx<'_>, root: Node<'_>) {
    let src = cx.src();
    let prefix = cx.owner_prefix();
    let mut found: Vec<Raw> = Vec::new();
    let mut seen_attr: std::collections::HashSet<String> = std::collections::HashSet::new();
    // For each class, the attributes a method other than `__init__` grows.
    let mut grown: std::collections::HashMap<usize, std::collections::HashSet<String>> =
        std::collections::HashMap::new();
    visit(root, &mut |n| match n.kind() {
        "assignment" => {
            let Some(l) = n.child_by_field_name("left") else {
                return;
            };
            let func = ancestors(n).find(|a| a.kind() == "function_definition");
            let class = ancestors(n).find(|a| a.kind() == "class_definition");
            let value = n.child_by_field_name("right");
            // A name declared in a class body: the annotation says whether it is a
            // collection that instances hold, one value, or a class attribute.
            if func.is_none()
                && l.kind() == "identifier"
                && let Some(c) = class
            {
                let Some(dataclass) = class_shape(c, src) else {
                    return;
                };
                if let Some(t) = n.child_by_field_name("type") {
                    let name = text(l, src);
                    match declared(dataclass, text(t, src), name, value, src) {
                        Declared::Drop => return,
                        Declared::ClassAttr => {}
                        Declared::Field => {
                            let cp = class_path(n, src, Lang::Python);
                            let owner_class = cp.rsplit('.').next().unwrap_or("");
                            let ordinary = !(cx.info.is_long_lived(owner_class)
                                || cx.info.selfref.contains(owner_class));
                            if ordinary
                                && !grown
                                    .entry(c.id())
                                    .or_insert_with(|| grown_attrs(c, src))
                                    .contains(name)
                            {
                                return;
                            }
                            // The same name set again by `self.name = ..` is one holder.
                            if !seen_attr.insert(format!("{cp}.{name}")) {
                                return;
                            }
                            let scope = if name.starts_with('_') {
                                Scope::File
                            } else {
                                Scope::Project
                            };
                            found.push(
                                Raw::new(
                                    "instance-field",
                                    Holder::ContainerField,
                                    Region::Heap,
                                    &cx.file.rel,
                                    line(n),
                                    join_owner(&prefix, &format!("{cp}.{name}")),
                                )
                                .tracking(name, scope, true)
                                .ordinary(ordinary),
                            );
                            return;
                        }
                    }
                }
            }
            let Some(r) = value else {
                return;
            };
            match (func, l.kind()) {
                (None, "identifier") => {
                    let name = text(l, src);
                    if name.starts_with("__") && name.ends_with("__") {
                        return;
                    }
                    let rebound = global_rebound(src, name);
                    let Some((kind, holder)) = value_class(r, src, name, true, rebound) else {
                        return;
                    };
                    let cp = class_path(n, src, Lang::Python);
                    let (owner, kind, member) = if class.is_some() {
                        (
                            format!("{cp}.{name}"),
                            if holder == Holder::ClosureContinuation {
                                "class-closure"
                            } else {
                                "class-attr"
                            },
                            true,
                        )
                    } else {
                        (
                            name.to_owned(),
                            if holder == Holder::ThreadLocal {
                                "thread-local"
                            } else if kind == "pointer" {
                                "module-pointer"
                            } else {
                                "module-global"
                            },
                            false,
                        )
                    };
                    found.push(
                        Raw::new(
                            kind,
                            holder,
                            Region::Heap,
                            &cx.file.rel,
                            line(n),
                            join_owner(&prefix, &owner),
                        )
                        .tracking(name, Scope::Project, member),
                    );
                }
                (Some(_), "attribute") => {
                    let obj = field_text(l, "object", src).unwrap_or("");
                    let attr = field_text(l, "attribute", src).unwrap_or("");
                    if !matches!(obj, "self" | "cls") {
                        return;
                    }
                    let rebound = class
                        .is_some_and(|c| super::assigned_times(text(c, src), "self.", attr, 2));
                    let Some((kind, holder)) = value_class(r, src, attr, false, rebound) else {
                        return;
                    };
                    let cp = class_path(n, src, Lang::Python);
                    let (hk, h) = match holder {
                        Holder::StaticGlobal if obj == "cls" => {
                            ("class-attr", Holder::StaticGlobal)
                        }
                        Holder::StaticGlobal => ("instance-field", Holder::ContainerField),
                        Holder::RegistrationTable => ("registry-field", Holder::RegistrationTable),
                        other => ("instance-field", other),
                    };
                    let mut ordinary = false;
                    if h == Holder::ContainerField {
                        // Only collections (or the link of a linked structure) held by
                        // a plausibly process-lifetime class are container fields; a
                        // collection of any other class counts when a method other than
                        // the constructor grows it.
                        let owner_class = cp.rsplit('.').next().unwrap_or("");
                        if !(kind == "container" || kind == "instance" || link_name(attr)) {
                            return;
                        }
                        if !(cx.info.is_long_lived(owner_class)
                            || cx.info.selfref.contains(owner_class))
                        {
                            let grows = class.is_some_and(|c| {
                                grown
                                    .entry(c.id())
                                    .or_insert_with(|| grown_attrs(c, src))
                                    .contains(attr)
                            });
                            if !(grows && kind == "container") {
                                return;
                            }
                            ordinary = true;
                        }
                    }
                    // Repeated assignments to one attribute are one holder.
                    if !seen_attr.insert(format!("{cp}.{attr}")) {
                        return;
                    }
                    let scope = if attr.starts_with('_') {
                        Scope::File
                    } else {
                        Scope::Project
                    };
                    found.push(
                        Raw::new(
                            hk,
                            h,
                            Region::Heap,
                            &cx.file.rel,
                            line(n),
                            join_owner(&prefix, &format!("{cp}.{attr}")),
                        )
                        .tracking(attr, scope, true)
                        .ordinary(ordinary),
                    );
                }
                _ => {}
            }
        }
        "decorated_definition" => {
            let Some(def) = n.child_by_field_name("definition") else {
                return;
            };
            let name = def
                .child_by_field_name("name")
                .map(|c| text(c, src))
                .unwrap_or("");
            let mut c = n.walk();
            for d in n.named_children(&mut c).filter(|d| d.kind() == "decorator") {
                if cache_decorator().is_match(text(d, src).trim()) {
                    let cp = class_path(n, src, Lang::Python);
                    let owner = if cp.is_empty() {
                        name.to_owned()
                    } else {
                        format!("{cp}.{name}")
                    };
                    found.push(
                        Raw::new(
                            "cache-decorator",
                            Holder::StaticGlobal,
                            Region::Heap,
                            &cx.file.rel,
                            line(d),
                            join_owner(&prefix, &owner),
                        )
                        .tracking(name, Scope::Project, false),
                    );
                }
            }
        }
        "call" => {
            let Some(f) = n.child_by_field_name("function") else {
                return;
            };
            if ancestors(n).any(|a| a.kind() == "with_item") {
                return;
            }
            let callee = text(f, src);
            // `gc.freeze()` inside a function moves every live object into the permanent
            // generation, which no later collection looks at: cyclic garbage frozen
            // that way is never freed. At module level it runs once per process, the
            // documented use before a fork, and is not listed.
            if callee == "gc.freeze" && ancestors(n).any(|a| a.kind() == "function_definition") {
                let (path, _) = describe(n, src, Lang::Python);
                found.push(Raw::new(
                    "gc-freeze",
                    Holder::CycleOnly,
                    Region::Heap,
                    &cx.file.rel,
                    line(n),
                    join_owner(&prefix, &path),
                ));
                return;
            }
            let recv = (f.kind() == "attribute")
                .then(|| field_text(f, "object", src))
                .flatten();
            let mut tmp = Cx::new(cx.file, cx.info);
            tmp.call(n, callee, recv, call_table());
            found.extend(tmp.out);
            let _ = describe;
        }
        _ => {}
    });
    cx.out.extend(dedupe(found));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::{ProjectInfo, SourceFile},
        parse::parse,
    };

    fn run(src: &str) -> Vec<Raw> {
        let f = SourceFile {
            rel: "pkg/reg.py".into(),
            text: src.into(),
            lang: Lang::Python,
            is_test: false,
        };
        let mut info = ProjectInfo::default();
        collect(src, &mut info);
        info.finish();
        let tree = parse(Lang::Python, src).unwrap();
        let mut cx = Cx::new(&f, &info);
        holders(&mut cx, tree.root_node());
        cx.out
    }

    #[test]
    fn a_field_of_an_ordinary_class_is_a_row_only_when_a_method_other_than_the_constructor_grows_it()
     {
        let class = |body: &str| {
            format!("class Sink:\n    def __init__(self):\n        self._rows = []\n{body}")
        };
        let rows = |src: &str| -> Vec<(String, bool)> {
            run(src)
                .iter()
                .map(|r| (r.owner.clone(), r.ordinary))
                .collect()
        };
        let want = [("pkg.reg.Sink._rows".to_owned(), true)];
        assert_eq!(
            rows(&class(
                "\n    def put(self, x):\n        self._rows.append(x)\n"
            )),
            want
        );
        assert_eq!(
            rows(&class(
                "\n    def put(self, k, x):\n        self._rows[k] = x\n"
            )),
            want
        );
        // Grown in the constructor only, or only read: not a row.
        assert!(rows(&class("        self._rows.append(1)\n")).is_empty());
        assert!(
            rows(&class(
                "\n    def n(self):\n        return len(self._rows)\n"
            ))
            .is_empty()
        );
        // A class that is long-lived by its name keeps its row, which is not ordinary.
        let long = class("\n    def put(self, x):\n        self._rows.append(x)\n")
            .replace("Sink", "SinkRegistry");
        assert_eq!(
            rows(&long),
            [("pkg.reg.SinkRegistry._rows".to_owned(), false)]
        );
    }

    #[test]
    fn module_class_instance_and_calls() {
        let src = "import threading\n_LISTENERS = {}\nLIMITS = (1, 2)\nNAMES = ['a']\nstore = Store()\nclass C:\n    seen = set()\n    def __init__(self):\n        self.rows = []\n        self.n = 0\n        self.lock = threading.local()\n@lru_cache(maxsize=None)\ndef f(x):\n    t = threading.Thread(target=g)\n    with open('p') as fh:\n        pass\n    signal.signal(2, h)\napp = C()\n";
        let r = run(src);
        let got: Vec<(u32, &str, &str)> = r
            .iter()
            .map(|h| (h.line, h.kind.as_str(), h.holder.as_str()))
            .collect();
        assert_eq!(
            got,
            [
                (2, "module-global", "registration-table"),
                (5, "module-global", "static/global"),
                (7, "class-attr", "static/global"),
                (9, "instance-field", "container-field"),
                (11, "instance-field", "thread-local"),
                (12, "cache-decorator", "static/global"),
                (14, "spawn", "blocked-stack"),
                (17, "registration", "registration-table"),
                (18, "module-global", "static/global"),
            ]
        );
        assert_eq!(r[0].owner, "pkg.reg._LISTENERS");
        assert_eq!(r[3].owner, "pkg.reg.C.rows");
    }

    #[test]
    fn transient_owners_and_non_collections_are_not_container_fields() {
        // `Parsed` is a result object; `Server` is a role name; `Worker` is built at
        // module level; `_fut` is rebound but is not a collection or a link.
        let src = "class Parsed:\n    def __init__(self):\n        self.hits = []\n\nclass Server:\n    def __init__(self):\n        self._waiters = []\n        self._fut = None\n    def start(self):\n        self._waiters = []\n        self._fut = None\n\nclass Worker:\n    def __init__(self):\n        self.jobs = {}\n\nw = Worker()\n";
        let r = run(src);
        let fields: Vec<&str> = r
            .iter()
            .filter(|h| h.kind == "instance-field")
            .map(|h| h.owner.as_str())
            .collect();
        assert_eq!(fields, ["pkg.reg.Server._waiters", "pkg.reg.Worker.jobs"]);
    }

    #[test]
    fn class_held_by_a_long_lived_class_is_reachable() {
        let src = "class Entry:\n    def __init__(self):\n        self.tags = []\n\nclass Registry:\n    def __init__(self):\n        self.e = Entry()\n";
        let r = run(src);
        assert!(r.iter().any(|h| h.owner == "pkg.reg.Entry.tags"), "{r:?}");
    }

    fn listed(src: &str) -> Vec<(u32, String, String, String)> {
        run(src)
            .iter()
            .map(|h| {
                (
                    h.line,
                    h.kind.clone(),
                    h.holder.as_str().into(),
                    h.owner.clone(),
                )
            })
            .collect()
    }

    #[test]
    fn gc_freeze_in_a_function_is_listed_and_other_gc_calls_are_not() {
        let r = listed("import gc\ndef f():\n    gc.freeze()\n");
        assert_eq!(
            r,
            [(
                3,
                "gc-freeze".into(),
                "cycle-only".into(),
                "pkg.reg.f".into()
            )]
        );
        // A method, and a call whose result is used.
        let r = listed("import gc\nclass W:\n    def run(self):\n        n = gc.freeze()\n");
        assert_eq!(r.len(), 1, "{r:?}");
        assert_eq!(r[0].3, "pkg.reg.W.run");
        // Module level (the documented use before a fork) and the other gc calls.
        let none = "import gc\ngc.freeze()\ndef f():\n    gc.collect()\n    gc.set_threshold(700, 10, 10)\n    gc.unfreeze()\n    gc.disable()\n";
        assert!(listed(none).is_empty(), "{:?}", listed(none));
        // An async function, a nested one and a branch inside a function are all inside one;
        // a branch at module level (`if __name__ == "__main__"`) is not.
        let r = listed(
            "import gc\nasync def a():\n    gc.freeze()\ndef b():\n    def c():\n        gc.freeze()\n    if x:\n        gc.freeze()\nif __name__ == '__main__':\n    gc.freeze()\n",
        );
        assert_eq!(
            r.iter().map(|t| t.0).collect::<Vec<_>>(),
            [3, 6, 8],
            "{r:?}"
        );
        // A method named freeze on another object is not the gc call.
        assert!(listed("def f(o):\n    o.freeze()\n    gc_freeze()\n").is_empty());
    }

    #[test]
    fn native_codec_contexts_are_handles_and_one_shot_functions_are_not() {
        let src = "import zlib, bz2, lzma\nfrom compression import zstd\nclass R:\n    def a(self):\n        try:\n            return zstd.ZstdDecompressor(opts)\n        except ValueError:\n            return zstd.ZstdDecompressor()\n    def b(self):\n        x = zlib.compressobj(6)\n        y = zlib.decompressobj()\n        z = bz2.BZ2Compressor()\n        w = bz2.BZ2Decompressor()\n        u = lzma.LZMACompressor()\n        v = lzma.LZMADecompressor()\n        c = zstd.ZstdCompressor()\n        d = zstd.ZstdDict(data)\n";
        let r = listed(src);
        let lines: Vec<u32> = r.iter().map(|t| t.0).collect();
        assert_eq!(lines, [6, 8, 10, 11, 12, 13, 14, 15, 16, 17], "{r:?}");
        assert!(
            r.iter()
                .all(|t| t.1 == "handle" && t.2 == "native-handle/global-ref")
        );
        let quiet = "import zlib, bz2, lzma\nfrom compression import zstd\ndef f(b):\n    zlib.crc32(b)\n    zstd.compress(b)\n    zstd.decompress(b)\n    zlib.compress(b)\n    lzma.decompress(b)\n    bz2.compress(b)\n    MyZstdDecompressorFactory(b)\n    codec.ZstdDecompressorPool(b)\n";
        assert!(listed(quiet).is_empty(), "{:?}", listed(quiet));
        // A mention that is not a construction: a type test, an annotation, an import.
        let mention = "from compression.zstd import ZstdDecompressor\ndef f(x: ZstdDecompressor, o):\n    return isinstance(o, ZstdDecompressor)\n";
        assert!(listed(mention).is_empty(), "{:?}", listed(mention));
        // The same constructors reached through an alias of the module are still listed.
        let r = listed("import zstandard as zs\ndef f():\n    return zs.ZstdCompressor(level=3)\n");
        assert_eq!(r.len(), 1, "{r:?}");
    }

    /// The class members the census lists (module-level instances are left out).
    fn members(src: &str) -> Vec<String> {
        run(src)
            .iter()
            .filter(|h| h.kind == "instance-field" || h.kind == "class-attr")
            .map(|h| h.owner.clone())
            .collect()
    }

    fn owners(src: &str, kind: &str) -> Vec<String> {
        run(src)
            .iter()
            .filter(|h| h.kind == kind)
            .map(|h| h.owner.clone())
            .collect()
    }

    #[test]
    fn confident_declared_fields_are_instance_fields_and_the_rest_are_not_listed() {
        let src = "@dataclass\nclass O:\n    name: str\n    tags: list[str] = field(default_factory=list)\nclass P(Model):\n    meta: dict | None = Field(default=None)\n    hdr: str | None = None\nclass Q(Model):\n    items: dict\no = O()\np = P()\nq = Q()\n";
        assert_eq!(
            owners(src, "instance-field"),
            ["pkg.reg.O.tags", "pkg.reg.P.meta", "pkg.reg.Q.items"]
        );
        assert!(owners(src, "class-attr").is_empty(), "{:?}", run(src));
        // Every field is one holder of the kind `instance-field` and no other.
        assert_eq!(members(src).len(), 3);
    }

    #[test]
    fn class_attributes_and_bodies_that_declare_no_holders_stay_as_they_were() {
        let src = "class R:\n    reg: dict[str, int] = {}\nclass R2:\n    ids: ClassVar[set[int]] = set()\nclass R3(Base):\n    cache: dict = {}\nr = R()\nr3 = R3()\n";
        assert_eq!(
            owners(src, "class-attr"),
            ["pkg.reg.R.reg", "pkg.reg.R2.ids", "pkg.reg.R3.cache"]
        );
        assert!(owners(src, "instance-field").is_empty());
        let none = "class T(TypedDict):\n    rows: list\n    extra: dict = {}\nclass Color(Enum):\n    ALL = []\n    seen: set = set()\nclass NT(NamedTuple):\n    items: list\nclass Pr(Protocol):\n    sink: list\nclass Pr2(Protocol[T]):\n    sink2: list = []\nt = T()\nc = Color()\n";
        assert!(members(none).is_empty(), "{:?}", run(none));
    }

    #[test]
    fn a_field_that_holds_one_value_is_dropped_and_a_text_field_needs_a_growth_shape() {
        let src = "class S:\n    n: int = Field(default=0)\n    ok: bool\n    kind: Kind\n    code: str = Field(default='')\n    buf: str\n    buf2: str\n    def add(self, x):\n        self.buf += x\ns = S()\n";
        // `code: str = Field(default='')` is dropped: a `Field(..)` call says nothing of the
        // shape unless its default is a collection, so the text annotation decides.
        assert_eq!(owners(src, "instance-field"), ["pkg.reg.S.buf"]);
        assert_eq!(members(src).len(), 1, "{:?}", run(src));
        // A self-referential rebind counts as growth as well.
        let rebind = "class S:\n    buf: str\n    def add(self, x):\n        self.buf = self.buf + x\ns = S()\n";
        assert_eq!(owners(rebind, "instance-field"), ["pkg.reg.S.buf"]);
        // A scalar annotation does not drop a name that is given a collection.
        let kept = "class S:\n    n: int = []\ns = S()\n";
        assert_eq!(owners(kept, "class-attr"), ["pkg.reg.S.n"]);
    }

    #[test]
    fn a_field_call_counts_only_through_a_collection_default() {
        // No collection default: a text or scalar field with a `Field(..)` or `field(..)` call
        // is dropped, a text field unless the file rebinds it from itself.
        let none = "class S:\n    a: str | None = Field(None, description='x')\n    b: str = Field(description='x')\n    c: int = field(default=0)\n    d: Any = field(default=None)\ns = S()\n";
        assert!(members(none).is_empty(), "{:?}", run(none));
        let grows = "class S:\n    a: str = Field(description='x')\n    def add(self, x):\n        self.a += x\ns = S()\n";
        assert_eq!(owners(grows, "instance-field"), ["pkg.reg.S.a"]);
        // A collection default keeps a scalar or text annotation.
        let kept = "class S:\n    a: Any = field(default_factory=list)\n    b: str = Field(default_factory=dict)\n    c: int = Field(default=[])\n    d: Any = field(default_factory=lambda: [])\ns = S()\n";
        assert_eq!(
            owners(kept, "instance-field"),
            ["pkg.reg.S.a", "pkg.reg.S.b", "pkg.reg.S.c", "pkg.reg.S.d"],
            "{:?}",
            run(kept)
        );
    }

    #[test]
    fn a_union_with_a_collection_member_is_a_collection() {
        let src = "class S(Model):\n    a: str | list[str]\n    b: Union[int, List[int]]\n    c: Optional[Union[str, dict]]\n    d: int | None\n    e: Union[int, str]\ns = S()\n";
        assert_eq!(
            owners(src, "instance-field"),
            ["pkg.reg.S.a", "pkg.reg.S.b", "pkg.reg.S.c"],
            "{:?}",
            run(src)
        );
    }

    #[test]
    fn a_declared_field_obeys_the_long_lived_gate_and_is_one_holder_with_its_self_assignment() {
        // A result-shaped class is not long lived.
        let gate = "class Parsed:\n    hits: list = field(default_factory=list)\n";
        assert!(members(gate).is_empty(), "{:?}", run(gate));
        // The body field and `self.tags = []` are one holder.
        let one = "class W:\n    tags: list[str] = field(default_factory=list)\n    def __init__(self):\n        self.tags = []\nw = W()\n";
        assert_eq!(owners(one, "instance-field"), ["pkg.reg.W.tags"]);
        assert_eq!(members(one).len(), 1);
        // A declaration that is dropped does not hide the name from `self.items = []`.
        let dropped = "class V:\n    items: int = Field(default=0)\n    def __init__(self):\n        self.items = []\nv = V()\n";
        assert_eq!(owners(dropped, "instance-field"), ["pkg.reg.V.items"]);
    }
}
