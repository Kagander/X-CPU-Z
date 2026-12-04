//! The application: detection on a worker thread, CPU-Z's dialogs on top.

use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::time::{Duration, Instant};

use egui::{Align, Context, Layout, ScrollArea, Ui};
use xcpuz_core::model::{fmt_bytes, fmt_mhz, Mainboard, Memory};
use xcpuz_core::{CacheLevel, Clocks, Field, Missing, Source, SystemReport, Tab};

use crate::bench::Bench;
use crate::history::{History, Machine};
use crate::skin::{self, Cell, Dlg, Sheet, PAGE_H, PAGE_W};
use crate::widgets::{
    cache_cells, cache_label, cache_scope_note, cache_slots, cache_view, clock_note, cores_note,
    instruction_text, instruction_tip, selected_caches, selected_clock, selection_note,
    selection_options, CacheView, CACHE_SOURCE_NOTE,
};

/// How often the clocks are re-read. Everything else in the report is static
/// for the lifetime of the machine's current configuration.
const CLOCK_INTERVAL: Duration = Duration::from_secs(1);

/// How long a clocks request may go unanswered before the reading on screen
/// stops counting as a live sample.
///
/// Five refresh intervals, which is generous on purpose. A refresh is not free:
/// on macOS `refresh_clocks` measures the frequency with a dependent-instruction
/// chain — a warm-up and three samples, something over twenty milliseconds —
/// and on a loaded machine a thread that has to be scheduled, warmed and
/// sampled takes a multiple of that. Five seconds is two orders of magnitude
/// more than the nominal pass, so this fires for a worker that has stopped
/// answering and never for one that is merely slow. The cost of being wrong
/// each way is not symmetric: a reading needlessly blanked is a second of lost
/// information, and a stale reading left under "Core Speed" is a wrong number
/// presented as a current one.
const CLOCK_TIMEOUT: Duration = Duration::from_secs(5);

/// The same, for a full detection pass, which is the heavier of the two
/// requests and blocks the clocks behind it while it runs.
///
/// A pass measures the frequency at two QoS classes — a warm-up and samples
/// each — and walks the IO registry or sysfs on top of that, so a few hundred
/// milliseconds is a normal pass and a slow machine can take longer still.
/// Twenty seconds is far enough above that to mean the worker has stopped.
const COLLECT_TIMEOUT: Duration = Duration::from_secs(20);

// ------------------------------------------------------------------- worker

enum Request {
    /// Full detection. Expensive: on macOS this times the cores for tens of
    /// milliseconds.
    Collect,
    /// Re-read only what changes while running.
    Clocks,
}

enum Response {
    Full {
        backend: &'static str,
        report: Box<SystemReport>,
    },
    Clocks(Clocks),
    /// A request the worker could not serve. Answering it is what keeps the
    /// UI's in-flight flag from latching on: a request that gets no reply at all
    /// stops the refresh timer for good, and the last value stays on screen
    /// looking like a live one.
    Dropped,
}

/// Spawn the detection thread.
///
/// The backend is constructed inside the thread and never leaves it: `Backend`
/// is not `Send`, and it has no reason to be. Only the report crosses the
/// channel, and the thread keeps its own copy so a clocks refresh can be
/// applied incrementally instead of re-collecting.
fn spawn_worker(ctx: Context) -> (Sender<Request>, Receiver<Response>) {
    let (req_tx, req_rx) = mpsc::channel::<Request>();
    let (res_tx, res_rx) = mpsc::channel::<Response>();

    std::thread::Builder::new()
        .name("xcpuz-detect".to_owned())
        .spawn(move || {
            let backend = xcpuz_core::backend();
            let mut held: Option<SystemReport> = None;

            while let Ok(req) = req_rx.recv() {
                let response = match req {
                    Request::Collect => {
                        let report = backend.collect();
                        held = Some(report.clone());
                        Response::Full {
                            backend: backend.name(),
                            report: Box::new(report),
                        }
                    }
                    Request::Clocks => match held.as_mut() {
                        Some(report) => {
                            backend.refresh_clocks(report);
                            Response::Clocks(report.clocks.clone())
                        }
                        // A clocks request before the first collect has nothing
                        // to refresh; the UI does not send one, but it is told
                        // so rather than left waiting for an answer.
                        None => Response::Dropped,
                    },
                };
                if res_tx.send(response).is_err() {
                    break; // UI is gone.
                }
                ctx.request_repaint();
            }
        })
        .expect("spawning the detection thread");

    (req_tx, res_rx)
}

// ---------------------------------------------------------------------- app

pub struct App {
    requests: Sender<Request>,
    responses: Receiver<Response>,
    report: Option<SystemReport>,
    backend_name: &'static str,
    /// When each request in flight was sent, if there is one of that kind. One
    /// at a time of each, so a slow refresh cannot queue up behind itself once
    /// per second.
    ///
    /// `Instant`s rather than flags because they are also the watchdog's clock:
    /// a worker that dies closes the channel and is noticed at once, but one
    /// that is merely wedged keeps the channel open and never answers, and the
    /// only evidence of that is how long the answer has been outstanding.
    collect_sent: Option<Instant>,
    clocks_sent: Option<Instant>,
    /// Set once an outstanding clocks request has gone unanswered for
    /// [`CLOCK_TIMEOUT`]. Cleared by a reply, however late it is.
    clocks_stale: bool,
    /// Set once the detection thread is known to be gone. Nothing on screen can
    /// be refreshed after that, which the UI has to say rather than keep
    /// presenting the last reading under a label that implies it is current.
    worker_dead: bool,
    last_clocks: Instant,
    tab: Tab,
    bench: Bench,
    /// Which entry of CPU-Z's Selection combo is chosen: on a part with more
    /// than one kind of core, which cluster the Clocks and Cache boxes describe.
    selection: usize,
    gpu: usize,
    slot: usize,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let ctx = cc.egui_ctx.clone();
        skin::install(&ctx);
        let (requests, responses) = spawn_worker(ctx);
        Self::with_worker(requests, responses, Bench::with_history(History::open()))
    }

    /// The app around an already-spawned worker and an already-opened store.
    ///
    /// Separate from [`App::new`] so both can be substituted: the states that
    /// matter most here are a worker that dies and a worker that stops
    /// answering, and a real worker cannot be asked to produce either.
    fn with_worker(requests: Sender<Request>, responses: Receiver<Response>, bench: Bench) -> Self {
        let sent = requests.send(Request::Collect).is_ok();
        Self {
            requests,
            responses,
            report: None,
            backend_name: "detecting",
            collect_sent: sent.then(Instant::now),
            clocks_sent: None,
            clocks_stale: false,
            worker_dead: !sent,
            last_clocks: Instant::now(),
            tab: initial_tab(),
            bench,
            selection: 0,
            gpu: 0,
            slot: 0,
        }
    }

    fn pump(&mut self) {
        loop {
            match self.responses.try_recv() {
                Ok(Response::Full { backend, report }) => {
                    self.backend_name = backend;
                    // Selections can point past the end of a fresh report, e.g.
                    // after an eGPU is unplugged and Refresh is pressed.
                    self.gpu = self.gpu.min(report.gpus.len().saturating_sub(1));
                    self.slot = self.slot.min(report.memory.modules.len().saturating_sub(1));
                    self.selection = self
                        .selection
                        .min(report.topology.clusters.len().saturating_sub(1));
                    self.report = Some(*report);
                    self.collect_sent = None;
                    // A whole pass came back, clocks included, so there is
                    // nothing stale on screen and nothing wedged behind it.
                    self.clocks_stale = false;
                    self.last_clocks = Instant::now();
                }
                // Taken whenever it arrives. A reply that beat the watchdog by a
                // second and one that lost to it by a minute are both a real
                // sample of the clock, and the second one is also the evidence
                // that the worker is answering again.
                Ok(Response::Clocks(clocks)) => {
                    if let Some(report) = self.report.as_mut() {
                        report.clocks = clocks;
                    }
                    self.clocks_sent = None;
                    self.clocks_stale = false;
                }
                Ok(Response::Dropped) => {
                    self.collect_sent = None;
                    self.clocks_sent = None;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.worker_stopped();
                    break;
                }
            }
        }

        // Either request going unanswered is the same problem for the clocks:
        // a full pass blocks the refresh timer while it runs, so a wedged
        // Collect leaves the last sample on screen exactly as a wedged refresh
        // does. Nothing to invalidate before the first pass lands, and then
        // there is no reading on screen to be wrong about.
        if self.report.is_some() && !self.clocks_stale {
            let waited = self
                .outstanding()
                .iter()
                .flatten()
                .map(|(sent, limit)| (sent.elapsed(), *limit))
                .filter(|(waited, limit)| waited >= limit)
                .map(|(waited, _)| waited)
                .max();
            if let Some(waited) = waited {
                self.clocks_wedged(waited);
            }
        }

        if self.report.is_some()
            && !self.worker_dead
            && self.collect_sent.is_none()
            && self.clocks_sent.is_none()
            && self.last_clocks.elapsed() >= CLOCK_INTERVAL
        {
            match self.requests.send(Request::Clocks) {
                Ok(()) => {
                    self.clocks_sent = Some(Instant::now());
                    self.last_clocks = Instant::now();
                }
                Err(_) => self.worker_stopped(),
            }
        }
    }

    /// The requests in flight, each with how long it may take before the
    /// reading on screen stops counting as a current one.
    fn outstanding(&self) -> [Option<(Instant, Duration)>; 2] {
        [
            self.clocks_sent.map(|t| (t, CLOCK_TIMEOUT)),
            self.collect_sent.map(|t| (t, COLLECT_TIMEOUT)),
        ]
    }

    /// The detection thread is still there and has stopped answering.
    ///
    /// A worker that dies closes the channel, and [`App::worker_stopped`]
    /// handles that. This is the other way it can go wrong: the thread is alive,
    /// the request is sitting in it, and no reply is coming. The clocks have the
    /// same problem either way — the figure in the box was sampled at a moment
    /// that keeps receding — so they lose their value for the same reason, with
    /// a reason that says which of the two happened.
    ///
    /// No further request is sent while this holds. The outstanding one is still
    /// outstanding, and asking once a second for something nobody is answering
    /// would pile requests up in the channel for a worker that may yet wake and
    /// run every one of them.
    fn clocks_wedged(&mut self, waited: Duration) {
        self.clocks_stale = true;
        if let Some(r) = self.report.as_mut() {
            // How long it has actually been, not the threshold that was
            // crossed: the first is a fact about this window and the second is
            // a fact about this program.
            invalidate_clocks(
                &mut r.clocks,
                &format!(
                    "no reply from the detection thread for {} s",
                    waited.as_secs()
                ),
            );
        }
    }

    /// The detection thread is gone — it panicked, or the channel closed.
    ///
    /// The clocks are the only fields the UI claims are seconds old, so they are
    /// the ones that have to lose their value here: a measured figure left under
    /// "Core Speed" would go on reading as a live sample of a clock nobody is
    /// sampling any more. Everything else in the report was a one-shot reading
    /// at collect time and is as true as it was.
    fn worker_stopped(&mut self) {
        self.collect_sent = None;
        self.clocks_sent = None;
        // The death is now the reason the clocks are gone, and it is the more
        // specific of the two.
        self.clocks_stale = false;
        if self.worker_dead {
            return;
        }
        self.worker_dead = true;
        if let Some(r) = self.report.as_mut() {
            invalidate_clocks(&mut r.clocks, "detection thread stopped");
            r.note("The detection thread stopped; clocks are no longer being refreshed.");
        }
    }

    fn tab_strip(&mut self, ui: &mut Ui) {
        let titles: Vec<&str> = Tab::ALL.iter().map(|t| t.title()).collect();
        let current = Tab::ALL.iter().position(|t| *t == self.tab).unwrap_or(0);
        if let Some(i) = skin::tab_strip(ui, &titles, current) {
            self.tab = Tab::ALL[i];
        }
    }

    /// The strip along the bottom, where CPU-Z keeps its version and its
    /// buttons — and where the tooltip legend lives, because the value boxes
    /// are too small to carry a provenance badge of their own.
    fn status_bar(&mut self, ui: &mut Ui, ctx: &Context) {
        ui.horizontal(|ui| {
            // CPU-Z's bottom bar is a version label on the left and buttons on
            // the right, and the window is narrow. The backend name moves to
            // this label's tooltip rather than competing for the same strip.
            ui.label(
                egui::RichText::new(format!(
                    "{}  ver. {}",
                    xcpuz_core::DISPLAY_NAME,
                    env!("CARGO_PKG_VERSION")
                ))
                .font(skin::small_font())
                .color(skin::LABEL_TEXT),
            )
            .on_hover_text(format!("{} backend", self.backend_name));
            if self.worker_dead {
                ui.label(
                    egui::RichText::new("detection stopped")
                        .font(skin::small_font())
                        .color(skin::ALARM_TEXT),
                )
                .on_hover_text(
                    "The detection thread is no longer running, so nothing on these tabs is being \
                     re-read.",
                );
            } else if self.clocks_stale {
                // The clock boxes already say why they are empty. This is for
                // the reader who is looking at the window rather than at one
                // box: something that should be moving has stopped.
                ui.label(
                    egui::RichText::new("clocks stale")
                        .font(skin::small_font())
                        .color(skin::ALARM_TEXT),
                )
                .on_hover_text(STALE_NOTE);
            } else {
                ui.label(
                    egui::RichText::new(skin::TOOLTIP_HINT)
                        .font(skin::small_font())
                        .color(skin::ABSENT_TEXT),
                )
                .on_hover_text(skin::TOOLTIP_LEGEND);
            }

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let busy = self.collect_sent.is_some();
                // Not while the clocks are stale: the one request the worker
                // already has is unanswered, and a pass queued behind it would
                // not run either. A button that looks like it worked and
                // changed nothing is worse than one that says why it is off.
                let can_refresh = !busy && !self.worker_dead && !self.clocks_stale;
                if ui
                    .add_enabled(can_refresh, egui::Button::new("Refresh"))
                    .on_hover_text("Run a full detection pass again")
                    .on_disabled_hover_text(if self.worker_dead {
                        "The detection thread has stopped; restart X-CPU-Z to detect again"
                    } else if self.clocks_stale {
                        STALE_NOTE
                    } else {
                        "A detection pass is already running"
                    })
                    .clicked()
                {
                    match self.requests.send(Request::Collect) {
                        Ok(()) => self.collect_sent = Some(Instant::now()),
                        // Reporting the failure beats a button that looks like
                        // it worked and changed nothing.
                        Err(_) => self.worker_stopped(),
                    }
                }
                if ui
                    .add_enabled(self.report.is_some(), egui::Button::new("Copy Report"))
                    .on_hover_text("Copy the whole report, with every field's provenance")
                    .clicked()
                {
                    if let Some(r) = self.report.as_ref() {
                        ctx.copy_text(xcpuz_core::text_report(r));
                    }
                }
                if busy {
                    ui.add(egui::Spinner::new().size(10.0));
                }
            });
        });
    }

    fn body(&mut self, ui: &mut Ui, ctx: &Context) {
        // The Bench tab measures this machine rather than reading it, so it is
        // usable before — and regardless of whether — detection finishes.
        if self.tab == Tab::Bench {
            self.bench.autostart(ctx);
            Dlg::page(ui, PAGE_W, PAGE_H, |d| self.bench.ui(d, ctx));
            return;
        }

        // Taken out for the duration of the frame so the tab renderers can
        // borrow it while they also take `&mut self` for their selections;
        // cloning a whole report every frame would be gratuitous.
        let Some(report) = self.report.take() else {
            ui.vertical_centered(|ui| {
                ui.add_space(24.0);
                if self.worker_dead {
                    // A spinner that will never stop is a worse answer than none.
                    ui.label(
                        egui::RichText::new(
                            "The detection thread stopped before it produced a report. Restart \
                             xcpuz to try again.",
                        )
                        .color(skin::ABSENT_TEXT),
                    );
                } else {
                    ui.add(egui::Spinner::new());
                    ui.add_space(8.0);
                    ui.label(
                        egui::RichText::new("Detecting hardware\u{2026}").color(skin::ABSENT_TEXT),
                    );
                }
            });
            return;
        };

        ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| match self.tab {
                Tab::Cpu => Dlg::page(ui, PAGE_W, PAGE_H, |d| {
                    cpu_tab(d, &report, &mut self.selection)
                }),
                // The one tab with no recovered template: CPU-Z's Caches dialog
                // is not among the extracted resources, so its rows follow each
                // other rather than being placed at invented coordinates.
                Tab::Caches => Sheet::page(ui, |s| caches_tab(s, &report)),
                Tab::Mainboard => Dlg::page(ui, PAGE_W, PAGE_H, |d| mainboard_tab(d, &report)),
                Tab::Memory => Dlg::page(ui, PAGE_W, PAGE_H, |d| memory_tab(d, &report)),
                Tab::Spd => Dlg::page(ui, PAGE_W, PAGE_H, |d| spd_tab(d, &report, &mut self.slot)),
                Tab::Graphics => Dlg::page(ui, PAGE_W, PAGE_H, |d| {
                    graphics_tab(d, &report, &mut self.gpu)
                }),
                Tab::Bench => {}
                Tab::About => Dlg::page(ui, PAGE_W, about_height(&report), |d| {
                    about_tab(d, &report, self.backend_name, ctx)
                }),
            });

        self.report = Some(report);
    }
}

/// What "clocks stale" means, wherever the strip or a button has to say it.
const STALE_NOTE: &str = "The detection thread has not answered the last request for a clock \
                          sample. The clock boxes show why they are empty rather than the reading \
                          from before it stopped answering, which is no longer a sample of \
                          anything. Nothing further is asked of it until it answers; a reply is \
                          taken whenever it arrives, however late, and the clocks resume. If it \
                          never does, restart xcpuz.";

impl eframe::App for App {
    fn update(&mut self, ctx: &Context, _frame: &mut eframe::Frame) {
        self.pump();
        // The Bench tab records which machine a score was measured on, and the
        // report is what names it. Set here rather than in the tab, because a
        // run can finish on a frame that is drawing a different one.
        self.bench.set_machine(
            self.report
                .as_ref()
                .map(Machine::from_report)
                .unwrap_or_default(),
        );
        self.bench.poll();

        egui::TopBottomPanel::top("tabs")
            .frame(skin::panel_frame(egui::Margin {
                left: 6.0,
                right: 6.0,
                top: 4.0,
                bottom: 0.0,
            }))
            .show_separator_line(false)
            .show(ctx, |ui| self.tab_strip(ui));
        egui::TopBottomPanel::bottom("status")
            .frame(skin::panel_frame(egui::Margin::symmetric(6.0, 4.0)))
            .show_separator_line(false)
            .show(ctx, |ui| self.status_bar(ui, ctx));
        egui::CentralPanel::default()
            .frame(skin::panel_frame(egui::Margin::symmetric(6.0, 6.0)))
            .show(ctx, |ui| self.body(ui, ctx));

        // Wake up when the next clock sample is due, or when the watchdog is.
        // Without this the app only repaints on input, so an idle window would
        // show a reading that stops ageing the moment the pointer leaves it —
        // and a wedged worker would go unnoticed until something moved the
        // mouse. A benchmark in flight paints on its own progress messages and
        // needs no timer of its own.
        // Already given up on the request in flight, and no new one goes out
        // until it is answered: the worker repaints the window itself if it
        // ever gets there, so there is nothing to wake up for.
        if self.report.is_some() && !self.worker_dead && !self.clocks_stale {
            let idle = self.outstanding().iter().flatten().count() == 0;
            let due = self
                .outstanding()
                .iter()
                .flatten()
                .map(|(sent, limit)| limit.saturating_sub(sent.elapsed()))
                .chain(idle.then(|| CLOCK_INTERVAL.saturating_sub(self.last_clocks.elapsed())))
                .min();
            if let Some(due) = due {
                ctx.request_repaint_after(due);
            }
        }
    }
}

/// The tab to open on, from `XCPUZ_TAB`.
///
/// Exists so a screenshot or a bug report can be taken on a given tab without
/// driving the UI; an unrecognised value falls back to CPU rather than failing,
/// because this is a convenience and not a contract.
fn initial_tab() -> Tab {
    let Ok(want) = std::env::var("XCPUZ_TAB") else {
        return Tab::Cpu;
    };
    Tab::ALL
        .into_iter()
        .find(|t| t.title().eq_ignore_ascii_case(want.trim()))
        .unwrap_or(Tab::Cpu)
}

// ------------------------------------------------------------------ the tabs

/// Dialog 129: a tall Processor group, Clocks and Cache side by side under it,
/// and an untitled strip holding the core counts and the Selection combo.
fn cpu_tab(d: &mut Dlg<'_>, r: &SystemReport, selection: &mut usize) {
    let options = selection_options(r);
    if *selection >= options.len() {
        *selection = 0;
    }

    d.group(2.0, 1.0, 257.0, 113.0, "Processor");
    d.label(9.0, 11.0, 39.0, "Name");
    d.value(52.0, 10.0, 140.0, &r.cpu.name);
    // CPU-Z fills this box with the vendor's logo. There is no logo to draw, so
    // it holds what the logo would have stood for.
    d.emblem(195.0, 10.0, 60.0, 43.0, &r.cpu.vendor);

    d.label(5.0, 22.0, 43.0, "Code Name");
    d.value(52.0, 21.0, 73.0, &r.cpu.codename);
    d.label(126.0, 22.0, 31.0, "Brand ID");
    d.value(161.0, 21.0, 31.0, &r.cpu.brand_id);

    d.label(7.0, 33.0, 41.0, "Package");
    d.value(52.0, 32.0, 140.0, &r.cpu.package);

    d.label(8.0, 44.0, 40.0, "Technology");
    d.value(52.0, 43.0, 38.0, &r.cpu.technology);
    d.label(98.0, 44.0, 42.0, "Core Voltage");
    d.value(
        144.0,
        43.0,
        48.0,
        &r.clocks.core_voltage.map(|v| format!("{v:.3} V")),
    );

    d.label(5.0, 59.0, 43.0, "Specification");
    d.value_tip(52.0, 58.0, 203.0, &r.cpu.name, SPEC_NOTE);

    d.label(10.0, 70.0, 38.0, "Family");
    d.value_tip(
        52.0,
        69.0,
        35.0,
        &r.cpu.family,
        &ident_note(&r.cpu.family, FAMILY_HELP),
    );
    d.label(96.0, 70.0, 36.0, "Model");
    d.value_tip(
        137.0,
        69.0,
        35.0,
        &r.cpu.model,
        &ident_note(&r.cpu.model, MODEL_HELP),
    );
    d.label(178.0, 70.0, 35.0, "Stepping");
    d.value_tip(
        220.0,
        69.0,
        35.0,
        &r.cpu.stepping,
        &ident_note(&r.cpu.stepping, ""),
    );

    d.label(8.0, 81.0, 40.0, "Ext. Family");
    d.value_tip(
        52.0,
        80.0,
        35.0,
        &r.cpu.ext_family,
        &ident_note(&r.cpu.ext_family, EXT_HELP),
    );
    d.label(95.0, 80.0, 37.0, "Ext. Model");
    d.value_tip(
        137.0,
        80.0,
        35.0,
        &r.cpu.ext_model,
        &ident_note(&r.cpu.ext_model, EXT_HELP),
    );
    d.label(180.0, 81.0, 33.0, "Revision");
    d.value(220.0, 80.0, 35.0, &r.cpu.revision);

    d.label(8.0, 92.0, 40.0, "Instructions");
    if r.cpu.instructions.is_empty() {
        let absent = Field::<String>::not_reported();
        d.block(
            52.0,
            91.0,
            203.0,
            18.0,
            &absent.display(),
            false,
            &skin::field_tip(&absent),
        );
    } else {
        d.block(
            52.0,
            91.0,
            203.0,
            18.0,
            &instruction_text(&r.cpu.instructions),
            true,
            &instruction_tip(&r.cpu.instructions),
        );
    }

    // Clocks and Cache share a row, as the template has them.
    d.group(2.0, 115.0, 119.0, 59.0, "Clocks");
    d.label(4.0, 126.0, 43.0, "Core Speed");
    d.value_tip(
        51.0,
        125.0,
        67.0,
        &selected_clock(r, *selection).map(|m| fmt_mhz(*m)),
        &format!("{}\n\n{}", clock_note(r), cache_scope_note(r, *selection)),
    );
    d.label(4.0, 137.0, 43.0, "Multiplier");
    d.value(
        51.0,
        136.0,
        67.0,
        &r.clocks.multiplier.map(|m| format!("x {m:.1}")),
    );
    d.label(4.0, 148.0, 43.0, "Bus Speed");
    d.value(51.0, 147.0, 67.0, &r.clocks.bus_mhz.map(|m| fmt_mhz(*m)));
    d.label(4.0, 159.0, 43.0, "Rated FSB");
    d.value(
        51.0,
        158.0,
        67.0,
        &r.clocks.rated_fsb_mhz.map(|m| fmt_mhz(*m)),
    );

    d.group(123.0, 115.0, 136.0, 59.0, "Cache");
    let scope = cache_scope_note(r, *selection);
    for (i, slot) in cache_slots(selected_caches(r, *selection))
        .iter()
        .enumerate()
    {
        let y = 125.0 + 11.0 * i as f32;
        d.label(126.0, y + 1.0, 27.0, &slot.label);
        match &slot.size {
            Ok(text) => {
                d.text_value(
                    156.0,
                    y,
                    66.0,
                    text,
                    &format!(
                        "{}: {}\n\n{scope}\n{CACHE_SOURCE_NOTE}",
                        slot.label, slot.detail
                    ),
                );
            }
            Err(why) => {
                d.absent(156.0, y, 66.0, why);
            }
        }
        match &slot.ways {
            Some(ways) => {
                d.text_value(
                    223.0,
                    y,
                    32.0,
                    ways,
                    &format!("{} associativity: {ways}\n\n{scope}", slot.label),
                );
            }
            None => {
                d.blank(
                    223.0,
                    y,
                    32.0,
                    "No associativity for this slot: the backend did not report one, or the slot \
                     holds more than one cache.",
                );
            }
        }
    }

    // The untitled bottom strip.
    d.group(2.0, 172.0, 257.0, 25.0, "");
    d.label(9.0, 182.0, 38.0, "Selection");
    let selected_text = options[*selection].clone();
    d.combo(
        51.0,
        180.0,
        63.0,
        "cpu-selection",
        &selected_text,
        options.len() > 1,
        |ui| {
            for (i, name) in options.iter().enumerate() {
                ui.selectable_value(selection, i, name.as_str());
            }
        },
    )
    .on_hover_text(selection_note(r, *selection));
    d.label(117.0, 182.0, 21.0, "Cores");
    d.value_tip(
        142.0,
        181.0,
        49.0,
        &r.topology.physical_cores,
        &cores_note(r),
    );
    d.label(192.0, 182.0, 30.0, "Threads");
    d.value_tip(
        226.0,
        181.0,
        29.0,
        &r.topology.logical_cores,
        &cores_note(r),
    );
}

/// The columns the Caches tab lines up, and their widths in dialog units.
const CACHE_COLUMNS: [(f32, &str); 4] = [
    (66.0, "Size"),
    (46.0, "Ways"),
    (46.0, "Line"),
    (38.0, "Shared"),
];

fn cache_table<'a>(s: &mut Sheet<'_>, caches: impl Iterator<Item = &'a CacheLevel>) {
    s.captions(&CACHE_COLUMNS);
    for c in caches {
        let cells = cache_cells(c);
        let detail = cache_detail_tip(c);
        s.cells(
            &cache_label(c),
            &[
                Cell::text(CACHE_COLUMNS[0].0, cells.size.clone(), detail.clone()),
                Cell::maybe(
                    CACHE_COLUMNS[1].0,
                    cells.ways,
                    detail.clone(),
                    "The source reported no associativity for this cache.",
                ),
                Cell::maybe(
                    CACHE_COLUMNS[2].0,
                    cells.line,
                    detail.clone(),
                    "The source reported no line size for this cache.",
                ),
                Cell::maybe(
                    CACHE_COLUMNS[3].0,
                    cells.shared,
                    format!("Logical processors sharing one instance.\n\n{detail}"),
                    "The source did not say how many logical processors share this cache.",
                ),
            ],
        );
    }
}

fn cache_detail_tip(c: &CacheLevel) -> String {
    format!(
        "{}: {}\n\n{CACHE_SOURCE_NOTE}",
        cache_label(c),
        crate::widgets::cache_detail(c)
    )
}

fn caches_tab(s: &mut Sheet<'_>, r: &SystemReport) {
    match cache_view(r) {
        CacheView::Flat([]) => {
            s.group("Caches", |s| {
                s.note("No cache descriptors were reported on this system.");
            });
        }
        CacheView::Flat(caches) => {
            s.group("Caches", |s| cache_table(s, caches.iter()));
        }
        CacheView::ByCluster { clusters, shared } => {
            for (name, caches) in clusters {
                s.group(name, |s| {
                    if caches.is_empty() {
                        s.note("No caches reported for this cluster.");
                    } else {
                        cache_table(s, caches.iter());
                    }
                });
            }
            if !shared.is_empty() {
                s.group("Shared", |s| {
                    s.note("Reported for the package, not for any one cluster.");
                    cache_table(s, shared.into_iter());
                });
            }
        }
    }
}

// ------------------------------------------------------------- mainboard

/// Dialog 131: a Motherboard group, a BIOS group and the Graphic Interface
/// group under it.
///
/// Every label here has the width the template gives it, which is the fix for
/// the one that used to read "CPU Microc\u{2026}": the sequential layout gave
/// every row the same 47-DLU label column, and this one needs 50.
fn mainboard_tab(d: &mut Dlg<'_>, r: &SystemReport) {
    let m = &r.mainboard;

    d.group(2.0, 1.0, 257.0, 87.0, "Motherboard");
    d.label(6.0, 14.0, 43.0, "Manufacturer");
    d.value(54.0, 13.0, 197.0, &m.manufacturer);

    // The template's Model row has a second, unlabelled box: the board
    // revision. The serial number and the UUID have no slot anywhere on the
    // dialog, so they hang off this row's hover with their provenance intact
    // rather than getting a box CPU-Z does not have.
    d.label(10.0, 25.0, 39.0, "Model");
    d.value_tip(54.0, 24.0, 126.0, &m.model, &board_identity_note(m));
    d.value_tip(181.0, 24.0, 70.0, &m.revision, REVISION_NOTE);

    d.label(6.0, 36.0, 43.0, "Bus Specs.");
    d.blank(54.0, 35.0, 197.0, BUS_SPECS_NOTE);

    // Chipset and southbridge get a vendor box, a part box and a revision box;
    // the LPC I/O controller gets the first two. xcpuz records one string per
    // part, so the string goes in the part box and the boxes it does not split
    // into say why they are empty.
    d.label(10.0, 51.0, 39.0, "Chipset");
    d.blank(54.0, 50.0, 46.0, PART_VENDOR_NOTE);
    d.value(101.0, 50.0, 104.0, &m.chipset);
    d.label(210.0, 51.0, 15.0, "Rev.");
    d.blank(227.0, 50.0, 24.0, PART_REV_NOTE);

    d.label(6.0, 62.0, 43.0, "Southbridge");
    d.blank(54.0, 61.0, 46.0, PART_VENDOR_NOTE);
    d.value(101.0, 61.0, 104.0, &m.southbridge);
    d.label(210.0, 62.0, 15.0, "Rev.");
    d.blank(227.0, 61.0, 24.0, PART_REV_NOTE);

    d.label(12.0, 73.0, 37.0, "LPCIO");
    d.blank(54.0, 72.0, 46.0, PART_VENDOR_NOTE);
    d.value(101.0, 72.0, 104.0, &m.lpcio);

    d.group(2.0, 90.0, 257.0, 49.0, "BIOS");
    d.label(13.0, 102.0, 36.0, "Brand");
    d.value(54.0, 101.0, 197.0, &m.bios_vendor);
    d.label(13.0, 113.0, 36.0, "Version");
    d.value(54.0, 112.0, 197.0, &m.bios_version);
    d.label(13.0, 124.0, 36.0, "Date");
    d.value(54.0, 123.0, 91.0, &m.bios_date);
    d.label(150.0, 124.0, 50.0, "CPU Microcode");
    d.value(206.0, 123.0, 45.0, &m.cpu_microcode);

    d.group(2.0, 143.0, 257.0, 48.0, "Graphic Interface");
    d.label(38.0, 154.0, 37.0, "Bus");
    d.blank(81.0, 153.0, 169.0, LINK_NOTE);
    d.label(5.0, 165.0, 70.0, "Transfer Rate");
    d.blank(81.0, 164.0, 56.0, LINK_NOTE);
    d.label(138.0, 165.0, 55.0, "Max. Supported");
    d.blank(197.0, 164.0, 53.0, LINK_NOTE);
    d.label(5.0, 176.0, 70.0, "Side Band Addressing");
    d.blank(81.0, 175.0, 56.0, LINK_NOTE);
    d.label(138.0, 176.0, 55.0, "Max. Supported");
    d.blank(197.0, 175.0, 53.0, LINK_NOTE);
}

const REVISION_NOTE: &str = "The board revision, in the unlabelled box CPU-Z keeps beside the \
                             model.";
const BUS_SPECS_NOTE: &str =
    "X-CPU-Z reads no bus specification for the board: nothing in the model \
                              carries one, so this box is empty on every platform rather than \
                              unread on this one.";
const PART_VENDOR_NOTE: &str = "X-CPU-Z records the chipset, the southbridge and the LPC I/O \
                                controller as one string each, which is in the box to the right. \
                                It does not split the vendor out, so this box is empty on every \
                                platform.";
const PART_REV_NOTE: &str =
    "X-CPU-Z records one string per chipset part and no revision of its own, \
                             so this box is empty on every platform.";
const LINK_NOTE: &str = "X-CPU-Z reads nothing about the graphics link \u{2014} not the bus, its \
                         transfer rate, nor side-band addressing. Nothing in the model carries \
                         any of them, so this group is empty on every platform. The link is also \
                         the one group here that describes neither the board nor the GPU, which \
                         is why the Graphics tab does not repeat it.";

/// The two board identifiers dialog 131 has no box for.
fn board_identity_note(m: &Mainboard) -> String {
    format!(
        "Serial number: {}\nUUID: {}\n\nCPU-Z's template has no box for either: they identify this \
         board rather than describing it, and both are longer than the boxes it does have.",
        m.serial.display_with_source(),
        m.uuid.display_with_source()
    )
}

// ---------------------------------------------------------------- memory

/// Dialog 132: the General group and CPU-Z's eleven-row Timings group.
fn memory_tab(d: &mut Dlg<'_>, r: &SystemReport) {
    let m = &r.memory;

    d.group(2.0, 1.0, 249.0, 48.0, "General");
    d.label(5.0, 12.0, 22.0, "Type");
    d.value(35.0, 11.0, 67.0, &m.kind);
    d.label(112.0, 12.0, 64.0, "Channel #");
    d.value(179.0, 11.0, 67.0, &m.channels);
    d.label(5.0, 23.0, 22.0, "Size");
    d.value(35.0, 22.0, 67.0, &m.total_bytes.map(|b| fmt_bytes(*b)));
    d.label(107.0, 23.0, 69.0, "DC Mode");
    d.blank(179.0, 22.0, 67.0, DC_MODE_NOTE);
    d.label(112.0, 34.0, 64.0, "Uncore Frequency");
    d.blank(179.0, 33.0, 67.0, UNCORE_NOTE);

    d.group(2.0, 50.0, 197.0, 136.0, "Timings");
    d.label(10.0, 60.0, 109.0, "DRAM Frequency");
    d.value_tip(
        127.0,
        59.0,
        57.0,
        &m.dram_mhz.map(|v| fmt_mhz(*v)),
        &bandwidth_note(m),
    );
    d.label(10.0, 71.0, 109.0, "FSB:DRAM");
    d.blank(127.0, 70.0, 57.0, FSB_RATIO_NOTE);
    d.label(10.0, 82.0, 109.0, "CAS# Latency (CL)");
    d.value(127.0, 81.0, 57.0, &m.cas_latency.map(timing));
    d.label(10.0, 93.0, 109.0, "RAS# to CAS# Delay (tRCD)");
    d.value(127.0, 92.0, 57.0, &m.trcd.map(timing));
    d.label(10.0, 104.0, 109.0, "RAS# Precharge (tRP)");
    d.value(127.0, 103.0, 57.0, &m.trp.map(timing));
    d.label(10.0, 115.0, 109.0, "Cycle Time (tRAS)");
    d.value(127.0, 114.0, 57.0, &m.tras.map(timing));
    d.label(10.0, 126.0, 109.0, "Bank Cycle Time (tRC)");
    d.value(127.0, 125.0, 57.0, &m.trc.map(timing));
    d.label(10.0, 137.0, 109.0, "Command Rate (CR)");
    d.value(127.0, 136.0, 57.0, &m.command_rate.map(|c| format!("{c}T")));
    d.label(10.0, 148.0, 109.0, "DRAM Idle Timer");
    d.blank(127.0, 147.0, 57.0, IDLE_TIMER_NOTE);
    d.label(10.0, 159.0, 109.0, "Total CAS# (tRDRAM)");
    d.blank(127.0, 158.0, 57.0, RDRAM_NOTE);
    d.label(10.0, 170.0, 109.0, "Row To Column (tRCD)");
    d.blank(127.0, 169.0, 57.0, SECOND_TRCD_NOTE);
}

const DC_MODE_NOTE: &str =
    "No dual-channel mode: X-CPU-Z records how many channels the controller \
                            has, in the box above, and nothing about how it interleaves them.";
const UNCORE_NOTE: &str =
    "X-CPU-Z reads no uncore frequency: nothing in the model carries one, so \
                           this box is empty on every platform.";
const FSB_RATIO_NOTE: &str =
    "X-CPU-Z derives no front-side-bus to DRAM ratio. The Clocks group on \
                              the CPU tab carries the bus speed one would be computed from, where \
                              the platform reports it.";
const IDLE_TIMER_NOTE: &str =
    "X-CPU-Z reads no DRAM idle timer: it is a chipset register nothing in \
                               the model carries.";
const RDRAM_NOTE: &str = "An RDRAM-era figure. Nothing X-CPU-Z reads reports it, so this box is \
                          empty on every platform.";
const SECOND_TRCD_NOTE: &str = "The template has a second RAS#-to-CAS# row. X-CPU-Z records one \
                                tRCD, which is in the row above; a second box showing the same \
                                figure would imply two readings.";

/// The one memory figure dialog 132 has no box for.
fn bandwidth_note(m: &Memory) -> String {
    format!(
        "Memory bandwidth: {}\n\nCPU-Z's Timings group has no box for a bandwidth figure, so it \
         hangs off the frequency row instead of getting one of its own.",
        m.bandwidth_mb_s
            .map(|b| format!("{b:.0} MB/s"))
            .display_with_source()
    )
}

// ------------------------------------------------------------------- spd

/// The Timings Table's rows: value y, label x, label width, label.
const SPD_TIMING_ROWS: [(f32, f32, f32, &str); 8] = [
    (100.0, 13.0, 48.0, "Frequency"),
    (111.0, 5.0, 56.0, "CAS# Latency"),
    (122.0, 5.0, 56.0, "RAS# to CAS#"),
    (133.0, 5.0, 56.0, "RAS# Precharge"),
    (144.0, 16.0, 45.0, "tRAS"),
    (155.0, 16.0, 45.0, "tRC"),
    (166.0, 6.0, 55.0, "Command Rate"),
    (177.0, 23.0, 38.0, "Voltage"),
];

/// The two rows of [`SPD_TIMING_ROWS`] the module itself reports, which are the
/// only cells of the table xcpuz has anything to put in.
const SPD_FREQUENCY_ROW: usize = 0;
const SPD_VOLTAGE_ROW: usize = 7;

/// Where the Timings Table's four profile columns start, and how wide they are.
const SPD_PROFILE_X: f32 = 65.0;
const SPD_PROFILE_STEP: f32 = 48.0;
const SPD_PROFILE_W: f32 = 47.0;

/// Dialog 133: the slot selector with the selected module's SPD fields, and the
/// four-profile timings table under it.
fn spd_tab(d: &mut Dlg<'_>, r: &SystemReport, slot: &mut usize) {
    d.group(2.0, 1.0, 257.0, 83.0, "Memory Slot Selection");
    if r.memory.modules.is_empty() {
        d.paragraph(6.0, 13.0, 247.0, 64.0, &no_modules_text(r));
        d.group(2.0, 85.0, 257.0, 106.0, "Timings Table");
        d.paragraph(6.0, 97.0, 247.0, 30.0, NO_PROFILES_TEXT);
        return;
    }

    *slot = (*slot).min(r.memory.modules.len() - 1);
    let selected = r.memory.modules[*slot].slot.clone();
    d.combo(
        4.0,
        12.0,
        57.0,
        "spd-slot",
        &selected,
        r.memory.modules.len() > 1,
        |ui| {
            for (i, m) in r.memory.modules.iter().enumerate() {
                ui.selectable_value(slot, i, m.slot.as_str());
            }
        },
    )
    .on_hover_text("Which module's SPD every box on this tab describes.")
    .on_disabled_hover_text("There is one module to describe, so there is nothing to choose.");

    let m = &r.memory.modules[*slot];

    // The left column: the module as its SPD describes itself. The box beside
    // the selector has no label of its own in the template; it is the type.
    d.value_tip(63.0, 14.0, 85.0, &m.kind, MODULE_TYPE_NOTE);
    d.label(3.0, 27.0, 56.0, "Max Bandwidth");
    d.value_tip(
        63.0,
        26.0,
        85.0,
        &m.rated_mhz.map(|v| fmt_mhz(*v)),
        RATED_NOTE,
    );
    d.label(6.0, 38.0, 53.0, "Module Manuf.");
    d.value(63.0, 37.0, 85.0, &m.manufacturer);
    d.label(6.0, 49.0, 53.0, "DRAM Manuf.");
    d.blank(63.0, 48.0, 85.0, DRAM_MANUF_NOTE);
    d.label(10.0, 60.0, 49.0, "Part Number");
    d.value(63.0, 59.0, 85.0, &m.part_number);
    d.label(3.0, 71.0, 56.0, "Serial Number");
    d.value(63.0, 70.0, 85.0, &m.serial);

    d.label(150.0, 16.0, 41.0, "Module Size");
    d.value(194.0, 14.0, 62.0, &m.size_bytes.map(|b| fmt_bytes(*b)));
    d.label(150.0, 27.0, 41.0, "SPD Ext.");
    d.blank(194.0, 26.0, 62.0, SPD_EXT_NOTE);
    d.label(150.0, 38.0, 41.0, "Week/Year");
    d.value(194.0, 37.0, 62.0, &m.week_year);
    d.label(150.0, 49.0, 41.0, "Buffered");
    d.blank(194.0, 48.0, 62.0, BUFFERED_NOTE);
    d.label(150.0, 60.0, 41.0, "Correction");
    d.value_tip(194.0, 59.0, 62.0, &m.ecc.map(yes_no), ECC_NOTE);
    d.label(150.0, 71.0, 41.0, "Registered");
    d.value(194.0, 71.0, 62.0, &m.registered.map(yes_no));

    d.group(2.0, 85.0, 257.0, 106.0, "Timings Table");
    for i in 0..4 {
        d.label(
            SPD_PROFILE_X + SPD_PROFILE_STEP * i as f32,
            90.0,
            SPD_PROFILE_W,
            &format!("Profile #{}", i + 1),
        );
    }
    for (row, &(y, label_x, label_w, label)) in SPD_TIMING_ROWS.iter().enumerate() {
        d.label(label_x, y + 1.0, label_w, label);
        for column in 0..4 {
            let x = SPD_PROFILE_X + SPD_PROFILE_STEP * column as f32;
            // xcpuz decodes no per-profile SPD table. The first column is the
            // only one with anything to put in it, and only for the two rows
            // the module itself reports; every other cell says so rather than
            // repeating a figure under a profile that was never read.
            match (column, row) {
                (0, SPD_FREQUENCY_ROW) => {
                    d.value_tip(
                        x,
                        y,
                        SPD_PROFILE_W,
                        &m.rated_mhz.map(|v| fmt_mhz(*v)),
                        PROFILE_FREQUENCY_NOTE,
                    );
                }
                (0, SPD_VOLTAGE_ROW) => {
                    d.value_tip(
                        x,
                        y,
                        SPD_PROFILE_W,
                        &m.voltage.map(|v| format!("{v:.2} V")),
                        PROFILE_VOLTAGE_NOTE,
                    );
                }
                (0, _) => {
                    d.blank(x, y, SPD_PROFILE_W, PROFILE_ONE_NOTE);
                }
                _ => {
                    d.blank(x, y, SPD_PROFILE_W, OTHER_PROFILES_NOTE);
                }
            }
        }
    }
}

const NO_PROFILES_TEXT: &str = "CPU-Z fills this table from the module's own SPD EEPROM. There is \
                                no module to read one from, so there are no profiles to show.";
const MODULE_TYPE_NOTE: &str =
    "The module type, in the unlabelled box CPU-Z keeps beside the slot \
                                selector.";
const RATED_NOTE: &str = "CPU-Z writes this slot as a transfer rate with the clock in brackets. \
                          xcpuz records the module's rated clock alone, so the box shows the \
                          clock: doubling it to make a DDR label true would be arithmetic nobody \
                          read.";
const DRAM_MANUF_NOTE: &str =
    "X-CPU-Z records the module's manufacturer, in the box above, and not \
                               the maker of the DRAM dies on it: the SPD field for it is not \
                               decoded on any platform.";
const SPD_EXT_NOTE: &str = "X-CPU-Z does not decode the SPD extension block, so nothing here \
                            establishes whether the module carries an XMP or EXPO profile.";
const BUFFERED_NOTE: &str = "X-CPU-Z records whether the module is registered, in the box below. \
                             The separate SPD buffered flag is not decoded on any platform.";
const ECC_NOTE: &str = "CPU-Z's Correction box. This is the module's own SPD error-correction \
                        flag; it does not say whether the memory controller has ECC enabled.";
const PROFILE_ONE_NOTE: &str = "X-CPU-Z decodes no SPD timing profiles. The two boxes this column \
                                does fill are the module's own rated figures, not a profile that \
                                was read from it.";
const OTHER_PROFILES_NOTE: &str = "X-CPU-Z decodes no SPD timing profiles, so there is no second, \
                                   third or fourth profile to show.";
const PROFILE_FREQUENCY_NOTE: &str = "The module's rated clock, which the Max Bandwidth box above \
                                      shows as well. xcpuz decodes no SPD profile table, so this \
                                      column carries the module's own figures rather than its \
                                      first profile.";
const PROFILE_VOLTAGE_NOTE: &str = "The module's rated voltage, which is the one figure on this \
                                    tab the upper group has no box for. xcpuz decodes no SPD \
                                    profile table, so this column carries the module's own figures \
                                    rather than its first profile.";

/// Why the SPD tab is empty, and whether that is permanent.
fn no_modules_text(r: &SystemReport) -> String {
    let mut s = String::from("No memory modules are enumerable on this system.");
    if r.notes.is_empty() {
        s.push_str(
            " This is usually permanent rather than a transient failure: soldered memory has no \
             SPD EEPROM to read, and some platforms expose no SMBus interface at all.",
        );
    } else {
        for n in &r.notes {
            s.push_str(&format!("  \u{2022} {n}"));
        }
    }
    s
}

// -------------------------------------------------------------- graphics

/// Dialog 203: the device selector, the GPU group with its logo slot, and the
/// Clocks and Memory groups under it.
fn graphics_tab(d: &mut Dlg<'_>, r: &SystemReport, gpu: &mut usize) {
    d.group(2.0, 1.0, 257.0, 28.0, "Display Device Selection");
    if r.gpus.is_empty() {
        d.paragraph(9.0, 12.0, 243.0, 14.0, NO_DEVICE_TEXT);
        d.group(2.0, 31.0, 257.0, 68.0, "GPU");
        d.paragraph(9.0, 42.0, 243.0, 40.0, NO_DEVICE_DETAIL);
        return;
    }

    *gpu = (*gpu).min(r.gpus.len() - 1);
    let selected = gpu_title(r, *gpu);
    d.combo(
        9.0,
        12.0,
        133.0,
        "gpu-select",
        &selected,
        r.gpus.len() > 1,
        |ui| {
            for i in 0..r.gpus.len() {
                ui.selectable_value(gpu, i, gpu_title(r, i));
            }
        },
    )
    .on_hover_text("Which display device every box on this tab describes.")
    .on_disabled_hover_text("One display device was enumerated, so there is nothing to choose.");
    d.label(145.0, 14.0, 37.0, "Perf Level");
    d.combo(
        187.0,
        12.0,
        66.0,
        "gpu-perf-level",
        "\u{2014}",
        false,
        |_| {},
    )
    .on_hover_text(PERF_LEVEL_NOTE)
    .on_disabled_hover_text(PERF_LEVEL_NOTE);

    let g = &r.gpus[*gpu];
    d.group(2.0, 31.0, 257.0, 68.0, "GPU");
    d.label(13.0, 40.0, 39.0, "Name");
    d.value(57.0, 39.0, 139.0, &g.name);
    // CPU-Z fills this slot with the vendor's logo. The same drawn package the
    // CPU tab's slot carries goes here, tinted to the vendor the device
    // reports, and the vendor itself is on its hover: the template has no box
    // for it anywhere else on the dialog.
    d.logo(202.0, 39.0, 24.0, 21.0, &g.vendor);
    d.label(4.0, 51.0, 48.0, "Board Manuf.");
    d.value(57.0, 50.0, 139.0, &g.board_manufacturer);
    d.label(9.0, 62.0, 43.0, "Code Name");
    d.value(57.0, 61.0, 63.0, &g.codename);
    d.label(125.0, 62.0, 27.0, "Revision");
    d.value(157.0, 61.0, 39.0, &g.revision);
    d.label(12.0, 73.0, 40.0, "Technology");
    d.value(57.0, 72.0, 63.0, &g.technology);
    d.label(125.0, 73.0, 27.0, "TDP");
    d.value(157.0, 72.0, 39.0, &g.tdp_watts.map(|w| format!("{w:.0} W")));
    d.label(3.0, 84.0, 49.0, "ROPs / TMUs");
    d.value(57.0, 83.0, 63.0, &g.rops_tmus);
    d.label(125.0, 84.0, 27.0, "Cores");
    d.value(157.0, 83.0, 39.0, &g.cores);

    // Clocks and Memory share a row, as the template has them, and the Memory
    // group is the taller of the two.
    d.group(2.0, 100.0, 124.0, 48.0, "Clocks");
    d.group(129.0, 100.0, 129.0, 61.0, "Memory");
    d.label(9.0, 111.0, 43.0, "GFX Core");
    d.value(57.0, 110.0, 63.0, &g.core_mhz.map(|v| fmt_mhz(*v)));
    d.label(131.0, 111.0, 39.0, "Size");
    d.value(178.0, 110.0, 71.0, &g.memory_bytes.map(|b| fmt_bytes(*b)));
    d.label(9.0, 122.0, 43.0, "Shader / SoC");
    d.value(57.0, 121.0, 63.0, &g.shader_mhz.map(|v| fmt_mhz(*v)));
    d.label(131.0, 122.0, 39.0, "Type");
    d.value(178.0, 121.0, 71.0, &g.memory_kind);
    d.label(9.0, 133.0, 43.0, "Memory");
    d.value(57.0, 132.0, 63.0, &g.memory_mhz.map(|v| fmt_mhz(*v)));
    d.label(131.0, 133.0, 39.0, "Vendor");
    d.blank(178.0, 132.0, 71.0, MEMORY_VENDOR_NOTE);
    d.label(131.0, 145.0, 39.0, "Bus Width");
    d.value(
        178.0,
        144.0,
        71.0,
        &g.bus_width_bits.map(|b| format!("{b} bit")),
    );
}

const NO_DEVICE_TEXT: &str = "No graphics device could be enumerated.";
const NO_DEVICE_DETAIL: &str = "There is nothing to describe: the backend enumerated no display \
                                device, so every box in this group would be empty and none of them \
                                would say anything about the hardware.";
const PERF_LEVEL_NOTE: &str = "CPU-Z switches between a GPU's performance levels here and shows \
                               the clocks of the one chosen. xcpuz reads no performance-level \
                               table, so there is nothing to choose between: the clocks below are \
                               the single set the backend reported.";
const MEMORY_VENDOR_NOTE: &str = "X-CPU-Z reads no memory vendor for a display device: nothing in \
                                  the model carries one, so this box is empty on every platform.";

// ----------------------------------------------------------------- about

/// Where the About page's groups sit, and how tall the notes make it.
const ABOUT_NOTES_Y: f32 = 257.0;
const ABOUT_NOTES_HEADER: f32 = 9.0;
/// Three rows of the small font, which holds every note this project's backends
/// produce; a longer one ellipsises and keeps the whole of itself on hover.
const ABOUT_NOTE_H: f32 = 26.0;

/// How tall the About page is, which depends on how many notes the pass left.
///
/// Taller than dialog 134, and the one page here that is: it carries the
/// provenance legend and the detection notes, neither of which CPU-Z's About
/// page has anything like. The page is in a scroll area, so the height is
/// computed rather than clipped.
fn about_height(r: &SystemReport) -> f32 {
    if r.notes.is_empty() {
        ABOUT_NOTES_Y
    } else {
        ABOUT_NOTES_Y + ABOUT_NOTES_HEADER + ABOUT_NOTE_H * r.notes.len() as f32 + 7.0
    }
}

/// Dialog 134's arrangement, with this program's content in it.
///
/// None of CPU-Z's About text is reproduced: its author, its validator and its
/// website are theirs to put on a page. What fills the same shapes is ours —
/// this build's version and backend, the host rows where the template has the
/// system ones, the provenance legend that the value tooltips are the other
/// half of, the report button in the tools slot, and the pass's notes.
fn about_tab(d: &mut Dlg<'_>, r: &SystemReport, backend: &'static str, ctx: &Context) {
    d.group(2.0, 1.0, 257.0, 45.0, "About X-CPU-Z");
    d.label(6.0, 10.0, 43.0, "Version");
    d.text_value(
        52.0,
        9.0,
        86.0,
        env!("CARGO_PKG_VERSION"),
        "The version of this build",
    );
    d.label(6.0, 21.0, 43.0, "Backend");
    d.text_value(
        52.0,
        20.0,
        86.0,
        backend,
        "The platform backend that produced this report",
    );
    d.paragraph(6.0, 31.0, 245.0, 12.0, ABOUT_LINE);

    d.group(1.0, 48.0, 258.0, 80.0, "Host");
    d.label(5.0, 59.0, 58.0, "Operating System");
    d.value(66.0, 58.0, 191.0, &r.host.os_name);
    d.label(5.0, 70.0, 58.0, "Version");
    d.value(66.0, 69.0, 191.0, &r.host.os_version);
    d.label(5.0, 81.0, 58.0, "Kernel");
    d.value(66.0, 80.0, 191.0, &r.host.kernel);
    d.label(5.0, 92.0, 58.0, "Architecture");
    d.value(66.0, 91.0, 191.0, &r.host.arch);
    d.label(5.0, 103.0, 58.0, "Host Name");
    d.value(66.0, 102.0, 191.0, &r.host.hostname);
    d.label(5.0, 114.0, 58.0, "Elevated");
    d.value_tip(
        66.0,
        113.0,
        191.0,
        &r.host.elevated.map(yes_no),
        ELEVATED_NOTE,
    );

    // The legend for the tooltips every value box carries. CPU-Z has no such
    // thing because CPU-Z shows no provenance; dropping it to match would make
    // the page tidier and the tool less honest.
    d.group(1.0, 131.0, 258.0, 90.0, "Provenance");
    d.paragraph(5.0, 140.0, 250.0, 20.0, PROVENANCE_LINE);
    for (i, source) in [
        Source::Hardware,
        Source::OperatingSystem,
        Source::Firmware,
        Source::Measured,
        Source::Table,
    ]
    .into_iter()
    .enumerate()
    {
        let y = 162.0 + 11.0 * i as f32;
        d.label(5.0, y + 1.0, 46.0, source.label());
        d.text_value(
            52.0,
            y,
            205.0,
            skin::source_help(source),
            &format!(
                "A value whose tooltip says \"Source: {}\" was {}.",
                source.label(),
                skin::source_help(source)
            ),
        );
    }

    // The template's Tools group, which is where CPU-Z keeps its report button.
    d.group(1.0, 224.0, 190.0, 30.0, "Tools");
    // Always enabled: this page is only drawn once a pass has produced a
    // report, and a report of nothing but reasons is still a report worth
    // pasting into a bug.
    let copy = d
        .button(10.0, 234.0, 86.0, 13.0, "Copy Report", true)
        .on_hover_text("Copy the whole report, with every field's provenance");
    if copy.clicked() {
        ctx.copy_text(xcpuz_core::text_report(r));
    }
    d.paragraph(100.0, 232.0, 88.0, 20.0, TOOLS_LINE);

    if !r.notes.is_empty() {
        // Why a field is missing, or how one was obtained, is often the most
        // useful thing the pass produced; it should not be buried.
        let h = ABOUT_NOTES_HEADER + ABOUT_NOTE_H * r.notes.len() as f32 + 4.0;
        d.group(1.0, ABOUT_NOTES_Y, 258.0, h, "Notes");
        for (i, note) in r.notes.iter().enumerate() {
            let y = ABOUT_NOTES_Y + ABOUT_NOTES_HEADER + ABOUT_NOTE_H * i as f32;
            d.paragraph(5.0, y, 250.0, ABOUT_NOTE_H, note);
        }
    }
}

const ABOUT_LINE: &str = "Every value on these tabs carries the source it was read from.";
const TOOLS_LINE: &str = "Every field, with its source.";
const PROVENANCE_LINE: &str = "A value's tooltip carries the whole value and one of the sources \
                               below. A box with a grey em dash in it has no reading at all, and \
                               its tooltip says why.";
const ELEVATED_NOTE: &str = "Whether this process has the privileges an MSR-class read needs. \
                             Boxes elsewhere that say \"needs privilege\" are the ones this \
                             decides.";

// -------------------------------------------------------------------- bits

/// Drop the values that only a refresh keeps true.
///
/// The current clock and the per-cluster clocks are the only fields the UI
/// presents as a reading from a second ago; the rest of the report is a one-shot
/// reading from collect time and stays as true as it was. Keeping a frequency
/// once nothing is re-reading it would show the last sample as the live one, and
/// a figure like that is worse than the reason it is gone.
fn invalidate_clocks(clocks: &mut Clocks, why: &str) {
    clocks.core_mhz = Field::Unknown(Missing::Error(why.to_string()));
    for (_, f) in clocks.per_cluster_mhz.iter_mut() {
        *f = Field::Unknown(Missing::Error(why.to_string()));
    }
}

/// What the identification rows mean here, which is not what CPU-Z means by the
/// same four labels: `x86::fill` puts the effective family (the base CPUID field
/// with the extended one folded in as the vendor defines the fold) in `family`
/// and the raw extended field in `ext_family`, while CPU-Z splits the same two
/// numbers the other way round. Both are correct readings of the same CPUID
/// leaf; a reader comparing the two tools needs to know which is on screen.
const FAMILY_HELP: &str = "Effective family: the base CPUID family with the extended family \
                           folded in, as the vendor defines it. CPU-Z shows the raw base field \
                           under this label, so the two tools disagree here by convention, not \
                           about the silicon.";
const MODEL_HELP: &str = "Effective model: the base CPUID model with the extended model folded \
                          in. CPU-Z shows the raw base field under this label.";
const EXT_HELP: &str = "The raw CPUID extended field, not the effective value. CPU-Z shows the \
                        effective value under this label.";
const SPEC_NOTE: &str = "CPU-Z's Specification is the part's own marketing string, which is the \
                         same brand string the Name box shows. It is one reading, shown in the \
                         two places the template has for it.";

/// The identification boxes are 35 DLU wide, which holds a decimal number and
/// not a decimal and a hexadecimal one. Vendor documentation quotes these
/// fields in hex, so the hex form goes where there is room for it.
fn ident_note(f: &Field<u32>, help: &str) -> String {
    let hex = match f.value() {
        Some(v) => format!("0x{v:X} in hexadecimal."),
        None => String::new(),
    };
    match (hex.is_empty(), help.is_empty()) {
        (true, true) => String::new(),
        (true, false) => help.to_string(),
        (false, true) => hex,
        (false, false) => format!("{hex}\n\n{help}"),
    }
}

fn gpu_title(r: &SystemReport, i: usize) -> String {
    match r.gpus[i].name.value() {
        Some(name) => name.clone(),
        None => format!("Display device #{}", i + 1),
    }
}

fn timing(v: &f64) -> String {
    // Memory timings are whole clock cycles whenever the backend read them from
    // SPD; the float only exists for the half-cycle CAS latencies DDR allows.
    if (v - v.round()).abs() < 0.01 {
        format!("{v:.0} clocks")
    } else {
        format!("{v:.1} clocks")
    }
}

fn yes_no(b: &bool) -> &'static str {
    if *b {
        "yes"
    } else {
        "no"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whole_cycle_timings_lose_the_decimal() {
        assert_eq!(timing(&16.0), "16 clocks");
        assert_eq!(timing(&16.5), "16.5 clocks");
    }

    #[test]
    fn the_identification_hover_carries_the_hexadecimal_form() {
        let note = ident_note(&Field::hw(154), MODEL_HELP);
        assert!(note.starts_with("0x9A in hexadecimal."));
        assert!(note.contains("extended model folded in"));
        // No value, no hex claim.
        assert_eq!(ident_note(&Field::na(), MODEL_HELP), MODEL_HELP);
        assert_eq!(ident_note(&Field::na(), ""), "");
        assert_eq!(ident_note(&Field::hw(6), ""), "0x6 in hexadecimal.");
    }

    #[test]
    fn a_clock_nobody_is_reading_loses_its_value_and_says_why() {
        let mut clocks = Clocks {
            core_mhz: Field::measured(4421.8),
            max_mhz: Field::measured(4491.0),
            per_cluster_mhz: vec![
                ("Super".to_string(), Field::measured(4421.8)),
                ("Efficiency".to_string(), Field::measured(2592.0)),
            ],
            ..Default::default()
        };
        invalidate_clocks(&mut clocks, "detection thread stopped");

        assert_eq!(
            clocks.core_mhz.display(),
            "\u{2014} (error: detection thread stopped)"
        );
        for (name, f) in &clocks.per_cluster_mhz {
            assert!(!f.is_known(), "{name} kept a stale reading");
        }
        // Max Clock was never presented as a live reading, so it survives.
        assert_eq!(clocks.max_mhz.value(), Some(&4491.0));
    }

    #[test]
    fn gpu_titles_fall_back_to_the_index() {
        let mut r = SystemReport {
            gpus: vec![xcpuz_core::Gpu::default(), xcpuz_core::Gpu::default()],
            ..Default::default()
        };
        r.gpus[0].name = Field::os("Apple M1 Pro GPU".to_string());
        assert_eq!(gpu_title(&r, 0), "Apple M1 Pro GPU");
        assert_eq!(gpu_title(&r, 1), "Display device #2");
    }

    /// The shape this host really reports, as the `dump` example prints it: an
    /// Apple M5 with two kinds of core, no x86 identification fields, a
    /// measured performance-cluster clock and an efficiency cluster whose
    /// reading failed.
    fn host_report() -> SystemReport {
        use xcpuz_core::{CacheKind, CoreCluster};

        let cache = |level: u8, kind: CacheKind, size: u64, instances: u32| CacheLevel {
            level,
            kind,
            size_bytes: size,
            instances,
            ways: None,
            line_bytes: Some(64),
            sets: None,
            shared_by: None,
        };
        let fast = vec![
            cache(1, CacheKind::Instruction, 192 * 1024, 4),
            cache(1, CacheKind::Data, 128 * 1024, 4),
            cache(2, CacheKind::Unified, 16 * 1024 * 1024, 1),
        ];
        let slow = vec![
            cache(1, CacheKind::Instruction, 128 * 1024, 6),
            cache(1, CacheKind::Data, 64 * 1024, 6),
            cache(2, CacheKind::Unified, 6 * 1024 * 1024, 1),
        ];

        let mut r = SystemReport::default();
        r.cpu.name = Field::os("Apple M5".to_string());
        r.cpu.vendor = Field::os("Apple".to_string());
        r.cpu.codename = Field::os("Apple M5".to_string());
        r.cpu.package = Field::os("SoC (soldered)".to_string());
        r.cpu.revision = Field::Unknown(Missing::NoPlatformApi);
        r.cpu.family = Field::na();
        r.cpu.instructions = [
            "NEON", "FP16", "BF16", "AES", "SHA1", "SHA2", "SHA3", "SHA512", "CRC32", "LSE",
            "LSE2", "RDM", "DotProd", "I8MM", "JSCVT", "FCMA", "FlagM", "SME", "PAuth",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        r.caches = fast.iter().chain(slow.iter()).cloned().collect();
        r.topology.physical_cores = Field::os(10);
        r.topology.logical_cores = Field::os(10);
        r.topology.clusters = vec![
            CoreCluster {
                name: "Super".to_string(),
                physical_cores: Some(4),
                logical_cores: 4,
                max_mhz: Some(4368.5),
                caches: fast,
            },
            CoreCluster {
                name: "Efficiency".to_string(),
                physical_cores: Some(6),
                logical_cores: 6,
                max_mhz: None,
                caches: slow,
            },
        ];
        r.clocks.core_mhz = Field::measured(4368.5);
        r.clocks.max_mhz = Field::measured(4368.5);
        r.clocks.multiplier = Field::na();
        r.clocks.bus_mhz = Field::na();
        r.clocks.core_voltage = Field::Unknown(Missing::NoPlatformApi);
        r.clocks.per_cluster_mhz = vec![
            ("Super".to_string(), Field::measured(4368.5)),
            (
                "Efficiency".to_string(),
                Field::Unknown(Missing::Error("QoS steering did not hold".into())),
            ),
        ];
        r.memory.kind = Field::os("LPDDR (on-package)".to_string());
        r.memory.total_bytes = Field::os(16 * 1024 * 1024 * 1024);
        r.memory.cas_latency = Field::needs_driver("SPD/SMBus needs a kernel extension");
        r.mainboard.manufacturer = Field::os("Apple Inc.".to_string());
        r.mainboard.model = Field::fw("Mac17,2".to_string());
        r.mainboard.uuid = Field::os("B2F1C7A4-3D5E-4F60-9A8B-0C1D2E3F4A5B".to_string());
        r.host.os_name = Field::os("macOS".to_string());
        r.host.kernel = Field::os("Darwin 27.2.0".to_string());
        r.host.elevated = Field::os(false);
        r.note("MIDR_EL1 is not readable from userspace on macOS; identification uses sysctl.");
        r
    }

    /// What this host's graphics and firmware really look like, added to
    /// [`host_report`]: an integrated GPU whose code name is the IOKit
    /// accelerator node, which is wider than the box the template gives it.
    fn host_graphics(r: &mut SystemReport) {
        let g = xcpuz_core::Gpu {
            name: Field::os("Apple M5 GPU".to_string()),
            vendor: Field::os("Apple".to_string()),
            codename: Field::fw("AGXAcceleratorG17G".to_string()),
            cores: Field::fw(10),
            memory_bytes: r.memory.total_bytes.clone(),
            memory_kind: Field::os("Unified (LPDDR)".to_string()),
            core_mhz: Field::fw(1398.0),
            shader_mhz: Field::fw(1398.0),
            rops_tmus: Field::na(),
            bus_width_bits: Field::not_reported(),
            ..Default::default()
        };
        r.gpus.push(g);
    }

    /// A machine with sockets and a readable SPD, which this host is not: the
    /// SPD tab's boxes are only exercised by a report that has a module in it.
    fn ddr_report() -> SystemReport {
        let mut r = SystemReport::default();
        r.memory.kind = Field::os("DDR5".to_string());
        r.memory.total_bytes = Field::os(32 * 1024 * 1024 * 1024);
        r.memory.channels = Field::os(2);
        r.memory.dram_mhz = Field::hw(2800.0);
        r.memory.cas_latency = Field::hw(36.0);
        r.memory.command_rate = Field::hw(2);
        r.memory.bandwidth_mb_s = Field::measured(44800.0);
        for (i, slot) in ["DIMM0", "DIMM1"].into_iter().enumerate() {
            r.memory.modules.push(xcpuz_core::MemoryModule {
                slot: slot.to_string(),
                size_bytes: Field::fw(16 * 1024 * 1024 * 1024),
                kind: Field::fw("DDR5-5600".to_string()),
                manufacturer: Field::fw("Micron Technology".to_string()),
                part_number: Field::fw("MTC16C2085S1EC56BA1".to_string()),
                serial: Field::fw(format!("E4F1A2{i}0")),
                week_year: Field::fw("18/2025".to_string()),
                rated_mhz: Field::fw(2800.0),
                voltage: Field::fw(1.1),
                ecc: Field::fw(false),
                registered: Field::fw(false),
            });
        }
        r.mainboard.chipset = Field::fw("Intel Z790".to_string());
        r.mainboard.cpu_microcode = Field::hw("0x12B".to_string());
        r
    }

    /// An app with the worker's end of both channels in the test's hands.
    ///
    /// The two ways detection can fail cannot be asked of a real worker: one
    /// where the thread dies, and one where it stays alive and never answers.
    /// The store is the detached one, so nothing here touches the real file.
    fn detached_app() -> (App, Sender<Response>, Receiver<Request>) {
        let (req_tx, req_rx) = mpsc::channel();
        let (res_tx, res_rx) = mpsc::channel();
        let app = App::with_worker(req_tx, res_rx, Bench::default());
        (app, res_tx, req_rx)
    }

    /// An `Instant` that far in the past, to stand in for time passing.
    fn ago(d: Duration) -> Instant {
        Instant::now()
            .checked_sub(d)
            .expect("the monotonic clock to be older than this program's own timeouts")
    }

    /// Hand the app a finished detection pass.
    fn deliver_report(app: &mut App, responses: &Sender<Response>, r: SystemReport) {
        responses
            .send(Response::Full {
                backend: "test",
                report: Box::new(r),
            })
            .expect("the app holds the receiver");
        app.pump();
    }

    #[test]
    fn a_pass_that_is_merely_slow_keeps_its_reading() {
        // The watchdog's whole risk is firing on a legitimate pass. On macOS a
        // clocks refresh measures the frequency for tens of milliseconds, and
        // under load that stretches, so the timeout is orders of magnitude
        // above the nominal cost rather than a small multiple of it.
        assert!(
            CLOCK_TIMEOUT >= CLOCK_INTERVAL * 5,
            "the timeout has to allow several refresh intervals"
        );
        assert!(
            CLOCK_TIMEOUT >= Duration::from_millis(100) * 20,
            "the timeout has to dwarf the cost of a measured refresh"
        );

        let (mut app, responses, requests) = detached_app();
        deliver_report(&mut app, &responses, host_report());
        assert!(matches!(requests.try_recv(), Ok(Request::Collect)));

        // A sample is due, so one goes out.
        app.last_clocks = ago(CLOCK_INTERVAL);
        app.pump();
        assert!(matches!(requests.try_recv(), Ok(Request::Clocks)));
        assert!(app.clocks_sent.is_some());

        // Outstanding, but not for long enough.
        app.clocks_sent = Some(ago(CLOCK_TIMEOUT / 2));
        app.pump();
        assert!(!app.clocks_stale, "a slow pass was taken for a wedged one");
        assert_eq!(
            app.report
                .as_ref()
                .expect("a report")
                .clocks
                .core_mhz
                .value(),
            Some(&4368.5),
            "the reading was dropped while the sample was still coming"
        );
        // And nothing else was sent: there is one request in flight.
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn a_worker_that_stops_answering_takes_the_clock_down_with_it() {
        let (mut app, responses, requests) = detached_app();
        deliver_report(&mut app, &responses, host_report());
        let _ = requests.try_recv();

        app.last_clocks = ago(CLOCK_INTERVAL);
        app.pump();
        assert!(matches!(requests.try_recv(), Ok(Request::Clocks)));

        // Nothing comes back for long enough that the figure on screen is no
        // longer a sample of anything.
        app.clocks_sent = Some(ago(CLOCK_TIMEOUT));
        app.pump();
        assert!(app.clocks_stale);
        let clocks = &app.report.as_ref().expect("a report").clocks;
        assert!(
            !clocks.core_mhz.is_known(),
            "a stale reading stayed on screen"
        );
        assert!(
            clocks
                .core_mhz
                .display()
                .contains("no reply from the detection thread"),
            "the box has to say which way the refresh failed: {}",
            clocks.core_mhz.display()
        );
        for (name, f) in &clocks.per_cluster_mhz {
            assert!(!f.is_known(), "{name} kept a stale reading");
        }
        // The thread is alive as far as anyone knows, so this is not its death.
        assert!(!app.worker_dead);
        // And no further request goes out: the one it has is unanswered, and a
        // queue of them would all run at once if it ever woke up.
        app.last_clocks = ago(CLOCK_INTERVAL * 10);
        app.pump();
        assert!(
            requests.try_recv().is_err(),
            "another request was queued behind a wedged one"
        );
    }

    #[test]
    fn a_full_pass_that_never_comes_back_leaves_no_live_clock_either() {
        // The same defect by the other route: a pass blocks the refresh timer
        // while it runs, so a Refresh nobody answers leaves the last sample on
        // screen with nothing re-reading it, exactly as a wedged refresh does.
        assert!(
            COLLECT_TIMEOUT > CLOCK_TIMEOUT,
            "a pass is the heavier request"
        );

        let (mut app, responses, requests) = detached_app();
        deliver_report(&mut app, &responses, host_report());
        let _ = requests.try_recv();

        // A pass that is merely slow keeps the reading, as a slow refresh does.
        app.collect_sent = Some(ago(COLLECT_TIMEOUT / 2));
        app.pump();
        assert!(!app.clocks_stale);
        assert!(app
            .report
            .as_ref()
            .expect("a report")
            .clocks
            .core_mhz
            .is_known());

        app.collect_sent = Some(ago(COLLECT_TIMEOUT));
        app.pump();
        assert!(app.clocks_stale);
        assert!(!app.worker_dead);
        let shown = app
            .report
            .as_ref()
            .expect("a report")
            .clocks
            .core_mhz
            .display();
        assert!(
            shown.contains(&format!("for {} s", COLLECT_TIMEOUT.as_secs())),
            "the box has to say how long it has been: {shown}"
        );
    }

    #[test]
    fn a_late_reply_is_taken_and_clears_the_stale_mark() {
        let (mut app, responses, _requests) = detached_app();
        deliver_report(&mut app, &responses, host_report());
        app.clocks_sent = Some(ago(CLOCK_TIMEOUT));
        app.pump();
        assert!(app.clocks_stale);

        // However late it is, it is a real sample, and it is also the evidence
        // that the worker is answering again.
        let clocks = Clocks {
            core_mhz: Field::measured(3912.0),
            ..Default::default()
        };
        responses
            .send(Response::Clocks(clocks))
            .expect("the app holds the receiver");
        app.pump();
        assert!(!app.clocks_stale);
        assert_eq!(
            app.report
                .as_ref()
                .expect("a report")
                .clocks
                .core_mhz
                .value(),
            Some(&3912.0)
        );
        assert!(app.clocks_sent.is_none(), "the request was answered");
    }

    #[test]
    fn a_dead_worker_is_reported_as_a_death_and_not_as_a_stale_sample() {
        let (mut app, responses, _requests) = detached_app();
        deliver_report(&mut app, &responses, host_report());
        drop(responses);
        app.pump();
        assert!(app.worker_dead);
        // One reason, the specific one: the thread is gone, not merely quiet.
        assert!(!app.clocks_stale);
        let shown = app
            .report
            .as_ref()
            .expect("a report")
            .clocks
            .core_mhz
            .display();
        assert!(shown.contains("detection thread stopped"), "{shown}");
    }

    /// Run two real egui frames with real fonts. Two, because ids, tooltips and
    /// the combo state are only exercised once a frame has been through the
    /// previous frame's memory — an id collision shows up on the second pass.
    fn frame(mut add: impl FnMut(&mut Ui)) {
        let ctx = Context::default();
        skin::install(&ctx);
        for _ in 0..2 {
            let _ = ctx.run(Default::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| add(ui));
            });
        }
    }

    /// Every placed tab, at the page size the window gives it.
    fn lay_out_every_tab(r: &SystemReport, ctx: &Context) {
        let (mut selection, mut slot, mut gpu) = (0usize, 0usize, 0usize);
        frame(|ui| Dlg::page(ui, PAGE_W, PAGE_H, |d| cpu_tab(d, r, &mut selection)));
        frame(|ui| Sheet::page(ui, |s| caches_tab(s, r)));
        frame(|ui| Dlg::page(ui, PAGE_W, PAGE_H, |d| mainboard_tab(d, r)));
        frame(|ui| Dlg::page(ui, PAGE_W, PAGE_H, |d| memory_tab(d, r)));
        frame(|ui| Dlg::page(ui, PAGE_W, PAGE_H, |d| spd_tab(d, r, &mut slot)));
        frame(|ui| Dlg::page(ui, PAGE_W, PAGE_H, |d| graphics_tab(d, r, &mut gpu)));
        frame(|ui| {
            Dlg::page(ui, PAGE_W, about_height(r), |d| {
                about_tab(d, r, "macos", ctx)
            })
        });
    }

    #[test]
    fn every_tab_lays_out_without_panicking() {
        // There is no display session to open the window in, so this is what
        // stands in for looking at it: every tab, laid out by the real egui with
        // the real report shapes, twice.
        let ctx = Context::default();
        let mut r = host_report();
        host_graphics(&mut r);
        lay_out_every_tab(&r, &ctx);

        // The CPU tab's second cluster, and the second module of a machine that
        // has two: the selections are what make those paths run at all.
        let mut selection = 1usize;
        frame(|ui| Dlg::page(ui, PAGE_W, PAGE_H, |d| cpu_tab(d, &r, &mut selection)));
        let ddr = ddr_report();
        lay_out_every_tab(&ddr, &ctx);
        let mut slot = 1usize;
        frame(|ui| Dlg::page(ui, PAGE_W, PAGE_H, |d| spd_tab(d, &ddr, &mut slot)));

        // And an empty report: every tab has to survive a backend that filled
        // nothing, which is what an unsupported platform produces.
        lay_out_every_tab(&SystemReport::default(), &ctx);
    }

    #[test]
    fn what_this_host_reports_fits_the_boxes_it_goes_in() {
        // The boxes are CPU-Z's, which are small, and nobody here can see the
        // window: this is the check that a real reading is not quietly
        // ellipsised. Widths are the DLU from the recovered templates.
        let values: &[(&str, f32)] = &[
            // CPU, dialog 129.
            ("Apple M5", 140.0),       // Name
            ("Apple M5", 73.0),        // Code Name
            ("SoC (soldered)", 140.0), // Package
            ("Apple M5", 203.0),       // Specification
            ("4368.5 MHz", 67.0),      // Core Speed
            ("1.105 V", 48.0),         // Core Voltage
            ("12 W", 31.0),            // the TDP slot
            ("4 x 128 KB", 66.0),      // L1 Data
            ("6 x 128 KB", 66.0),
            ("16 MB", 66.0),
            ("16-way", 32.0), // the associativity box
            ("154", 35.0),    // an x86 Model, in decimal
            ("10", 49.0),     // Cores
            ("10", 29.0),     // Threads
            // Bench, dialog 280.
            ("x 5.07", 46.0), // Multi Thread Ratio
            ("Single 812  \u{b7}  Multi 4121  \u{b7}  x 5.07", 192.0),
            ("Run 1 \u{b7} 10 threads \u{b7} 812 / 4121", 192.0),
            // The Reference drop-down's kept runs.
            ("Saved \u{b7} 10 threads \u{b7} 812 / 4121", 192.0),
            ("Apple M4 \u{b7} 10 threads \u{b7} 600 / 3000", 192.0),
            // A whole x86 brand string, which is as long as a machine gets
            // named. A label built from one is wider than the drop-down and
            // truncates, and this is why the machine goes first in it: the part
            // that says whose score it is fits on its own.
            ("Intel(R) Core(TM) i9-13900K", 192.0),
            ("CPU Multi Thread \u{2026} 4121 (1.5 s)", 192.0),
            // A stress run is open-ended, so the worst case is a long one: the
            // clock keeps growing where a phase's never does.
            ("Stress 3:17 \u{2026} 9999 on 128 threads", 192.0),
            ("Stress 199:04 \u{2026} 9999 on 128 threads", 192.0),
            ("no second run yet \u{2014} run the benchmark again", 192.0),
            // The Benchmark drop-down's only entry, as bench.rs draws it.
            // The Benchmark selector, at its longest entry.
            ("CPU-Z noise kernel \u{b7} Version 17.01.64", 192.0),
            ("CPU-Z noise kernel \u{b7} Version 19.01.64", 192.0),
            ("10 threads", 75.0),
            // Mainboard, dialog 131.
            ("Apple Inc.", 197.0),    // Manufacturer
            ("Mac17,2", 126.0),       // Model
            ("Apple (iBoot)", 197.0), // BIOS brand
            ("Apple M5", 104.0),      // the chipset part box
            ("Intel Z790", 104.0),
            ("0x12B", 45.0),   // CPU Microcode
            ("06/2026", 91.0), // BIOS date
            // Memory, dialog 132. The type box is the tightest fit on any tab:
            // 95 of the 96.5 px it has.
            ("LPDDR (on-package)", 67.0),
            ("DDR5", 67.0),
            ("16 GB", 67.0),
            ("2800.0 MHz", 57.0), // DRAM Frequency
            ("36 clocks", 57.0),  // CAS# Latency
            ("2T", 57.0),         // Command Rate
            // SPD, dialog 133.
            ("DDR5-5600", 85.0),
            ("Micron Technology", 85.0),
            ("MTC16C2085S1EC56BA1", 85.0),
            ("16 GB", 62.0),      // Module Size
            ("18/2025", 62.0),    // Week/Year
            ("2800.0 MHz", 47.0), // Profile #1 frequency
            ("1.10 V", 47.0),     // Profile #1 voltage
            // Graphics, dialog 203.
            ("Apple M5 GPU", 139.0),   // Name
            ("1398.0 MHz", 63.0),      // GFX Core
            ("10", 39.0),              // Cores
            ("Unified (LPDDR)", 71.0), // memory Type
            ("128 bit", 71.0),         // Bus Width
            // About, dialog 134: our own widths, and the source legend, which
            // holds the longest strings anywhere in the program.
            ("0.1.0", 86.0),
            ("macos", 86.0),
            ("Darwin 27.2.0", 191.0),
            (
                "looked up in X-CPU-Z's own table from a hardware identifier",
                205.0,
            ),
            (
                "read from the hardware itself (CPUID, MIDR_EL1, an MSR)",
                205.0,
            ),
            (
                "from a firmware table (SMBIOS/DMI, ACPI, device tree)",
                205.0,
            ),
            ("measured by timing, so it varies between refreshes", 205.0),
            ("reported by the operating system", 205.0),
        ];
        let labels: &[(&str, f32)] = &[
            // CPU, dialog 129.
            ("Name", 39.0),
            ("Code Name", 43.0),
            ("Brand ID", 31.0),
            ("Package", 41.0),
            ("Technology", 40.0),
            ("Core Voltage", 42.0),
            ("Specification", 43.0),
            ("Family", 38.0),
            ("Model", 36.0),
            ("Stepping", 35.0),
            ("Ext. Family", 40.0),
            ("Ext. Model", 37.0),
            ("Revision", 33.0),
            ("Instructions", 40.0),
            ("Core Speed", 43.0),
            ("Multiplier", 43.0),
            ("Bus Speed", 43.0),
            ("Rated FSB", 43.0),
            ("L1 Data", 27.0),
            ("L1 Inst.", 27.0),
            ("Level 2", 27.0),
            ("Level 3", 27.0),
            ("Selection", 38.0),
            ("Cores", 21.0),
            ("Threads", 30.0),
            // Bench, dialog 280.
            ("This Processor", 54.0),
            ("Reference", 46.0),
            ("Benchmark", 40.0),
            ("Run on", 46.0),
            ("Multi Thread Ratio", 63.0),
            // Mainboard, dialog 131. "CPU Microcode" is the label this whole
            // pass started with: 72 px, and the slot it now has holds 84.
            ("Manufacturer", 43.0),
            ("Model", 39.0),
            ("Bus Specs.", 43.0),
            ("Chipset", 39.0),
            ("Rev.", 15.0),
            ("Southbridge", 43.0),
            ("LPCIO", 37.0),
            ("Brand", 36.0),
            ("Version", 36.0),
            ("Date", 36.0),
            ("CPU Microcode", 50.0),
            ("Bus", 37.0),
            ("Transfer Rate", 70.0),
            ("Max. Supported", 55.0),
            ("Side Band Addressing", 70.0),
            // Memory, dialog 132.
            ("Type", 22.0),
            ("Channel #", 64.0),
            ("Size", 22.0),
            ("DC Mode", 69.0),
            ("Uncore Frequency", 64.0),
            ("DRAM Frequency", 109.0),
            ("FSB:DRAM", 109.0),
            ("CAS# Latency (CL)", 109.0),
            ("RAS# to CAS# Delay (tRCD)", 109.0),
            ("RAS# Precharge (tRP)", 109.0),
            ("Cycle Time (tRAS)", 109.0),
            ("Bank Cycle Time (tRC)", 109.0),
            ("Command Rate (CR)", 109.0),
            ("DRAM Idle Timer", 109.0),
            ("Total CAS# (tRDRAM)", 109.0),
            ("Row To Column (tRCD)", 109.0),
            // SPD, dialog 133.
            ("Module Size", 41.0),
            ("Max Bandwidth", 56.0),
            ("SPD Ext.", 41.0),
            ("Module Manuf.", 53.0),
            ("Week/Year", 41.0),
            ("DRAM Manuf.", 53.0),
            ("Buffered", 41.0),
            ("Part Number", 49.0),
            ("Correction", 41.0),
            ("Serial Number", 56.0),
            ("Registered", 41.0),
            ("Profile #1", 47.0),
            ("Profile #4", 47.0),
            ("Frequency", 48.0),
            ("CAS# Latency", 56.0),
            ("RAS# to CAS#", 56.0),
            ("RAS# Precharge", 56.0),
            ("tRAS", 45.0),
            ("tRC", 45.0),
            ("Command Rate", 55.0),
            ("Voltage", 38.0),
            // Graphics, dialog 203.
            ("Perf Level", 37.0),
            ("Board Manuf.", 48.0),
            ("TDP", 27.0),
            ("ROPs / TMUs", 49.0),
            ("GFX Core", 43.0),
            ("Shader / SoC", 43.0),
            ("Memory", 43.0),
            ("Vendor", 39.0),
            ("Bus Width", 39.0),
            // About, dialog 134: these widths are ours, not CPU-Z's.
            ("Backend", 43.0),
            ("Operating System", 58.0),
            ("Architecture", 58.0),
            ("Host Name", 58.0),
            ("Elevated", 58.0),
            ("hardware", 46.0),
            ("firmware", 46.0),
            ("measured", 46.0),
        ];

        let ctx = Context::default();
        skin::install(&ctx);
        let _ = ctx.run(Default::default(), |ctx| {
            for (text, dlu) in values {
                assert!(
                    skin::value_fits(ctx, text, *dlu),
                    "{text:?} needs {:.1} px, its {dlu} DLU box gives {:.1}",
                    skin::text_px(ctx, text, skin::body_font()),
                    skin::px_x(*dlu) - 4.0
                );
            }
            // And the reason the identification boxes show decimal alone, with
            // the hexadecimal form in the hover: both together do not fit a
            // 35-DLU box, and half of "154 (0x9A)" is no use to anybody.
            assert!(
                !skin::value_fits(ctx, "154 (0x9A)", 35.0),
                "if both bases now fit, the boxes can carry both"
            );
            // The one multi-line box on the CPU tab holds the whole feature
            // set, and the template gives it two rows.
            let list = instruction_text(&host_report().cpu.instructions);
            assert!(
                skin::block_fits(ctx, &list, 203.0, 18.0),
                "the instruction list no longer fits its box: {list}"
            );
            for (text, dlu) in labels {
                assert!(
                    skin::label_fits(ctx, text, *dlu),
                    "label {text:?} needs {:.1} px, its {dlu} DLU slot gives {:.1}",
                    skin::text_px(ctx, text, skin::body_font()),
                    skin::px_x(*dlu + skin::LABEL_SLACK)
                );
            }
            // The Bench tab's captions and its one note are drawn at the small
            // size, in the width `msctls_progress32` and the group give them.
            for caption in [
                "812 \u{2014} 2.4% faster than the reference",
                "4121 \u{2014} 12.5% slower than the reference",
                "the same as the reference",
                "no second run yet",
                "reference hidden",
                "not run yet",
                // A kept run's bar, which says whose score it is.
                "600 \u{b7} Apple M4",
                "2500 \u{b7} ver 0.0.9",
                "2000 \u{b7} unidentified machine \u{b7} ver 0.0.9",
                // The multi-thread bar during a stress run.
                "9999 \u{2026} stress run",
            ] {
                assert!(
                    skin::note_fits(ctx, caption, 185.0 - 4.0),
                    "bar caption {caption:?} does not fit its bar"
                );
            }
            assert!(skin::note_fits(ctx, crate::bench::SCALE_NOTE, 257.0));
        });
    }

    #[test]
    fn the_labels_that_outgrew_one_shared_column_have_their_own_width_now() {
        let ctx = Context::default();
        skin::install(&ctx);
        let _ = ctx.run(Default::default(), |ctx| {
            // What the bug was. The sequential layout gives every row the same
            // label column — 47 DLU, no slack — and these labels are wider than
            // it, so each was ellipsised. "CPU Microc…" was the one that got
            // noticed; it was not the only one.
            for clipped in [
                "CPU Microcode",
                "Operating System",
                "Board Manufacturer",
                "Manufacturing Date",
                "Rated Frequency",
                "DRAM Frequency",
                "Command Rate",
                "Cycle Time (tRAS)",
                "RAS# to CAS# (tRCD)",
                "RAS# Precharge (tRP)",
                "Row Refresh (tRC)",
            ] {
                assert!(
                    !skin::sheet_label_fits(ctx, clipped),
                    "{clipped:?} fits the shared column after all, so this list is stale"
                );
            }
            // What the fix is: the width the recovered template gives each one,
            // which is checked string by string in the test above.
            assert!(skin::label_fits(ctx, "CPU Microcode", 50.0));
            assert!(skin::label_fits(ctx, "RAS# to CAS# Delay (tRCD)", 109.0));
            assert!(skin::label_fits(ctx, "Operating System", 58.0));

            // The Caches tab keeps the shared column, because CPU-Z's Caches
            // dialog is not among the recovered resources. Its labels are cache
            // names, and they fit — that is what makes leaving it there safe.
            for level in 1..=4u8 {
                for kind in [
                    xcpuz_core::CacheKind::Data,
                    xcpuz_core::CacheKind::Instruction,
                    xcpuz_core::CacheKind::Unified,
                    xcpuz_core::CacheKind::Trace,
                ] {
                    let label = crate::widgets::cache_label(&CacheLevel {
                        level,
                        kind,
                        size_bytes: 0,
                        instances: 1,
                        ways: None,
                        line_bytes: None,
                        sets: None,
                        shared_by: None,
                    });
                    assert!(
                        skin::sheet_label_fits(ctx, &label),
                        "cache label {label:?} does not fit the Caches tab's column"
                    );
                }
            }
        });
    }

    #[test]
    fn a_value_too_wide_for_its_box_keeps_the_whole_of_itself_on_hover() {
        let ctx = Context::default();
        skin::install(&ctx);
        let _ = ctx.run(Default::default(), |ctx| {
            // This host's GPU code name is an IOKit entry name, and dialog 203
            // gives Code Name 63 DLU. It does not fit and the template has no
            // wider slot for it, so the box ellipsises and the hover carries it
            // whole. What must not happen is the box going blank.
            let codename = "AGXAcceleratorG17G";
            assert!(!skin::value_fits(ctx, codename, 63.0));
            assert_eq!(
                skin::value_box_text(ctx, codename, true, 63.0),
                codename,
                "a reading was collapsed to an em dash, which is what an absent one looks like"
            );
            let f = Field::fw(codename.to_string());
            assert!(skin::field_tip(&f).starts_with(codename));

            // An absent field's reason is several times the width of a narrow
            // box. Ellipsising it would leave "— (needs d…", which reads as a
            // different and shorter reason, so the box keeps the em dash alone
            // and the reason moves to the hover.
            let driver = Field::<f64>::needs_driver("SPD/SMBus needs a kernel extension");
            let shown = driver.display();
            assert_eq!(
                shown,
                "\u{2014} (needs driver (SPD/SMBus needs a kernel extension))"
            );
            assert!(!skin::value_fits(ctx, &shown, 57.0));
            assert_eq!(skin::value_box_text(ctx, &shown, false, 57.0), "\u{2014}");
            assert!(skin::field_tip(&driver).contains("SPD/SMBus needs a kernel extension"));

            // The same for the error this host's efficiency cluster produces,
            // in the Core Speed box the Selection combo points at.
            let failed: Field<f64> =
                Field::Unknown(Missing::Error("QoS steering did not hold".into()));
            let shown = failed.display();
            assert_eq!(shown, "\u{2014} (error: QoS steering did not hold)");
            assert!(!skin::value_fits(ctx, &shown, 67.0));
            assert_eq!(skin::value_box_text(ctx, &shown, false, 67.0), "\u{2014}");
            assert!(skin::field_tip(&failed).contains("QoS steering did not hold"));

            // A reason that does fit stays on screen: the em dash is a fallback,
            // not the house style.
            assert_eq!(
                skin::value_box_text(ctx, "\u{2014} (not reported)", false, 67.0),
                "\u{2014} (not reported)"
            );
            assert_eq!(
                skin::value_box_text(ctx, "\u{2014}", false, 24.0),
                "\u{2014}"
            );
        });
    }

    #[test]
    fn the_board_identifiers_the_template_has_no_box_for_are_whole_on_hover() {
        // A UUID is 36 characters. Dialog 131 has no slot for one, and the one
        // box wide enough to hold it belongs to the BIOS version, so it goes to
        // the hover of the row it identifies rather than into a box of its own.
        let mut r = host_report();
        r.mainboard.serial = Field::fw("C02XY1Z2ABCD".to_string());
        let note = board_identity_note(&r.mainboard);
        assert!(note.contains("B2F1C7A4-3D5E-4F60-9A8B-0C1D2E3F4A5B"));
        assert!(note.contains("C02XY1Z2ABCD"));
        // With their provenance, as every value here carries.
        assert!(note.contains("[firmware]"));
        assert!(note.contains("[OS]"));
    }

    #[test]
    fn every_paragraph_fits_the_rows_its_slot_has() {
        let ctx = Context::default();
        skin::install(&ctx);
        let _ = ctx.run(Default::default(), |ctx| {
            // Slot by slot, as the tabs place them: (text, width, height).
            let slots: &[(&str, f32, f32)] = &[
                (ABOUT_LINE, 245.0, 12.0),
                (PROVENANCE_LINE, 250.0, 20.0),
                (TOOLS_LINE, 88.0, 20.0),
                (NO_PROFILES_TEXT, 247.0, 30.0),
                (NO_DEVICE_TEXT, 243.0, 14.0),
                (NO_DEVICE_DETAIL, 243.0, 40.0),
            ];
            for (text, w, h) in slots {
                assert!(
                    skin::paragraph_fits(ctx, text, *w, *h),
                    "a paragraph of {} characters does not fit {w} x {h} DLU: {text:?}",
                    text.chars().count()
                );
            }
            // The empty-SPD explanation carries the pass's notes, so it is as
            // long as the backend made it.
            let mut r = host_report();
            r.note(
                "Memory is on-package: there is no SPD EEPROM or SMBus to read, so the SPD tab \
                    is empty by construction.",
            );
            assert!(skin::paragraph_fits(ctx, &no_modules_text(&r), 247.0, 64.0));
            assert!(skin::paragraph_fits(
                ctx,
                &no_modules_text(&SystemReport::default()),
                247.0,
                64.0
            ));
            // And the About tab's notes rows, one per note.
            for note in &r.notes {
                assert!(
                    skin::paragraph_fits(ctx, note, 250.0, ABOUT_NOTE_H),
                    "a detection note does not fit its row: {note:?}"
                );
            }
        });
    }

    #[test]
    fn the_status_bar_fits_the_window_it_is_in() {
        // The strip is a horizontal layout, so nothing in it is placed and the
        // only check is arithmetic: the version label, the tooltip hint and the
        // two buttons, with egui's own padding and spacing, against the width
        // the window opens at less the panel's margins.
        let ctx = Context::default();
        skin::install(&ctx);
        let _ = ctx.run(Default::default(), |ctx| {
            let small = |t: &str| skin::text_px(ctx, t, skin::small_font());
            let button = |t: &str| skin::text_px(ctx, t, skin::body_font()) + 2.0 * 5.0;
            let version = small(&format!(
                "{}  ver. {}",
                xcpuz_core::DISPLAY_NAME,
                env!("CARGO_PKG_VERSION")
            ));
            for second in [skin::TOOLTIP_HINT, "detection stopped", "clocks stale"] {
                let used =
                    version + small(second) + button("Refresh") + button("Copy Report") + 3.0 * 4.0;
                assert!(
                    used <= 406.0 - 12.0,
                    "the status bar needs {used:.1} px of the 394 the window gives it"
                );
            }
        });
    }

    #[test]
    fn the_about_page_grows_by_exactly_the_notes_it_shows() {
        // The one page taller than its dialog, because it carries what CPU-Z's
        // About page has no equivalent of. A height that did not follow the
        // notes would either clip the last one or leave a gap under it.
        let mut r = SystemReport::default();
        assert_eq!(about_height(&r), ABOUT_NOTES_Y);
        r.note("one");
        let one = about_height(&r);
        r.note("two");
        assert_eq!(about_height(&r) - one, ABOUT_NOTE_H);
        // Every note's row is inside the page.
        let last = ABOUT_NOTES_Y + ABOUT_NOTES_HEADER + ABOUT_NOTE_H * r.notes.len() as f32;
        assert!(last <= about_height(&r));
    }

    #[test]
    fn the_spd_profile_column_fills_the_rows_it_names() {
        // The two filled cells of the Timings Table are addressed by row index,
        // so the indices and the row list have to agree: a reordered table
        // would otherwise put the module's voltage under "Command Rate".
        assert_eq!(SPD_TIMING_ROWS[SPD_FREQUENCY_ROW].3, "Frequency");
        assert_eq!(SPD_TIMING_ROWS[SPD_VOLTAGE_ROW].3, "Voltage");
        // And the four columns have to end inside the group, which runs to 259.
        let last = SPD_PROFILE_X + SPD_PROFILE_STEP * 3.0 + SPD_PROFILE_W;
        assert!(last <= PAGE_W, "the profile columns run off the page");
    }

    /// How many shapes a laid-out page painted strictly inside one slot.
    ///
    /// This is the nearest thing to looking at the window that a session with
    /// no display has: whether a box holds a picture or is empty cannot be
    /// asserted about a string, so it is counted. An empty slot paints its
    /// border and nothing else.
    fn shapes_in_slot(slot: (f32, f32, f32, f32), mut draw: impl FnMut(&mut Dlg<'_>)) -> usize {
        let ctx = Context::default();
        skin::install(&ctx);
        let area = std::cell::Cell::new(egui::Rect::NOTHING);
        let mut found = 0;
        for _ in 0..2 {
            let out = ctx.run(Default::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    Dlg::page(ui, PAGE_W, PAGE_H, |d| {
                        area.set(d.rect(slot.0, slot.1, slot.2, slot.3));
                        draw(d);
                    });
                });
            });
            let a = area.get();
            found = out
                .shapes
                .iter()
                .filter(|clipped| {
                    let b = clipped.shape.visual_bounding_rect();
                    b.is_positive() && a.contains_rect(b)
                })
                .count();
        }
        found
    }

    #[test]
    fn both_logo_slots_hold_a_picture() {
        // CPU-Z keeps a slot for the vendor's logo on the CPU tab and another
        // beside the GPU's name. A logo is the manufacturer's mark to place; a
        // drawn package says what the slot is there to say and claims nothing,
        // so that is what goes in both of them.
        let mut r = host_report();
        host_graphics(&mut r);

        let mut selection = 0usize;
        let cpu = shapes_in_slot((195.0, 10.0, 60.0, 43.0), |d| {
            cpu_tab(d, &r, &mut selection)
        });
        assert!(
            cpu >= 12,
            "the CPU tab's logo slot was painted with {cpu} shapes, which is not a picture"
        );

        let mut gpu = 0usize;
        let graphics = shapes_in_slot((202.0, 39.0, 24.0, 21.0), |d| graphics_tab(d, &r, &mut gpu));
        assert!(
            graphics >= 12,
            "the GPU's logo slot was painted with {graphics} shapes, which is not a picture"
        );

        // A part whose vendor was never read still gets the picture: the slot
        // says a processor is there, which is true either way. Only the tint
        // depends on the vendor, and the hover says it was not reported.
        let empty = SystemReport::default();
        let mut selection = 0usize;
        let unknown = shapes_in_slot((195.0, 10.0, 60.0, 43.0), |d| {
            cpu_tab(d, &empty, &mut selection)
        });
        assert!(
            unknown >= 12,
            "an unknown vendor left the logo slot with {unknown} shapes in it"
        );
    }

    #[test]
    fn the_cache_columns_fit_the_page() {
        // The table is placed by hand, so the arithmetic is worth a test: the
        // columns start at the value column and must stop short of the border.
        let used: f32 = CACHE_COLUMNS.iter().map(|(w, _)| w + 2.0).sum();
        assert!(52.0 + used <= PAGE_W, "cache columns run off the page");
    }
}
