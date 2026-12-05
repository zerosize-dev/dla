//! `type-histogram-diff` over `dotnet-gcdump report` text (`dotnet-<n>.types.txt` of
//! `dla harness run --capture histogram`, or the output of `dla attach dotnet --op
//! histogram`).
//!
//! The report lists, per type, the size of one object and the count. A type whose count
//! grows at every capture is a growth column. `dotnet-gcdump` cannot tell a leaking
//! `Dictionary` from a capped one and does not name the class that declares a static, so
//! the histogram gives per-type counts only; holder claims come from the ClrMD heap
//! summaries (`dla-clrmd`).

use dla_core::evidence::{Authority, tool_class};
use dla_core::runtime::Runtime;
use dla_parsers::dotnet::{has_gcdump_header, parse_gcdump_report};

use super::{
    Adapter, AdapterOut, Ctx, Op, Opts,
    histogram::{self, Capture, Origin},
    input::Input,
};
use crate::fail::{Failure, Res};

/// Largest report read.
const MAX_BYTES: u64 = 16 << 20;
/// Most types kept per report.
const MAX_ROWS: usize = 2_000;

/// The `dotnet-gcdump report` reader.
pub struct DotnetGcdumpTypes;

impl Adapter for DotnetGcdumpTypes {
    fn name(&self) -> &'static str {
        "dotnet-gcdump-types"
    }
    fn op(&self) -> Op {
        Op::TypeHistogramDiff
    }
    fn runtime(&self) -> &'static str {
        "dotnet"
    }
    fn tool_class(&self) -> &'static str {
        tool_class::HISTOGRAM
    }
    fn formats(&self) -> &'static str {
        "dotnet-gcdump report text (\"Object Bytes  Count  Type\" table)"
    }
    fn sniff(&self, input: &Input) -> bool {
        has_gcdump_header(&input.head_text())
    }
    fn run(&self, ctx: &Ctx<'_>, inputs: &[Input], opts: &Opts) -> Res<AdapterOut> {
        let mut captures = Vec::new();
        for i in inputs {
            let text = i.read_text(MAX_BYTES)?;
            let Some(mut hist) = parse_gcdump_report(&text) else {
                return Err(Failure::refuse(
                    "malformed-artifact",
                    format!("{} holds no dotnet-gcdump type table", i.shown()),
                    "the text of dotnet-gcdump report <file>.gcdump",
                    "dla attach dotnet --pid <pid> --op histogram   and pass the file it writes",
                ));
            };
            hist.rows.truncate(MAX_ROWS);
            captures.push(Capture {
                label: i.shown().to_owned(),
                hist,
                sha256: i.sha256.clone(),
            });
        }
        histogram::run_diff(
            ctx,
            opts,
            captures,
            &Origin {
                tool: self.name(),
                class: self.tool_class(),
                authority: Authority::Live,
                runtime: Some(Runtime::Dotnet),
                partial: false,
                order_by_time: false,
                limitations: vec![
                    "the report gives the size of one object and a count; bytes are that size times the count, and large arrays are grouped in size buckets, so their bytes are approximate".into(),
                    "dotnet-gcdump cannot tell a growing Dictionary from a capped one, and names a static root without its declaring class: the histogram supports per-type counts only, holders come from the ClrMD heap summary".into(),
                    "the files carry no time, so they are ordered as given".into(),
                ],
            },
        )
    }
}
