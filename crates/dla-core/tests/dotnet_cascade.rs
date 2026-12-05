//! Every per-runtime function that has to answer for a new runtime answers for dotnet, or
//! sits in the allow-list below with the package that finishes it.
//!
//! A site that cannot be called from here (it is private, or it lives in another crate) is
//! listed in the report of the skeleton package with a `git grep` that shows its dotnet arm.

use std::collections::BTreeSet;

use dla_core::{
    HarnessManifest,
    archetypes::runtime_rows,
    gate::{self, UnrunHarness},
    measurement::Measurement,
    queue::batch_command,
    rank::is_non_product_site,
    release::{RemoverRun, remover_run},
    runtime::{DOTNET_PENDING_MARKER, Runtime},
    series::{SeriesRegion, Unit, column_meta},
    trend::LIVE_HEAP_COLUMNS,
};

/// The sites that still answer with the marker or with nothing, and the package that
/// finishes each. A package removes its rows in its own definition of done. The test fails
/// when a row here already answers (remove it) and when a site is pending but not named.
const PENDING: &[(&str, &str)] = &[
    (
        "archetypes::runtime_rows",
        "P6 (adds the dotnet archetype rows and dotnet-archetypes.md)",
    ),
    (
        "queue::batch_command (test loop)",
        "P5 (xUnit loop command)",
    ),
    (
        "gate::UnrunHarness::fix (hook hint)",
        "P5 (xUnit loop hint)",
    ),
];

/// `Ok` when `rt` has a deliberate answer at the site, `Err` with a reason when the answer
/// is the marker or nothing.
type Answer = Result<(), String>;

fn pending(text: &str) -> Answer {
    Err(text.to_owned())
}

fn runtime_rows_site(rt: Runtime) -> Answer {
    match runtime_rows(rt.as_str()) {
        Some(_) => Ok(()),
        None => pending("no archetype rows"),
    }
}

fn supports_capture_site(rt: Runtime) -> Answer {
    // Every runtime answers a bool; dotnet must take histogram, heap and alloc captures.
    let yes = gate::supports_capture(rt);
    if rt == Runtime::Dotnet && !yes {
        return pending("dotnet refuses captures");
    }
    Ok(())
}

fn series_prefix_site(rt: Runtime) -> Answer {
    if rt != Runtime::Dotnet {
        return Ok(());
    }
    if !gate::is_whole_process("dotnet.heap_used") {
        return pending("dotnet.heap_used is not a whole-process column");
    }
    if gate::is_whole_process("dotnet.type:Shop.Order.count") {
        return pending("a per-type column is a whole-process column");
    }
    if !gate::is_type_count("dotnet.type:Shop.Order.count") {
        return pending("dotnet.type: is not a type count");
    }
    Ok(())
}

fn column_meta_site(rt: Runtime) -> Answer {
    if rt != Runtime::Dotnet {
        return Ok(());
    }
    let m = column_meta("dotnet.heap_used");
    if m.unit != Unit::Bytes || m.region != SeriesRegion::Heap {
        return pending("dotnet.heap_used has the default meaning");
    }
    let t = column_meta("dotnet.type:Shop.Order.count");
    if t.unit != Unit::Count || t.region != SeriesRegion::Heap {
        return pending("dotnet.type: has the default meaning");
    }
    Ok(())
}

fn live_heap_site(rt: Runtime) -> Answer {
    if rt == Runtime::Dotnet && !LIVE_HEAP_COLUMNS.contains(&"dotnet.heap_used") {
        return pending("no live heap column");
    }
    Ok(())
}

fn manifest(rt: Runtime) -> HarnessManifest {
    serde_json::from_value(serde_json::json!({
        "schema_version": 1, "id": "H1", "runtime": rt.as_str(), "mode": "command",
        "scratch": "harness/H1/work",
        "run": {"argv": ["sh"], "cwd": "."},
        "warmup": 1, "iterations": 8, "step": 100, "key_modes": ["native"],
        "agent": "none", "timeout_secs": 60
    }))
    .expect("manifest")
}

fn remover_run_site(rt: Runtime) -> Answer {
    let dir = tempfile::tempdir().unwrap();
    match remover_run(dir.path(), &manifest(rt), None, "src/a.cs:10") {
        RemoverRun::NotShown(why) if why.contains(DOTNET_PENDING_MARKER) => pending(&why),
        _ => Ok(()),
    }
}

fn is_own_site(rt: Runtime) -> Answer {
    if rt != Runtime::Dotnet {
        return Ok(());
    }
    let m = Measurement::default();
    if m.is_own("static:DlaAgent.Capture.Seen") {
        Ok(())
    } else {
        pending("the DlaAgent namespace is not the measurement's")
    }
}

fn is_test_file_site(rt: Runtime) -> Answer {
    if rt != Runtime::Dotnet {
        return Ok(());
    }
    for site in [
        "src/Shop.Tests/OrderCache.cs:3",
        "src/Shop/OrderCacheTests.cs:3",
        "src/Shop/OrderCacheTest.cs:3",
    ] {
        if !is_non_product_site(site) {
            return pending(site);
        }
    }
    if is_non_product_site("src/Shop/OrderCache.cs:3") {
        return pending("a product file is a test file");
    }
    Ok(())
}

fn batch_driver_site(rt: Runtime) -> Answer {
    let text = batch_command(rt.as_str(), false);
    if text.contains(DOTNET_PENDING_MARKER) {
        return pending(&text);
    }
    Ok(())
}

fn batch_loop_site(rt: Runtime) -> Answer {
    // Only the runtimes that have a test loop answer with a loop command; dotnet's is pending.
    let text = batch_command(rt.as_str(), true);
    if text.contains(DOTNET_PENDING_MARKER) {
        return pending(&text);
    }
    Ok(())
}

fn hook_hint_site(rt: Runtime) -> Answer {
    let h = UnrunHarness {
        id: "H1".to_owned(),
        runtime: rt.as_str().to_owned(),
        minutes_left: 30,
        minutes_total: 60,
        hooks_unfilled: true,
        last_attempt: None,
        build_failed: false,
        test_loop: false,
    };
    let text = h.fix("run-1");
    if text.contains(DOTNET_PENDING_MARKER) {
        return pending(&text);
    }
    Ok(())
}

#[allow(clippy::type_complexity)]
fn sites() -> Vec<(&'static str, fn(Runtime) -> Answer)> {
    vec![
        ("archetypes::runtime_rows", runtime_rows_site),
        ("gate::supports_capture", supports_capture_site),
        ("gate::is_whole_process / is_type_count", series_prefix_site),
        ("series::column_meta", column_meta_site),
        ("trend::LIVE_HEAP_COLUMNS", live_heap_site),
        ("release::remover_run", remover_run_site),
        ("Measurement::is_own", is_own_site),
        ("rank::is_test_file", is_test_file_site),
        ("queue::batch_command (driver)", batch_driver_site),
        ("queue::batch_command (test loop)", batch_loop_site),
        ("gate::UnrunHarness::fix (hook hint)", hook_hint_site),
    ]
}

#[test]
fn every_site_answers_for_every_runtime_or_is_named_as_pending() {
    let allowed: BTreeSet<&str> = PENDING.iter().map(|(s, _)| *s).collect();
    let mut pending_now: BTreeSet<&str> = BTreeSet::new();
    for (name, site) in sites() {
        for rt in Runtime::ALL {
            if let Err(why) = site(*rt) {
                assert_eq!(
                    *rt,
                    Runtime::Dotnet,
                    "{name} does not answer for {rt}: {why}"
                );
                pending_now.insert(name);
            }
        }
    }
    let unnamed: Vec<_> = pending_now.difference(&allowed).collect();
    assert!(
        unnamed.is_empty(),
        "pending and not in the allow-list (name an owner or finish it): {unnamed:?}"
    );
    let finished: Vec<_> = allowed.difference(&pending_now).collect();
    assert!(
        finished.is_empty(),
        "in the allow-list but answering now (remove the row): {finished:?}"
    );
}

#[test]
fn every_pending_row_names_its_owner_package() {
    for (site, owner) in PENDING {
        assert!(
            owner.starts_with('P') && owner.as_bytes().get(1).is_some_and(u8::is_ascii_digit),
            "{site}: {owner}"
        );
    }
}
