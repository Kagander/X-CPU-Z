//! xcpuz: a cross-platform CPU-Z.
//!
//! The window opens at the size CPU-Z's own dialogs declare: its tab pages are
//! 261 x 199 dialog units, which is 392 x 324 px of client area, plus the tab
//! strip above and the status strip below. The layout is placed from those
//! templates and does not stretch, so the window has no reason to be larger
//! than them.

#![cfg_attr(windows, windows_subsystem = "windows")]

mod app;
mod bench;
mod history;
mod skin;
mod widgets;

// The 392x324 page, the panels around it and the margins between. It stays
// resizable: at a larger system font scale the densest tab can outgrow the
// default, and a fixed window would trap the reader in a scroll area instead of
// letting them widen it. Extra width is left as margin rather than spent on the
// boxes, because a template laid out to the pixel looks like a mistake when its
// columns drift apart.
const WINDOW_SIZE: [f32; 2] = [406.0, 400.0];
const WINDOW_MIN: [f32; 2] = [406.0, 300.0];

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("xcpuz")
            .with_inner_size(WINDOW_SIZE)
            .with_min_inner_size(WINDOW_MIN)
            .with_resizable(true),
        ..Default::default()
    };

    eframe::run_native(
        "xcpuz",
        options,
        Box::new(|cc| Ok(Box::new(app::App::new(cc)))),
    )
}
