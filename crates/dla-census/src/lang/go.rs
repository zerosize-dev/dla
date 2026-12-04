//! Go holders.

use dla_core::finding::{Holder, Region};
use regex::Regex;
use std::sync::OnceLock;

use super::{CallRule, Cx, Table, dedupe, describe, join_owner, rules};
use crate::{
    ast::{self, children_of, first_word, last_word, text, visit},
    model::{ProjectInfo, Raw, Scope},
    parse::{Lang, parse, tree_sitter::Node},
    vocab,
};

/// Type names declared with a field of their own type (through a pointer or slice).
pub fn selfref(src: &str) -> Vec<String> {
    let Ok(tree) = parse(Lang::Go, src) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    visit(tree.root_node(), &mut |n| {
        if n.kind() != "type_spec" {
            return;
        }
        let (Some(name), Some(ty)) = (n.child_by_field_name("name"), n.child_by_field_name("type"))
        else {
            return;
        };
        let name = text(name, src);
        if ty.kind() != "struct_type" {
            return;
        }
        let mut found = false;
        visit(ty, &mut |f| {
            if f.kind() == "field_declaration"
                && let Some(t) = f.child_by_field_name("type")
            {
                let tt = text(t, src);
                found |= tt.trim_start_matches(['*', '[', ']']) == name;
            }
        });
        if found {
            out.push(name.to_owned());
        }
    });
    out
}

/// Records which struct types are plausibly process-lifetime (named by a package
/// variable, referenced from `main`/`init`) and which types each struct holds.
pub fn collect(src: &str, info: &mut ProjectInfo) {
    let Ok(tree) = parse(Lang::Go, src) else {
        return;
    };
    visit(tree.root_node(), &mut |n| match n.kind() {
        "type_spec" => {
            let (Some(name), Some(ty)) =
                (n.child_by_field_name("name"), n.child_by_field_name("type"))
            else {
                return;
            };
            info.go_types.insert(text(name, src).to_owned());
            if ty.kind() == "struct_type" {
                note_go_fields(text(name, src), ty, src, info);
            }
            if ty.kind() == "interface_type" {
                info.go_interfaces.insert(text(name, src).to_owned());
            }
        }
        "assignment_statement" => {
            if let Some(field) = self_wrapped_field(n, src) {
                info.go_self_wrapped.insert(field);
            }
        }
        "var_spec"
            if !ast::ancestors(n).any(|a| {
                matches!(
                    a.kind(),
                    "function_declaration" | "method_declaration" | "func_literal"
                )
            }) =>
        {
            info.longlived.extend(super::caps_idents(text(n, src)));
            info.longlived.extend(built_types(n, src));
            info.go_startup_calls.extend(plain_calls(n, src));
        }
        "method_declaration" => note_grown_fields(n, src, info),
        "function_declaration" => {
            let name = n.child_by_field_name("name").map_or("", |c| text(c, src));
            let built = built_types(n, src);
            if name == "init" {
                info.go_startup_calls.extend(plain_calls(n, src));
            }
            if super::entry_fn_name(name) {
                info.longlived.extend(built.iter().cloned());
            }
            info.go_fn_built
                .entry(name.to_owned())
                .or_default()
                .extend(built);
            if super::entry_fn_name(name) {
                let body = text(n, src);
                for t in super::caps_idents(body) {
                    if let Some(rest) = t.strip_prefix("New") {
                        info.longlived.insert(rest.to_owned());
                    }
                    info.longlived.insert(t);
                }
            }
        }
        _ => {}
    });
}

/// Records the fields that a method grows: `append(<recv>.<field>, ..)` or
/// `<recv>.<field>[..] = ..` in a method of the type.
fn note_grown_fields(method: Node<'_>, src: &str, info: &mut ProjectInfo) {
    let Some(param) = method
        .child_by_field_name("receiver")
        .and_then(|r| children_of(r, "parameter_declaration").into_iter().next())
    else {
        return;
    };
    let (Some(recv), Some(ty), Some(body)) = (
        param.child_by_field_name("name"),
        param.child_by_field_name("type"),
        method.child_by_field_name("body"),
    ) else {
        return;
    };
    let recv = regex::escape(text(recv, src));
    let ty = text(ty, src)
        .trim_start_matches('*')
        .split('[')
        .next()
        .unwrap_or("")
        .to_owned();
    let body = text(body, src);
    for pat in [
        format!(r"\bappend\(\s*{recv}\.(\w+)"),
        format!(r"\b{recv}\.(\w+)\s*\[[^\]\n]*\]\s*=[^=]"),
    ] {
        if let Ok(re) = Regex::new(&pat) {
            for c in re.captures_iter(body) {
                info.grown_fields.insert((ty.clone(), c[1].to_owned()));
            }
        }
    }
}

/// Records the types the fields of struct `owner` mention. A name through a package
/// qualifier counts when it is exported; any other name is kept, of any case, until
/// `ProjectInfo::finish` knows the declared types. Field names are not type names.
fn note_go_fields(owner: &str, ty: Node<'_>, src: &str, info: &mut ProjectInfo) {
    visit(ty, &mut |f| {
        if f.kind() != "field_declaration" {
            return;
        }
        let Some(t) = f.child_by_field_name("type") else {
            return;
        };
        visit(t, &mut |id| {
            if id.kind() != "type_identifier" {
                return;
            }
            let name = text(id, src);
            if id.parent().is_some_and(|p| p.kind() == "qualified_type") {
                if name.starts_with(char::is_uppercase) && name != owner {
                    info.holds
                        .entry(owner.to_owned())
                        .or_default()
                        .push(name.to_owned());
                }
            } else {
                info.go_field_types
                    .entry(owner.to_owned())
                    .or_default()
                    .push(name.to_owned());
            }
        });
    });
}

/// Names of the types built under `n` by a composite literal (`T{..}`, `&T{..}`) or
/// `new(T)`, of any case.
fn built_types(n: Node<'_>, src: &str) -> Vec<String> {
    let mut out = Vec::new();
    let plain = |t: Node<'_>| {
        let t = if t.kind() == "generic_type" {
            t.child_by_field_name("type")?
        } else {
            t
        };
        (t.kind() == "type_identifier").then(|| text(t, src).to_owned())
    };
    visit(n, &mut |c| match c.kind() {
        "composite_literal" => {
            out.extend(c.child_by_field_name("type").and_then(plain));
        }
        "call_expression" => {
            let is_new = c
                .child_by_field_name("function")
                .is_some_and(|f| f.kind() == "identifier" && text(f, src) == "new");
            if is_new && let Some(args) = c.child_by_field_name("arguments") {
                out.extend(named_kids(args).first().copied().and_then(plain));
            }
        }
        _ => {}
    });
    out
}

/// Names of the package-level functions called as `name(..)` under `n`.
fn plain_calls(n: Node<'_>, src: &str) -> Vec<String> {
    let mut out = Vec::new();
    visit(n, &mut |c| {
        if c.kind() == "call_expression"
            && let Some(f) = c.child_by_field_name("function")
            && f.kind() == "identifier"
        {
            out.push(text(f, src).to_owned());
        }
    });
    out
}

fn named_kids<'t>(n: Node<'t>) -> Vec<Node<'t>> {
    let mut c = n.walk();
    n.named_children(&mut c).collect()
}

/// The field name of `x.f = call(.., x.f, ..)` (a call that takes the field's own value and
/// is not a call on the field itself), else `None`.
fn self_wrapped_field(n: Node<'_>, src: &str) -> Option<String> {
    let (l, r) = (
        n.child_by_field_name("left")?,
        n.child_by_field_name("right")?,
    );
    let (ls, rs) = (named_kids(l), named_kids(r));
    let ([l], [r]) = (ls.as_slice(), rs.as_slice()) else {
        return None;
    };
    if l.kind() != "selector_expression" || r.kind() != "call_expression" {
        return None;
    }
    let lt = text(*l, src).trim();
    let callee = text(r.child_by_field_name("function")?, src);
    if callee.starts_with(&format!("{lt}."))
        || matches!(
            callee,
            "append" | "len" | "cap" | "make" | "min" | "max" | "string"
        )
    {
        return None;
    }
    let args = r.child_by_field_name("arguments")?;
    let own = named_kids(args).iter().any(|a| text(*a, src).trim() == lt);
    if !own {
        return None;
    }
    Some(text(l.child_by_field_name("field")?, src).to_owned())
}

/// True for a field type that can hold the value it replaces: an interface, a func or a
/// pointer to a self-referencing type (the cases the DLA chain rule reports).
fn can_hold_predecessor(ty: &str, info: &ProjectInfo) -> bool {
    let t = ty.trim();
    t.starts_with("interface")
        || matches!(t, "context.Context" | "any")
        || info.go_interfaces.contains(t)
        || t.strip_prefix('*')
            .is_some_and(|b| info.selfref.contains(b.trim()))
}

fn container_type() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"^\*?(?:map\[|\[\]|chan\b|<-chan\b|chan<-|sync\.Map\b|sync\.Pool\b|list\.List\b|ring\.Ring\b|container/|lru\.|\*?\w*(?:Cache|Registry|Pool|Queue|Store|Table|Index|Buffer)$)").expect("static")
    })
}

fn handle_type() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"^\*?(?:os\.File|net\.Conn|net\.Listener|net\.UDPConn|net\.TCPConn|sql\.DB|sql\.Rows|sql\.Stmt|http\.Response|http\.Server|grpc\.ClientConn|exec\.Cmd|zip\.Reader|gzip\.Reader|bufio\.Scanner)$").expect("static")
    })
}

fn call_table() -> &'static [CallRule] {
    static T: Table = Table::new();
    T.get_or_init(|| {
        use Holder::*;
        use Region::*;
        rules(&[
            (r"^time\.(?:NewTicker|Tick|AfterFunc|NewTimer)$", "timer", BlockedStack, NonHeap, true),
            (r"^(?:os\.(?:Open|Create|OpenFile)|net\.(?:Dial|DialTimeout|Listen|ListenPacket)|sql\.Open|http\.(?:Get|Post|Head|PostForm)|grpc\.(?:Dial|NewClient)|exec\.Command|os\.StartProcess)$", "handle", NativeHandleGlobalRef, OffHeap, true),
            (r"^signal\.Notify$|(?:^|\.)(?:HandleFunc|Handle)$", "registration", RegistrationTable, Heap, false),
        ])
    })
}

/// Enumerates the holders of one Go file.
pub fn holders(cx: &mut Cx<'_>, root: Node<'_>) {
    let src = cx.src();
    let prefix = cx.owner_prefix();
    let dir = cx
        .file
        .rel
        .rsplit_once('/')
        .map_or("", |(d, _)| d)
        .to_owned();
    let mut found: Vec<Raw> = Vec::new();
    visit(root, &mut |n| match n.kind() {
        "var_spec"
            if !ast::ancestors(n).any(|a| {
                matches!(
                    a.kind(),
                    "function_declaration" | "method_declaration" | "func_literal"
                )
            }) =>
        {
            let ty = n
                .child_by_field_name("type")
                .map(|t| text(t, src))
                .unwrap_or("");
            let val = n
                .child_by_field_name("value")
                .map(|t| text(t, src))
                .unwrap_or("");
            let mut c = n.walk();
            for id in n.children_by_field_name("name", &mut c) {
                let name = text(id, src);
                if name == "_" {
                    continue;
                }
                let Some((kind, holder, region)) = classify_var(name, ty, val) else {
                    continue;
                };
                found.push(
                    Raw::new(
                        kind,
                        holder,
                        region,
                        &cx.file.rel,
                        ast::line(id),
                        join_owner(&prefix, name),
                    )
                    .tracking(name, Scope::Project, false),
                );
            }
        }
        "field_declaration"
            if n.parent()
                .is_some_and(|p| p.kind() == "field_declaration_list") =>
        {
            let Some(ts) = ast::ancestors(n).find(|a| a.kind() == "type_spec") else {
                return;
            };
            let tname = ts
                .child_by_field_name("name")
                .map(|t| text(t, src))
                .unwrap_or("");
            let ty = n
                .child_by_field_name("type")
                .map(|t| text(t, src))
                .unwrap_or("")
                .trim();
            let names: Vec<&str> = children_of(n, "field_identifier")
                .into_iter()
                .map(|i| text(i, src))
                .collect();
            for name in names {
                let mut ordinary = false;
                let exported = name.chars().next().is_some_and(char::is_uppercase);
                let base = ty.trim_start_matches(['*', '[', ']']);
                let (kind, holder, region) =
                    if ty.starts_with("func(") || ty.contains("[]func(") || ty.contains("]func(") {
                        ("closure-field", Holder::ClosureContinuation, Region::Heap)
                    } else if vocab::registration_name().is_match(name)
                        && (container_type().is_match(ty) || ty.contains("func"))
                    {
                        ("registry-field", Holder::RegistrationTable, Region::Heap)
                    } else if container_type().is_match(ty)
                        || (cx.info.selfref.contains(base)
                            && (base == tname || ty.starts_with('*') || ty.starts_with("[]")))
                    {
                        if !cx.info.is_long_lived(tname) && !cx.info.selfref.contains(tname) {
                            // A class that callers build: listed when a method grows it.
                            if !cx
                                .info
                                .grown_fields
                                .contains(&(tname.to_owned(), name.to_owned()))
                            {
                                continue;
                            }
                            ordinary = true;
                        }
                        ("container-field", Holder::ContainerField, Region::Heap)
                    } else if handle_type().is_match(ty) {
                        (
                            "handle-field",
                            Holder::NativeHandleGlobalRef,
                            Region::OffHeap,
                        )
                    } else if ty.contains("time.Ticker") || ty.contains("time.Timer") {
                        ("timer-field", Holder::BlockedStack, Region::NonHeap)
                    } else if cx.info.go_self_wrapped.contains(name)
                        && can_hold_predecessor(ty, cx.info)
                    {
                        // Written only by wrapping its own value: a chain that can grow.
                        ("container-field", Holder::ContainerField, Region::Heap)
                    } else {
                        continue;
                    };
                let scope = if exported {
                    Scope::Project
                } else {
                    Scope::Dir(dir.clone())
                };
                found.push(
                    Raw::new(
                        kind,
                        holder,
                        region,
                        &cx.file.rel,
                        ast::line(n),
                        join_owner(&prefix, &format!("{tname}.{name}")),
                    )
                    .tracking(name, scope, true)
                    .ordinary(ordinary),
                );
            }
        }
        "go_statement" => {
            let (path, range) = describe(n, src, Lang::Go);
            let target = n.named_child(0).map(|c| text(c, src)).unwrap_or("");
            let label = if target.starts_with("func") {
                "func literal".to_owned()
            } else {
                first_line(target)
            };
            let owner = join_owner(&prefix, &path);
            let mut r = Raw::new(
                "goroutine",
                Holder::BlockedStack,
                Region::NonHeap,
                &cx.file.rel,
                ast::line(n),
                format!("{owner} -> {label}"),
            );
            if let Some((a, b)) = range {
                r = r.tracking("", Scope::Lines(a, b), false);
                r.name = None;
            }
            found.push(r);
        }
        "call_expression" => {
            let Some(f) = n.child_by_field_name("function") else {
                return;
            };
            let callee = text(f, src);
            let recv = f.child_by_field_name("operand").map(|o| text(o, src));
            let mut tmp = Cx::new(cx.file, cx.info);
            tmp.call(n, callee, recv, call_table());
            found.extend(tmp.out);
        }
        _ => {}
    });
    cx.out.extend(dedupe(found));
}

fn first_line(s: &str) -> String {
    let l = s.lines().next().unwrap_or("");
    l.chars().take(60).collect()
}

fn classify_var(name: &str, ty: &str, val: &str) -> Option<(&'static str, Holder, Region)> {
    let ty = ty.trim();
    let val = val.trim();
    if val.starts_with("errors.New")
        || val.starts_with("fmt.Errorf")
        || val.starts_with("regexp.")
        || val.starts_with("template.Must")
    {
        return None;
    }
    if ty == "error"
        || matches!(
            ty,
            "int"
                | "int32"
                | "int64"
                | "uint"
                | "uint32"
                | "uint64"
                | "string"
                | "bool"
                | "float64"
                | "float32"
                | "byte"
        )
    {
        return None;
    }
    let registration = vocab::registration_name().is_match(name);
    let container = container_type().is_match(ty)
        || val.starts_with("make(")
        || val.starts_with("map[")
        || val.starts_with("[]")
        || val.starts_with("&") && val.contains('{')
        || val.starts_with("sync.");
    if ty.starts_with("func(") || val.starts_with("func(") {
        return Some(("static-closure", Holder::ClosureContinuation, Region::Heap));
    }
    if registration && (container || val.is_empty()) {
        return Some(("package-registry", Holder::RegistrationTable, Region::Heap));
    }
    if container {
        return Some(("package-var", Holder::StaticGlobal, Region::Heap));
    }
    if handle_type().is_match(ty) {
        return Some((
            "package-handle",
            Holder::NativeHandleGlobalRef,
            Region::OffHeap,
        ));
    }
    if (val.starts_with("New") || val.contains(".New") || val.starts_with("new("))
        && first_word(val).is_some()
    {
        return Some(("package-var", Holder::StaticGlobal, Region::Heap));
    }
    if ty.starts_with('*')
        || ty.starts_with("sync.")
        || (ty.chars().next().is_some_and(char::is_uppercase) && last_word(ty).is_some())
    {
        return Some(("package-var", Holder::StaticGlobal, Region::Heap));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ProjectInfo, SourceFile};

    fn run(src: &str) -> Vec<Raw> {
        let f = SourceFile {
            rel: "p/a.go".into(),
            text: src.into(),
            lang: Lang::Go,
            is_test: false,
        };
        let mut info = ProjectInfo::default();
        info.selfref.extend(selfref(src));
        collect(src, &mut info);
        info.finish();
        let tree = parse(Lang::Go, src).unwrap();
        let mut cx = Cx::new(&f, &info);
        holders(&mut cx, tree.root_node());
        cx.out
    }

    #[test]
    fn package_vars_fields_goroutines_timers() {
        let r = run(
            "package p\nvar registry = map[string]int{}\nvar ErrX = errors.New(\"x\")\nvar n int\ntype Pool struct {\n\tmu sync.Mutex\n\tfree [][]byte\n\tnext *Pool\n\tdone chan struct{}\n}\nfunc (p *Pool) Run() {\n\tgo func() { <-p.done }()\n\tt := time.NewTicker(time.Second)\n\tdefer t.Stop()\n}\n",
        );
        let got: Vec<(u32, &str)> = r.iter().map(|h| (h.line, h.holder.as_str())).collect();
        assert_eq!(
            got,
            [
                (2, "registration-table"),
                (7, "container-field"),
                (8, "container-field"),
                (9, "container-field"),
                (12, "blocked-stack"),
                (13, "blocked-stack"),
            ]
        );
        assert_eq!(r[4].owner, "p.a.Pool.Run -> func literal");
        assert_eq!(r[5].name.as_deref(), Some("t"));
    }

    #[test]
    fn container_fields_need_a_long_lived_owner() {
        let transient = "package p\ntype Result struct {\n\tHits []int\n}\nfunc Parse() Result { return Result{} }\n";
        assert!(run(transient).is_empty());
        let built = "package p\ntype Hub struct {\n\tsubs []int\n}\ntype Inner struct {\n\titems map[string]int\n}\ntype App struct {\n\tin *Inner\n}\nfunc main() {\n\t_ = &App{}\n}\n";
        let owners: Vec<String> = run(built).iter().map(|h| h.owner.clone()).collect();
        assert_eq!(owners, ["p.a.Hub.subs", "p.a.Inner.items"]);
    }

    const LEAK: &str = "package p\nvar global = defaultProvider()\nfunc defaultProvider() *Box {\n\tv := &Box{}\n\tv.Store(&provider{})\n\treturn v\n}\ntype provider struct {\n\tmeters map[string]*meter\n}\ntype meter struct {\n\tinstruments []instrument\n}\nfunc (m *meter) Counter() {\n\tm.instruments = append(m.instruments, &counter{})\n}\nfunc (m *meter) Reset() {\n\tm.instruments = nil\n}\n";

    #[test]
    fn unexported_types_built_at_start_up_hold_their_fields() {
        let owners: Vec<String> = run(LEAK).iter().map(|h| h.owner.clone()).collect();
        assert!(
            owners.contains(&"p.a.meter.instruments".to_owned()),
            "{owners:?}"
        );
        assert!(
            owners.contains(&"p.a.provider.meters".to_owned()),
            "{owners:?}"
        );
        // The same types, with the start-up call removed: nothing long-lived holds them.
        // `meter.instruments` is grown by a method, so it stays as a field of an ordinary
        // class (the census drops it later: `Reset` removes); `provider.meters` is no longer
        // listed as a long-lived holder.
        let idle = LEAK.replace("var global = defaultProvider()\n", "");
        let idle_owners: Vec<(String, bool)> = run(&idle)
            .iter()
            .map(|h| (h.owner.clone(), h.ordinary))
            .collect();
        assert_eq!(idle_owners, [("p.a.meter.instruments".to_owned(), true)]);
        // A literal directly in a package variable, and a call from `init`, count too.
        let direct = "package p\nvar g = &hub{}\ntype hub struct {\n\titems []int\n}\n";
        assert_eq!(run(direct).len(), 2);
        let from_init = "package p\nfunc init() {\n\tmk()\n}\nfunc mk() {\n\t_ = new(hub)\n}\ntype hub struct {\n\titems []int\n}\n";
        assert_eq!(run(from_init).len(), 1);
    }

    #[test]
    fn a_type_built_only_where_a_test_calls_it_is_not_long_lived() {
        let src = "package p\nfunc build() *hub {\n\treturn &hub{}\n}\nfunc TestBuild() {\n\t_ = build()\n}\ntype hub struct {\n\titems []int\n}\n";
        assert!(run(src).is_empty());
    }

    #[test]
    fn builtin_types_and_field_names_are_not_edges() {
        // `string` and the field name `meter` are not project types.
        let src = "package p\ntype root struct {\n\tmeter string\n\tn int\n}\ntype meter struct {\n\titems []int\n}\nfunc main() {\n\t_ = &root{}\n}\n";
        assert!(run(src).is_empty());
        let mut info = ProjectInfo::default();
        collect(src, &mut info);
        info.finish();
        assert!(info.holds.get("root").is_none_or(Vec::is_empty));
        assert!(!info.is_long_lived("meter"));
    }

    #[test]
    fn a_field_wrapped_around_its_own_value_is_listed() {
        let wrapped = "package p\ntype Poller struct {\n\tctx context.Context\n\tpath string\n}\nfunc (p *Poller) Lookup(s string) {\n\tp.ctx = trace.Start(p.ctx, \"lookup\")\n\tp.path = filepath.Join(p.path, s)\n}\n";
        let r = run(wrapped);
        let got: Vec<(u32, &str, &str)> = r
            .iter()
            .map(|h| (h.line, h.kind.as_str(), h.holder.as_str()))
            .collect();
        assert_eq!(got, [(3, "container-field", "container-field")]);
        assert_eq!(r[0].region.as_str(), "heap");
        assert_eq!(r[0].owner, "p.a.Poller.ctx");
        // Only assigned a fresh value, or taken from a call on the field itself: not listed.
        let fresh = "package p\ntype Poller struct {\n\tctx context.Context\n}\nfunc (p *Poller) Reset() {\n\tp.ctx = context.Background()\n\tp.ctx = p.ctx.Parent()\n}\n";
        assert!(run(fresh).is_empty());
        // A project interface counts as a type that can hold the value it replaces.
        let iface = "package p\ntype Stage interface{ Next() }\ntype Pipe struct {\n\tcur Stage\n}\nfunc (p *Pipe) Add() {\n\tp.cur = wrap(p.cur)\n}\n";
        assert_eq!(run(iface).len(), 1);
    }
}
