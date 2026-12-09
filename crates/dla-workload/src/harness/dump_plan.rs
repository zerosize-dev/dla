//! Where the heap dumps of a short .NET command-mode series are taken.
//!
//! A heavy point of a command-mode series (see [`super::capture::select_points`]) is calibrated
//! (run once with no capture), then run with an in-run heap dump requested at half of `Main`'s
//! work. The freeze comes some time after the request (4 to 15 ms on Linux, 20 to 44 ms on
//! macOS), plus the collection gate (up to `GateWaitMs`, 50 ms). A point whose `Main` ends within
//! that time freezes its dump after `Main` returned: an exit dump, which cannot see what the
//! locals of `Main` held.
//!
//! When the first heavy point (the shortest) is too short for a dump while `Main` runs, the
//! heap dumps of every heavy point are taken in separate dump-only processes at
//! `n_dump = m * n_k`, one factor `m` for the series. The measured series does not change: the
//! same `n = step * k`, the same records. This module holds the rules that are pure: the length
//! test, the factor, the share targets, the fits that project the cost of the dump processes,
//! and the allowance check. `run.rs` runs the processes.

use dla_core::harness::{
    ENV_CAPTURE_CAL_MAIN_ALLOC, ENV_CAPTURE_DUMP_SCALE, ENV_CAPTURE_MAIN_ALLOC,
    ENV_CAPTURE_MAIN_MS, ENV_CAPTURE_STOP_AFTER_DUMP,
};

/// The time, in ms, that must remain after the half-way request of `Main`'s bytes (the time
/// `end - t_half`) for the dump to freeze while `Main` runs.
///
/// Derivation: the request-to-freeze latency measured on the macOS CI machines is up to 44 ms
/// (20 to 44 ms; 4 to 15 ms on Linux), and the collection gate is waited for up to
/// `GateWaitMs`, 50 ms, before the request goes out: 44 + 50 = 94 ms, times a safety factor of
/// about 1.6 for the run-to-run spread of a short run (up to 1.6 times at a fixed n) gives
/// 150 ms. The request-to-freeze latency on Windows has not been measured; the same figure is
/// used there.
pub const MIN_DUMP_REMAINING_MS: f64 = 150.0;

/// The span of `Main` (its end less its start) that stands in for the remaining time when the
/// calibration run has no `t_half` (its sampler did not record the bytes with the times).
///
/// Derivation: the request is at half of `Main`'s bytes, which for a workload whose time grows
/// up to quadratically with n and whose bytes grow linearly is at 25 to 50% of its time, so
/// about 0.5 of the span remains at the request in the worst case of a linear workload; the
/// 150 ms of [`MIN_DUMP_REMAINING_MS`] needs a span of 300 ms. The Windows latency is unmeasured.
pub const MIN_DUMP_MAIN_MS: f64 = 300.0;

/// The factors `m` tried, in this order, at the first heavy point: the smallest that lands is
/// kept. A small factor keeps the first dump on the fill of a bounded cache (a cap of 1000
/// entries is filled by about n = 1140), where a larger one puts every dump on its plateau.
pub const M_LADDER: [u32; 5] = [2, 3, 4, 6, 8];

/// The part of `Main`'s work at which the rerun of a point (or of a dump-only process of the
/// second heavy point on) whose dump froze after `Main` returned asks for it: with the length
/// rule a share that late lands, and an earlier one (10% was used) gives a set too small to
/// name (under the via threshold, `ViaMinBytes`).
pub const RETRY_AT_FRACTION: f64 = 0.3;

/// The fewest dump-only processes that make a series: the gate needs three dumps.
pub const MIN_DUMP_PROCESSES: usize = 3;

/// Seconds a dump-only process spends writing its dump and reading it with the helper, on top
/// of the time its `Main` runs: about 0.2 s for the dump on Linux and up to 2 s on macOS, and
/// the helper reads the dump in the process's exit path (about 0.7 s on Linux).
pub const DUMP_WRITE_SECS: f64 = 2.5;

/// How the length of the first heavy point was judged.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Verdict {
    /// `Main`'s time (end less start), ms.
    pub span_ms: f64,
    /// `end - t_half`, ms, when the calibration run recorded when half of `Main`'s bytes were
    /// reached.
    pub remaining_ms: Option<f64>,
    /// The dump cannot freeze while `Main` runs.
    pub too_short: bool,
}

impl Verdict {
    /// The limitation line that says what the length test found.
    pub fn line(&self, label: &str) -> String {
        let (what, min) = match self.remaining_ms {
            Some(r) => (
                format!(
                    "{r:.0} ms of Main were left after half of its bytes (span {:.0} ms)",
                    self.span_ms
                ),
                MIN_DUMP_REMAINING_MS,
            ),
            None => (format!("Main ran {:.0} ms", self.span_ms), MIN_DUMP_MAIN_MS),
        };
        if self.too_short {
            format!(
                "{label}: {what}, under the {min:.0} ms a dump needs to freeze while Main runs (the request-to-freeze latency measured on macOS is up to 44 ms and the collection gate waits up to 50 ms; Windows is unmeasured): the heap dumps of this series are taken in separate dump-only processes at m times n"
            )
        } else {
            format!(
                "{label}: {what}, at least the {min:.0} ms a dump needs to freeze while Main runs: the heap dumps are taken in the measured runs"
            )
        }
    }
}

/// Judges the first heavy point's calibration run: with `half_ms` (when `Main` had allocated
/// half of its bytes) the time remaining after it must be at least
/// [`MIN_DUMP_REMAINING_MS`]; without it the span of `Main` at least [`MIN_DUMP_MAIN_MS`].
/// `None` when the run did not stamp the start of `Main` (an old agent), or the times are not
/// ordered: nothing is known, the in-run path runs as it always did.
pub fn judge(main_start_ms: Option<f64>, end_ms: f64, half_ms: Option<f64>) -> Option<Verdict> {
    let start = main_start_ms.filter(|s| s.is_finite() && *s >= 0.0)?;
    if !end_ms.is_finite() || end_ms <= start {
        return None;
    }
    let span_ms = end_ms - start;
    let remaining_ms = half_ms
        .filter(|h| h.is_finite() && *h >= start && *h <= end_ms)
        .map(|h| end_ms - h);
    let too_short = match remaining_ms {
        Some(r) => r < MIN_DUMP_REMAINING_MS,
        None => span_ms < MIN_DUMP_MAIN_MS,
    };
    Some(Verdict {
        span_ms,
        remaining_ms,
        too_short,
    })
}

/// The factors to try from the ladder, those whose projected memory fits (see [`memory_ok`]):
/// `fits` says whether a factor does.
pub fn ladder(fits: impl Fn(u32) -> bool) -> Vec<u32> {
    M_LADDER.iter().copied().filter(|m| fits(*m)).collect()
}

/// The factor after `m` in the ladder `rungs`, `None` at the end.
pub fn next_rung(rungs: &[u32], m: u32) -> Option<u32> {
    rungs.iter().copied().find(|r| *r > m)
}

/// Whether a dump-only process at `n_dump` iterations fits in the free memory: the bytes it
/// allocates (the estimate `bytes(n_dump)`) must be at most half of it (the retained set is at
/// most what was allocated). `None` for the free memory (not known on this system) fits.
pub fn memory_ok(bytes_at_n_dump: f64, free_bytes: Option<u64>) -> bool {
    free_bytes.is_none_or(|f| bytes_at_n_dump <= 0.5 * f as f64)
}

/// A line `a + b * n` fitted by least squares to `(n, y)` pairs: `Main`'s allocated bytes against
/// n. The bytes of these workloads grow linearly with n, with an intercept (the first call's
/// start-up allocations): `m` times one calibration would over-state the bytes of a dump
/// process at small n by the intercept. One pair gives the line through the origin.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Affine {
    /// Value at n = 0.
    pub a: f64,
    /// Slope per iteration.
    pub b: f64,
}

impl Affine {
    /// Fits `pairs`; `None` when there are none or no value is positive.
    pub fn fit(pairs: &[(f64, f64)]) -> Option<Self> {
        let pairs: Vec<(f64, f64)> = pairs
            .iter()
            .copied()
            .filter(|(n, y)| n.is_finite() && y.is_finite() && *n > 0.0 && *y > 0.0)
            .collect();
        match pairs.as_slice() {
            [] => None,
            [(n, y)] => Some(Self { a: 0.0, b: y / n }),
            _ => {
                let k = pairs.len() as f64;
                let mx = pairs.iter().map(|p| p.0).sum::<f64>() / k;
                let my = pairs.iter().map(|p| p.1).sum::<f64>() / k;
                let sxx: f64 = pairs.iter().map(|p| (p.0 - mx).powi(2)).sum();
                if sxx <= 0.0 {
                    return Some(Self { a: 0.0, b: my / mx });
                }
                let sxy: f64 = pairs.iter().map(|p| (p.0 - mx) * (p.1 - my)).sum();
                let b = sxy / sxx;
                let a = my - b * mx;
                if b <= 0.0 {
                    // Falling or flat bytes: the mean stands.
                    return Some(Self { a: my, b: 0.0 });
                }
                Some(Self { a, b })
            }
        }
    }

    /// The value at `n`, at least 1.
    pub fn at(&self, n: f64) -> f64 {
        (self.a + self.b * n).max(1.0)
    }
}

/// `a + b * n^e`: the seconds a process takes at `n`, fitted over `(n, secs)` pairs.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TimeFit {
    /// Start-up seconds.
    pub a: f64,
    /// Seconds per `n^e`.
    pub b: f64,
    /// The exponent, in [1, 2.5].
    pub e: f64,
}

/// The smallest exponent the fit may take, and the largest.
pub const E_MIN: f64 = 1.0;
/// See [`E_MIN`].
pub const E_MAX: f64 = 2.5;
/// A fit whose exponent is under this, over points that span less than [`E_SPAN`] times in n,
/// is not trusted (the points sit in the start-up dominated range, where time looks flat):
/// the exponent is taken as 2.
pub const E_TRUSTED: f64 = 1.5;
/// See [`E_TRUSTED`].
pub const E_SPAN: f64 = 4.0;

impl TimeFit {
    /// Fits `a + b * n^e` to `(n, secs)` pairs: for each exponent on a grid of 0.05 in
    /// [`E_MIN`], [`E_MAX`] the line `a + b * x` (`x = n^e`, both at least 0) is fitted by least
    /// squares and the exponent with the smallest squared error is kept (the smallest when they
    /// tie, as they do with two points). When the exponent is under [`E_TRUSTED`] and the n of
    /// the pairs span less than [`E_SPAN`] times, it is 2. `None` with no pair, or one n only.
    pub fn fit(pairs: &[(f64, f64)]) -> Option<Self> {
        let pairs: Vec<(f64, f64)> = pairs
            .iter()
            .copied()
            .filter(|(n, t)| n.is_finite() && t.is_finite() && *n > 0.0 && *t > 0.0)
            .collect();
        let lo = pairs.iter().map(|p| p.0).fold(f64::INFINITY, f64::min);
        let hi = pairs.iter().map(|p| p.0).fold(0.0, f64::max);
        if pairs.len() < 2 || hi <= lo {
            return None;
        }
        let mut best: Option<(f64, Self)> = None;
        let steps = ((E_MAX - E_MIN) / 0.05).round() as i32;
        for i in 0..=steps {
            let e = E_MIN + 0.05 * f64::from(i);
            let (fit, sse) = Self::at_exponent(&pairs, e);
            if best.is_none_or(|(s, _)| sse < s * (1.0 - 1e-9) - 1e-18) {
                best = Some((sse, fit));
            }
        }
        let (_, mut fit) = best?;
        if fit.e < E_TRUSTED && hi / lo < E_SPAN {
            fit = Self::at_exponent(&pairs, 2.0).0;
        }
        Some(fit)
    }

    /// The best `a, b >= 0` at exponent `e` and its squared error.
    fn at_exponent(pairs: &[(f64, f64)], e: f64) -> (Self, f64) {
        let k = pairs.len() as f64;
        let xs: Vec<f64> = pairs.iter().map(|p| p.0.powf(e)).collect();
        let mx = xs.iter().sum::<f64>() / k;
        let my = pairs.iter().map(|p| p.1).sum::<f64>() / k;
        let sxx: f64 = xs.iter().map(|x| (x - mx).powi(2)).sum();
        let sxy: f64 = xs
            .iter()
            .zip(pairs)
            .map(|(x, p)| (x - mx) * (p.1 - my))
            .sum();
        let mut b = if sxx > 0.0 { sxy / sxx } else { 0.0 };
        let mut a = my - b * mx;
        if a < 0.0 {
            // No negative start-up: the line through the origin.
            a = 0.0;
            let sx2: f64 = xs.iter().map(|x| x * x).sum();
            let sxt: f64 = xs.iter().zip(pairs).map(|(x, p)| x * p.1).sum();
            b = if sx2 > 0.0 { sxt / sx2 } else { 0.0 };
        }
        if b < 0.0 {
            b = 0.0;
            a = my;
        }
        let sse = xs
            .iter()
            .zip(pairs)
            .map(|(x, p)| (a + b * x - p.1).powi(2))
            .sum();
        (Self { a, b, e }, sse)
    }

    /// The seconds at `n`.
    pub fn at(&self, n: f64) -> f64 {
        self.a + self.b * n.powf(self.e)
    }
}

/// The heavy points whose dump-only process fits in `usable_secs`: `ks` are `(k, n_dump)` in
/// ascending k; the largest k are dropped until the projected time of the rest, each with
/// `write_secs` for its dump, fits. Fewer than `need` that fit is none at all (they could not
/// form a series): `need` is [`MIN_DUMP_PROCESSES`], less the dumps already taken.
pub fn plan_dumps(
    ks: &[(u32, f64)],
    fit: &TimeFit,
    write_secs: f64,
    usable_secs: f64,
    need: usize,
) -> Vec<u32> {
    let mut used = 0.0;
    let mut take = Vec::new();
    for (k, n) in ks {
        used += fit.at(*n) + write_secs;
        if used > usable_secs {
            break;
        }
        take.push(*k);
    }
    if take.len() < need {
        take.clear();
    }
    take
}

/// The factor the projected times of the processes still to run are scaled by after one
/// finished: the larger of the factor so far and `actual / projected` of that process (never
/// below 1, so a process that was faster than projected does not make the rest look cheaper).
pub fn rescale(factor: f64, actual_secs: f64, projected_secs: f64) -> f64 {
    if projected_secs > 0.0 && actual_secs.is_finite() {
        factor.max(actual_secs / projected_secs)
    } else {
        factor
    }
}

/// The share a p4+ dump-only process is asked for again when its first dump froze after `Main`
/// returned: [`RETRY_AT_FRACTION`], raised so that `n_dump * share` stays above `prev_x` (the
/// x of the dump taken before it, which sorts first), with a 10% margin. `None` when that needs
/// `first_share` or more: a retry could not freeze before the request of the first attempt, so
/// the exit dump of the first attempt is kept.
pub fn retry_share(prev_x: Option<f64>, n_dump: u64, first_share: f64) -> Option<f64> {
    let needed = match prev_x {
        Some(x) if n_dump > 0 && x.is_finite() => 1.1 * x / n_dump as f64,
        _ => 0.0,
    };
    let share = RETRY_AT_FRACTION.max(needed);
    (share < first_share).then_some(share)
}

/// The share of `Main`'s work the heap note of a dump says it froze at: `(alloc_frozen -
/// main_start_bytes) / cal_main_bytes`. `None` when a number is missing.
pub fn realised_share(
    alloc_frozen: Option<u64>,
    main_start_bytes: Option<u64>,
    cal_main_bytes: Option<u64>,
) -> Option<f64> {
    let (f, s, b) = (alloc_frozen?, main_start_bytes?, cal_main_bytes?);
    (b > 0 && f >= s).then(|| (f - s) as f64 / b as f64)
}

/// The share targets of a process, as the agent reads them: the dump is requested no earlier
/// than `share * main_ms` after the start of `Main`, and when `Main` has allocated
/// `share * main_bytes` more than it had at its start; `main_bytes` is also passed as the base
/// the share of the frozen dump is counted against (`DLA_CAPTURE_CAL_MAIN_ALLOC`).
pub fn share_env(share: f64, main_ms: f64, main_bytes: Option<f64>) -> Vec<(&'static str, String)> {
    let at_ms = (share * main_ms).round().max(1.0) as u64;
    let mut env = vec![(ENV_CAPTURE_MAIN_MS, at_ms.to_string())];
    if let Some(b) = main_bytes.filter(|b| b.is_finite() && *b >= 1.0) {
        env.push((
            ENV_CAPTURE_MAIN_ALLOC,
            ((share * b).round().max(1.0) as u64).to_string(),
        ));
        env.push((ENV_CAPTURE_CAL_MAIN_ALLOC, (b.round() as u64).to_string()));
    }
    env
}

/// The environment of a dump-only process of factor `m`: the share targets against the
/// estimated bytes and time of its `Main`, the factor (written back in the note of the dump)
/// and the stop after the dump.
pub fn dump_env(
    share: f64,
    m: u32,
    est_main_ms: f64,
    est_main_bytes: f64,
) -> Vec<(&'static str, String)> {
    let mut env = share_env(share, est_main_ms, Some(est_main_bytes));
    env.push((ENV_CAPTURE_DUMP_SCALE, m.to_string()));
    env.push((ENV_CAPTURE_STOP_AFTER_DUMP, "1".to_owned()));
    env
}

/// `Main`'s allocated bytes in a run: its whole-run bytes less the bytes it had at its start.
/// `None` when either is missing or the result is not positive.
pub fn main_bytes(allocated: Option<f64>, main_start_bytes: Option<f64>) -> Option<f64> {
    let (a, s) = (allocated?, main_start_bytes?);
    (a > s && s >= 0.0).then_some(a - s)
}

/// The bytes free in the system's memory, `None` where this cannot be read (only Linux's
/// `MemAvailable` is).
pub fn free_memory() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    let line = text.lines().find(|l| l.starts_with("MemAvailable:"))?;
    let kb: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kb.saturating_mul(1024))
}

/// What the heap note of a dump-only process says about where the dump froze.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Landing {
    /// No heap capture was written (the note has an error, or there is none).
    NoDump,
    /// Requested while `Main` ran and frozen after it returned (an exit dump).
    AfterMain,
    /// Frozen while `Main` ran, at this share of its work (when the note gives it).
    InMain(Option<f64>),
}

impl Landing {
    /// Whether the dump froze while `Main` ran.
    pub fn landed(&self) -> bool {
        matches!(self, Self::InMain(_))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_length_test_uses_the_time_left_after_half_the_bytes_when_it_is_known() {
        // t_half path: remaining = end - t_half, at least 150 ms.
        let v = judge(Some(10.0), 400.0, Some(250.0)).unwrap();
        assert_eq!(v.remaining_ms, Some(150.0));
        assert!(!v.too_short, "exactly the minimum is long enough: {v:?}");
        let v = judge(Some(10.0), 400.0, Some(250.1)).unwrap();
        assert!(v.too_short, "{v:?}");
        // The span (390 ms) is long, but half of the bytes come late: the t_half path wins.
        let v = judge(Some(10.0), 400.0, Some(380.0)).unwrap();
        assert!(v.too_short && v.remaining_ms == Some(20.0), "{v:?}");
        // A t_half outside the run is not used: the span decides.
        let v = judge(Some(10.0), 400.0, Some(500.0)).unwrap();
        assert_eq!((v.remaining_ms, v.too_short), (None, false));
    }

    #[test]
    fn the_length_test_falls_back_to_the_span_of_main_and_has_its_boundaries() {
        let v = judge(Some(20.0), 320.0, None).unwrap();
        assert_eq!((v.span_ms, v.too_short), (300.0, false));
        let v = judge(Some(20.0), 319.9, None).unwrap();
        assert!(v.too_short, "{v:?}");
        // The span counts from the start of Main, not from the start of the process.
        let v = judge(Some(200.0), 450.0, None).unwrap();
        assert!(v.too_short, "{v:?}");
        // No stamp (an old agent), or an end before the start: nothing is known.
        assert_eq!(judge(None, 900.0, Some(400.0)), None);
        assert_eq!(judge(Some(500.0), 400.0, None), None);
        assert_eq!(judge(Some(f64::NAN), 400.0, None), None);
    }

    #[test]
    fn the_verdict_line_says_which_measure_decided_and_what_follows() {
        let short = judge(Some(10.0), 40.0, None).unwrap().line("p1-native");
        assert!(
            short.starts_with("p1-native: Main ran 30 ms, under the 300 ms a dump needs")
                && short.contains("dump-only processes at m times n")
                && short.contains("Windows is unmeasured"),
            "{short}"
        );
        let long = judge(Some(10.0), 600.0, Some(100.0))
            .unwrap()
            .line("p1-native");
        assert!(
            long.contains("500 ms of Main were left after half of its bytes (span 590 ms)")
                && long.contains("taken in the measured runs"),
            "{long}"
        );
    }

    #[test]
    fn the_ladder_is_tried_in_order_and_stops_at_the_end_or_the_memory() {
        let all = ladder(|_| true);
        assert_eq!(all, vec![2, 3, 4, 6, 8]);
        assert_eq!(next_rung(&all, 2), Some(3));
        assert_eq!(next_rung(&all, 4), Some(6));
        assert_eq!(next_rung(&all, 8), None);
        let capped = ladder(|m| m <= 4);
        assert_eq!(capped, vec![2, 3, 4]);
        assert_eq!(next_rung(&capped, 4), None);
        assert_eq!(ladder(|_| false), Vec::<u32>::new());
    }

    #[test]
    fn the_memory_bound_halves_the_free_memory_and_an_unknown_one_fits() {
        assert!(memory_ok(500.0, Some(1000)));
        assert!(!memory_ok(500.1, Some(1000)));
        assert!(memory_ok(1e18, None));
    }

    #[test]
    fn the_bytes_of_a_dump_process_are_an_affine_fit_and_keep_a_known_intercept() {
        // Main bytes 290_000 + 1_170 per iteration, as the price-feed fixture's.
        let truth = |n: f64| 290_000.0 + 1_170.0 * n;
        let pairs: Vec<(f64, f64)> = [890.0, 3560.0, 5340.0, 8010.0]
            .iter()
            .map(|n| (*n, truth(*n)))
            .collect();
        let fit = Affine::fit(&pairs).unwrap();
        assert!(
            (fit.a - 290_000.0).abs() < 1.0 && (fit.b - 1_170.0).abs() < 1e-3,
            "{fit:?}"
        );
        // m times one calibration over-states p1's bytes at m = 4 by about 19%; the fit does not.
        let n_dump = 4.0 * 890.0;
        let by_scaling = 4.0 * truth(890.0);
        assert!(by_scaling / truth(n_dump) > 1.15, "{by_scaling}");
        assert!((fit.at(n_dump) / truth(n_dump) - 1.0).abs() < 1e-6);
        // One calibration: through the origin. None: no fit.
        let one = Affine::fit(&[(100.0, 5000.0)]).unwrap();
        assert_eq!((one.a, one.at(300.0)), (0.0, 15000.0));
        assert_eq!(Affine::fit(&[]), None);
        assert_eq!(Affine::fit(&[(100.0, 0.0)]), None);
        // The same n twice: the mean per n.
        let same = Affine::fit(&[(100.0, 1000.0), (100.0, 3000.0)]).unwrap();
        assert_eq!(same.at(200.0), 4000.0);
    }

    fn quadratic(n: f64) -> f64 {
        0.1 + 0.37 * (n / 8010.0).powf(2.0)
    }

    #[test]
    fn a_quadratic_fixture_projects_a_quadratic_time_and_a_linear_one_a_linear_time() {
        let pairs: Vec<(f64, f64)> = [890.0, 3560.0, 5340.0, 8010.0]
            .iter()
            .map(|n| (*n, quadratic(*n)))
            .collect();
        let fit = TimeFit::fit(&pairs).unwrap();
        assert!((fit.e - 2.0).abs() < 0.11, "{fit:?}");
        let at = fit.at(64_080.0);
        assert!(
            (at / quadratic(64_080.0) - 1.0).abs() < 0.2,
            "{at} vs {}",
            quadratic(64_080.0)
        );
        let linear = |n: f64| 0.2 + 0.0001 * n;
        let pairs: Vec<(f64, f64)> = [890.0, 3560.0, 5340.0, 8010.0]
            .iter()
            .map(|n| (*n, linear(*n)))
            .collect();
        let fit = TimeFit::fit(&pairs).unwrap();
        assert!((fit.e - 1.0).abs() < 1e-9, "{fit:?}");
        assert!(
            (fit.at(64_080.0) / linear(64_080.0) - 1.0).abs() < 0.01,
            "{fit:?}"
        );
    }

    #[test]
    fn two_points_close_together_in_the_startup_range_are_read_as_quadratic() {
        // 129 ms at 890 and 219 ms at 3560 (the plain wall of the price-feed fixture): a fit alone gives
        // an exponent of 1 (the start-up dominates); the points span 4 times in n, which is not under the
        // span of 4, so spread them less: 890 and 2670 (3 times).
        let fit = TimeFit::fit(&[(890.0, 0.129), (2670.0, 0.17)]).unwrap();
        assert_eq!(fit.e, 2.0, "{fit:?}");
        // A wider span keeps the fitted exponent.
        let fit = TimeFit::fit(&[(890.0, 0.129), (8010.0, 0.2)]).unwrap();
        assert!(fit.e < E_TRUSTED, "{fit:?}");
        // One n only, or nothing: no fit.
        assert_eq!(TimeFit::fit(&[(890.0, 0.1), (890.0, 0.2)]), None);
        assert_eq!(TimeFit::fit(&[]), None);
    }

    #[test]
    fn the_plan_drops_the_largest_points_first_and_none_at_all_under_three() {
        let fit = TimeFit {
            a: 0.0,
            b: 1.0,
            e: 1.0,
        };
        // n_dump 10, 40, 60, 90 s with 1 s each for the write: 11, 52, 113, 204 cumulative.
        let ks = [(1, 10.0), (4, 40.0), (6, 60.0), (9, 90.0)];
        assert_eq!(plan_dumps(&ks, &fit, 1.0, 1000.0, 3), vec![1, 4, 6, 9]);
        assert_eq!(plan_dumps(&ks, &fit, 1.0, 203.0, 3), vec![1, 4, 6]);
        assert_eq!(plan_dumps(&ks, &fit, 1.0, 113.0, 3), vec![1, 4, 6]);
        assert_eq!(plan_dumps(&ks, &fit, 1.0, 112.9, 3), Vec::<u32>::new());
        assert_eq!(plan_dumps(&ks, &fit, 1.0, 0.0, 3), Vec::<u32>::new());
        // The write is part of every process.
        assert_eq!(plan_dumps(&ks, &fit, 50.0, 300.0, 3), vec![1, 4, 6]);
    }

    #[test]
    fn dumps_already_taken_lower_what_must_still_fit_and_a_slow_process_scales_the_rest() {
        let fit = TimeFit {
            a: 0.0,
            b: 1.0,
            e: 1.0,
        };
        let ks = [(6, 60.0), (9, 90.0)];
        // Two taken: one more is enough for a series of three.
        assert_eq!(plan_dumps(&ks, &fit, 1.0, 62.0, 1), vec![6]);
        assert_eq!(plan_dumps(&ks, &fit, 1.0, 62.0, 3), Vec::<u32>::new());
        // A process that took twice what was projected doubles the rest; a faster one does not lower it.
        assert_eq!(rescale(1.0, 20.0, 10.0), 2.0);
        assert_eq!(rescale(2.0, 5.0, 10.0), 2.0);
        assert_eq!(rescale(1.0, 5.0, 0.0), 1.0);
    }

    #[test]
    fn a_retry_keeps_the_dumps_in_x_order() {
        // No earlier dump: the plain 30%.
        assert_eq!(retry_share(None, 26640, 0.5), Some(RETRY_AT_FRACTION));
        // p4 froze at x = 9946; p6 (n_dump 26640) at 30% would give 7992, below it: ask for more.
        let s = retry_share(Some(9946.0), 26640, 0.5).unwrap();
        assert!(s > RETRY_AT_FRACTION && s * 26640.0 > 9946.0, "{s}");
        // A far earlier dump leaves the 30%.
        assert_eq!(
            retry_share(Some(100.0), 26640, 0.5),
            Some(RETRY_AT_FRACTION)
        );
        // What would be needed is the first request's share or more: no retry.
        assert_eq!(retry_share(Some(20000.0), 26640, 0.5), None);
        // The share a dump froze at, from its note.
        assert_eq!(
            realised_share(Some(1_900_000), Some(650_000), Some(2_500_000)),
            Some(0.5)
        );
        assert_eq!(
            realised_share(Some(1), Some(650_000), Some(2_500_000)),
            None
        );
        assert_eq!(realised_share(None, Some(1), Some(2)), None);
    }

    #[test]
    fn a_quadratic_fixture_at_the_top_of_the_ladder_is_dropped_from_its_largest_point() {
        let pairs: Vec<(f64, f64)> = [890.0, 3560.0, 5340.0, 8010.0]
            .iter()
            .map(|n| (*n, quadratic(*n)))
            .collect();
        let fit = TimeFit::fit(&pairs).unwrap();
        let m = 8.0;
        let ks: Vec<(u32, f64)> = [(1, 890.0), (4, 3560.0), (6, 5340.0), (9, 8010.0)]
            .iter()
            .map(|(k, n)| (*k, m * n))
            .collect();
        assert_eq!(
            plan_dumps(&ks, &fit, DUMP_WRITE_SECS, 900.0, 3),
            vec![1, 4, 6, 9]
        );
        // About 49 s with the writes: 40 s leaves the last one out.
        let all: f64 = ks.iter().map(|(_, n)| fit.at(*n) + DUMP_WRITE_SECS).sum();
        assert!(all > 30.0 && all < 80.0, "{all}");
        let three: f64 = ks[..3]
            .iter()
            .map(|(_, n)| fit.at(*n) + DUMP_WRITE_SECS)
            .sum();
        assert_eq!(
            plan_dumps(&ks, &fit, DUMP_WRITE_SECS, three + 0.5, 3),
            vec![1, 4, 6]
        );
    }

    #[test]
    fn the_share_env_asks_for_a_share_of_the_main_bytes_and_time_and_passes_the_base() {
        let env = share_env(0.5, 120.0, Some(4_000_000.0));
        assert_eq!(
            env,
            vec![
                ("DLA_CAPTURE_MAIN_MS", "60".to_owned()),
                ("DLA_CAPTURE_MAIN_ALLOC", "2000000".to_owned()),
                ("DLA_CAPTURE_CAL_MAIN_ALLOC", "4000000".to_owned()),
            ]
        );
        // No bytes: the time alone, at least 1 ms.
        assert_eq!(
            share_env(0.3, 2.0, None),
            vec![("DLA_CAPTURE_MAIN_MS", "1".to_owned())]
        );
        // The retry's share is 30% of Main's work.
        let env = share_env(RETRY_AT_FRACTION, 400.0, Some(5_000_000.0));
        assert_eq!(env[0], ("DLA_CAPTURE_MAIN_MS", "120".to_owned()));
        assert_eq!(env[1], ("DLA_CAPTURE_MAIN_ALLOC", "1500000".to_owned()));
        // The dump process also gets its factor and the stop.
        let env = dump_env(0.5, 4, 400.0, 5_000_000.0);
        assert!(env.contains(&("DLA_CAPTURE_DUMP_SCALE", "4".to_owned())));
        assert!(env.contains(&("DLA_CAPTURE_STOP_AFTER_DUMP", "1".to_owned())));
    }

    #[test]
    fn main_bytes_are_the_whole_run_less_the_start_and_need_both() {
        assert_eq!(
            main_bytes(Some(3_300_000.0), Some(300_000.0)),
            Some(3_000_000.0)
        );
        assert_eq!(main_bytes(Some(3_300_000.0), None), None);
        assert_eq!(main_bytes(None, Some(1.0)), None);
        assert_eq!(main_bytes(Some(100.0), Some(100.0)), None);
    }

    #[test]
    fn only_a_dump_frozen_while_main_ran_has_landed() {
        assert!(Landing::InMain(Some(0.52)).landed());
        assert!(Landing::InMain(None).landed());
        assert!(!Landing::AfterMain.landed());
        assert!(!Landing::NoDump.landed());
    }
}
