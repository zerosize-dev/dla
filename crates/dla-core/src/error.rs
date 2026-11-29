//! Errors and refusals.
//!
//! A [`Refusal`] is a rule-based "no" that always says what is missing and which
//! command fixes it. [`Error`] is the umbrella type returned by every fallible
//! operation in this crate and maps onto the CLI exit codes.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::version::SchemaError;

/// Exit code: success.
pub const EXIT_OK: i32 = 0;
/// Exit code: I/O or parse error.
pub const EXIT_ERROR: i32 = 1;
/// Exit code: refused by a rule.
pub const EXIT_REFUSED: i32 = 2;
/// Exit code: run directory written by a different schema version.
pub const EXIT_SCHEMA: i32 = 3;

/// Stable refusal codes.
pub mod codes {
    /// A finding or checklist answer cites no evidence.
    pub const MISSING_EVIDENCE: &str = "missing-evidence";
    /// A cited evidence ID does not exist (earlier in the ledger).
    pub const UNKNOWN_EVIDENCE: &str = "unknown-evidence";
    /// A referenced finding does not exist.
    pub const UNKNOWN_FINDING: &str = "unknown-finding";
    /// A sibling's parent does not exist.
    pub const UNKNOWN_PARENT: &str = "unknown-parent";
    /// A referenced open item does not exist.
    pub const UNKNOWN_OPEN_ITEM: &str = "unknown-open-item";
    /// A checklist item ID is not in the checklist.
    pub const UNKNOWN_CHECKLIST_ITEM: &str = "unknown-checklist-item";
    /// An ID was used twice.
    pub const DUPLICATE_ID: &str = "duplicate-id";
    /// The open item already has a resolution.
    pub const ALREADY_RESOLVED: &str = "already-resolved";
    /// An ID or enum value did not parse.
    pub const INVALID_VALUE: &str = "invalid-value";
    /// The origin string is not one of the allowed forms.
    pub const INVALID_ORIGIN: &str = "invalid-origin";
    /// An attempt to set the archetype through `ledger add`.
    pub const ARCHETYPE_LOCKED: &str = "archetype-locked";
    /// A new finding must start as `candidate`.
    pub const NOT_CANDIDATE: &str = "state-not-candidate";
    /// The move is not an edge of the state machine.
    pub const ILLEGAL_TRANSITION: &str = "illegal-transition";
    /// The record's `from` differs from the replayed state.
    pub const FROM_MISMATCH: &str = "from-mismatch";
    /// `unresolved` / `suspected_static_only` without a reason.
    pub const REASON_REQUIRED: &str = "reason-required";
    /// A reason without a non-empty remedy.
    pub const REMEDY_REQUIRED: &str = "remedy-required";
    /// A reason on a move that does not take one.
    pub const UNEXPECTED_REASON: &str = "unexpected-reason";
    /// `suspected_static_only` without static evidence.
    pub const STATIC_EVIDENCE_REQUIRED: &str = "static-evidence-required";
    /// `refuted` without a discriminator evidence record in `contradicts`.
    pub const DISCRIMINATOR_REQUIRED: &str = "discriminator-required";
    /// Evidence `result` over the size bound.
    pub const RESULT_TOO_LARGE: &str = "result-too-large";
    /// A sibling without `hypothesis` and `refute_if`, or other sibling misuse.
    pub const SIBLING_FIELDS: &str = "sibling-fields-required";
    /// The finding's `parent` disagrees with its ID.
    pub const PARENT_MISMATCH: &str = "parent-mismatch";
    /// The `siblings` list is maintained by the ledger only.
    pub const SIBLINGS_MANAGED: &str = "siblings-managed";
    /// A required text field is empty.
    pub const EMPTY_FIELD: &str = "empty-field";
    /// Sequence number gap or reordering.
    pub const BAD_SEQ: &str = "bad-seq";
    /// Blank line inside a ledger.
    pub const BLANK_LINE: &str = "blank-line";
    /// A ledger line is not valid JSON for a record.
    pub const MALFORMED: &str = "malformed-line";
    /// The run was aborted or is incomplete.
    pub const RUN_NOT_ACTIVE: &str = "run-not-active";
    /// A `file:line` site is malformed.
    pub const INVALID_SITE: &str = "invalid-site";
    /// An annotation carries no writer, remover or note.
    pub const EMPTY_ANNOTATION: &str = "empty-annotation";
    /// The plugin data files directory cannot be found.
    pub const NO_DATA_DIR: &str = "no-data-dir";
    /// A data file (detector table) is invalid.
    pub const INVALID_DATA_FILE: &str = "invalid-data-file";
    /// The step needs a consent tier the run has not been given.
    pub const CONSENT_REQUIRED: &str = "consent-required";
    /// The command exists but this build has no implementation yet.
    pub const NOT_IMPLEMENTED: &str = "not-implemented";
    /// A backend name is not in the registry.
    pub const UNKNOWN_BACKEND: &str = "unknown-backend";
    /// A tool could not be installed or run.
    pub const TOOL_FAILED: &str = "tool-failed";
    /// A leak-side finding went under test without a harness record.
    pub const HARNESS_REQUIRED: &str = "harness-required";
    /// A leak-side finding went under test without a non-leak sibling.
    pub const SIBLING_REQUIRED: &str = "sibling-required";
    /// Confirmation without a growth record whose gate passed.
    pub const GROWTH_GATE_FAILED: &str = "growth-gate-failed";
    /// Confirmation of a finding that has no site.
    pub const SITE_REQUIRED: &str = "site-required";
    /// No passing growth column a leak-side confirmation cites is tied to the finding.
    pub const GROWTH_NOT_TIED: &str = "growth-not-tied";
    /// Confirmation of a finding that has no holder.
    pub const HOLDER_REQUIRED: &str = "holder-required";
    /// Confirmation of a leak without a refuted non-leak sibling.
    pub const NONLEAK_REFUTATION_REQUIRED: &str = "nonleak-refutation-required";
    /// Confirmation of a non-leak hypothesis whose leak-side root is not refuted.
    pub const LEAK_REFUTATION_REQUIRED: &str = "leak-refutation-required";
    /// A discriminator points the other way (or names another family).
    pub const DISCRIMINATOR_DIRECTION: &str = "discriminator-direction";
    /// An annotation conflicts with a value the finding already has.
    pub const ANNOTATION_CONFLICT: &str = "annotation-conflict";
    /// A series file is invalid.
    pub const INVALID_SERIES: &str = "invalid-series";
    /// A finding was closed without exercising it while a generated harness of its runtime
    /// was never run and budget remains.
    pub const HARNESS_NOT_RUN: &str = "harness-not-run";
    /// A finding was closed without exercising it in a runtime with discovered entry
    /// points and no generated harness, while budget remains.
    pub const HARNESS_NOT_GENERATED: &str = "harness-not-generated";
    /// The run's or the worker's time budget has passed.
    pub const TIME_BUDGET: &str = "time-budget";
    /// `inconclusive` was given for a finding with no measurement tied to its family.
    pub const MEASUREMENT_REQUIRED: &str = "measurement-required";
    /// `time_budget` was given while more than the shared floor of the budget is left and
    /// no command was refused with nothing smaller that fits.
    pub const TIME_LEFT: &str = "time-left";
    /// `dla run abort` without a blocker while budget is left and the run can still measure.
    pub const BUDGET_LEFT: &str = "budget-left";
    /// `dla run abort --blocker tool|build|environment|privilege` while budget is left and work
    /// is open, with no `--evidence` that names a failure this run recorded.
    pub const BLOCKER_NOT_RECORDED: &str = "blocker-not-recorded";
    /// A finding a passed growth column points at was closed without an alloc-test bound to it.
    pub const GROWTH_NOT_MEASURED: &str = "growth-not-measured";
    /// The open item of a heap residual above its threshold was closed unresolved while its
    /// harness has no summarized capture.
    pub const CAPTURE_NOT_SUMMARIZED: &str = "capture-not-summarized";
    /// The open item of a heap growth that a live heap column measured was closed unresolved
    /// while nothing decided it (no capture that shows the growing stack, no alloc-test) and
    /// the budget is over its floor.
    pub const HEAP_GROWTH_UNDECIDED: &str = "heap-growth-undecided";
    /// An open item with rows of several series above their thresholds was resolved by a
    /// remedy that does not name each of those series.
    pub const REMEDY_MISSES_SERIES: &str = "remedy-misses-series";
    /// `dla ledger verify` chose `N-WARM` or `N-HWM` (the level stops) for a finding whose
    /// alloc-test measured its live heap column still growing in the extra window, and the
    /// mechanism text does not name that evidence.
    pub const VERIFY_CONTRADICTS_MEASUREMENT: &str = "verify-contradicts-measurement";
    /// A finding whose newest alloc-test favors leak was closed unresolved: it is confirmed or
    /// refuted, never closed.
    pub const LEAK_FAVORED: &str = "leak-favored";
    /// `intake.workload` was recorded as blocked although a harness of the run ran and wrote a
    /// series for every runtime that has candidates.
    pub const WORKLOAD_RAN: &str = "workload-ran";
    /// `intake.workload` was recorded as blocked for a runtime that has a generated test loop
    /// whose run never reached an end (no series, no recorded finished attempt).
    pub const LOOP_NOT_FINISHED: &str = "loop-not-finished";
    /// A candidate ranked for measurement was closed as not exercised while its runtime's
    /// queue is open.
    pub const TARGET_PENDING: &str = "target-pending";
    /// A ranked candidate was closed with `env_unavailable` although no run of a harness that
    /// declared it failed.
    pub const ENV_NOT_SHOWN: &str = "env-not-shown";
    /// A harness was asked to declare more targets than the limit.
    pub const TOO_MANY_TARGETS: &str = "too-many-targets";
    /// A leak-side finding was confirmed although the only growth measured comes from a unit that
    /// calls the registration function of a start-up registration itself with new keys.
    pub const REGISTRATION_ONLY: &str = "registration-only";
    /// `--entry` named a finding that is not a leak-side finding that grew in some harness.
    pub const ENTRY_NOT_GROWN: &str = "entry-not-grown";
    /// `dla harness run` was asked to run an entry-path harness whose `VARIES.txt` is empty or
    /// still the placeholder.
    pub const VARIES_MISSING: &str = "varies-missing";
    /// `dla bundle` was asked for a confirmed or strong leak-side finding whose growth is a count
    /// of blocks allocated at one line, where the bundle would hold no allocation or retention
    /// evidence and the stacks that lead to the line were never captured.
    pub const STACKS_NOT_CAPTURED: &str = "stacks-not-captured";
    /// `dla alloc-test <H> --finding <F>` on a harness that does not target the finding and
    /// whose series have nothing tied to it, or `dla ledger refute` / `confirm` citing the
    /// discriminator of such a harness.
    pub const HARNESS_NOT_ABOUT: &str = "harness-not-about";
    /// A harness copy of the project was thinned (only the files that differ from the project
    /// were kept) and a file it needs back has changed or gone from the project since.
    pub const WORK_COPY_STALE: &str = "work-copy-stale";
    /// `dla harness gen --next` was asked while a measurement showed a holder of the project that
    /// keeps growing lines and that no finding covers: the holder comes before the next
    /// candidate of the queue.
    pub const MEASURED_HOLDER_FIRST: &str = "measured-holder-first";
    /// `dla harness gen --next` was asked while a heap residual above its threshold has no
    /// summarized capture of its harness: the capture comes before the next candidate of the
    /// queue (a harness for a named finding, `--probe` or `--entry`, is not refused).
    pub const CAPTURE_FIRST: &str = "capture-first";
}

/// A rule-based refusal: what was refused, what is missing, the command that fixes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("{message} (missing: {missing}; fix: {fix})")]
pub struct Refusal {
    /// Stable machine-readable code, see [`codes`].
    pub code: String,
    /// One-sentence explanation.
    pub message: String,
    /// The item that is missing or wrong.
    pub missing: String,
    /// A concrete command line (or edit) that resolves the refusal.
    pub fix: String,
}

impl Refusal {
    /// Builds a refusal.
    pub fn new(
        code: &str,
        message: impl Into<String>,
        missing: impl Into<String>,
        fix: impl Into<String>,
    ) -> Self {
        Self {
            code: code.to_owned(),
            message: message.into(),
            missing: missing.into(),
            fix: fix.into(),
        }
    }
}

/// A refusal raised while replaying a ledger, located at a line.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{path}line {line}: {refusal}", path = path_prefix(.path))]
pub struct ReplayError {
    /// File the line came from, when replaying from disk.
    pub path: Option<PathBuf>,
    /// 1-based line number.
    pub line: u64,
    /// True for unparseable JSON, false for a rule violation.
    pub malformed: bool,
    /// What is wrong and how to fix it.
    pub refusal: Refusal,
}

fn path_prefix(p: &Option<PathBuf>) -> String {
    p.as_ref()
        .map(|p| format!("{}: ", crate::paths::to_slash(p)))
        .unwrap_or_default()
}

/// A string did not match any variant of a closed enum.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid {kind} {input:?}: expected one of {expected}")]
pub struct ParseEnumError {
    /// Enum type name.
    pub kind: &'static str,
    /// The rejected input.
    pub input: String,
    /// Accepted spellings joined with `|`.
    pub expected: String,
}

/// Umbrella error for operations in this crate.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Filesystem failure.
    #[error("{}: {source}", crate::paths::to_slash(path))]
    Io {
        /// Path involved.
        path: PathBuf,
        /// Underlying error.
        source: std::io::Error,
    },
    /// A run-directory file is not valid JSON for its type.
    #[error("{}: {message}", crate::paths::to_slash(path))]
    Malformed {
        /// Path involved.
        path: PathBuf,
        /// Parser message.
        message: String,
    },
    /// Schema version mismatch (exit code 3).
    #[error(transparent)]
    Schema(#[from] SchemaError),
    /// Ledger replay refused a line.
    #[error(transparent)]
    Replay(Box<ReplayError>),
    /// A rule refused the operation.
    #[error(transparent)]
    Refused(#[from] Refusal),
}

impl From<ReplayError> for Error {
    fn from(e: ReplayError) -> Self {
        Error::Replay(Box::new(e))
    }
}

impl Error {
    /// Wraps an I/O error with the path involved.
    pub fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Error::Io {
            path: path.into(),
            source,
        }
    }

    /// The process exit code the CLI should use for this error.
    pub fn exit_code(&self) -> i32 {
        match self {
            Error::Io { .. } | Error::Malformed { .. } => EXIT_ERROR,
            Error::Schema(_) => EXIT_SCHEMA,
            Error::Replay(r) if r.malformed => EXIT_ERROR,
            Error::Replay(_) | Error::Refused(_) => EXIT_REFUSED,
        }
    }

    /// Renders any error in the `{code, message, missing, fix}` shape.
    pub fn to_refusal(&self) -> Refusal {
        match self {
            Error::Refused(r) => r.clone(),
            Error::Replay(r) => Refusal {
                message: r.to_string(),
                ..r.refusal.clone()
            },
            Error::Schema(s) => Refusal::new(s.code(), s.to_string(), s.missing(), s.fix()),
            Error::Io { path, .. } => Refusal::new(
                "io-error",
                self.to_string(),
                crate::paths::to_slash(path),
                "check that the path exists and is readable and writable",
            ),
            Error::Malformed { path, .. } => Refusal::new(
                "malformed-file",
                self.to_string(),
                crate::paths::to_slash(path),
                "restore the file or start a new run with `dla run init`",
            ),
        }
    }
}
