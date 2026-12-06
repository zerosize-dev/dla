//! `dla summarize heap-graph` over the heap summaries of the DLA ClrMD helper
//! (`dotnet-<n>.heap.json`, from `dla harness run --capture heap` and `dla attach dotnet
//! --op heap`).
//!
//! The helper has already walked a `dotnet-dump` heap dump and written a
//! `dla_parsers::hprof::HeapSummary`: holders with real static field names, the retention
//! path with real instance field names, and the dominator figures. This reader checks the
//! shape and hands it to the shared heap-graph steps (retention-path evidence per dump, the
//! dump-series rule, the plateau discriminator, ties to findings).

use dla_core::evidence::tool_class;
use dla_core::runtime::Runtime;
use dla_parsers::hprof::{HeapSummary, Options};

use super::{
    Adapter, AdapterOut, Ctx, Op, Opts,
    hprof::{Reader, heap_graph},
    input::Input,
};
use crate::fail::{Failure, Res};

/// Largest summary read.
const MAX_BYTES: u64 = 32 << 20;

/// The header version the helper writes.
pub const HEADER_VERSION: &str = "dotnet-clrmd";

/// The reader of ClrMD helper summaries.
pub struct DlaClrmd;

impl Adapter for DlaClrmd {
    fn name(&self) -> &'static str {
        "dla-clrmd"
    }
    fn op(&self) -> Op {
        Op::HeapGraph
    }
    fn runtime(&self) -> &'static str {
        "dotnet"
    }
    fn tool_class(&self) -> &'static str {
        tool_class::DUMP_PARSER
    }
    fn formats(&self) -> &'static str {
        ".NET heap summaries written by the DLA ClrMD helper (dotnet-<n>.heap.json, header version \"dotnet-clrmd\")"
    }
    fn sniff(&self, input: &Input) -> bool {
        input.head_text().contains("\"dotnet-clrmd\"")
    }
    fn run(&self, ctx: &Ctx<'_>, inputs: &[Input], opts: &Opts) -> Res<AdapterOut> {
        heap_graph(ctx, inputs, opts, &READER)
    }
}

const READER: Reader = Reader {
    tool: "dla-clrmd",
    runtime: Runtime::Dotnet,
    load,
    same_way: true,
};

fn bad(i: &Input, why: String) -> Failure {
    Failure::refuse(
        "malformed-artifact",
        format!("{} is not a ClrMD heap summary: {why}", i.shown()),
        "a dotnet-<n>.heap.json written by the DLA helper",
        "dla install dotnet-diagnostics   then dla harness run <H> --capture heap, or dla attach dotnet --op heap",
    )
}

/// Reads one summary. The helper writes the 20 largest holders; they are also the ones
/// tracked across dumps, and the class table is the histogram.
fn load(i: &Input, _opts: &Options) -> Res<HeapSummary> {
    let text = i.read_text(MAX_BYTES)?;
    let mut s: HeapSummary = serde_json::from_str(&text).map_err(|e| bad(i, e.to_string()))?;
    if s.header.version != HEADER_VERSION {
        return Err(bad(
            i,
            format!(
                "header version {:?}, expected {HEADER_VERSION:?}",
                s.header.version
            ),
        ));
    }
    s.tracked = s.holders.clone();
    s.histogram = s.top_classes.clone();
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_helper_sample_deserializes_and_tracks_its_holders() {
        let text = include_str!("../../tests/fixtures/summarize/dla-clrmd/heap-1.json");
        let mut s: HeapSummary = serde_json::from_str(text).unwrap();
        assert_eq!(s.header.version, HEADER_VERSION);
        assert!(s.holders.iter().any(|h| h.key == "static:Holder.Items"));
        s.tracked = s.holders.clone();
        assert!(!s.tracked.is_empty());
    }

    #[test]
    fn via_holders_of_the_helper_are_read_and_tracked() {
        let text = include_str!("../../tests/fixtures/summarize/dla-clrmd/heap-via.json");
        let mut s: HeapSummary = serde_json::from_str(text).unwrap();
        assert_eq!(s.via_holders.len(), 1);
        let key = "field:Reports.ReportScheduler._timers";
        assert_eq!(s.via_holders[0].key, key);
        s.tracked = s.holders.clone();
        assert!(s.tracked.iter().all(|h| h.key != key));
        super::super::hprof::add_via_holders(&mut s);
        let h = s.tracked.iter().find(|h| h.key == key).expect("tracked");
        assert_eq!(h.retained, 4_096_000);
        assert_eq!(h.field.as_deref(), Some("_timers"));
        assert!(h.path.iter().any(|p| p.contains("ReportScheduler._timers")));
    }

    #[test]
    fn a_field_holding_timers_is_observed_as_a_registration_table() {
        let text = include_str!("../../tests/fixtures/summarize/dla-clrmd/heap-via.json");
        let mut s: HeapSummary = serde_json::from_str(text).unwrap();
        s.tracked = s.holders.clone();
        super::super::hprof::add_via_holders(&mut s);
        let key = "field:Reports.ReportScheduler._timers";
        let h = s.tracked.iter().find(|h| h.key == key).unwrap();
        assert_eq!(
            super::super::hprof::observed_holder(h),
            dla_core::finding::Holder::RegistrationTable
        );
        // A list of plain bytes stays what its root says.
        let items = s.tracked.iter().find(|h| h.key == "static:Holder.Items");
        if let Some(items) = items {
            assert_eq!(
                super::super::hprof::observed_holder(items),
                dla_core::finding::Holder::StaticGlobal
            );
        }
    }
}
