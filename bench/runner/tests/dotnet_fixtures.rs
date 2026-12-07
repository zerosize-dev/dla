//! The six C# fixtures: `--only dotnet-` selects exactly them, and each is a dotnet fixture
//! with a `[toolchain]` that names the .NET release.

use std::path::PathBuf;

use dla_bench::{
    fixture::{fixture_dirs, load_expected, selected_by_only},
    model::Runtime,
};

const DOTNET_FIXTURES: [&str; 6] = [
    "dotnet-order-cache",
    "dotnet-order-cache-bounded",
    "dotnet-poller",
    "dotnet-poller-disposed",
    "dotnet-price-feed",
    "dotnet-price-feed-unsubscribed",
];

fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../fixtures")
}

#[test]
fn only_dotnet_selects_exactly_the_six_fixtures() {
    let selected: Vec<String> = fixture_dirs(&fixtures())
        .unwrap()
        .iter()
        .filter_map(|d| d.file_name().map(|n| n.to_string_lossy().into_owned()))
        .filter(|n| selected_by_only(n, Some("dotnet-")))
        .collect();
    assert_eq!(selected, DOTNET_FIXTURES);
}

#[test]
fn every_fixture_is_selected_without_a_filter_and_by_its_own_id() {
    assert!(selected_by_only("jvm-order-cache", None));
    assert!(selected_by_only("dotnet-poller", Some("dotnet-poller")));
    assert!(!selected_by_only("jvm-order-cache", Some("dotnet-")));
}

#[test]
fn the_six_fixtures_are_dotnet_fixtures_on_8_0() {
    for id in DOTNET_FIXTURES {
        let e = load_expected(&fixtures(), id).unwrap();
        assert_eq!(e.runtime, Runtime::Dotnet, "{id}");
        assert_eq!(e.schema_version, 2, "{id}");
        assert_eq!(
            e.toolchain.and_then(|t| t.dotnet).as_deref(),
            Some("8.0"),
            "{id}"
        );
    }
}
