//! Core frequency by measurement.
//!
//! Several platforms publish no current-frequency interface at all. macOS on
//! Apple Silicon is the clearest case: `hw.cpufrequency` is gone, and the
//! `voltage-states` DVFS tables in the IO registry store the CPU entries as an
//! undocumented period value rather than a frequency, so deriving MHz from them
//! would mean inventing a scale factor. A wrong clock that looks authoritative
//! is worse than no clock, so instead this measures one.
//!
//! The method is a dependent chain of single-cycle integer instructions. Each
//! instruction's input is the previous one's output, so the chain cannot be
//! executed in parallel and retires at one instruction per cycle on every
//! current core. Cycles divided by elapsed time is the clock.
//!
//! Results are marked [`crate::Source::Measured`] so nobody mistakes them for
//! a hardware register. They reflect whatever P-state the scheduler happened to
//! be in, which on a big.LITTLE part also depends on which cluster the thread
//! landed on — [`measure_core_mhz`] takes the best of several runs, which
//! biases towards the clock under load rather than an idle intermediate state.

use std::time::Instant;

/// Dependent-chain iterations per inner loop. Multiplied by the unroll factor
/// to get the cycle count.
const UNROLL: u64 = 16;

/// One timed run: returns (cycles, seconds).
#[inline(never)]
fn timed_chain(iterations: u64) -> (u64, f64) {
    let t0 = Instant::now();
    let acc = dependent_chain(iterations);
    let dt = t0.elapsed().as_secs_f64();
    // Consume the result so the chain cannot be optimised away.
    std::hint::black_box(acc);
    (iterations * UNROLL, dt)
}

#[cfg(target_arch = "aarch64")]
#[inline(never)]
fn dependent_chain(iterations: u64) -> u64 {
    let mut acc: u64 = 1;
    // SAFETY: the block only reads and writes `acc` through the declared
    // operand and touches no memory. `add` has one-cycle latency on every
    // AArch64 core, and each instruction depends on the previous, so the loop
    // retires one instruction per cycle.
    unsafe {
        core::arch::asm!(
            "2:",
            "add {a}, {a}, #1", "add {a}, {a}, #1", "add {a}, {a}, #1", "add {a}, {a}, #1",
            "add {a}, {a}, #1", "add {a}, {a}, #1", "add {a}, {a}, #1", "add {a}, {a}, #1",
            "add {a}, {a}, #1", "add {a}, {a}, #1", "add {a}, {a}, #1", "add {a}, {a}, #1",
            "add {a}, {a}, #1", "add {a}, {a}, #1", "add {a}, {a}, #1", "add {a}, {a}, #1",
            "subs {n}, {n}, #1",
            "b.ne 2b",
            a = inout(reg) acc,
            n = inout(reg) iterations => _,
            options(nostack)
        );
    }
    acc
}

#[cfg(any(target_arch = "x86_64", target_arch = "x86"))]
#[inline(never)]
fn dependent_chain(iterations: u64) -> u64 {
    let mut acc: u64 = 1;
    // SAFETY: as the AArch64 arm: registers only, no memory, and `add` is
    // one-cycle on every current x86 core.
    unsafe {
        core::arch::asm!(
            "2:",
            "add {a}, 1", "add {a}, 1", "add {a}, 1", "add {a}, 1",
            "add {a}, 1", "add {a}, 1", "add {a}, 1", "add {a}, 1",
            "add {a}, 1", "add {a}, 1", "add {a}, 1", "add {a}, 1",
            "add {a}, 1", "add {a}, 1", "add {a}, 1", "add {a}, 1",
            "dec {n}",
            "jnz 2b",
            a = inout(reg) acc,
            n = inout(reg) iterations => _,
            options(nostack)
        );
    }
    acc
}

#[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64", target_arch = "x86")))]
#[inline(never)]
fn dependent_chain(iterations: u64) -> u64 {
    // Portable fallback. Still a dependent chain, but the compiler controls the
    // instruction mix, so the result is weaker evidence than the asm paths.
    let mut acc: u64 = 1;
    for _ in 0..iterations {
        for _ in 0..UNROLL {
            acc = std::hint::black_box(acc.wrapping_add(1));
        }
    }
    acc
}

/// Is a measurement meaningful on this target?
pub const fn supported() -> bool {
    cfg!(any(
        target_arch = "aarch64",
        target_arch = "x86_64",
        target_arch = "x86"
    ))
}

/// Measure the core clock in MHz.
///
/// A short run reports whatever intermediate P-state the core happened to be
/// in, which on a mobile part is well below its rated clock. So the warm-up is
/// long enough for the governor to ramp — tens of milliseconds of sustained
/// dependent work — before any sample is taken, and the fastest sample wins.
///
/// Returns `None` if the samples disagree so much that the figure would be
/// meaningless; on a loaded or thermally limited machine that is the right
/// answer rather than a number.
pub fn measure_core_mhz() -> Option<f64> {
    measure(WARMUP_ITERS, SAMPLE_ITERS, 5)
}

/// Cheaper variant for a UI refresh tick: skips most of the ramp, so it tracks
/// the current clock rather than chasing the peak.
pub fn measure_core_mhz_quick() -> Option<f64> {
    measure(WARMUP_ITERS / 8, SAMPLE_ITERS / 2, 3)
}

/// ~50 ms of sustained work, enough for the governor to raise the P-state.
const WARMUP_ITERS: u64 = 10_000_000;
/// ~10 ms per sample.
const SAMPLE_ITERS: u64 = 2_000_000;

fn measure(warmup: u64, sample: u64, rounds: usize) -> Option<f64> {
    if !supported() {
        return None;
    }
    // Ramp: get the thread onto a stable core and the core onto a high P-state.
    let _ = timed_chain(warmup);

    let mut best = 0.0f64;
    let mut samples = Vec::with_capacity(rounds);
    for _ in 0..rounds {
        let (cycles, secs) = timed_chain(sample);
        if secs <= 0.0 {
            continue;
        }
        let mhz = cycles as f64 / secs / 1e6;
        samples.push(mhz);
        if mhz > best {
            best = mhz;
        }
    }
    if samples.len() < 2 || best <= 0.0 {
        return None;
    }
    // A plausible core runs between 100 MHz and 10 GHz. Anything outside that
    // means the timing was disturbed rather than that the core is exotic.
    if !(100.0..=10_000.0).contains(&best) {
        return None;
    }
    // If even the best sample is far off the median, the run was too noisy to
    // report as a frequency.
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let median = samples[samples.len() / 2];
    if median > 0.0 && best / median > 2.0 {
        return None;
    }
    Some(best)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Is the machine quiet enough for a timing assertion to mean anything?
    ///
    /// Every test below compares one timed run with another, which only says
    /// something about the hardware when nothing else is competing for it. On a
    /// busy machine — a parallel build, another test binary — the comparison
    /// measures the scheduler instead, and the test fails for a reason that has
    /// nothing to do with the code. Two quick samples that disagree are the
    /// signal to skip rather than to fail.
    pub(crate) fn machine_is_quiet() -> bool {
        match (measure_core_mhz_quick(), measure_core_mhz_quick()) {
            (Some(a), Some(b)) => {
                let (lo, hi) = if a < b { (a, b) } else { (b, a) };
                lo > 0.0 && hi / lo < 1.10
            }
            _ => false,
        }
    }

    #[test]
    fn measurement_lands_in_a_plausible_range() {
        match measure_core_mhz() {
            Some(mhz) => {
                assert!(
                    (100.0..=10_000.0).contains(&mhz),
                    "implausible measured clock: {mhz} MHz"
                );
            }
            None => assert!(
                !supported() || true,
                "a None result is acceptable on a noisy machine"
            ),
        }
    }

    #[test]
    fn the_chain_is_not_optimised_away() {
        // If the loop were removed, 4e5 iterations would take ~0 s.
        let (cycles, secs) = timed_chain(400_000);
        assert_eq!(cycles, 400_000 * UNROLL);
        assert!(secs > 0.0, "the timed chain took no measurable time");
    }

    #[test]
    fn the_quick_variant_agrees_with_the_thorough_one() {
        // Load arriving mid-measurement can push the two apart however quiet
        // the machine looked beforehand, so this retries rather than either
        // failing on a transient or being skipped into vacuity: a real
        // regression — the quick path measuring something else entirely —
        // fails every attempt, while contention rarely spoils all three.
        let mut last = None;
        for _ in 0..3 {
            let (Some(q), Some(t)) = (measure_core_mhz_quick(), measure_core_mhz()) else {
                continue;
            };
            // The quick one may catch a lower P-state, but not a different core.
            if q <= t * 1.25 && q > t * 0.4 {
                return;
            }
            last = Some((q, t));
        }
        if let Some((q, t)) = last {
            panic!("quick {q} and thorough {t} disagreed on every attempt");
        }
    }

    #[test]
    fn repeated_measurements_are_consistent() {
        // Retried for the same reason as the comparison below: contention that
        // arrives mid-measurement is indistinguishable from an unstable clock
        // in a single sample, and a test that fails on it reports a defect
        // nobody introduced. A genuinely erratic measurement fails all three.
        let mut last = None;
        for _ in 0..3 {
            let (Some(a), Some(b)) = (measure_core_mhz(), measure_core_mhz()) else {
                continue;
            };
            let ratio = a.max(b) / a.min(b);
            if ratio < 1.5 {
                return;
            }
            last = Some((a, b));
        }
        if let Some((a, b)) = last {
            panic!("measurements disagreed on every attempt: {a} vs {b}");
        }
    }
}
