//! End-to-end tests of the census over small projects.

use std::fs;

use dla_core::{Ledger, RunState, state::now_utc, toolctx::ToolCtx};

use super::*;

pub(crate) fn project(files: &[(&str, &str)]) -> (tempfile::TempDir, ToolCtx) {
    let dir = tempfile::tempdir().unwrap();
    for (p, c) in files {
        let path = dir.path().join(p);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, c).unwrap();
    }
    let run_dir = dir.path().join(".dla/r1");
    fs::create_dir_all(&run_dir).unwrap();
    let mut st = RunState::init(
        dir.path().to_str().unwrap(),
        Some("s"),
        3600,
        None,
        now_utc(),
    )
    .unwrap();
    st.run_id = "r1".into();
    st.save(&run_dir).unwrap();
    Ledger::create(&run_dir).unwrap();
    let ctx = ToolCtx {
        project: dir.path().to_path_buf(),
        run_dir,
        run_id: "r1".into(),
        source_commit: "abc".into(),
        data_flag: None,
        worker: None,
    };
    (dir, ctx)
}

#[test]
fn python_census_writes_evidence_candidates_annotations_and_coverage() {
    let (_d, ctx) = project(&[(
        "app/reg.py",
        "_L = {}\n\ndef sub(t, l):\n    _L.setdefault(t, []).append(l)\n\ndef reset():\n    _L.clear()\n",
    )]);
    let out = census(&ctx, Runtime::Python).unwrap();
    assert_eq!(out.candidates, 1);
    assert_eq!(out.evidence.len(), 1);
    let ledger = ctx.ledger().unwrap();
    let f = ledger.findings().next().unwrap();
    assert_eq!(f.origin.to_string(), "census");
    assert_eq!(f.site.as_deref(), Some("app/reg.py:1"));
    assert_eq!(f.holder.map(|h| h.as_str()), Some("static/global"));
    assert_eq!(f.suggested_archetype, None);
    assert_eq!(f.supports.len(), 1);
    let a = ledger.annotation(&f.id).unwrap();
    assert_eq!(a.writers, ["app/reg.py:4"]);
    assert_eq!(a.removers, ["app/reg.py:7"]);
    let raw: serde_json::Value =
        serde_json::from_slice(&fs::read(ctx.run_dir.join("census/python.json")).unwrap()).unwrap();
    assert_eq!(raw["entries"][0]["owner"], "app.reg._L");
    let cov = CoverageManifest::load(&ctx.run_dir).unwrap().unwrap();
    assert_eq!(cov.workers["python"].backends["census"].enumerated, 1);
}

#[test]
fn rerunning_does_not_duplicate_candidates() {
    let (_d, ctx) = project(&[("a.py", "X = []\n")]);
    census(&ctx, Runtime::Python).unwrap();
    let again = census(&ctx, Runtime::Python).unwrap();
    assert_eq!((again.candidates, again.skipped_duplicates), (0, 1));
}

#[test]
fn test_files_and_build_output_are_not_enumerated() {
    let (_d, ctx) = project(&[
        ("src/a.py", "X = []\n"),
        ("tests/test_a.py", "Y = []\n"),
        ("build/b.py", "Z = []\n"),
        ("node_modules/m/c.py", "W = []\n"),
    ]);
    let out = census(&ctx, Runtime::Python).unwrap();
    assert_eq!(out.candidates, 1);
}

#[test]
fn kotlin_build_logic_is_not_enumerated_and_is_counted() {
    let holder = |what: &str| {
        format!("import java.util.Properties\n\nval {what} = mutableListOf<String>()\n")
    };
    let (_d, ctx) = project(&[
        ("build.gradle.kts", &holder("extraTags")),
        ("docker.gradle.kts", &holder("dockerProperties")),
        (
            "buildSrc/src/main/kotlin/Conventions.kt",
            "object Conventions {\n    val registry = mutableMapOf<String, String>()\n}\n",
        ),
        (
            "src/main/kotlin/app/Cache.kt",
            "package app\n\nobject Cache {\n    val entries = mutableMapOf<String, String>()\n}\n",
        ),
    ]);
    let out = census(&ctx, Runtime::Jvm).unwrap();
    assert_eq!(out.candidates, 1, "{out:?}");
    assert_eq!(out.summary["build_logic"], 3);
    let ledger = ctx.ledger().unwrap();
    let sites: Vec<_> = ledger.findings().filter_map(|f| f.site.clone()).collect();
    assert_eq!(sites, ["src/main/kotlin/app/Cache.kt:4"]);
    let cov = CoverageManifest::load(&ctx.run_dir).unwrap().unwrap();
    assert_eq!(cov.workers["jvm"].build_logic, 3);
    assert_eq!(cov.workers["jvm"].out_of_scope, 0);
}

#[test]
fn class_files_take_precedence_and_cover_their_source() {
    let (d, ctx) = project(&[(
        "src/a/b/Foo.java",
        "package a.b;\nclass Foo {\n  static final java.util.Map<String,String> CACHE = new java.util.HashMap<>();\n}\n",
    )]);
    let dir = d.path().join("target/classes/a/b");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("Foo.class"),
        classfile::testutil::sample("a/b/Foo", "CACHE", "Ljava/util/Map;"),
    )
    .unwrap();
    let out = census(&ctx, Runtime::Jvm).unwrap();
    assert_eq!(out.summary["source"], "class-files+tree-sitter");
    let ledger = ctx.ledger().unwrap();
    let sites: Vec<_> = ledger.findings().filter_map(|f| f.site.clone()).collect();
    // From the class file: the field at its <clinit> line and the thread spawn.
    assert!(
        sites.contains(&"src/a/b/Foo.java:7".to_owned()),
        "{sites:?}"
    );
    assert!(
        !sites.contains(&"src/a/b/Foo.java:3".to_owned()),
        "{sites:?}"
    );
}

#[test]
fn jvm_without_class_files_uses_tree_sitter() {
    let (_d, ctx) = project(&[(
        "src/Foo.java",
        "class Foo {\n  static final java.util.Map<String,String> CACHE = new java.util.HashMap<>();\n}\n",
    )]);
    let out = census(&ctx, Runtime::Jvm).unwrap();
    assert_eq!(out.summary["source"], "tree-sitter");
    assert_eq!(out.candidates, 1);
}

/// The census must not read archetype or known-leak data: the crate's sources name
/// neither directory nor the tag field.
#[test]
fn the_crate_never_touches_archetype_or_known_leak_data() {
    let forbidden = [
        ["data/", "archetypes"].concat(),
        ["known", "-leaks"].concat(),
        ["known", "_leaks"].concat(),
        ["suggested", "_archetype: Some"].concat(),
        ["suggested", "_archetype = Some"].concat(),
        ["archetype", "s/"].concat(),
        ["ARCHETYPE", "_IDS"].concat(),
    ];
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut stack = vec![dir];
    let mut checked = 0;
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x == "rs")
                && p.file_name().is_some_and(|n| n != "tests.rs")
            {
                let text = fs::read_to_string(&p).unwrap();
                for f in &forbidden {
                    assert!(!text.contains(f.as_str()), "{} mentions {f}", p.display());
                }
                checked += 1;
            }
        }
    }
    assert!(checked >= 10);
}

/// Candidates never carry a suggested archetype, so blanking tags cannot change
/// the enumerated set.
#[test]
fn candidates_carry_no_archetype_tag() {
    let (_d, ctx) = project(&[(
        "a.js",
        "const seen = new Map();\nlet timer = null;\nsetInterval(f, 5);\n",
    )]);
    let out = census(&ctx, Runtime::Node).unwrap();
    assert_eq!(out.candidates, 3);
    assert!(
        ctx.ledger()
            .unwrap()
            .findings()
            .all(|f| f.suggested_archetype.is_none())
    );
}

/// Sets the run's scope in `state.json`.
fn set_scope(ctx: &ToolCtx, kind: dla_core::state::ScopeKind, path: &str, excluded: &[&str]) {
    RunState::update(&ctx.run_dir, |s| {
        s.scope = Some(dla_core::state::Scope {
            kind,
            path: path.into(),
            excluded: excluded.iter().map(|e| (*e).to_owned()).collect(),
        });
        Ok(())
    })
    .unwrap();
}

#[test]
fn module_scope_skips_other_modules_and_excluded_dirs_and_counts_them() {
    let reg = "_L = {}\n\ndef sub(t, l):\n    _L.setdefault(t, []).append(l)\n";
    let (_d, ctx) = project(&[
        ("svc/a/reg.py", reg),
        ("svc/a/gen/reg.py", reg),
        ("other/reg.py", reg),
        ("other/two.py", reg),
    ]);
    set_scope(
        &ctx,
        dla_core::state::ScopeKind::Module,
        "svc/a",
        &["svc/a/gen"],
    );
    let out = census(&ctx, Runtime::Python).unwrap();
    assert_eq!(out.candidates, 1);
    assert_eq!(out.summary["out_of_scope"], 3);
    let ledger = ctx.ledger().unwrap();
    let sites: Vec<_> = ledger.findings().filter_map(|f| f.site.clone()).collect();
    assert_eq!(sites, ["svc/a/reg.py:1"]);
    let cov = CoverageManifest::load(&ctx.run_dir).unwrap().unwrap();
    assert_eq!(cov.workers["python"].out_of_scope, 3);
}

#[test]
fn no_scope_reports_no_out_of_scope_field() {
    let (_d, ctx) = project(&[("a.py", "_L = {}\n")]);
    let out = census(&ctx, Runtime::Python).unwrap();
    assert!(out.summary.get("out_of_scope").is_none());
}

/// The shape of a Node library written in TypeScript: two sources, a bundle built from them
/// with a source map, a declaration file of the build output. The sources hold the candidates;
/// the bundle and the declaration file do not repeat them.
#[test]
fn node_census_counts_sources_once_not_their_bundle_or_declarations() {
    let map = r#"{"version":3,"sources":["../src/reg.ts","../src/cache.ts"],"mappings":""}"#;
    let (_d, ctx) = project(&[
        (
            "src/reg.ts",
            "const L: Array<() => void> = [];\nexport function on(f: () => void) {\n  L.push(f);\n}\n",
        ),
        (
            "src/cache.ts",
            "const seen = new Map<string, number>();\nexport function put(k: string) {\n  seen.set(k, 1);\n}\n",
        ),
        (
            "lib/index.js",
            "const L = [];\nfunction on(f) { L.push(f); }\nconst seen = new Map();\nfunction put(k) { seen.set(k, 1); }\nmodule.exports = { on, put };\n//# sourceMappingURL=index.js.map\n",
        ),
        ("lib/index.js.map", map),
        (
            "lib/index.d.ts",
            "export declare class Hub {\n  private cache: Map<string, number>;\n  private static all: Array<Hub>;\n  static handlers: Set<() => void>;\n}\nexport declare const registry: Map<string, number>;\n",
        ),
    ]);
    let out = census(&ctx, Runtime::Node).unwrap();
    let ledger = ctx.ledger().unwrap();
    let mut sites: Vec<String> = ledger.findings().filter_map(|f| f.site.clone()).collect();
    sites.sort();
    assert!(
        sites.iter().all(|s| s.starts_with("src/")),
        "candidates outside the sources: {sites:?}"
    );
    assert_eq!(out.candidates, 2, "{sites:?}");
}

mod admission {
    use dla_core::census::{
        CensusEntry, ContainerClass, HolderFacts, Lifetime, SiteFact, SiteKind,
    };
    use dla_core::finding::{Holder, Region};

    use super::super::admit_ordinary;

    fn site(kind: SiteKind, f: &str) -> SiteFact {
        SiteFact {
            site: format!("a.py:{}", f.len()),
            kind,
            depth: 0,
            function: Some(f.to_owned()),
            init: false,
            startup: false,
            startup_via: Vec::new(),
            param: true,
            constant: false,
            exported: true,
            thread_init: false,
        }
    }

    /// An ordinary-class container with one run-time adding site.
    fn row(change: impl FnOnce(&mut HolderFacts)) -> Vec<CensusEntry> {
        let mut facts = HolderFacts {
            owner_ordinary: true,
            container: Some(ContainerClass::Container),
            lifetime: Some(Lifetime::Object),
            writer_sites: vec![site(SiteKind::Insert, "put")],
            ..HolderFacts::default()
        };
        change(&mut facts);
        let mut e = CensusEntry {
            kind: "instance-field".into(),
            holder: Holder::ContainerField,
            region: Region::Heap,
            site: "a.py:1".into(),
            owner: "a.Sink.rows".into(),
            writers: vec!["a.py:3".into()],
            removers: Vec::new(),
            facts,
        };
        e.removers = e
            .facts
            .remover_sites
            .iter()
            .map(|s| s.site.clone())
            .collect();
        vec![e]
    }

    fn kept(change: impl FnOnce(&mut HolderFacts)) -> bool {
        let mut es = row(change);
        admit_ordinary(&mut es);
        !es.is_empty()
    }

    #[test]
    fn a_container_a_run_time_site_adds_to_and_nothing_removes_is_kept() {
        assert!(kept(|_| {}));
    }

    #[test]
    fn a_holder_that_is_not_a_container_or_is_a_unit_is_dropped() {
        assert!(!kept(|f| f.container = Some(ContainerClass::NotContainer)));
        assert!(!kept(|f| f.container = None));
        assert!(!kept(|f| f.unit = true));
    }

    #[test]
    fn an_adder_in_an_initialiser_or_at_start_up_or_below_depth_zero_does_not_count() {
        assert!(!kept(|f| f.writer_sites[0].init = true));
        assert!(!kept(|f| f.writer_sites[0].startup = true));
        assert!(!kept(|f| f.writer_sites[0].depth = 1));
        assert!(!kept(|f| f.writer_sites[0].kind = SiteKind::Reset));
        assert!(!kept(|f| f.writer_sites.clear()));
    }

    #[test]
    fn a_remover_drops_it_but_an_initialisers_reset_does_not() {
        assert!(!kept(
            |f| f.remover_sites = vec![site(SiteKind::Delete, "drop")]
        ));
        assert!(!kept(
            |f| f.remover_sites = vec![site(SiteKind::Reset, "clear")]
        ));
        assert!(kept(|f| {
            let mut s = site(SiteKind::Reset, "__init__");
            s.init = true;
            f.remover_sites = vec![s];
        }));
    }

    #[test]
    fn a_scoped_adder_drops_it() {
        assert!(!kept(
            |f| f.scoped_sites = vec![f.writer_sites[0].site.clone()]
        ));
    }

    #[test]
    fn rows_of_other_holders_are_untouched_and_a_language_without_facts_goes_by_its_sites() {
        let mut es = row(|f| f.container = None);
        es.extend(row(|f| f.owner_ordinary = false));
        admit_ordinary(&mut es);
        // The ordinary row without a container class is gone; the other row stays.
        assert_eq!(es.len(), 1);
        assert!(!es[0].facts.owner_ordinary);
        // Name matches only (no syntax-tree facts): writers and no removers.
        let mut bare = row(|f| {
            *f = HolderFacts {
                owner_ordinary: true,
                ..HolderFacts::default()
            }
        });
        admit_ordinary(&mut bare);
        assert_eq!(bare.len(), 1);
        let mut with_remover = row(|f| {
            *f = HolderFacts {
                owner_ordinary: true,
                ..HolderFacts::default()
            }
        });
        with_remover[0].removers = vec!["a.py:9".into()];
        admit_ordinary(&mut with_remover);
        assert!(with_remover.is_empty());
    }
}
