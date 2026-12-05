//! The Bench tab: CPU-Z's bench dialog over this project's own engine.
//!
//! The arrangement is dialog 280's — a single-thread group and a multi-thread
//! group, each with a bar for this processor and one for a reference, the ratio
//! between them, and the two buttons. What is behind it is not CPU-Z's: the
//! scores come from [`xcpuz_core::bench`], whose scale is its own, and the
//! reference is a run the user has made in this session rather than a figure
//! from a database. CPU-Z's reference list is a set of submitted results we do
//! not have and cannot approximate; a number invented to fill the bar would be
//! the one thing this program does not do.
//!
//! The run happens on its own thread and reports through a channel, so a
//! six-second benchmark never blocks a repaint, and the Cancel the buttons turn
//! into sets the stop flag the engine polls.
//!
//! Completed runs are kept between launches by [`crate::history`], which is
//! what makes the reference useful on the second day. A kept run is still a run
//! somebody made, and the drop-down says which machine and which build made it:
//! a stored score presented as this machine's would be the same fabrication as
//! an invented one.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;

use egui::Context;
use xcpuz_core::bench::{self, BenchResult, Phase, Progress, Version};

use crate::history::{History, Machine, SavedRun};
use crate::skin::Dlg;

/// Which button started the work in flight.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Bench,
    Stress,
}

enum Msg {
    Progress(Progress),
    Done(BenchResult),
    /// The run ended with no result to keep: cancelled, or a stress run, which
    /// reports a score throughout but never produces one to store.
    Ended,
}

// --------------------------------------------------------------- formatting

/// A score, at the width the boxes allow.
///
/// Points are a rate divided by [`bench::SCALE`], so they run from the tens to
/// the thousands; a decimal is worth having at the low end and is noise at the
/// high end.
pub fn fmt_score(v: f64) -> String {
    if v >= 100.0 {
        format!("{v:.0}")
    } else {
        format!("{v:.1}")
    }
}

/// The multi-thread ratio, as CPU-Z writes it.
pub fn fmt_ratio(v: f64) -> String {
    format!("x {v:.2}")
}

/// How full the two bars of one group are.
///
/// Both bars share a scale, because two lengths only mean anything against the
/// same one, and the larger of the two fills its bar. A score with nothing to
/// compare against fills its own bar completely: a bar alone says nothing about
/// magnitude, and leaving it half full would imply it did.
/// The hover for the thread-count control.
///
/// Says where the work runs as well as how much of it there is, because on a
/// platform that cannot pin a thread the two look different in a per-core
/// utilisation display than a reader expects.
fn threads_help() -> String {
    let base = "How many threads the multi-thread phase and the stress test use. The \
                single-thread phase always uses one.";
    if xcpuz_core::bench::pinning_supported() {
        format!("{base} Each worker is confined to one logical processor, as CPU-Z does.")
    } else {
        format!(
            "{base} This platform has no working thread affinity — macOS refuses it outright on \
             Apple Silicon — so the one thread is free to move between performance cores. A \
             per-core display therefore shows the load hopping rather than one core at 100%, \
             even though exactly one thread is running. CPU-Z pins its workers on Windows, which \
             is why it looks different there."
        )
    }
}

/// Where a score sits on CPU-Z's absolute bar scale.
///
/// The full scale belongs to the benchmark version, so the same score draws a
/// different bar under version 17 than under version 19.
pub fn bar_fraction(kernel: Version, score: f64) -> f32 {
    (score / kernel.bar_full_scale()).clamp(0.0, 1.0) as f32
}

pub fn bar_pair(
    kernel: Version,
    this: Option<f64>,
    reference: Option<f64>,
) -> (Option<f32>, Option<f32>) {
    // An absolute scale, as CPU-Z uses: its bar position is
    // `score * 100 / full_scale`, with the full scale fixed by the benchmark
    // version rather than by what else is on screen. Scaling the pair against
    // each other instead made the larger of any two runs fill the bar
    // completely, so two near-identical runs both sat at 100% and the bars said
    // nothing about how fast the machine actually is.
    (
        this.map(|s| bar_fraction(kernel, s)),
        reference.map(|s| bar_fraction(kernel, s)),
    )
}

/// Which run the comparison bars use as their reference.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pick {
    /// A run made in this session, by position in its result list.
    Session(usize),
    /// A run loaded from the store at startup, by position in that list.
    Stored(usize),
}

/// Which completed run the comparison bars use.
///
/// The user's pick wins while it still names a run other than the newest of
/// this session. Failing that the newest run is compared with the one before
/// it, which is what "run it again and see" means — comparing a run with itself
/// would draw two identical bars and call one of them a reference — and failing
/// that with the newest stored run this build measured on this machine, which
/// is also what the tab shows before anything has been run at all.
///
/// A stored run from another machine or another build is never chosen here. It
/// is in the list and it is labelled, and it becomes the reference when somebody
/// picks it: a comparison nobody asked for should not quietly cross machines.
pub fn resolve_pick(
    session: usize,
    stored: &[SavedRun],
    machine: &Machine,
    kernel: Version,
    pinned: Option<Pick>,
) -> Option<Pick> {
    let latest = session.checked_sub(1);
    match pinned {
        Some(Pick::Session(i)) if i < session && Some(i) != latest => {
            return Some(Pick::Session(i))
        }
        Some(Pick::Stored(i)) if i < stored.len() => return Some(Pick::Stored(i)),
        _ => {}
    }
    if let Some(previous) = latest.and_then(|l| l.checked_sub(1)) {
        return Some(Pick::Session(previous));
    }
    stored
        .iter()
        .enumerate()
        .rev()
        .find(|(_, r)| r.is_comparable(machine, kernel))
        .map(|(i, _)| Pick::Stored(i))
}

/// How this score stands against the reference.
pub fn compare_note(this: f64, reference: f64) -> String {
    if reference <= 0.0 || this <= 0.0 {
        return String::new();
    }
    let pct = (this / reference - 1.0) * 100.0;
    if pct.abs() < 0.05 {
        "the same as the reference".to_string()
    } else if pct > 0.0 {
        format!("{pct:.1}% faster than the reference")
    } else {
        format!("{:.1}% slower than the reference", -pct)
    }
}

/// How a run of this session is named in the reference drop-down.
pub fn run_label(i: usize, r: &BenchResult) -> String {
    format!(
        "Run {} \u{b7} {} threads \u{b7} {} / {}",
        i + 1,
        r.threads,
        fmt_score(r.single),
        fmt_score(r.multi)
    )
}

/// How a stored run is named there.
///
/// It leads with whatever tells it apart from a run made here — the machine,
/// when that is not this one, and the build, when that is not this build —
/// because the drop-down truncates what does not fit, and the part that has to
/// reach the reader is the part that says whose score it is.
pub fn stored_label(r: &SavedRun, machine: &Machine, kernel: Version) -> String {
    let mut who = if r.is_machine(machine) {
        "Saved".to_string()
    } else {
        r.machine.describe()
    };
    if let Some(why) = scale_caveat(r, kernel) {
        who.push_str(&format!(" \u{b7} {why}"));
    }
    format!(
        "{who} \u{b7} {} threads \u{b7} {} / {}",
        r.result.threads,
        fmt_score(r.result.single),
        fmt_score(r.result.multi)
    )
}

/// What the reference bar has to say about a stored run beside its score, or
/// `None` when it was measured here by this build and there is nothing to
/// qualify.
pub fn stored_caveat(r: &SavedRun, machine: &Machine, kernel: Version) -> Option<String> {
    match (r.is_machine(machine), scale_caveat(r, kernel)) {
        (true, None) => None,
        (false, None) => Some(r.machine.describe()),
        (true, Some(why)) => Some(why),
        (false, Some(why)) => Some(format!("{} \u{b7} {why}", r.machine.describe())),
    }
}

/// Why a stored run is not on the same scale as one measured now, if it is not.
///
/// Two different reasons get two different words. A run from another build of
/// this program is qualified by that build's version; a run from CPU-Z's other
/// benchmark is qualified by the benchmark, because the build has nothing to do
/// with it and saying "ver 0.1.2" there would name the wrong difference.
fn scale_caveat(r: &SavedRun, kernel: Version) -> Option<String> {
    if !r.is_this_kernel(kernel) {
        return Some(match r.kernel_version() {
            Some(v) => v.label().to_string(),
            None => "another workload".to_string(),
        });
    }
    (!r.is_this_build(kernel)).then(|| format!("ver {}", r.version))
}

/// The "This Processor" line under the buttons.
pub fn result_line(r: &BenchResult) -> String {
    format!(
        "Single {}  \u{b7}  Multi {}  \u{b7}  {}",
        fmt_score(r.single),
        fmt_score(r.multi),
        fmt_ratio(r.ratio)
    )
}

/// The same line while a run is still going.
pub fn running_line(p: &Progress) -> String {
    format!(
        "{} \u{2026} {} ({:.1} s)",
        p.phase.label(),
        fmt_score(p.score),
        p.elapsed.as_secs_f64()
    )
}

/// How the Benchmark selector names one of CPU-Z's benchmark versions.
///
/// The version alone, spelled as CPU-Z spells it in its own selector. Naming
/// the kernel beside it said nothing a reader could act on - every entry is
/// the same kernel - and made the one thing that does vary harder to see.
pub fn workload_label(kernel: Version) -> String {
    kernel.label().to_string()
}

/// What picking a different benchmark version does.
pub fn workload_help(kernel: Version) -> String {
    format!(
        "{}\n\nCPU-Z's benchmark versions are different workloads, not different \
         instruction sets, so their scores are not comparable and a run kept under one \
         is never compared against another. Scores here are on {}'s scale.\n\n{SCALE_NOTE}",
        kernel.label(),
        kernel.label()
    )
}

/// Elapsed time for a run with no end, at a width that does not grow.
///
/// Seconds alone would be fine for a scored phase and wrong here: a stress run
/// is meant to be left going, and four digits of seconds would push the rest of
/// the line out of the box it is drawn in.
pub fn fmt_elapsed(d: std::time::Duration) -> String {
    let secs = d.as_secs();
    format!("{}:{:02}", secs / 60, secs % 60)
}

/// The "This Processor" line during a stress run.
pub fn stress_line(p: &Progress, threads: usize) -> String {
    format!(
        "Stress {} \u{2026} {} on {threads} threads",
        fmt_elapsed(p.elapsed),
        fmt_score(p.score),
    )
}

/// What the figure on screen during a stress run is.
///
/// It needs saying because the number sits on the multi-thread bar, where a
/// benchmark result normally sits, and the two are not the same measurement.
pub const STRESS_RUNNING_HELP: &str =
    "The multi-thread score, averaged since the stress run began, on the same scale as a \
     benchmark result. It is not one: a benchmark measures a fixed span from rest, while \
     this is a machine held at full load, so a part that throttles will show a figure that \
     climbs and then sags. CPU-Z reports its stress run the same way.";

/// What the scores are and are not. CPU-Z's numbers come from a different
/// workload and a different scale, and two numbers in the same units that mean
/// different things are worse than no number at all.
pub const SCALE_NOTE: &str =
    "CPU-Z's workload on CPU-Z's scale. Compare only against its non-AVX benchmark.";

const SCALE_HELP: &str = "The workload is CPU-Z's own: a tiled render of fractal Brownian \
                          motion over 2D simplex noise, ported from cpuz_x64.exe, scored with \
                          CPU-Z's formula of pixels per millisecond over ten. Two things bound \
                          what a comparison means. CPU-Z ships scalar, AVX2 and AVX-512 \
                          implementations and this is the scalar one, so only its non-AVX \
                          benchmark version compares; and a score measures a compilation as well \
                          as a processor, so part of any gap between platforms is the compiler \
                          and the instruction set rather than the chip. That is the same basis on \
                          which Cinebench and Geekbench compare across instruction sets.";

const REFERENCE_HELP: &str = "CPU-Z compares against a database of submitted results. There is no \
                              such database here, and inventing reference scores would be \
                              fabricating data, so the reference is a run somebody actually made: \
                              one from this session, or one kept from an earlier one. A kept run \
                              names the machine it was measured on when that is not this machine, \
                              and the build when that is not this build.";

const OTHER_BUILD_HELP: &str = "This reference was measured by another build of X-CPU-Z. A score \
                                depends on how the kernel was compiled, so the two \
                                numbers are not on one scale and no percentage between them is \
                                shown. Run the benchmark again to get a reference this build \
                                measured.";

const NO_REFERENCE_HELP: &str = "Nothing to compare against yet: run the benchmark again, and the \
                                 earlier run becomes the reference. Completed runs are kept \
                                 between launches, so the second run of a later session has one \
                                 waiting.";

/// What the two bars of one group show.
#[derive(Debug, PartialEq)]
pub struct Bars {
    pub this: Option<f32>,
    pub this_caption: String,
    pub reference: Option<f32>,
    pub reference_caption: String,
    /// The reference bar's hover, which is where a stored run's machine and
    /// build are spelled out in full.
    pub reference_tip: String,
}

/// The reference the bars are drawn against, resolved.
#[derive(Debug)]
struct Chosen {
    single: f64,
    multi: f64,
    /// What the drop-down shows for it.
    label: String,
    /// What the reference bar adds beside its score.
    caveat: Option<String>,
    /// Whether its scores are on the same scale as one measured now, which is
    /// what decides whether a percentage between them means anything.
    same_scale: bool,
    /// How many threads its multi-thread phase used. A percentage between two
    /// multi-thread scores measured on different thread counts is a comparison
    /// of two different experiments, so it is withheld rather than shown
    /// without that qualification.
    threads: usize,
}

impl Chosen {
    fn score(&self, phase: Phase) -> f64 {
        if phase == Phase::Single {
            self.single
        } else {
            self.multi
        }
    }
}

// -------------------------------------------------------------------- state

pub struct Bench {
    rx: Option<Receiver<Msg>>,
    stop: Arc<AtomicBool>,
    running: Option<Kind>,
    /// Which CPU-Z benchmark is selected. CPU-Z's own Bench tab has this
    /// selector because the versions are different workloads, not different
    /// instruction sets, so every run and every stored record carries it.
    kernel: Version,
    live: Option<Progress>,
    /// The single-thread score reported at the end of the single-thread phase.
    ///
    /// `bench::run` only returns both scores together, so without this the
    /// single-thread bar would sit empty for the whole time the multi-thread
    /// phase runs, having just measured a score.
    provisional_single: Option<f64>,
    results: Vec<BenchResult>,
    pinned: Option<Pick>,
    /// Runs kept from earlier sessions, and where this session's go.
    history: History,
    /// The machine the report names, so a run is recorded with the hardware it
    /// was measured on rather than with an assumption about it.
    machine: Machine,
    threads: usize,
    show_reference: bool,
    /// Why there is no run, when the reason is this program rather than the user.
    error: Option<String>,
    /// Whether the environment-driven run has already been offered.
    autostarted: bool,
}

impl Default for Bench {
    /// A tab with no store behind it.
    ///
    /// Deliberately not the one the program uses: a default that read the real
    /// configuration directory would make every test that lays this tab out
    /// touch — and on a completed run, write to — the user's own kept runs.
    fn default() -> Self {
        Self {
            rx: None,
            stop: Arc::new(AtomicBool::new(false)),
            running: None,
            // CPU-Z's own default selection, so a fresh run here and a fresh
            // run there measure the same thing without anyone changing a
            // setting. Runs kept by earlier builds of this program were
            // version 19, and are labelled as such rather than compared
            // against this.
            kernel: Version::V17,
            live: None,
            provisional_single: None,
            results: Vec::new(),
            pinned: None,
            history: History::detached(),
            machine: Machine::default(),
            threads: bench::default_threads(),
            show_reference: true,
            error: None,
            autostarted: false,
        }
    }
}

impl Drop for Bench {
    /// A stress run holds every core until its flag is set. Closing the window
    /// is as good a cancel as pressing the button.
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl Bench {
    /// The tab with the store it keeps its runs in.
    pub fn with_history(history: History) -> Self {
        // Assigned rather than built with struct-update syntax, which cannot
        // move out of a type that implements `Drop`.
        let mut bench = Self::default();
        bench.history = history;
        bench
    }

    /// Tell the tab which machine it is running on.
    ///
    /// Called every frame from the app rather than read here, because a run can
    /// finish on a frame that is drawing another tab, and the machine is what
    /// the record of that run is about.
    pub fn set_machine(&mut self, machine: Machine) {
        self.machine = machine;
    }

    fn pick(&self) -> Option<Pick> {
        resolve_pick(
            self.results.len(),
            self.history.stored(),
            &self.machine,
            self.kernel,
            self.pinned,
        )
    }

    /// The reference, with whatever has to be said about where it came from.
    fn chosen(&self) -> Option<Chosen> {
        match self.pick()? {
            Pick::Session(i) => {
                let r = self.results.get(i)?;
                Some(Chosen {
                    single: r.single,
                    multi: r.multi,
                    label: run_label(i, r),
                    caveat: None,
                    same_scale: true,
                    threads: r.threads,
                })
            }
            Pick::Stored(i) => {
                let r = self.history.stored().get(i)?;
                Some(Chosen {
                    single: r.result.single,
                    multi: r.result.multi,
                    label: stored_label(r, &self.machine, self.kernel),
                    caveat: stored_caveat(r, &self.machine, self.kernel),
                    same_scale: r.is_this_build(self.kernel),
                    threads: r.result.threads,
                })
            }
        }
    }

    /// The drop-down's hover, with whatever the store has to report.
    fn reference_help(&self) -> String {
        match self.history.problem() {
            Some(p) => format!("{REFERENCE_HELP}\n\n{p}"),
            None => REFERENCE_HELP.to_string(),
        }
    }

    /// Act on one message from the worker.
    fn handle(&mut self, msg: Msg) {
        match msg {
            Msg::Progress(p) => {
                if p.phase == Phase::Single {
                    self.provisional_single = Some(p.score);
                }
                self.live = Some(p);
            }
            // Only a completed scored run produces one of these, so this is
            // the one path that keeps anything. A stress run reports a score
            // throughout and still ends with `Ended`, which keeps nothing.
            Msg::Done(r) => {
                self.results.push(r);
                self.record(r);
                self.finish();
            }
            Msg::Ended => self.finish(),
        }
    }

    /// Drain the worker's messages. Called once per frame.
    pub fn poll(&mut self) {
        loop {
            let Some(rx) = self.rx.as_ref() else { return };
            match rx.try_recv() {
                Ok(msg) => self.handle(msg),
                Err(TryRecvError::Empty) => return,
                // The worker is gone and said nothing more: whatever it was
                // doing, it is not doing it now.
                Err(TryRecvError::Disconnected) => self.finish(),
            }
        }
    }

    fn finish(&mut self) {
        self.rx = None;
        self.running = None;
        self.live = None;
        self.provisional_single = None;
    }

    /// Keep a completed run for the next launch.
    fn record(&mut self, r: BenchResult) {
        let displaced = self.history.push(SavedRun::measured_here(
            self.machine.clone(),
            r,
            self.kernel,
        ));
        if displaced > 0 {
            // Stored runs are picked by position and the cap has just moved
            // them along. A pin that kept its number would silently point at a
            // different run than the one that was chosen.
            self.pinned = match self.pinned {
                Some(Pick::Stored(i)) => i.checked_sub(displaced).map(Pick::Stored),
                other => other,
            };
        }
    }

    /// Start a run without a click, from `XCPUZ_BENCH=bench|stress`.
    ///
    /// Exists so a screenshot or a smoke test can exercise the tab on a machine
    /// with no one at the keyboard; an unrecognised value starts nothing.
    pub fn autostart(&mut self, ctx: &Context) {
        // A one-shot latch, not "are there results yet": this is called every
        // frame the tab is drawn, a cancelled run leaves no result behind, and
        // a stress run never produces one at all. Either would restart here on
        // the next frame, and Cancel could never win.
        if self.autostarted {
            return;
        }
        self.autostarted = true;
        if self.running.is_some() {
            return;
        }
        match std::env::var("XCPUZ_BENCH").as_deref().map(str::trim) {
            Ok("bench") | Ok("1") => self.start(Kind::Bench, ctx),
            Ok("stress") => self.start(Kind::Stress, ctx),
            _ => {}
        }
    }

    fn start(&mut self, kind: Kind, ctx: &Context) {
        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        // Three handles on one flag: the engine polls it, the progress callback
        // reads it to decide whether to go on, and the Cancel button sets it.
        let flag = Arc::clone(&stop);
        let cancel = Arc::clone(&stop);
        let threads = self.threads;
        // Captured at the click: changing the selector mid-run would otherwise
        // score the rest of the run as a workload it never ran.
        let kernel = self.kernel;
        let ctx = ctx.clone();

        let spawned = std::thread::Builder::new()
            .name("xcpuz-bench".to_owned())
            .spawn(move || {
                let mut on_progress = |p: Progress| {
                    // A send that fails means the UI dropped the receiver, which
                    // is as much a cancel as the flag being set.
                    let alive = tx.send(Msg::Progress(p)).is_ok();
                    ctx.request_repaint();
                    alive && !flag.load(Ordering::Relaxed)
                };
                match kind {
                    Kind::Bench => {
                        let r = bench::run(kernel, threads, bench::PHASE, &stop, &mut on_progress);
                        // A cancelled run has done part of each phase, so the
                        // numbers it returns are for less work than the scale
                        // assumes. They are not a result and are not kept.
                        let msg = if stop.load(Ordering::Relaxed) {
                            Msg::Ended
                        } else {
                            Msg::Done(r)
                        };
                        let _ = tx.send(msg);
                    }
                    Kind::Stress => {
                        bench::stress(kernel, threads, &stop, &mut on_progress);
                        let _ = tx.send(Msg::Ended);
                    }
                }
                ctx.request_repaint();
            });

        match spawned {
            Ok(_) => {
                self.stop = cancel;
                self.rx = Some(rx);
                self.running = Some(kind);
                self.live = None;
                self.provisional_single = None;
                self.error = None;
            }
            Err(e) => self.error = Some(format!("the benchmark thread could not be started: {e}")),
        }
    }

    fn cancel(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    /// What one group's two bars show, given what has been measured so far.
    fn bars(&self, phase: Phase) -> Bars {
        let phase_score = |r: &BenchResult| {
            if phase == Phase::Single {
                r.single
            } else {
                r.multi
            }
        };
        let latest = self.results.last().map(phase_score);
        let chosen = self.chosen();
        let reference = chosen.as_ref().map(|c| c.score(phase));
        let shown_reference = if self.show_reference { reference } else { None };
        let (mut this, reference_f) = bar_pair(self.kernel, latest, shown_reference);
        // A reference from another build is measured on another scale, so the
        // bars are still drawn against each other — two lengths are still two
        // lengths — but no percentage is claimed between them.
        let same_scale = chosen.as_ref().is_none_or(|c| c.same_scale);
        // A multi-thread score is a function of how many threads ran, so a
        // percentage against a reference that used a different number compares
        // two different experiments. The single-thread phase always runs on one
        // thread, so it is unaffected.
        let comparable_run = match (phase, chosen.as_ref(), self.results.last()) {
            (Phase::Multi, Some(c), Some(latest)) => c.threads == latest.threads,
            _ => true,
        };
        let same_scale = same_scale && comparable_run;
        let mut this_caption = match (latest, shown_reference) {
            // The comparison is a statement about THIS processor, so it belongs
            // on this processor's bar.
            (Some(v), Some(r)) if same_scale => {
                let note = compare_note(v, r);
                if note.is_empty() {
                    fmt_score(v)
                } else {
                    format!("{} \u{2014} {}", fmt_score(v), note)
                }
            }
            (Some(v), Some(_)) if !comparable_run => {
                let n = chosen.as_ref().map_or(0, |c| c.threads);
                format!("{} \u{2014} reference ran {n} threads", fmt_score(v))
            }
            (Some(v), _) => fmt_score(v),
            (None, _) => "not run yet".to_string(),
        };

        if self.running == Some(Kind::Bench) {
            match (phase, self.live.map(|p| p.phase)) {
                (p, Some(live)) if p == live => {
                    let live = self.live.expect("matched on Some above");
                    // The running score on the same absolute scale as a
                    // finished one, which is what CPU-Z shows: it keeps a live
                    // score beside the dialog and positions the bar at
                    // `score * 100 / full_scale` throughout. The bar therefore
                    // reaches roughly its final length early and stays there —
                    // it is a reading, not a progress indicator, and filling it
                    // with elapsed time made it sweep to full like one.
                    this = Some(bar_fraction(self.kernel, live.score));
                    this_caption = format!("{} \u{2026}", fmt_score(live.score));
                }
                (Phase::Single, Some(Phase::Multi)) => {
                    if let Some(v) = self.provisional_single {
                        this = Some(bar_fraction(self.kernel, v));
                        this_caption = format!("{} \u{2026}", fmt_score(v));
                    }
                }
                _ => {}
            }
        }

        if self.running == Some(Kind::Stress) && phase == Phase::Multi {
            // A stress run loads every thread, so what it measures belongs
            // beside the multi-thread score and nowhere near the single-thread
            // one, which keeps showing whatever was last measured for it.
            //
            // The caption says which it is. The figure is on the same scale as
            // a multi-thread result — same tiles, same thread count — but it is
            // an average over a machine held at load, not a measurement taken
            // for a fixed span from rest, and a reader comparing the two needs
            // to be told that much. For the same reason no percentage against
            // the reference is claimed here.
            if let Some(live) = self.live.filter(|p| p.phase == Phase::Stress) {
                this = Some(bar_fraction(self.kernel, live.score));
                this_caption = format!("{} \u{2026} stress run", fmt_score(live.score));
            }
        }

        let reference_caption = match (&chosen, self.show_reference) {
            (_, false) => "reference hidden".to_string(),
            (None, _) => "no second run yet".to_string(),
            // The reference's own score, and whose it is when that is not this
            // machine or this build. The comparison sentence is about THIS
            // processor, so putting it in the reference bar made that bar claim
            // the reference was faster or slower than itself.
            (Some(c), _) => match &c.caveat {
                Some(whose) => format!("{} \u{b7} {whose}", fmt_score(c.score(phase))),
                None => fmt_score(c.score(phase)),
            },
        };

        let reference_tip = match &chosen {
            None => format!("{NO_REFERENCE_HELP}\n\n{}", self.reference_help()),
            Some(c) if !c.same_scale => format!("{}\n\n{OTHER_BUILD_HELP}", c.label),
            Some(c) => format!("{}\n\n{}", c.label, self.reference_help()),
        };

        Bars {
            this,
            this_caption,
            reference: reference_f,
            reference_caption,
            reference_tip,
        }
    }

    /// The session's runs as text, for the clipboard.
    fn as_text(&self) -> String {
        let mut s = format!("{} benchmark\n", xcpuz_core::DISPLAY_NAME);
        s.push_str(SCALE_NOTE);
        s.push('\n');
        for (i, r) in self.results.iter().enumerate() {
            s.push_str(&format!(
                "\nRun {}: single {:.1}, multi {:.1}, ratio {:.2} on {} threads ({:.2} per thread)",
                i + 1,
                r.single,
                r.multi,
                r.ratio,
                r.threads,
                r.efficiency()
            ));
        }
        s.push('\n');
        s
    }

    // ------------------------------------------------------------------ view

    /// Dialog 280, with this engine behind it.
    pub fn ui(&mut self, d: &mut Dlg<'_>, ctx: &Context) {
        let running = self.running;
        let max_threads = bench::default_threads();

        for (phase, group_y, title) in [
            (Phase::Single, 3.0, "CPU Single Thread"),
            (Phase::Multi, 43.0, "CPU Multi Thread"),
        ] {
            let y = group_y + 12.0;
            let bars = self.bars(phase);
            d.group(2.0, group_y, 257.0, 39.0, title);
            d.label(6.0, y, 54.0, "This Processor");
            let tip = format!("{}: {}\n\n{SCALE_HELP}", phase.label(), bars.this_caption);
            d.bar(65.0, y, 185.0, 10.0, bars.this, &bars.this_caption, &tip);
            let mut show = self.show_reference;
            // Both groups' checkboxes drive the one flag: there is one reference
            // run, and two switches for it that disagreed would be a bug with a
            // control attached.
            let has_reference = self.pick().is_some();
            if d.checkbox(
                13.0,
                y + 11.0,
                46.0,
                10.0,
                "Reference",
                &mut show,
                has_reference,
            )
            .on_hover_text(&bars.reference_tip)
            .on_disabled_hover_text(NO_REFERENCE_HELP)
            .changed()
            {
                self.show_reference = show;
            }
            d.bar(
                65.0,
                y + 11.0,
                185.0,
                10.0,
                bars.reference,
                &bars.reference_caption,
                &bars.reference_tip,
            );
        }

        d.group(1.0, 82.0, 257.0, 61.0, "");
        d.label(13.0, 92.0, 40.0, "Benchmark");
        let workload_text = workload_label(self.kernel);
        d.combo(
            58.0,
            91.0,
            192.0,
            "bench-workload",
            &workload_text,
            running.is_none(),
            |ui| {
                // CPU-Z's own selector, with its own entries. Changing it
                // changes which workload runs, not how fast it runs, so a run
                // kept under one version is never compared against another.
                for &k in Version::ALL {
                    ui.selectable_value(&mut self.kernel, k, workload_label(k));
                }
            },
        )
        .on_hover_text(workload_help(self.kernel));

        d.label(7.0, 107.0, 46.0, "Run on");
        let threads_text = format!("{} threads", self.threads);
        d.combo(
            58.0,
            106.0,
            75.0,
            "bench-threads",
            &threads_text,
            running.is_none(),
            |ui| {
                for n in 1..=max_threads {
                    ui.selectable_value(&mut self.threads, n, format!("{n} threads"));
                }
            },
        )
        .on_hover_text(threads_help());

        d.label(137.0, 108.0, 63.0, "Multi Thread Ratio");
        match self.results.last() {
            Some(r) => {
                d.text_value(
                    204.0,
                    108.0,
                    46.0,
                    &fmt_ratio(r.ratio),
                    &format!(
                        "Multi-thread score divided by single-thread score, on {} threads.\n\
                         {:.2} of linear scaling per thread.\n\nComputed from this session's last \
                         run, not read from the hardware.",
                        r.threads,
                        r.efficiency()
                    ),
                );
            }
            None => {
                d.blank(
                    204.0,
                    108.0,
                    46.0,
                    "No completed run in this session yet, so there is no ratio to show.",
                );
            }
        }

        let bench_label = if running == Some(Kind::Bench) {
            "Cancel"
        } else {
            "Bench CPU"
        };
        if d.button(
            8.0,
            126.0,
            68.0,
            13.0,
            bench_label,
            running != Some(Kind::Stress),
        )
        .clicked()
        {
            if running == Some(Kind::Bench) {
                self.cancel();
            } else {
                self.start(Kind::Bench, ctx);
            }
        }

        let stress_label = if running == Some(Kind::Stress) {
            "Cancel"
        } else {
            "Stress CPU"
        };
        if d.button(
            78.0,
            126.0,
            68.0,
            13.0,
            stress_label,
            running != Some(Kind::Bench),
        )
        .on_hover_text(
            "Load every selected thread until cancelled, reporting the multi-thread score as it \
             goes. For watching what the clocks on the CPU tab do while the machine is held \
             busy, and whether the score holds up with them.",
        )
        .clicked()
        {
            if running == Some(Kind::Stress) {
                self.cancel();
            } else {
                self.start(Kind::Stress, ctx);
            }
        }

        // CPU-Z submits the run to its own database from this slot. There is
        // nowhere to submit to, so the space goes to the clipboard instead.
        if d.button(
            148.0,
            126.0,
            107.0,
            13.0,
            "Copy Scores",
            !self.results.is_empty(),
        )
        .on_hover_text("Copy this session's runs to the clipboard")
        .clicked()
        {
            ctx.copy_text(self.as_text());
        }

        d.group(2.0, 142.0, 257.0, 42.0, "");
        d.label(3.0, 152.0, 50.0, "This Processor");
        match (&self.error, self.results.last(), &self.live) {
            (Some(e), _, _) => {
                d.blank(58.0, 151.0, 192.0, e);
            }
            (None, Some(r), None) => {
                let line = result_line(r);
                d.text_value(
                    58.0,
                    151.0,
                    192.0,
                    &line,
                    &format!(
                        "{line}\n\nMeasured here by X-CPU-Z on {} threads.\n{SCALE_NOTE}",
                        r.threads
                    ),
                );
            }
            (None, _, Some(p)) if p.phase == Phase::Stress => {
                let line = stress_line(p, self.threads);
                d.text_value(58.0, 151.0, 192.0, &line, STRESS_RUNNING_HELP);
            }
            (None, _, Some(p)) => {
                let line = running_line(p);
                d.text_value(
                    58.0,
                    151.0,
                    192.0,
                    &line,
                    &format!("{line}\n\n{SCALE_HELP}"),
                );
            }
            (None, None, None) => {
                d.blank(
                    58.0,
                    151.0,
                    192.0,
                    "Nothing has been measured yet. Press Bench CPU: a run takes about six \
                     seconds, two phases of three.",
                );
            }
        }

        d.label(13.0, 165.0, 40.0, "Reference");
        let chosen = self.chosen();
        let latest = self.results.len().checked_sub(1);
        let selected = match &chosen {
            Some(c) => c.label.clone(),
            None => "no second run yet \u{2014} run the benchmark again".to_string(),
        };
        // Everything that could be a reference: this session's runs bar the
        // newest, which is what the other bar already shows, and every run kept
        // from an earlier session.
        let choices = self.results.len().saturating_sub(1) + self.history.stored().len();
        let help = match &chosen {
            Some(c) if !c.same_scale => format!("{OTHER_BUILD_HELP}\n\n{}", self.reference_help()),
            _ => self.reference_help(),
        };
        d.combo(
            58.0,
            164.0,
            192.0,
            "bench-reference",
            &selected,
            choices > 0,
            |ui| {
                for i in 0..self.results.len() {
                    if Some(i) == latest {
                        continue;
                    }
                    let label = run_label(i, &self.results[i]);
                    ui.selectable_value(&mut self.pinned, Some(Pick::Session(i)), label);
                }
                // Kept runs newest first: the one worth comparing against is
                // usually the last one that was made.
                for (i, r) in self.history.stored().iter().enumerate().rev() {
                    let label = stored_label(r, &self.machine, self.kernel);
                    ui.selectable_value(&mut self.pinned, Some(Pick::Stored(i)), label);
                }
            },
        )
        .on_hover_text(help)
        .on_disabled_hover_text(NO_REFERENCE_HELP);

        d.note(2.0, 186.0, 257.0, SCALE_NOTE, egui::Align2::CENTER_CENTER)
            .on_hover_text(SCALE_HELP);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The benchmark a default `Bench` is on. Fixtures use it so a stored run
    /// is on the tab's scale unless a test is deliberately mixing versions.
    const KERNEL: Version = Version::V17;
    use std::time::Duration;

    fn result(single: f64, multi: f64, threads: usize) -> BenchResult {
        BenchResult {
            single,
            multi,
            threads,
            ratio: if single > 0.0 { multi / single } else { 0.0 },
        }
    }

    /// The machine the tab believes it is on.
    fn machine() -> Machine {
        Machine {
            cpu: Some("Apple M5".to_string()),
            threads: Some(10),
        }
    }

    /// A run kept from an earlier session of this build, on `m`.
    fn saved(single: f64, multi: f64, m: &Machine) -> SavedRun {
        SavedRun::measured_here(m.clone(), result(single, multi, 10), KERNEL)
    }

    #[test]
    fn scores_keep_a_decimal_only_where_it_is_worth_one() {
        assert_eq!(fmt_score(0.0), "0.0");
        assert_eq!(fmt_score(12.34), "12.3");
        assert_eq!(fmt_score(99.94), "99.9");
        assert_eq!(fmt_score(812.46), "812");
        assert_eq!(fmt_score(4120.6), "4121");
    }

    #[test]
    fn the_ratio_is_written_as_cpuz_writes_it() {
        assert_eq!(fmt_ratio(5.0712), "x 5.07");
        assert_eq!(fmt_ratio(0.0), "x 0.00");
    }

    fn frac(score: f64) -> f32 {
        bar_fraction(KERNEL, score)
    }

    #[test]
    fn a_stress_run_drives_the_multi_thread_bar_and_leaves_the_other_alone() {
        // The bug this guards: every live path was gated on `Kind::Bench`, so
        // during a stress run both groups sat frozen on the last result and the
        // tab showed nothing moving at all.
        let mut b = Bench::default();
        b.results.push(result(800.0, 4000.0, 10));
        b.running = Some(Kind::Stress);
        b.live = Some(Progress {
            phase: Phase::Stress,
            fraction: 0.3,
            score: 3600.0,
            elapsed: Duration::from_secs(12),
        });

        let multi = b.bars(Phase::Multi);
        assert_eq!(multi.this, Some(frac(3600.0)));
        assert_eq!(multi.this_caption, "3600 \u{2026} stress run");

        // The single-thread phase is not what a stress run loads, so its bar
        // keeps the score that was actually measured for it.
        let single = b.bars(Phase::Single);
        assert_eq!(single.this, Some(frac(800.0)));
        assert_eq!(single.this_caption, "800");
    }

    #[test]
    fn a_stress_reading_is_never_compared_against_a_reference() {
        // A percentage between a stress average and a benchmark result would
        // be a figure about two different experiments.
        let here = machine();
        let mut b = Bench::default();
        b.set_machine(here.clone());
        b.results.push(result(800.0, 4000.0, 10));
        b.history = History::with_stored(vec![saved(800.0, 2000.0, &here)]);
        b.pinned = Some(Pick::Stored(0));
        b.running = Some(Kind::Stress);
        b.live = Some(Progress {
            phase: Phase::Stress,
            fraction: 0.3,
            score: 3600.0,
            elapsed: Duration::from_secs(12),
        });

        let multi = b.bars(Phase::Multi);
        assert_eq!(multi.this_caption, "3600 \u{2026} stress run");
        assert!(
            !multi.this_caption.contains("faster") && !multi.this_caption.contains("slower"),
            "a stress reading claimed a comparison: {}",
            multi.this_caption
        );
    }

    #[test]
    fn the_tab_opens_on_the_benchmark_cpuz_opens_on() {
        // CPU-Z's own selector defaults to version 17, and its ARM64 builds
        // offer nothing else. Opening on the same one means a fresh run here
        // and a fresh run there measure the same workload without anyone
        // changing a setting first.
        let b = Bench::default();
        assert_eq!(b.kernel, Version::V17);

        // The entry reads as the version alone, as CPU-Z writes it.
        assert_eq!(workload_label(Version::V17), "Version 17.01.64");
        assert_eq!(workload_label(Version::V19), "Version 19.01.64");

        // Both are offered, version 17 first, as CPU-Z lists them.
        assert_eq!(Version::ALL, &[Version::V17, Version::V19]);
    }

    #[test]
    fn a_stress_run_is_never_kept_as_a_result() {
        // `stress` reports a score throughout, which makes it look like a
        // measurement; nothing may store it. The worker only ever sends
        // `Msg::Ended` for a stress run, and `Ended` keeps nothing.
        let mut b = Bench::default();
        b.handle(Msg::Progress(Progress {
            phase: Phase::Stress,
            fraction: 0.3,
            score: 3600.0,
            elapsed: Duration::from_secs(12),
        }));
        b.handle(Msg::Ended);
        assert!(b.results.is_empty(), "a stress run reached the results");
        assert!(
            b.history.stored().is_empty(),
            "a stress run reached the history"
        );
        assert!(b.live.is_none(), "the stress reading outlived the run");
    }

    #[test]
    fn bars_use_an_absolute_scale_not_each_other() {
        // CPU-Z's bar position is `score * 100 / full_scale`, so a bar's length
        // says how fast the machine is, not merely which of two runs was
        // quicker. Scaling the pair against each other made the larger always
        // fill completely, so two near-identical runs both sat at 100%.
        let (a, b) = bar_pair(KERNEL, Some(400.0), Some(800.0));
        assert_eq!((a, b), (Some(frac(400.0)), Some(frac(800.0))));
        assert!(
            a.unwrap() < 0.1 && b.unwrap() < 0.1,
            "both should be short bars"
        );
        // Doubling the score doubles the bar, which a relative scale would not.
        assert!((b.unwrap() / a.unwrap() - 2.0).abs() < 1e-5);
    }

    #[test]
    fn a_score_with_nothing_to_compare_against_keeps_its_own_length() {
        assert_eq!(
            bar_pair(KERNEL, Some(812.0), None),
            (Some(frac(812.0)), None)
        );
    }

    #[test]
    fn a_score_past_the_full_scale_is_clamped_rather_than_overflowing() {
        let over = KERNEL.bar_full_scale() * 1.5;
        assert_eq!(bar_pair(KERNEL, Some(over), None), (Some(1.0), None));
    }

    #[test]
    fn a_bar_with_no_score_has_no_length_rather_than_a_zero_one() {
        // `None` is "nothing measured", which must not render as a zero score.
        assert_eq!(bar_pair(KERNEL, None, None), (None, None));
        assert_eq!(
            bar_pair(KERNEL, None, Some(500.0)),
            (None, Some(frac(500.0)))
        );
        // A measured zero is a different thing and does get a bar.
        assert_eq!(bar_pair(KERNEL, Some(0.0), None), (Some(0.0), None));
    }

    #[test]
    fn the_reference_defaults_to_the_run_before_the_newest() {
        let none: &[SavedRun] = &[];
        let m = machine();
        assert_eq!(resolve_pick(0, none, &m, KERNEL, None), None);
        // One run has nothing to compare against.
        assert_eq!(resolve_pick(1, none, &m, KERNEL, None), None);
        assert_eq!(
            resolve_pick(2, none, &m, KERNEL, None),
            Some(Pick::Session(0))
        );
        assert_eq!(
            resolve_pick(5, none, &m, KERNEL, None),
            Some(Pick::Session(3))
        );
    }

    #[test]
    fn a_pinned_reference_wins_unless_it_is_the_newest_run() {
        let none: &[SavedRun] = &[];
        let m = machine();
        assert_eq!(
            resolve_pick(5, none, &m, KERNEL, Some(Pick::Session(1))),
            Some(Pick::Session(1))
        );
        // Pinning the newest would compare a run with itself.
        assert_eq!(
            resolve_pick(5, none, &m, KERNEL, Some(Pick::Session(4))),
            Some(Pick::Session(3))
        );
        // A pick that a later run has invalidated falls back rather than panics.
        assert_eq!(
            resolve_pick(2, none, &m, KERNEL, Some(Pick::Session(9))),
            Some(Pick::Session(0))
        );
    }

    #[test]
    fn the_first_run_of_a_session_falls_back_to_a_kept_one_from_this_machine() {
        let m = machine();
        let stored = vec![
            saved(700.0, 3500.0, &m),
            // Measured elsewhere, and so never the default.
            SavedRun::measured_here(
                Machine {
                    cpu: Some("Apple M4".into()),
                    threads: Some(10),
                },
                result(600.0, 3000.0, 10),
                KERNEL,
            ),
        ];
        // The first run of the session has nothing of its own to compare with,
        // so the newest kept run measured here stands in.
        assert_eq!(
            resolve_pick(1, &stored, &m, KERNEL, None),
            Some(Pick::Stored(0))
        );
        // Once there are two session runs, they are what "again" means.
        assert_eq!(
            resolve_pick(2, &stored, &m, KERNEL, None),
            Some(Pick::Session(0))
        );
        // And before anything has been run at all, which is what the tab looks
        // like on launch: the kept run is on the reference bar and this
        // processor's own bar says it has not run. Nothing is compared, because
        // there is nothing yet to compare.
        assert_eq!(
            resolve_pick(0, &stored, &m, KERNEL, None),
            Some(Pick::Stored(0))
        );
    }

    #[test]
    fn a_kept_run_from_elsewhere_is_only_the_reference_when_it_is_picked() {
        let m = machine();
        let elsewhere = SavedRun::measured_here(
            Machine {
                cpu: Some("Apple M4".into()),
                threads: Some(10),
            },
            result(600.0, 3000.0, 10),
            KERNEL,
        );
        let older = SavedRun {
            version: "0.0.9".to_string(),
            ..saved(700.0, 3500.0, &m)
        };
        let stored = vec![elsewhere, older];
        // Neither is comparable, so neither is chosen for anybody.
        assert_eq!(resolve_pick(1, &stored, &m, KERNEL, None), None);
        // Both are there to be chosen.
        assert_eq!(
            resolve_pick(1, &stored, &m, KERNEL, Some(Pick::Stored(1))),
            Some(Pick::Stored(1))
        );
        // A pin past the end of the list falls back rather than panicking.
        assert_eq!(
            resolve_pick(1, &stored, &m, KERNEL, Some(Pick::Stored(7))),
            None
        );
    }

    #[test]
    fn the_comparison_says_which_way_it_went() {
        assert!(compare_note(110.0, 100.0).starts_with("10.0% faster"));
        assert!(compare_note(90.0, 100.0).starts_with("10.0% slower"));
        assert_eq!(compare_note(100.0, 100.0), "the same as the reference");
        // Nothing to compare: no claim.
        assert_eq!(compare_note(100.0, 0.0), "");
        assert_eq!(compare_note(0.0, 100.0), "");
    }

    #[test]
    fn runs_are_named_by_their_place_in_the_session() {
        assert_eq!(
            run_label(0, &result(812.0, 4120.0, 10)),
            "Run 1 \u{b7} 10 threads \u{b7} 812 / 4120"
        );
    }

    #[test]
    fn a_kept_run_is_named_by_whose_it_is() {
        let here = machine();
        // This machine, this build: nothing to qualify, so it reads like a run
        // of this session with "Saved" where the run number would be.
        assert_eq!(
            stored_label(&saved(812.0, 4120.0, &here), &here, KERNEL),
            "Saved \u{b7} 10 threads \u{b7} 812 / 4120"
        );
        assert_eq!(
            stored_caveat(&saved(812.0, 4120.0, &here), &here, KERNEL),
            None
        );

        // Another machine: it is named, and the name leads, because the
        // drop-down truncates from the end.
        let elsewhere = Machine {
            cpu: Some("Apple M4".into()),
            threads: Some(10),
        };
        let other = saved(600.0, 3000.0, &elsewhere);
        assert_eq!(
            stored_label(&other, &here, KERNEL),
            "Apple M4 \u{b7} 10 threads \u{b7} 600 / 3000"
        );
        assert_eq!(
            stored_caveat(&other, &here, KERNEL),
            Some("Apple M4".to_string())
        );

        // Another build: the version leads for the same reason, because it is
        // the version that says the scores are on a different scale.
        let older = SavedRun {
            version: "0.0.9".to_string(),
            ..saved(812.0, 4120.0, &here)
        };
        assert_eq!(
            stored_label(&older, &here, KERNEL),
            "Saved \u{b7} ver 0.0.9 \u{b7} 10 threads \u{b7} 812 / 4120"
        );
        assert_eq!(
            stored_caveat(&older, &here, KERNEL),
            Some("ver 0.0.9".to_string())
        );

        // Both, and a machine nothing identified.
        let foreign = SavedRun {
            version: "0.0.9".to_string(),
            ..saved(600.0, 3000.0, &Machine::default())
        };
        assert_eq!(
            stored_caveat(&foreign, &here, KERNEL),
            Some("unidentified machine \u{b7} ver 0.0.9".to_string())
        );
    }

    #[test]
    fn a_kept_run_from_another_machine_is_compared_and_says_which_machine() {
        let here = machine();
        let mut b = Bench::default();
        b.set_machine(here.clone());
        b.results.push(result(800.0, 4000.0, 10));
        // Stood up by hand, because the store is where these normally come
        // from and no test may read the real one.
        let elsewhere = Machine {
            cpu: Some("Apple M4".into()),
            threads: Some(10),
        };
        b.history = History::with_stored(vec![saved(400.0, 2000.0, &elsewhere)]);
        b.pinned = Some(Pick::Stored(0));

        let bars = b.bars(Phase::Single);
        assert_eq!(bars.this, Some(frac(800.0)));
        assert_eq!(bars.reference, Some(frac(400.0)));
        // Same build, so the percentage means something and is shown.
        assert!(
            bars.this_caption.contains("100.0% faster"),
            "{}",
            bars.this_caption
        );
        // And the reference bar says whose score it is.
        assert_eq!(bars.reference_caption, "400 \u{b7} Apple M4");
        assert!(bars.reference_tip.contains("Apple M4"));
    }

    #[test]
    fn a_kept_run_from_another_build_is_shown_without_a_percentage() {
        let here = machine();
        let mut b = Bench::default();
        b.set_machine(here.clone());
        b.results.push(result(800.0, 4000.0, 10));
        b.history = History::with_stored(vec![SavedRun {
            version: "0.0.9".to_string(),
            ..saved(400.0, 2000.0, &here)
        }]);
        b.pinned = Some(Pick::Stored(0));

        let bars = b.bars(Phase::Multi);
        // Two lengths are still two lengths, so both bars are drawn.
        assert_eq!(bars.this, Some(frac(4000.0)));
        assert_eq!(bars.reference, Some(frac(2000.0)));
        // But a percentage between two scales is not a figure about anything,
        // so this processor's bar carries its score and nothing more.
        assert_eq!(bars.this_caption, "4000");
        assert_eq!(bars.reference_caption, "2000 \u{b7} ver 0.0.9");
        assert!(
            bars.reference_tip.contains("not on one scale"),
            "the hover has to say why there is no percentage: {}",
            bars.reference_tip
        );
    }

    #[test]
    fn a_pin_follows_the_kept_run_it_names_when_the_cap_moves_them() {
        let here = machine();
        let mut b = Bench::default();
        b.set_machine(here.clone());
        b.history = History::with_stored(
            (0..crate::history::MAX_RECORDS)
                .map(|i| saved(100.0 + i as f64, 1000.0, &here))
                .collect(),
        );
        b.pinned = Some(Pick::Stored(1));
        let picked = b.chosen().expect("a reference").single;

        // A completed run displaces the oldest kept one, so every position in
        // that list moves down by one.
        let r = result(900.0, 4500.0, 10);
        b.results.push(r);
        b.record(r);
        assert_eq!(b.pinned, Some(Pick::Stored(0)));
        assert!(
            (b.chosen().expect("a reference").single - picked).abs() < 0.001,
            "the pin points at a different run than the one that was chosen"
        );

        // And a pin on the run that went is dropped rather than moved onto its
        // neighbour.
        b.pinned = Some(Pick::Stored(0));
        let next = result(910.0, 4600.0, 10);
        b.results.push(next);
        b.record(next);
        assert_eq!(b.pinned, None);
    }

    #[test]
    fn a_completed_run_is_written_where_the_next_launch_will_find_it() {
        let path = std::env::temp_dir()
            .join(format!("xcpuz-bench-{}", std::process::id()))
            .join("bench-history.txt");
        let here = machine();
        {
            let mut b = Bench::with_history(History::at(path.clone()));
            b.set_machine(here.clone());
            let r = result(812.0, 4120.0, 10);
            b.results.push(r);
            b.record(r);
            // Not offered twice: this session already shows it as its own run.
            assert!(b.history.stored().is_empty());
        }

        // What the next launch sees.
        let next = History::at(path.clone());
        assert_eq!(next.stored().len(), 1);
        let kept = &next.stored()[0];
        assert!(kept.is_comparable(&here, KERNEL));
        assert_eq!(stored_caveat(kept, &here, KERNEL), None);
        assert!((kept.result.single - 812.0).abs() < 0.001);

        // And it is the reference for the first run of that next session.
        let mut b = Bench::with_history(next);
        b.set_machine(here);
        b.results.push(result(900.0, 4500.0, 10));
        assert_eq!(b.pick(), Some(Pick::Stored(0)));
        assert!(b.bars(Phase::Single).this_caption.contains("faster"));

        let _ = std::fs::remove_dir_all(path.parent().expect("a directory of its own"));
    }

    #[test]
    fn the_result_line_carries_both_scores_and_the_ratio() {
        let line = result_line(&result(812.0, 4120.0, 10));
        assert!(line.contains("Single 812"));
        assert!(line.contains("Multi 4120"));
        assert!(line.contains("x 5.07"));
    }

    #[test]
    fn a_run_in_flight_says_so_in_the_result_line() {
        let p = Progress {
            phase: Phase::Multi,
            fraction: 0.5,
            score: 4120.0,
            elapsed: Duration::from_millis(1500),
        };
        assert_eq!(running_line(&p), "CPU Multi Thread \u{2026} 4120 (1.5 s)");
    }

    #[test]
    fn with_no_runs_the_bars_are_empty_and_say_why() {
        let b = Bench::default();
        let bars = b.bars(Phase::Single);
        assert_eq!(bars.this, None);
        assert_eq!(bars.this_caption, "not run yet");
        assert_eq!(bars.reference, None);
        assert_eq!(bars.reference_caption, "no second run yet");
    }

    #[test]
    fn one_run_fills_its_own_bar_and_leaves_the_reference_bar_empty() {
        let mut b = Bench::default();
        b.results.push(result(800.0, 4000.0, 10));
        let bars = b.bars(Phase::Multi);
        assert_eq!(bars.this, Some(frac(4000.0)));
        assert_eq!(bars.this_caption, "4000");
        // Not a zero-length bar: there is nothing to draw, and the control says
        // so rather than implying a reference scored nothing.
        assert_eq!(bars.reference, None);
        assert_eq!(bars.reference_caption, "no second run yet");
    }

    #[test]
    fn a_multi_thread_percentage_is_withheld_across_different_thread_counts() {
        // A multi-thread score is a function of the thread count, so a
        // percentage against a run that used a different one compares two
        // different experiments. The single-thread phase always runs on one
        // thread, so it keeps its comparison.
        let mut b = Bench::default();
        b.results.push(result(400.0, 2000.0, 4));
        b.results.push(result(800.0, 6000.0, 10));

        let multi = b.bars(Phase::Multi);
        assert!(
            !multi.this_caption.contains('%'),
            "a percentage was claimed across thread counts: {}",
            multi.this_caption
        );
        assert!(multi.this_caption.contains("reference ran 4 threads"));

        let single = b.bars(Phase::Single);
        assert!(
            single.this_caption.contains("100.0% faster"),
            "the single-thread comparison should survive: {}",
            single.this_caption
        );
    }

    #[test]
    fn a_second_run_becomes_the_reference_the_first_is_compared_with() {
        let mut b = Bench::default();
        b.results.push(result(400.0, 2000.0, 10));
        b.results.push(result(800.0, 4000.0, 10));
        let bars = b.bars(Phase::Single);
        assert_eq!(bars.this, Some(frac(800.0)));
        assert_eq!(bars.reference, Some(frac(400.0)));
        // The reference bar states the reference's own score and nothing more.
        // The comparison is about this processor, so it sits on this
        // processor's bar; on the reference bar it would read as the reference
        // being faster than itself.
        assert_eq!(bars.reference_caption, "400");
        assert!(bars.this_caption.starts_with("800 \u{2014} "));
        assert!(bars.this_caption.contains("100.0% faster"));
    }

    #[test]
    fn unchecking_reference_hides_the_bar_without_forgetting_the_run() {
        let mut b = Bench::default();
        b.results.push(result(400.0, 2000.0, 10));
        b.results.push(result(800.0, 4000.0, 10));
        b.show_reference = false;
        let bars = b.bars(Phase::Single);
        assert_eq!(bars.reference, None);
        assert_eq!(bars.reference_caption, "reference hidden");
        // The score's own bar is now the only one, so it fills.
        assert_eq!(bars.this, Some(frac(800.0)));
        assert_eq!(b.pick(), Some(Pick::Session(0)));
    }

    #[test]
    fn a_running_phase_fills_with_elapsed_time_and_shows_the_running_score() {
        let mut b = Bench::default();
        b.running = Some(Kind::Bench);
        b.live = Some(Progress {
            phase: Phase::Single,
            fraction: 0.25,
            score: 812.0,
            elapsed: Duration::from_millis(750),
        });
        let bars = b.bars(Phase::Single);
        // A running bar is the live score on the same absolute scale as a
        // finished one, not a progress indicator: it settles near its final
        // length within the first batch and stays, which is what CPU-Z does.
        // Note this is independent of `fraction`, which is 0.25 here.
        assert_eq!(bars.this, Some(frac(812.0)));
        assert_eq!(bars.this_caption, "812 \u{2026}");
        // The other group is not running and has no result yet.
        assert_eq!(b.bars(Phase::Multi).this, None);
    }

    #[test]
    fn a_running_bar_is_not_a_progress_indicator() {
        // The reported bug: the bar swept from empty to full over the phase,
        // reading as a loading bar. It is a score on an absolute scale, so a
        // run that is 10% through and one that is 90% through show the same
        // length for the same score, and neither reaches full.
        let mk = |fraction: f32| {
            let mut b = Bench::default();
            b.running = Some(Kind::Bench);
            b.live = Some(Progress {
                phase: Phase::Single,
                fraction,
                score: 652.0,
                elapsed: Duration::from_millis(100),
            });
            b.bars(Phase::Single).this
        };
        assert_eq!(mk(0.1), mk(0.9), "the bar followed elapsed time");
        let len = mk(0.9).expect("a running bar has a length");
        assert!(
            len < 0.1,
            "an ordinary score should be a short bar, got {len}"
        );
    }

    #[test]
    fn the_finished_single_phase_keeps_its_score_while_the_multi_phase_runs() {
        let mut b = Bench::default();
        b.running = Some(Kind::Bench);
        b.provisional_single = Some(812.0);
        b.live = Some(Progress {
            phase: Phase::Multi,
            fraction: 0.5,
            score: 4000.0,
            elapsed: Duration::from_millis(1500),
        });
        // Both bars read their own score on the absolute scale. Neither tracks
        // the phase's elapsed `fraction`, which is 0.5 here.
        let single = b.bars(Phase::Single);
        assert_eq!(single.this, Some(frac(812.0)));
        assert_eq!(single.this_caption, "812 \u{2026}");
        let multi = b.bars(Phase::Multi);
        assert_eq!(multi.this, Some(frac(4000.0)));
        assert_eq!(multi.this_caption, "4000 \u{2026}");
    }

    #[test]
    fn a_cancelled_run_is_not_kept_as_a_result() {
        let mut b = Bench::default();
        b.running = Some(Kind::Bench);
        b.provisional_single = Some(400.0);
        b.live = Some(Progress {
            phase: Phase::Single,
            fraction: 0.1,
            score: 400.0,
            elapsed: Duration::from_millis(300),
        });
        // What the worker sends when the stop flag was set: partial work, so no
        // score at all rather than a score for less work than the scale assumes.
        b.finish();
        assert!(b.results.is_empty());
        assert_eq!(b.running, None);
        assert_eq!(b.bars(Phase::Single).this, None);
    }

    /// Lay the tab out with real egui and real fonts, twice, so an id collision
    /// or a panic in a state nobody can click into here still shows up.
    fn frame(b: &mut Bench) {
        let ctx = Context::default();
        crate::skin::install(&ctx);
        for _ in 0..2 {
            let _ = ctx.run(Default::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let inner = ui.ctx().clone();
                    crate::skin::Dlg::page(ui, crate::skin::PAGE_W, crate::skin::PAGE_H, |d| {
                        b.ui(d, &inner)
                    });
                });
            });
        }
    }

    #[test]
    fn the_tab_lays_out_in_every_state_it_can_be_in() {
        let mut b = Bench::default();
        frame(&mut b);

        b.live = Some(Progress {
            phase: Phase::Single,
            fraction: 0.4,
            score: 812.0,
            elapsed: Duration::from_millis(1200),
        });
        b.running = Some(Kind::Bench);
        frame(&mut b);

        b.running = Some(Kind::Stress);
        b.live = Some(Progress {
            phase: Phase::Stress,
            fraction: 0.6,
            score: 4063.0,
            elapsed: Duration::from_secs(9),
        });
        frame(&mut b);

        // A stress run is meant to be left going; the line has to still fit
        // after an hour of it, with a four-digit score beside the clock.
        b.live = Some(Progress {
            phase: Phase::Stress,
            fraction: 0.2,
            score: 9999.0,
            elapsed: Duration::from_secs(3 * 3600 + 17 * 60 + 4),
        });
        frame(&mut b);

        b.running = None;
        b.live = None;
        b.results.push(result(812.0, 4120.0, 10));
        frame(&mut b);
        b.results.push(result(804.0, 4190.0, 10));
        frame(&mut b);
        b.pinned = Some(Pick::Session(0));
        b.show_reference = false;
        frame(&mut b);

        // With kept runs in the drop-down beside this session's: one of this
        // machine, one of another, one of another build, and one whose machine
        // nothing identified.
        let here = machine();
        b.show_reference = true;
        b.set_machine(here.clone());
        b.history = History::with_stored(vec![
            saved(700.0, 3500.0, &here),
            saved(
                600.0,
                3000.0,
                &Machine {
                    cpu: Some("Apple M4".into()),
                    threads: Some(10),
                },
            ),
            SavedRun {
                version: "0.0.9".to_string(),
                ..saved(500.0, 2500.0, &here)
            },
            saved(400.0, 2000.0, &Machine::default()),
        ]);
        for i in 0..4 {
            b.pinned = Some(Pick::Stored(i));
            frame(&mut b);
        }
        // And on launch, with kept runs and nothing yet run in this session.
        b.pinned = None;
        b.results.clear();
        frame(&mut b);

        b.error = Some("the benchmark thread could not be started: too many threads".into());
        frame(&mut b);
    }

    #[test]
    fn the_clipboard_text_carries_the_scale_caveat_with_the_numbers() {
        let mut b = Bench::default();
        b.results.push(result(812.0, 4120.0, 10));
        let text = b.as_text();
        assert!(text.contains(SCALE_NOTE));
        assert!(text.contains("Run 1: single 812.0, multi 4120.0"));
        assert!(text.contains("10 threads"));
    }
}
