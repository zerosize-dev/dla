//! C# rules. The rule table is empty until the three C# rules are written.

use dla_core::static_hit::StaticHit;

use super::{RuleInfo, SrcFile};

/// Rule table (mirrors the `backend = "dla"` rows of `data/detectors/dotnet.toml`).
pub const RULES: &[RuleInfo] = &[];

/// Runs the C# rules over parsed files. No rule exists yet.
pub fn check(_files: &[SrcFile]) -> Vec<StaticHit> {
    Vec::new()
}
