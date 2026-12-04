//! CPU benchmark and stress test.
//!
//! The shape follows CPU-Z's Bench tab — a single-thread score, a multi-thread
//! score, the ratio between them, and a separate stress mode — because that is
//! a genuinely useful decomposition: the ratio tells you what the extra cores
//! are actually worth on this machine, which a single number never does.
//!
//! The workload is CPU-Z's own, recovered from `cpuz_x64.exe` and ported in
//! [`crate::noise`]: a tiled render of fractal Brownian motion over 2D simplex
//! noise, scored with CPU-Z's formula of work units per millisecond over ten.
//! Read [`crate::noise`] before trusting a cross-platform comparison — the port
//! corresponds to CPU-Z's scalar implementation, not its AVX2 or AVX-512 ones,
//! and any score is a property of a compilation as much as of a processor.
//!
//! The kernel is fixed and deterministic: the same build does the same work per
//! iteration on every machine, so iterations per second is a meaningful
//! comparison between runs of this tool. It is not a model of any real
//! application, and no benchmark of this size is.
//!
//! A useful check that the numbers mean something: on a part with four
//! performance cores and six efficiency cores delivering roughly half the
//! throughput each, the multi-to-single ratio should land near 4 + 6/2 = 7.
//! An Apple M5 measures 7.3.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// CPU-Z divides work units per millisecond by ten to get a score. The divisor
/// is theirs, not a choice made here.
pub const SCALE: f64 = 10.0;

/// Identifies the workload a score was measured with.
///
/// A score only means something next to another score of the same workload, so
/// this is recorded with every kept run and two runs are only comparable when
/// it matches. CPU-Z has the same problem and solves it the same way, with the
/// version selector on its Bench tab. Change the kernel, change this.
pub const KERNEL_ID: &str = "cpuz-noise-scalar-1";

/// How long each scored phase runs. Long enough for the governor to settle on a
/// clock, short enough that the whole tab finishes in a few seconds.
pub const PHASE: Duration = Duration::from_secs(3);

/// Which part of a run is in progress.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Single,
    Multi,
    Stress,
}

impl Phase {
    pub fn label(self) -> &'static str {
        match self {
            Phase::Single => "CPU Single Thread",
            Phase::Multi => "CPU Multi Thread",
            Phase::Stress => "Stress CPU",
        }
    }
}

/// Reported as a run proceeds.
#[derive(Clone, Copy, Debug)]
pub struct Progress {
    pub phase: Phase,
    /// 0.0 to 1.0 through this phase. Stress has no end, so it cycles.
    pub fraction: f32,
    /// Score so far for the phase, in points.
    pub score: f64,
    pub elapsed: Duration,
}

/// A completed benchmark.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BenchResult {
    pub single: f64,
    pub multi: f64,
    /// Threads the multi-thread phase used.
    pub threads: usize,
    /// multi / single. On a hybrid part this lands well below the thread count,
    /// because the efficiency cores contribute less than the performance ones.
    pub ratio: f64,
}

impl BenchResult {
    /// How the ratio compares with a perfect linear scale.
    pub fn efficiency(&self) -> f64 {
        if self.threads == 0 {
            return 0.0;
        }
        self.ratio / self.threads as f64
    }
}

/// Put a benchmark worker on the fastest cores available, and at a consistent
/// priority between runs.
///
/// macOS offers no thread affinity on Apple Silicon, but the QoS class steers
/// placement: without this a worker takes the default class, and on a
/// heterogeneous part the scheduler is free to put the single-thread phase on
/// an efficiency core. The score would then describe whichever cluster the
/// scheduler happened to pick, and the multi-to-single ratio would be inflated
/// by comparing a many-P-core run against one E core.
#[cfg(target_os = "macos")]
fn set_worker_priority() {
    const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;
    extern "C" {
        fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: i32) -> i32;
    }
    // SAFETY: documented libSystem call that only alters the calling thread's
    // QoS class; the thread is one this module just spawned.
    unsafe {
        pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0);
    }
}

#[cfg(not(target_os = "macos"))]
fn set_worker_priority() {}

/// Whether a worker could be confined to one processor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pinning {
    /// Confined to the given logical processor.
    Pinned(usize),
    /// The platform has no working way to do it.
    Unsupported,
}

/// Confine this worker to one logical processor.
///
/// CPU-Z does this — its run method resolves `SetThreadGroupAffinity` and
/// applies a per-worker `GROUP_AFFINITY` — and it is why a single-thread run
/// there shows one core at 100% rather than load moving around. It also makes
/// a score steadier, since a migrated thread arrives on a cold cache.
///
/// Apple Silicon is the exception: `thread_policy_set` with
/// `THREAD_AFFINITY_POLICY` returns `KERN_NOT_SUPPORTED` there, and no other
/// interface takes its place. A single-thread run on that platform is still
/// exactly one thread — it simply moves between performance cores, which a
/// per-core utilisation display shows as load hopping rather than one core
/// pinned. That is the operating system, not the benchmark.
#[cfg(target_os = "linux")]
fn pin_worker(index: usize) -> Pinning {
    let cpus = default_threads().max(1);
    let cpu = index % cpus;
    // SAFETY: `set` is zeroed and sized by `size_of`, `CPU_SET` is given an
    // index below `CPU_SETSIZE` because `cpus` is the online count, and a pid
    // of 0 names the calling thread.
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        if cpu >= 8 * std::mem::size_of::<libc::cpu_set_t>() {
            return Pinning::Unsupported;
        }
        libc::CPU_SET(cpu, &mut set);
        if libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set) == 0 {
            Pinning::Pinned(cpu)
        } else {
            Pinning::Unsupported
        }
    }
}

#[cfg(windows)]
fn pin_worker(index: usize) -> Pinning {
    use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadAffinityMask};
    let cpus = default_threads().max(1).min(64);
    let cpu = index % cpus;
    // SAFETY: a pseudo-handle for the current thread and a mask with exactly
    // one bit set, below the 64 a single processor group holds.
    let prev = unsafe { SetThreadAffinityMask(GetCurrentThread(), 1usize << cpu) };
    if prev == 0 {
        Pinning::Unsupported
    } else {
        Pinning::Pinned(cpu)
    }
}

#[cfg(target_os = "macos")]
fn pin_worker(_index: usize) -> Pinning {
    // Left unattempted rather than attempted and ignored: the affinity policy
    // is refused outright on Apple Silicon, and on Intel Macs it is a
    // cache-sharing hint between threads rather than a binding to a processor,
    // so claiming either as pinning would overstate what happened.
    Pinning::Unsupported
}

#[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
fn pin_worker(_index: usize) -> Pinning {
    Pinning::Unsupported
}

/// Whether this platform can confine a benchmark worker to one processor.
pub fn pinning_supported() -> bool {
    cfg!(any(target_os = "linux", windows))
}

/// One unit of scored work: a full-width tile of the frame.
///
/// CPU-Z splits the frame into eight tile rows and hands each to a worker
/// through an APC, counting the pixels each one reports back. A worker here
/// cycles through the rows so a long run keeps covering the whole frame rather
/// than re-rendering one band of it.
#[inline(never)]
fn render_unit(row: u64) -> u64 {
    let y0 = ((row % 8) as i32) * crate::noise::TILE_H;
    crate::noise::render_tile(0, y0, crate::noise::FRAME_W, crate::noise::TILE_H)
}

/// Iterations per batch between clock checks. Large enough that the timing call
/// is noise, small enough that a cancel is honoured promptly.
/// Tiles between clock checks. One tile is already milliseconds of work, so a
/// single one is enough to keep a cancel prompt.
const BATCH: u64 = 1;

/// Run the kernel for `duration` on this thread.
///
/// Each batch is published to `total` as it completes rather than once at the
/// end, so a caller watching progress sees a score build up instead of zero
/// until the thread exits.
fn run_for(duration: Duration, seed: u64, stop: &Stop, total: &AtomicU64) -> Duration {
    let start = Instant::now();
    let mut done = 0u64;
    let mut sink = 0u64;
    loop {
        if stop.is_set() {
            break;
        }
        let pixels = render_unit(seed.wrapping_add(done));
        sink ^= pixels;
        done += BATCH;
        total.fetch_add(pixels, Ordering::Relaxed);
        if start.elapsed() >= duration {
            break;
        }
    }
    std::hint::black_box(sink);
    start.elapsed()
}

/// CPU-Z's score: work units per millisecond, over ten.
fn score_of(work: u64, elapsed: Duration) -> f64 {
    crate::noise::score(work, elapsed.as_secs_f64() * 1000.0)
}

/// How many threads a multi-thread run should use by default.
pub fn default_threads() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
}

/// Run one scored phase.
///
/// `threads` of 1 is the single-thread score. Progress is reported through
/// `on_progress`; returning `false` from it cancels, and the partial score for
/// the elapsed time is returned.
pub fn run_phase(
    phase: Phase,
    threads: usize,
    duration: Duration,
    stop: &Arc<AtomicBool>,
    on_progress: &mut dyn FnMut(Progress) -> bool,
) -> f64 {
    let threads = threads.max(1);
    let total = Arc::new(AtomicU64::new(0));
    let start = Instant::now();
    let local_stop = Arc::new(AtomicBool::new(false));

    let workers: Vec<_> = (0..threads)
        .map(|i| {
            let total = Arc::clone(&total);
            let stop = Arc::clone(stop);
            let local_stop = Arc::clone(&local_stop);
            std::thread::spawn(move || {
                set_worker_priority();
                let _pinned = pin_worker(i);
                // Each worker checks both the caller's stop flag and the local
                // one, so a cancel reaches every thread without waiting for the
                // duration to expire.
                let stop = Stop {
                    caller: stop,
                    phase: local_stop,
                };
                run_for(duration, 0x1234_5678 ^ (i as u64), &stop, &total);
            })
        })
        .collect();

    // Poll for progress while the workers run.
    while !workers.iter().all(|w| w.is_finished()) {
        let elapsed = start.elapsed();
        let fraction = (elapsed.as_secs_f32() / duration.as_secs_f32()).min(1.0);
        let so_far = score_of(
            total.load(Ordering::Relaxed),
            elapsed.max(Duration::from_millis(1)),
        );
        if !on_progress(Progress {
            phase,
            fraction,
            score: so_far,
            elapsed,
        }) {
            stop.store(true, Ordering::Relaxed);
            local_stop.store(true, Ordering::Relaxed);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    for w in workers {
        let _ = w.join();
    }

    let elapsed = start.elapsed();
    let iterations = total.load(Ordering::Relaxed);
    // Per-thread rate times thread count is the throughput; dividing the total
    // by wall time already does that, because every thread ran the same span.
    score_of(iterations, elapsed)
}

/// The caller's cancel flag and this phase's own, as one condition.
///
/// A phase needs both: the caller cancels the whole run, while the phase sets
/// its own flag to bring its workers down when the duration has elapsed or a
/// progress callback refused. Checking one would leave the other ignored.
struct Stop {
    caller: Arc<AtomicBool>,
    phase: Arc<AtomicBool>,
}

impl Stop {
    fn is_set(&self) -> bool {
        self.caller.load(Ordering::Relaxed) || self.phase.load(Ordering::Relaxed)
    }
}

/// Run both scored phases.
pub fn run(
    threads: usize,
    duration: Duration,
    stop: &Arc<AtomicBool>,
    on_progress: &mut dyn FnMut(Progress) -> bool,
) -> BenchResult {
    let single = run_phase(Phase::Single, 1, duration, stop, on_progress);
    let multi = if stop.load(Ordering::Relaxed) {
        0.0
    } else {
        run_phase(Phase::Multi, threads, duration, stop, on_progress)
    };
    BenchResult {
        single,
        multi,
        threads,
        ratio: if single > 0.0 { multi / single } else { 0.0 },
    }
}

/// Load every thread until cancelled.
///
/// Unlike the scored phases this has no end and no score: it exists to hold the
/// machine at full load so the clocks, temperature and throttling behaviour can
/// be watched on the other tabs.
pub fn stress(
    threads: usize,
    stop: &Arc<AtomicBool>,
    on_progress: &mut dyn FnMut(Progress) -> bool,
) {
    let threads = threads.max(1);
    let start = Instant::now();
    let workers: Vec<_> = (0..threads)
        .map(|i| {
            let stop = Arc::clone(stop);
            std::thread::spawn(move || {
                set_worker_priority();
                let _pinned = pin_worker(i);
                let mut sink = 0u64;
                let mut n = i as u64;
                while !stop.load(Ordering::Relaxed) {
                    sink ^= render_unit(n);
                    n = n.wrapping_add(1);
                }
                std::hint::black_box(sink);
            })
        })
        .collect();

    while !workers.iter().all(|w| w.is_finished()) {
        let elapsed = start.elapsed();
        // No completion to report, so the bar sweeps to show it is still going.
        let fraction = (elapsed.as_secs_f32() % 2.0) / 2.0;
        if !on_progress(Progress {
            phase: Phase::Stress,
            fraction,
            score: 0.0,
            elapsed,
        }) {
            stop.store(true, Ordering::Relaxed);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    for w in workers {
        let _ = w.join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn either_stop_flag_halts_the_workers() {
        let caller = Arc::new(AtomicBool::new(false));
        let phase = Arc::new(AtomicBool::new(false));
        let s = Stop {
            caller: Arc::clone(&caller),
            phase: Arc::clone(&phase),
        };
        assert!(!s.is_set());
        phase.store(true, Ordering::Relaxed);
        assert!(s.is_set(), "the phase's own flag must stop it");
        phase.store(false, Ordering::Relaxed);
        caller.store(true, Ordering::Relaxed);
        assert!(s.is_set(), "the caller's flag must stop it");
    }

    #[test]
    fn pinning_matches_what_the_platform_can_actually_do() {
        // Apple Silicon refuses THREAD_AFFINITY_POLICY outright, so claiming a
        // worker was pinned there would be a false statement about where the
        // work ran — and the reason a single-thread run shows load moving
        // between cores instead of one core at 100%.
        let p = pin_worker(0);
        if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            assert_eq!(p, Pinning::Unsupported);
            assert!(!pinning_supported());
        }
        if cfg!(any(target_os = "linux", windows)) {
            assert!(pinning_supported());
        }
        // Whatever the platform, asking twice gives the same answer.
        assert_eq!(p, pin_worker(0));
    }

    #[test]
    fn a_work_unit_is_a_full_width_tile() {
        let expect = (crate::noise::FRAME_W as u64) * (crate::noise::TILE_H as u64);
        assert_eq!(render_unit(0), expect);
        assert_eq!(render_unit(7), expect);
    }

    #[test]
    fn work_units_cycle_through_the_frame() {
        // Row 8 is row 0 again: a long run keeps covering the whole frame
        // rather than re-rendering one band of it.
        assert_eq!(render_unit(0), render_unit(8));
    }

    #[test]
    fn the_score_is_cpuz_formula() {
        // 8 tiles of the frame is one frame; at one frame per 100 ms that is
        // 1024*1024 pixels / 100 ms / 10.
        let frame = 1024u64 * 1024;
        let want = (frame as f64 / 100.0) / 10.0;
        assert!((score_of(frame, Duration::from_millis(100)) - want).abs() < 1e-9);
    }

    #[test]
    fn a_short_run_produces_a_positive_score() {
        let stop = Arc::new(AtomicBool::new(false));
        let mut seen = 0;
        let score = run_phase(
            Phase::Single,
            1,
            Duration::from_millis(400),
            &stop,
            &mut |_p| {
                seen += 1;
                true
            },
        );
        assert!(score > 0.0, "single-thread score should be positive");
        assert!(seen > 0, "progress should be reported at least once");
    }

    #[test]
    fn progress_reports_a_running_score_not_zero() {
        // The counter has to be published per batch; if it is only written when
        // a worker exits, every progress callback sees zero and the bar and the
        // number disagree with each other for the whole run.
        //
        // The run asks for a long phase and cancels itself the moment it sees
        // a score, rather than guessing a duration: one unit is a whole tile
        // row, and an unoptimised build on a slow machine can take longer over
        // one of those than any wall-clock guess short enough to keep this
        // test quick.
        let stop = Arc::new(AtomicBool::new(false));
        let mut nonzero = 0;
        let _ = run_phase(Phase::Single, 1, Duration::from_secs(30), &stop, &mut |p| {
            if p.score > 0.0 {
                nonzero += 1;
            }
            nonzero == 0
        });
        assert!(nonzero > 0, "no progress callback carried a running score");
    }

    #[test]
    fn cancelling_stops_the_run_early() {
        let stop = Arc::new(AtomicBool::new(false));
        let start = Instant::now();
        // Ask for ten seconds but refuse at the first progress callback.
        let _ = run_phase(
            Phase::Single,
            1,
            Duration::from_secs(10),
            &stop,
            &mut |_p| false,
        );
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "cancel should cut a 10s phase short, took {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn more_threads_do_more_total_work() {
        // Only meaningful on an otherwise idle machine: with the cores already
        // busy, a multi-thread run cannot out-scale a single-thread one and the
        // assertion would be measuring the load, not the hardware.
        if default_threads() < 2 || !crate::clockmeas::tests::machine_is_quiet() {
            return;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let d = Duration::from_millis(250);
        let one = run_phase(Phase::Single, 1, d, &stop, &mut |_| true);
        let many = run_phase(Phase::Multi, default_threads(), d, &stop, &mut |_| true);
        assert!(
            many > one * 1.2,
            "multi ({many:.1}) should beat single ({one:.1}) by more than noise"
        );
    }

    #[test]
    fn efficiency_is_the_ratio_over_the_thread_count() {
        let r = BenchResult {
            single: 100.0,
            multi: 400.0,
            threads: 8,
            ratio: 4.0,
        };
        assert!((r.efficiency() - 0.5).abs() < 1e-9);
        let z = BenchResult {
            single: 0.0,
            multi: 0.0,
            threads: 0,
            ratio: 0.0,
        };
        assert_eq!(z.efficiency(), 0.0);
    }

    #[test]
    fn stress_runs_until_it_is_stopped() {
        let stop = Arc::new(AtomicBool::new(false));
        let start = Instant::now();
        let mut ticks = 0;
        stress(2, &stop, &mut |_p| {
            ticks += 1;
            ticks < 3
        });
        assert!(ticks >= 3);
        assert!(start.elapsed() < Duration::from_secs(5));
    }
}
