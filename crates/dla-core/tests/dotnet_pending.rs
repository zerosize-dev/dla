//! The temporary dotnet stubs say so in their output: every stub that is not final returns
//! text with `DOTNET_PENDING_MARKER`, and the surfaces the skeleton finishes never do.
//! P6 deletes the marker and this file.

use dla_core::{
    gate::UnrunHarness,
    queue::batch_command,
    runtime::{DOTNET_PENDING_MARKER, Runtime},
};

fn unrun(runtime: &str) -> UnrunHarness {
    UnrunHarness {
        id: "H1".to_owned(),
        runtime: runtime.to_owned(),
        minutes_left: 30,
        minutes_total: 60,
        hooks_unfilled: true,
        last_attempt: None,
        build_failed: false,
        test_loop: false,
    }
}

#[test]
fn the_marker_is_one_plain_word_in_brackets() {
    assert!(DOTNET_PENDING_MARKER.starts_with('[') && DOTNET_PENDING_MARKER.ends_with(']'));
    assert!(!DOTNET_PENDING_MARKER.contains(char::is_whitespace));
}

#[test]
fn the_xunit_loop_batch_command_is_final() {
    // A .NET queue has no class-by-class test batches: the loop is its own first step.
    let text = batch_command(Runtime::Dotnet.as_str(), true);
    assert!(!text.contains(DOTNET_PENDING_MARKER), "{text}");
    assert!(text.contains("--lang dotnet"), "{text}");
}

#[test]
fn the_driver_batch_command_is_final() {
    let text = batch_command(Runtime::Dotnet.as_str(), false);
    assert!(!text.contains(DOTNET_PENDING_MARKER), "{text}");
    assert!(text.contains("--lang dotnet"), "{text}");
}

#[test]
fn the_dotnet_hint_of_an_unfilled_driver_names_the_xunit_loop() {
    let text = unrun("dotnet").fix("run-1");
    assert!(!text.contains(DOTNET_PENDING_MARKER), "{text}");
    assert!(text.contains("--lang dotnet --dotnet-test"), "{text}");
}

#[test]
fn no_other_runtime_shows_the_marker() {
    for rt in Runtime::ALL.iter().filter(|r| **r != Runtime::Dotnet) {
        let text = unrun(rt.as_str()).fix("run-1");
        assert!(!text.contains(DOTNET_PENDING_MARKER), "{rt}: {text}");
        for test_loop in [false, true] {
            let cmd = batch_command(rt.as_str(), test_loop);
            assert!(!cmd.contains(DOTNET_PENDING_MARKER), "{rt}: {cmd}");
        }
    }
}
