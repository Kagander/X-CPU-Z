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
//! performance cores and six efficiency cores, the multi-to-single ratio
//! should land well below the ten threads it ran on, because the efficiency
//! cores contribute less than the performance ones. An Apple M5 measures 5.9,
//! or 59% of linear, over four runs from an idle machine.
//!
//! Measure it from idle. Run back to back the ratio climbs past 6.2, because
//! the single-thread phase is then taken on a part still hot from the previous
//! run's all-core phase - the denominator sags rather than the numerator
//! rising.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Which CPU-Z benchmark a run measures.
///
/// A score only means something next to another score of the same workload, so
/// the version is recorded with every kept run and two runs are only comparable
/// when it matches. CPU-Z has the same problem and solves it the same way, with
/// the version selector on its Bench tab. See [`crate::noise::Version`] for
/// what distinguishes the versions inside CPU-Z itself.
pub use crate::noise::Version;

/// How long each scored phase runs.
///
/// CPU-Z's own figure, not a preference. Its two-phase bench driver passes the
/// literal `0x2710` - 10000 - as the duration argument to both scored phases,
/// and the run methods treat it as milliseconds, stopping at the first tile
/// boundary at or past it. The call sites are `cpuz_x64.exe` at 0x14034dc89
/// for the multi-thread phase and 0x14034dcfb for the single-thread one; the
/// gate they feed is `1000 * (now - start) / freq >= duration`.
///
/// It is also the steadier measurement. Interleaving three-second and
/// ten-second single-thread phases on an Apple M5, four of each so that drift
/// over the session could not favour either, gave a standard deviation of
/// 1.11% at three seconds against 0.49% at ten, and a spread of 2.80% against
/// 1.06%: the shorter phase is about twice as noisy. Measure this with the
/// release profile the app ships, not a default one - at `opt-level = 3` the
/// same kernel scores around 38% higher, so figures from another build say
/// nothing about this one.
///
/// What the longer phase does not do is lose a boost clock. The ten-second
/// mean came out slightly *higher*, by 0.7%, which is inside the scatter of
/// the three-second runs and is the direction a fixed startup cost spread over
/// a longer window would push it. A three-second score is unsteady, not
/// inflated.
pub const PHASE: Duration = Duration::from_secs(10);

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
    ///
    /// Nothing in the GUI reads this - its bar carries the score rather than
    /// the time, the same way CPU-Z's does. It is here for callers that want a
    /// progress indicator, and [`crate::bench`]'s example uses it to spot the
    /// end of a phase.
    pub fraction: f32,
    /// Score so far, in points: the work done since the phase began over the
    /// time it took, which is the same formula a finished phase is scored with.
    ///
    /// A stress run reports this too, and on the same scale - it renders the
    /// same tiles on the same number of threads. It is an average since the run
    /// began, not a current rate, so it settles rather than tracking a part
    /// that throttles. CPU-Z computes its own live figure the same way.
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
fn render_unit(kernel: Version, unit: u64) -> u64 {
    // CPU-Z walks a row index across the frame and advances a separate origin
    // counter only when that index wraps - `inc r15d` at 0x14031d172 for
    // version 17, `inc r14d` at 0x14031c080 for version 19, each guarded by
    // the wrap test immediately above it. The origin is handed to the row
    // kernel as both the x start and the y base, so a frame is rendered once
    // and the next frame is taken one unit along in both axes.
    //
    // Getting this wrong in either direction changes what is measured. Holding
    // the origin fixed renders the same pixels over and over, which is easier
    // than the original. Advancing it every item renders a frame that is
    // sheared rather than shifted, which is not what the original draws.
    let per_frame = kernel.items_per_frame();
    let index = (unit % per_frame) as i32;
    // Wrapped only to stay inside the range an f32 holds exactly; a ten-second
    // phase gets nowhere near it.
    let origin = ((unit / per_frame) % (1 << 20)) as i32;
    let rows = kernel.rows_per_item();
    let y0 = origin + index * rows;
    match kernel {
        Version::V19 => crate::noise::render_tile(origin, y0, crate::noise::FRAME_W, rows),
        Version::V17 => crate::noise_v17::render_tile(origin, y0, crate::noise::FRAME_W, rows),
    }
}

/// Tiles between clock checks. One tile is already milliseconds of work, so a
/// single one is enough to keep a cancel prompt.
const BATCH: u64 = 1;

/// Run the kernel for `duration` on this thread.
///
/// Each batch is published to `total` as it completes rather than once at the
/// end, so a caller watching progress sees a score build up instead of zero
/// until the thread exits.
fn run_for(
    kernel: Version,
    duration: Duration,
    seed: u64,
    stop: &Stop,
    total: &AtomicU64,
) -> Duration {
    let start = Instant::now();
    let mut done = 0u64;
    let mut sink = 0u64;
    loop {
        if stop.is_set() {
            break;
        }
        let pixels = render_unit(kernel, seed.wrapping_add(done));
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
fn score_of(kernel: Version, phase: Phase, work: u64, elapsed: Duration) -> f64 {
    let ms = elapsed.as_secs_f64() * 1000.0;
    match phase {
        // A stress run loads every thread, so it is scored as a multi-thread
        // phase; that is also what CPU-Z does with its own stress mode.
        Phase::Multi | Phase::Stress => crate::noise::score_multi(kernel, work, ms),
        Phase::Single => crate::noise::score_single(kernel, work, ms),
    }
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
    kernel: Version,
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
                // Each worker starts a frame apart so two of them never render
                // the same pixels either.
                run_for(
                    kernel,
                    duration,
                    (i as u64) * kernel.items_per_frame(),
                    &stop,
                    &total,
                );
            })
        })
        .collect();

    // Poll for progress while the workers run.
    while !workers.iter().all(|w| w.is_finished()) {
        let elapsed = start.elapsed();
        let fraction = (elapsed.as_secs_f32() / duration.as_secs_f32()).min(1.0);
        let so_far = score_of(
            kernel,
            phase,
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
    score_of(kernel, phase, iterations, elapsed)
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
    kernel: Version,
    threads: usize,
    duration: Duration,
    stop: &Arc<AtomicBool>,
    on_progress: &mut dyn FnMut(Progress) -> bool,
) -> BenchResult {
    let single = run_phase(kernel, Phase::Single, 1, duration, stop, on_progress);
    let multi = if stop.load(Ordering::Relaxed) {
        0.0
    } else {
        run_phase(kernel, Phase::Multi, threads, duration, stop, on_progress)
    };
    BenchResult {
        single,
        multi,
        threads,
        ratio: if single > 0.0 { multi / single } else { 0.0 },
    }
}

/// Load every thread until cancelled, reporting the score as it goes.
///
/// This is the multi-thread phase with no end: the same tiles, the same thread
/// count, the same accounting, run until the caller's flag is set. CPU-Z does
/// it the same way - its stress mode is the multi-thread run method called with
/// a duration of -1 so the elapsed check never fires - and it reports a score
/// throughout, from the same work-over-time figure, which is why this does too.
///
/// The number is therefore on the same scale as a multi-thread result and can
/// be read beside one. What it is not is a benchmark result: it is an average
/// over however long the run has been going, taken on a machine that has been
/// held at full load rather than one measured for a fixed span from rest. A
/// part that throttles will show it as a figure that climbs and then sags.
pub fn stress(
    kernel: Version,
    threads: usize,
    stop: &Arc<AtomicBool>,
    on_progress: &mut dyn FnMut(Progress) -> bool,
) {
    let threads = threads.max(1);
    let total = Arc::new(AtomicU64::new(0));
    let start = Instant::now();
    // A stress run has no duration of its own, so the phase flag that stops a
    // scored phase early is never raised here; only the caller's flag ends it.
    let never = Arc::new(AtomicBool::new(false));

    let workers: Vec<_> = (0..threads)
        .map(|i| {
            let total = Arc::clone(&total);
            let stop = Arc::clone(stop);
            let never = Arc::clone(&never);
            std::thread::spawn(move || {
                set_worker_priority();
                let _pinned = pin_worker(i);
                let stop = Stop {
                    caller: stop,
                    phase: never,
                };
                // The same worker loop the scored phases use, given a duration
                // it cannot reach. Counting the work was the only thing this
                // run was missing.
                run_for(
                    kernel,
                    Duration::MAX,
                    0x1234_5678 ^ (i as u64),
                    &stop,
                    &total,
                );
            })
        })
        .collect();

    while !workers.iter().all(|w| w.is_finished()) {
        let elapsed = start.elapsed();
        // There is no completion to report, so this sweeps rather than fills.
        let fraction = (elapsed.as_secs_f32() % 2.0) / 2.0;
        let score = score_of(
            kernel,
            Phase::Stress,
            total.load(Ordering::Relaxed),
            elapsed.max(Duration::from_millis(1)),
        );
        if !on_progress(Progress {
            phase: Phase::Stress,
            fraction,
            score,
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
    fn each_version_dispatches_the_work_item_cpuz_dispatches() {
        // Version 17 queues one row at a time, version 19 an eighth of the
        // frame. Same pixels either way, but the dispatch rate differs by a
        // factor of 128 and that is part of what is being measured.
        assert_eq!(Version::V17.rows_per_item(), 1);
        assert_eq!(Version::V19.rows_per_item(), crate::noise::FRAME_H / 8);
        assert_eq!(Version::V17.items_per_frame(), 1024);
        assert_eq!(Version::V19.items_per_frame(), 8);

        // Every version covers the whole frame and no more.
        for v in [Version::V17, Version::V19] {
            assert_eq!(
                v.items_per_frame() * v.rows_per_item() as u64,
                crate::noise::FRAME_H as u64
            );
        }
    }

    #[test]
    fn the_origin_advances_once_a_frame_not_once_an_item() {
        // CPU-Z only bumps its origin counter when the row index wraps. A
        // frame therefore renders at one origin throughout; the next frame is
        // taken one unit along. Advancing per item would shear the frame, and
        // never advancing would re-render the same pixels for ten seconds.
        let rows = |v: Version, unit: u64| {
            let per_frame = v.items_per_frame();
            let origin = (unit / per_frame) as i32;
            (
                origin,
                origin + (unit % per_frame) as i32 * v.rows_per_item(),
            )
        };

        // Across one frame of version 17 the origin holds and y walks.
        assert_eq!(rows(Version::V17, 0), (0, 0));
        assert_eq!(rows(Version::V17, 1), (0, 1));
        assert_eq!(rows(Version::V17, 1023), (0, 1023));
        // The next item starts the next frame, one along in both axes.
        assert_eq!(rows(Version::V17, 1024), (1, 1));

        // Version 19 does the same eight items at a time.
        assert_eq!(rows(Version::V19, 0), (0, 0));
        assert_eq!(rows(Version::V19, 1), (0, 128));
        assert_eq!(rows(Version::V19, 7), (0, 896));
        assert_eq!(rows(Version::V19, 8), (1, 1));
    }

    #[test]
    fn a_work_unit_is_a_full_width_tile() {
        let expect = (crate::noise::FRAME_W as u64) * (crate::noise::TILE_H as u64);
        assert_eq!(render_unit(Version::V19, 0), expect);
        assert_eq!(render_unit(Version::V19, 7), expect);
    }

    #[test]
    fn work_units_cycle_through_the_frame() {
        // Row 8 is row 0 again: a long run keeps covering the whole frame
        // rather than re-rendering one band of it.
        assert_eq!(render_unit(Version::V19, 0), render_unit(Version::V19, 8));
    }

    #[test]
    fn the_score_is_cpuz_formula() {
        // 8 tiles of the frame is one frame; at one frame per 100 ms that is
        // 1024*1024 pixels / 100 ms / 10.
        //
        // The tolerance is a float's worth, not a rounding allowance: CPU-Z
        // computes and stores this as an f32 and prints it to one decimal, so
        // the port does the arithmetic in f32 too. Asking for f64 agreement
        // would be asking the port to differ from the thing it reproduces.
        let frame = 1024u64 * 1024;
        let want = (frame as f64 / 100.0) / 10.0;
        let got = score_of(
            Version::V19,
            Phase::Single,
            frame,
            Duration::from_millis(100),
        );
        assert!(
            (got - want).abs() < want * f32::EPSILON as f64,
            "{got} is not {want} to f32 precision"
        );
        // And what the user sees is identical, which is the claim that matters.
        assert_eq!(format!("{got:.1}"), format!("{want:.1}"));
    }

    #[test]
    fn a_short_run_produces_a_positive_score() {
        let stop = Arc::new(AtomicBool::new(false));
        let mut seen = 0;
        let score = run_phase(
            Version::V19,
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
        let _ = run_phase(
            Version::V19,
            Phase::Single,
            1,
            Duration::from_secs(30),
            &stop,
            &mut |p| {
                if p.score > 0.0 {
                    nonzero += 1;
                }
                nonzero == 0
            },
        );
        assert!(nonzero > 0, "no progress callback carried a running score");
    }

    #[test]
    fn cancelling_stops_the_run_early() {
        let stop = Arc::new(AtomicBool::new(false));
        let start = Instant::now();
        // Ask for ten seconds but refuse at the first progress callback.
        let _ = run_phase(
            Version::V19,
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
        let one = run_phase(Version::V19, Phase::Single, 1, d, &stop, &mut |_| true);
        let many = run_phase(
            Version::V19,
            Phase::Multi,
            default_threads(),
            d,
            &stop,
            &mut |_| true,
        );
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
        stress(Version::V19, 2, &stop, &mut |_p| {
            ticks += 1;
            ticks < 3
        });
        assert!(ticks >= 3);
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_stress_run_reports_a_score_while_it_runs() {
        // The bug this guards: stress used to render tiles and throw away the
        // count, so every Progress it emitted carried a score of zero and the
        // tab had nothing to show. Stop on the first real reading rather than
        // after a fixed time, because one tile on a debug build is slow enough
        // that any guess would be flaky.
        let stop = Arc::new(AtomicBool::new(false));
        let start = Instant::now();
        let mut seen = 0.0;
        stress(Version::V19, 2, &stop, &mut |p| {
            assert_eq!(p.phase, Phase::Stress);
            seen = p.score;
            seen == 0.0
        });
        assert!(seen > 0.0, "a stress run reported no score at all");
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "stress did not stop when the callback refused"
        );
    }

    #[test]
    fn the_scored_phase_duration_is_the_one_cpuz_uses() {
        // 0x2710 ms, read out of CPU-Z's bench driver; see the const's docs.
        // Pinned because it is a recovered figure, not a tuning knob: changing
        // it silently would make the scores a different measurement from the
        // one the documentation describes.
        assert_eq!(PHASE, Duration::from_millis(0x2710));
    }
}
