//! The census data model: raw holders found in source, before they become ledger
//! candidates.

use dla_core::finding::{Holder, Region};

use crate::parse::Lang;

/// Where heuristic writers and removers of a holder are looked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    /// Every source file of the runtime.
    Project,
    /// Files in one directory (Go package scope).
    Dir(String),
    /// The declaring file.
    File,
    /// A line range of the declaring file (a function body).
    Lines(u32, u32),
}

/// One holder as found in source.
#[derive(Debug, Clone)]
pub struct Raw {
    /// Declaration kind (`static-field`, `module-global`, `spawn`, ...).
    pub kind: String,
    /// Holder class.
    pub holder: Holder,
    /// Region.
    pub region: Region,
    /// Project-relative file.
    pub file: String,
    /// Declaration line.
    pub line: u32,
    /// Qualified owner.
    pub owner: String,
    /// The identifier to track for writers and removers.
    pub name: Option<String>,
    /// Where to look.
    pub scope: Scope,
    /// Only `x.name` / `x->name` accesses count (a field, not a variable).
    pub member_access: bool,
    /// A field of a class that is not long-lived (a class the project's callers build and
    /// keep), listed because a method other than the constructor grows it.
    pub ordinary: bool,
}

/// One parsed-or-readable source file.
pub struct SourceFile {
    /// Project-relative path with `/` separators.
    pub rel: String,
    /// Contents.
    pub text: String,
    /// Language.
    pub lang: Lang,
    /// A test file (holders in it are not enumerated).
    pub is_test: bool,
}

impl SourceFile {
    /// Dotted module path of the file (`a/b/c.py` gives `a.b.c`).
    pub fn module(&self) -> String {
        module_path(&self.rel)
    }
}

/// Dotted module path of a relative file path, without extension.
pub fn module_path(rel: &str) -> String {
    let stem = rel.rsplit_once('.').map_or(rel, |(s, _)| s);
    stem.trim_start_matches("./")
        .trim_end_matches("/__init__")
        .replace('/', ".")
}

/// Dotted import name of a Python source file (`ingest/registry.py` gives `ingest.registry`,
/// `ingest/__init__.py` gives `ingest`). A `src/` layout without `src/__init__.py` drops `src`:
/// the interpreter imports `pkg.m`, not `src.pkg.m`. The census owner of a holder keeps `src.`
/// (see [`module_path`]); [`python_import_owner`] maps one to the other.
pub fn python_module(project: &std::path::Path, rel: &str) -> String {
    let mut parts: Vec<&str> = rel.trim_end_matches(".py").split('/').collect();
    if parts.last() == Some(&"__init__") {
        parts.pop();
    }
    if parts.first() == Some(&"src")
        && parts.len() > 1
        && !project.join("src/__init__.py").is_file()
    {
        parts.remove(0);
    }
    parts.join(".")
}

/// The import path of a Python census owner: `(module, qualname)`, with `owner` found in the
/// file `rel` (`src/pkg/m.py`, owner `src.pkg.m.Cache.items` gives `("pkg.m", "Cache.items")`).
/// The one place that maps a census owner to what the interpreter can import, for every layout:
/// the module drops a leading `src` as [`python_module`] does, and so does the owner prefix. An
/// owner that does not start with the module of its file is returned whole as the qualname.
pub fn python_import_owner(project: &std::path::Path, rel: &str, owner: &str) -> (String, String) {
    let module = python_module(project, rel);
    let census = module_path(rel);
    let rest = [census.as_str(), module.as_str()]
        .iter()
        .find_map(|m| owner.strip_prefix(&format!("{m}.")))
        .unwrap_or(owner);
    (module, rest.to_owned())
}

impl Raw {
    /// A holder with no tracked name, whole-project scope and no member-access rule.
    pub fn new(
        kind: &str,
        holder: Holder,
        region: Region,
        file: &str,
        line: u32,
        owner: String,
    ) -> Self {
        Self {
            kind: kind.to_owned(),
            holder,
            region,
            file: file.to_owned(),
            line,
            owner,
            name: None,
            scope: Scope::File,
            member_access: false,
            ordinary: false,
        }
    }

    /// Marks the holder as a field of an ordinary class (see [`Raw::ordinary`]).
    pub fn ordinary(mut self, yes: bool) -> Self {
        self.ordinary = yes;
        self
    }

    /// Sets the tracked name and scope.
    pub fn tracking(mut self, name: &str, scope: Scope, member_access: bool) -> Self {
        self.name = Some(name.to_owned());
        self.scope = scope;
        self.member_access = member_access;
        self
    }
}

/// Cross-file facts gathered before the per-file pass.
#[derive(Debug, Default, Clone)]
pub struct ProjectInfo {
    /// Type names whose declaration holds a field of its own type (nodes of linked
    /// structures).
    pub selfref: std::collections::HashSet<String>,
    /// Rust: for each struct, the types it holds through `Rc`/`Arc` (without `Weak`),
    /// with whether the field is a collection of them.
    pub rc_edges: std::collections::HashMap<String, Vec<(String, bool)>>,
    /// Rust: structs that hold a `Weak` pointer to the named type.
    pub weak: std::collections::HashSet<(String, String)>,
    /// Owner types that are plausibly process-lifetime: named by a static or module
    /// global, constructed in `main`/`init`/startup code, self-recursive structures,
    /// or reached from another long-lived owner (see [`ProjectInfo::finish`]).
    pub longlived: std::collections::HashSet<String>,
    /// For each owner type, the type names mentioned by its fields.
    pub holds: std::collections::HashMap<String, Vec<String>>,
    /// Go: names of interface types declared in the project.
    pub go_interfaces: std::collections::HashSet<String>,
    /// Go: names of fields reassigned from a call that takes their own value
    /// (`p.ctx = start(p.ctx, ..)`), the shape of a retention chain.
    pub go_self_wrapped: std::collections::HashSet<String>,
    /// Go: names of every type the project declares, of any case.
    pub go_types: std::collections::HashSet<String>,
    /// Go: for each struct, the unqualified type names its fields mention, of any case
    /// (kept until [`ProjectInfo::finish`] knows which of them are project types).
    pub go_field_types: std::collections::HashMap<String, Vec<String>>,
    /// Go: for each package-level function, the types its body builds with a composite
    /// literal or `new`.
    pub go_fn_built: std::collections::HashMap<String, Vec<String>>,
    /// Go: names of the functions that a package-level `var` initializer or an `init`
    /// function calls directly.
    pub go_startup_calls: std::collections::HashSet<String>,
    /// Go and Rust: `(type, field)` pairs that a method of the type grows (`append(h.f, ..)`,
    /// `h.f[k] = ..`; `self.f.push(..)` in an `impl` method other than `new` or `default`).
    pub grown_fields: std::collections::HashSet<(String, String)>,
}

impl ProjectInfo {
    /// Closes `longlived` over `holds`: whatever a long-lived owner holds is reachable
    /// for as long as the owner is.
    pub fn finish(&mut self) {
        // Go: a field type counts as held only when the project declares a type of that
        // name, so builtin types do not become edges.
        for (owner, tys) in std::mem::take(&mut self.go_field_types) {
            for t in tys {
                if t == owner {
                    self.longlived.insert(owner.clone());
                } else if self.go_types.contains(&t) {
                    self.holds.entry(owner.clone()).or_default().push(t);
                }
            }
        }
        // Go: types built by a function that start-up code calls are built at start-up.
        for f in std::mem::take(&mut self.go_startup_calls) {
            if let Some(built) = self.go_fn_built.get(&f) {
                self.longlived.extend(built.iter().cloned());
            }
        }
        let named = self
            .holds
            .keys()
            .filter(|t| crate::vocab::longlived_type_name().is_match(t))
            .cloned()
            .collect::<Vec<_>>();
        self.longlived.extend(named);
        let mut work: Vec<String> = self.longlived.iter().cloned().collect();
        while let Some(t) = work.pop() {
            if let Some(next) = self.holds.get(&t) {
                for n in next {
                    if self.longlived.insert(n.clone()) {
                        work.push(n.clone());
                    }
                }
            }
        }
    }

    /// True when instances of `ty` are plausibly alive for the whole process: a
    /// project-derived fact or a role name such as `Registry`, `Cache` or `Server`.
    pub fn is_long_lived(&self, ty: &str) -> bool {
        self.longlived.contains(ty) || crate::vocab::longlived_type_name().is_match(ty)
    }

    /// Records that `owner` mentions the types named in `ty_text` and, when
    /// `owner` itself appears in it, that it is a recursive structure.
    pub fn note_fields(&mut self, owner: &str, ty_text: &str) {
        for t in crate::lang::caps_idents(ty_text) {
            if t == owner {
                self.longlived.insert(owner.to_owned());
            } else {
                self.holds.entry(owner.to_owned()).or_default().push(t);
            }
        }
    }
}

#[cfg(test)]
mod python_owner_tests {
    use super::*;

    #[test]
    fn a_src_layout_owner_maps_to_the_import_path() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path();
        // The census owner keeps `src.`; the interpreter imports `pkg.m`.
        assert_eq!(
            python_import_owner(p, "src/pkg/m.py", "src.pkg.m.Cache.items"),
            ("pkg.m".to_owned(), "Cache.items".to_owned())
        );
        assert_eq!(
            python_import_owner(p, "src/pkg/__init__.py", "src.pkg.REGISTRY"),
            ("pkg".to_owned(), "REGISTRY".to_owned())
        );
        // A flat layout is unchanged.
        assert_eq!(
            python_import_owner(p, "ingest/registry.py", "ingest.registry._LISTENERS"),
            ("ingest.registry".to_owned(), "_LISTENERS".to_owned())
        );
        // `src/__init__.py` makes `src` a package: it stays in both.
        std::fs::create_dir_all(p.join("src")).unwrap();
        std::fs::write(p.join("src/__init__.py"), "").unwrap();
        assert_eq!(
            python_import_owner(p, "src/pkg/m.py", "src.pkg.m.Cache.items"),
            ("src.pkg.m".to_owned(), "Cache.items".to_owned())
        );
        // An owner that does not start with its file's module is kept whole.
        assert_eq!(
            python_import_owner(p, "src/pkg/m.py", "Other.items"),
            ("src.pkg.m".to_owned(), "Other.items".to_owned())
        );
    }
}
