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

/// The window icon, as raw RGBA.
///
/// macOS reads the icon from the bundle and ignores this, but Linux and
/// Windows have no bundle to read, so without it the window and the task
/// switcher fall back to a blank default. It is stored decoded because
/// pulling in an image decoder to read one 64x64 file that `dist/make-icon.sh`
/// has already produced would be a poor trade for 16 KB.
const ICON_RGBA: &[u8] = include_bytes!("../../../assets/icon-64.rgba");
const ICON_SIDE: u32 = 64;

fn window_icon() -> Option<egui::IconData> {
    // A blob of the wrong length would be a build mistake, not a runtime
    // condition, but egui would read past the pixels it was promised. Checking
    // costs nothing and turns that into a window with no icon.
    if ICON_RGBA.len() != (ICON_SIDE * ICON_SIDE * 4) as usize {
        return None;
    }
    Some(egui::IconData {
        rgba: ICON_RGBA.to_vec(),
        width: ICON_SIDE,
        height: ICON_SIDE,
    })
}

fn main() -> eframe::Result<()> {
    let mut viewport = egui::ViewportBuilder::default()
        .with_title(xcpuz_core::DISPLAY_NAME)
        .with_inner_size(WINDOW_SIZE)
        .with_min_inner_size(WINDOW_MIN)
        .with_resizable(true);
    if let Some(icon) = window_icon() {
        viewport = viewport.with_icon(icon);
    }

    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        // An identifier, not a display name: eframe uses it for the
        // persistence directory and for the X11/Wayland application id, so
        // renaming it would orphan saved state and break .desktop matching.
        "xcpuz",
        options,
        Box::new(|cc| Ok(Box::new(app::App::new(cc)))),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_window_icon_blob_is_exactly_the_size_it_claims() {
        // dist/make-icon.sh renders this from assets/icon.svg. If the two ever
        // drift - a different render size, a truncated write - the icon is
        // silently dropped at startup instead of failing here.
        assert_eq!(ICON_RGBA.len(), (ICON_SIDE * ICON_SIDE * 4) as usize);
        assert!(window_icon().is_some());
    }

    #[test]
    fn the_window_icon_is_a_rounded_tile_and_not_a_blank_square() {
        // Two failures this guards against. A file of the right length full
        // of zeroes passes the length check and renders as nothing. And a
        // renderer that mis-sizes the tile - easily done, since the
        // full-canvas background rect carries the same width and height as
        // the root element - leaves a small opaque speck in a transparent
        // field. Pin the shape: most of the canvas is opaque, the mid-edges
        // are opaque, and the corners are clear because the tile is a
        // squircle.
        let icon = window_icon().expect("icon");
        let at = |x: u32, y: u32| {
            let i = ((y * ICON_SIDE + x) * 4) as usize;
            [
                icon.rgba[i],
                icon.rgba[i + 1],
                icon.rgba[i + 2],
                icon.rgba[i + 3],
            ]
        };

        let opaque = icon
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|px| px[3] == 255)
            .count();
        assert!(
            opaque > (ICON_SIDE * ICON_SIDE) as usize * 85 / 100,
            "only {opaque} of {} pixels are opaque; the tile is not filling the canvas",
            ICON_SIDE * ICON_SIDE
        );

        let mid = ICON_SIDE / 2;
        assert_eq!(at(2, mid)[3], 255, "left edge should be inside the tile");
        assert_eq!(at(mid, 2)[3], 255, "top edge should be inside the tile");
        assert_eq!(at(0, 0)[3], 0, "corner should be outside the rounded tile");

        // Content, not one flat fill: the cells differ from the plate.
        assert_ne!(at(mid, mid), at(2, mid));
    }

    /// The icon Explorer reads is a committed binary nothing else checks, so
    /// a truncated or half-written file would reach a release unnoticed.
    const ICON_ICO: &[u8] = include_bytes!("../../../assets/icon.ico");

    #[test]
    fn the_windows_icon_holds_the_sizes_explorer_asks_for() {
        let u16_at = |i: usize| u16::from_le_bytes([ICON_ICO[i], ICON_ICO[i + 1]]);
        let u32_at = |i: usize| {
            u32::from_le_bytes([
                ICON_ICO[i],
                ICON_ICO[i + 1],
                ICON_ICO[i + 2],
                ICON_ICO[i + 3],
            ]) as usize
        };

        assert_eq!(u16_at(0), 0, "reserved field");
        assert_eq!(
            u16_at(2),
            1,
            "resource type 1 is an icon, 2 would be a cursor"
        );

        let count = u16_at(4) as usize;
        let mut sizes: Vec<u32> = Vec::with_capacity(count);
        for i in 0..count {
            let entry = 6 + 16 * i;
            // A zero in the one-byte width field means 256; the field cannot
            // hold that value.
            let width = match ICON_ICO[entry] {
                0 => 256,
                w => u32::from(w),
            };
            assert_eq!(
                ICON_ICO[entry + 1],
                ICON_ICO[entry],
                "{width}px entry is not square"
            );
            assert_eq!(u16_at(entry + 6), 32, "{width}px entry is not 32-bit");

            let len = u32_at(entry + 8);
            let offset = u32_at(entry + 12);
            assert!(
                offset + len <= ICON_ICO.len(),
                "{width}px entry runs past the end of the file"
            );
            assert!(len > 0, "{width}px entry is empty");
            sizes.push(width);
        }

        assert_eq!(sizes, [16, 24, 32, 48, 64, 128, 256]);
    }

    #[test]
    fn the_name_in_the_windows_version_block_matches_the_one_the_app_shows() {
        // build.rs cannot link against xcpuz-core, so it carries the name as a
        // literal. This is the only thing keeping the two in step.
        let build = include_str!("../build.rs");
        assert!(
            build.contains(&format!("\"{}\"", xcpuz_core::DISPLAY_NAME)),
            "build.rs does not mention {}",
            xcpuz_core::DISPLAY_NAME
        );
    }
}
