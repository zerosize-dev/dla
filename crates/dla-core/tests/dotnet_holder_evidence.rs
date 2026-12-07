//! A holder change backed by `dla-clrmd` growth evidence is accepted like one backed by
//! `dla-hprof`, and a tool that is not a heap-graph reader is still refused.

mod common;

use common::*;
use dla_core::{
    Authority as A, Error, EvidenceKind as K, FindingId, Ledger, NewEvidence, Refusal, Tool,
    error::codes, finding::Holder, record::FindingAnnotation,
};
use serde_json::{Value, json};

fn refusal<T: std::fmt::Debug>(r: Result<T, Error>) -> Refusal {
    match r {
        Err(Error::Refused(r)) => r,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

fn growth(tool: &str, authority: A, passed: Value) -> NewEvidence {
    let mut e = evidence_with(
        K::GrowthSeries,
        authority,
        json!({"trend": "T1", "series": "S1", "n": 5, "passed": passed, "failed": 0, "gate": "pass"}),
    );
    e.tool = Tool {
        name: tool.into(),
        version: "0".into(),
    };
    e
}

/// The passing column of a ClrMD series: a static holder of a C# type, tied to F1.
fn column(kind: &str) -> Value {
    json!({"column": "holder:static:Shop.OrderCache.ById", "region": "heap", "shape": "steady",
        "finding": "F1", "holder_kind": kind})
}

fn add(l: &mut Ledger, e: NewEvidence) -> dla_core::EvidenceId {
    match l.add_evidence(e).unwrap().record {
        dla_core::Record::Evidence(r) => r.evidence_id,
        _ => unreachable!(),
    }
}

fn change(
    l: &mut Ledger,
    f: &FindingId,
    to: Holder,
    ev: &[dla_core::EvidenceId],
) -> Result<(), Error> {
    let mut a = FindingAnnotation::new(f.clone());
    a.holder = Some(to);
    a.evidence = ev.to_vec();
    l.annotate_record(a).map(|_| ())
}

#[test]
fn dla_clrmd_growth_confirms_a_holder_like_dla_hprof() {
    for tool in ["dla-clrmd", "dla-hprof"] {
        for authority in [A::Dump, A::Live] {
            let mut l = m3_ledger();
            let f = add_leak(&mut l);
            let e = add(
                &mut l,
                growth(tool, authority, json!([column("registration-table")])),
            );
            change(&mut l, &f, Holder::RegistrationTable, &[e]).unwrap();
            assert_eq!(
                l.finding(&f).unwrap().holder,
                Some(Holder::RegistrationTable),
                "{tool} {authority}"
            );
        }
    }
}

#[test]
fn an_unknown_tool_name_is_still_refused() {
    let mut l = m3_ledger();
    let f = add_leak(&mut l);
    for tool in [
        "dla-clrmd-extra",
        "dotnet-gcdump-types",
        "dla-sample",
        "clrmd",
    ] {
        let e = add(
            &mut l,
            growth(tool, A::Dump, json!([column("registration-table")])),
        );
        let r = refusal(change(&mut l, &f, Holder::RegistrationTable, &[e]));
        assert_eq!(r.code, codes::ANNOTATION_CONFLICT, "{tool}");
        assert!(
            r.message.contains("not a heap-graph reader") && r.message.contains("dla-clrmd"),
            "{tool}: {}",
            r.message
        );
        assert_eq!(l.finding(&f).unwrap().holder, Some(Holder::StaticGlobal));
    }
}

#[test]
fn a_dla_clrmd_column_with_another_holder_kind_is_refused() {
    let mut l = m3_ledger();
    let f = add_leak(&mut l);
    let e = add(
        &mut l,
        growth("dla-clrmd", A::Dump, json!([column("thread-local")])),
    );
    let r = refusal(change(&mut l, &f, Holder::RegistrationTable, &[e]));
    assert_eq!(r.code, codes::ANNOTATION_CONFLICT);
    assert!(r.message.contains("observed thread-local"), "{}", r.message);
}
