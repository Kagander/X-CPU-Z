//! CPU-Z's appearance, as egui primitives.
//!
//! The colours are the ones CPU-Z keeps in its own `cpuz.ini` (`TextFontColor`,
//! `LabelFontColor`) over the Win32 3D face colour, and the control shapes are
//! the two style bits its value controls all carry: `SS_SUNKEN` and
//! `SS_CENTER`. A grid of small recessed boxes with centred navy text is the
//! thing people recognise, so it is built here once and used by every tab.
//!
//! Nothing here follows the system theme. CPU-Z has one appearance on every
//! machine it runs on, and a dark-mode variant of it would be a different
//! program's look.
//!
//! Geometry stays in dialog units, the unit the recovered templates are
//! measured in, and is converted on the way to the screen by [`px_x`] and
//! [`px_y`]. Keeping the source numbers in DLU means a position here can be
//! compared with the template it came from without arithmetic.

use std::fmt::Display;

use egui::text::{LayoutJob, TextWrapping};
use egui::{
    Align, Align2, Color32, Context, Direction, FontFamily, FontId, Layout, Painter, Pos2, Rect,
    Response, Sense, Stroke, TextWrapMode, Ui, UiBuilder, Vec2,
};
use xcpuz_core::{Field, Missing, Source};

// -------------------------------------------------------------------- colours

/// The Win32 3D face colour, which is what the dialogs are drawn on.
pub const FACE: Color32 = Color32::from_rgb(0xF0, 0xF0, 0xF0);
/// `TextFontColor = 0000A0`: every value.
pub const VALUE_TEXT: Color32 = Color32::from_rgb(0x00, 0x00, 0xA0);
/// `LabelFontColor = 323232`: every label.
pub const LABEL_TEXT: Color32 = Color32::from_rgb(0x32, 0x32, 0x32);
/// Absent values, and explanatory lines that are not values.
///
/// Grey rather than navy on purpose: the colour alone has to separate "no
/// reading" from "a reading", because an em dash and a number are the same
/// shape at a glance across a grid of forty boxes.
pub const ABSENT_TEXT: Color32 = Color32::from_rgb(0x78, 0x78, 0x78);
/// The status strip's warning, for the two things that stop the tabs being
/// current: a detection thread that died and one that stopped answering.
///
/// Dark red rather than grey, because this is not another absent field — it is
/// a statement that what is on screen has stopped being re-read.
pub const ALARM_TEXT: Color32 = Color32::from_rgb(0xA0, 0x00, 0x00);

const SUNKEN_FILL: Color32 = Color32::from_rgb(0xE6, 0xE6, 0xE6);
const SUNKEN_TL: Color32 = Color32::from_rgb(0x94, 0x94, 0x94);
const SUNKEN_BR: Color32 = Color32::from_rgb(0xFD, 0xFD, 0xFD);
const ETCH_DARK: Color32 = Color32::from_rgb(0xA0, 0xA0, 0xA0);
const ETCH_LIGHT: Color32 = Color32::from_rgb(0xFF, 0xFF, 0xFF);
const BAR_TRACK: Color32 = Color32::from_rgb(0xE6, 0xE6, 0xE6);
const BAR_FILL: Color32 = Color32::from_rgb(0x06, 0xB0, 0x25);
const BAR_EDGE: Color32 = Color32::from_rgb(0xBC, 0xBC, 0xBC);
const BTN_FACE: Color32 = Color32::from_rgb(0xE1, 0xE1, 0xE1);
const BTN_EDGE: Color32 = Color32::from_rgb(0xAD, 0xAD, 0xAD);
const BTN_HOVER: Color32 = Color32::from_rgb(0xE5, 0xF1, 0xFB);
const BTN_HOVER_EDGE: Color32 = Color32::from_rgb(0x00, 0x78, 0xD7);
const BTN_ACTIVE: Color32 = Color32::from_rgb(0xCC, 0xE4, 0xF7);
const TAB_IDLE: Color32 = Color32::from_rgb(0xE4, 0xE4, 0xE4);

// ---------------------------------------------------------------------- units

/// Pixels per dialog unit for MS Shell Dlg 8pt, horizontally.
const DLU_X: f32 = 1.5;
/// Pixels per dialog unit for MS Shell Dlg 8pt, vertically.
const DLU_Y: f32 = 1.625;

#[inline]
pub fn px_x(u: f32) -> f32 {
    u * DLU_X
}

#[inline]
pub fn px_y(u: f32) -> f32 {
    u * DLU_Y
}

/// The client area every CPU-Z tab dialog declares: 261 x 199 DLU.
pub const PAGE_W: f32 = 261.0;
pub const PAGE_H: f32 = 199.0;

/// Height of a value control, from the templates. Every value box on every tab
/// is this tall.
const VALUE_H: f32 = 10.0;
/// Height of a label control.
const LABEL_H: f32 = 9.0;
/// Row pitch in the sequential layout, matching the templates' 10-11 DLU rows.
const ROW: f32 = 11.0;

/// Horizontal padding inside a value box, in pixels, so centred text does not
/// touch the sunken border. One constant rather than a literal per call site:
/// the tests that ask whether a string fits a box have to compute the same room
/// the drawing does.
const VALUE_PAD: f32 = 2.0;
/// Horizontal padding inside a multi-line box or a paragraph.
const BLOCK_PAD: f32 = 3.0;

/// How much wider than its declared slot a label may draw before it is
/// ellipsised. The templates were measured for MS Shell Dlg, and egui's font is
/// not metrically identical to it, so a few units of slack keeps labels that
/// exactly filled their slot in Windows from losing their last letter here.
pub const LABEL_SLACK: f32 = 6.0;

// --------------------------------------------------------------------- fonts

/// Body text. The dialogs declare MS Shell Dlg 8pt, which is about 11px tall at
/// 96 dpi; this is the size that gives the same row density.
pub fn body_font() -> FontId {
    FontId::new(11.0, FontFamily::Proportional)
}

/// Captions, notes and the status line.
pub fn small_font() -> FontId {
    FontId::new(9.5, FontFamily::Proportional)
}

/// Multi-line boxes only.
///
/// A hair smaller than the body, because the one box of this kind on the CPU tab
/// holds the instruction list: at body size a long list loses its tail to the
/// ellipsis, and at this size the two rows the template allows hold it.
fn block_font() -> FontId {
    FontId::new(10.0, FontFamily::Proportional)
}

/// Force the light Win32 palette and CPU-Z's density on both egui themes.
///
/// Both themes, not just the active one: egui keeps a style per theme, and a
/// window that opened in dark mode would otherwise come back the moment the
/// system appearance changed.
pub fn install(ctx: &Context) {
    ctx.set_theme(egui::ThemePreference::Light);
    ctx.all_styles_mut(|style| {
        use egui::TextStyle;
        for (text_style, font) in [
            (TextStyle::Body, body_font()),
            (TextStyle::Button, body_font()),
            (TextStyle::Small, small_font()),
            (TextStyle::Heading, body_font()),
            (
                TextStyle::Monospace,
                FontId::new(10.5, FontFamily::Monospace),
            ),
        ] {
            style.text_styles.insert(text_style, font);
        }
        style.spacing.interact_size = Vec2::new(24.0, px_y(12.0));
        style.spacing.item_spacing = Vec2::new(4.0, 2.0);
        style.spacing.button_padding = Vec2::new(5.0, 1.0);
        style.spacing.window_margin = egui::Margin::same(4.0);
        style.spacing.menu_margin = egui::Margin::same(2.0);
        style.spacing.combo_height = 220.0;
        style.spacing.icon_width = 12.0;
        style.spacing.icon_width_inner = 7.0;

        let v = &mut style.visuals;
        *v = egui::Visuals::light();
        v.override_text_color = Some(LABEL_TEXT);
        v.panel_fill = FACE;
        v.window_fill = FACE;
        v.faint_bg_color = FACE;
        v.extreme_bg_color = Color32::WHITE;
        v.window_stroke = Stroke::new(1.0_f32, BTN_EDGE);
        v.window_shadow = egui::epaint::Shadow::NONE;
        v.popup_shadow = egui::epaint::Shadow::NONE;
        v.window_rounding = egui::Rounding::ZERO;
        v.menu_rounding = egui::Rounding::ZERO;
        v.selection.bg_fill = BTN_ACTIVE;
        v.selection.stroke = Stroke::new(1.0_f32, LABEL_TEXT);
        for (w, fill, edge) in [
            (&mut v.widgets.noninteractive, FACE, BTN_EDGE),
            (&mut v.widgets.inactive, BTN_FACE, BTN_EDGE),
            (&mut v.widgets.hovered, BTN_HOVER, BTN_HOVER_EDGE),
            (&mut v.widgets.active, BTN_ACTIVE, BTN_HOVER_EDGE),
            (&mut v.widgets.open, BTN_HOVER, BTN_HOVER_EDGE),
        ] {
            w.bg_fill = fill;
            w.weak_bg_fill = fill;
            w.bg_stroke = Stroke::new(1.0_f32, edge);
            w.fg_stroke = Stroke::new(1.0_f32, LABEL_TEXT);
            w.rounding = egui::Rounding::same(1.0);
            w.expansion = 0.0;
        }
        v.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, ETCH_DARK);
    });
}

// ----------------------------------------------------------------- primitives

fn snap(r: Rect) -> Rect {
    Rect::from_min_size(
        Pos2::new(r.min.x.round(), r.min.y.round()),
        Vec2::new(r.width().round(), r.height().round()),
    )
}

/// `SS_SUNKEN`: a 1px recessed border around a slightly inset fill.
fn draw_sunken(p: &Painter, r: Rect) {
    let r = snap(r);
    p.rect_filled(r, 0.0, SUNKEN_FILL);
    let (x0, y0) = (r.min.x + 0.5, r.min.y + 0.5);
    let (x1, y1) = (r.max.x - 0.5, r.max.y - 0.5);
    p.hline(x0..=x1, y0, Stroke::new(1.0_f32, SUNKEN_TL));
    p.vline(x0, y0..=y1, Stroke::new(1.0_f32, SUNKEN_TL));
    p.hline(x0..=x1, y1, Stroke::new(1.0_f32, SUNKEN_BR));
    p.vline(x1, y0..=y1, Stroke::new(1.0_f32, SUNKEN_BR));
}

/// The classic etched group-box border, with the title drawn on the top line.
/// The tint a vendor's silicon is drawn in.
///
/// Recognition, not branding: the hue is the one people associate with the
/// manufacturer, which makes the box readable at a glance without reproducing
/// anyone's mark.
fn vendor_tint(vendor: Option<&str>) -> Color32 {
    let v = vendor.unwrap_or("").to_ascii_lowercase();
    if v.contains("intel") {
        Color32::from_rgb(0x00, 0x68, 0xB5)
    } else if v.contains("amd") || v.contains("hygon") {
        Color32::from_rgb(0xC5, 0x1A, 0x22)
    } else if v.contains("apple") {
        Color32::from_rgb(0x4A, 0x4A, 0x4F)
    } else if v.contains("arm") || v.contains("qualcomm") || v.contains("ampere") {
        Color32::from_rgb(0x00, 0x7A, 0x9C)
    } else if v.contains("via") || v.contains("zhaoxin") || v.contains("centaur") {
        Color32::from_rgb(0x6B, 0x3F, 0xA0)
    } else {
        Color32::from_rgb(0x70, 0x70, 0x70)
    }
}

/// A processor package, drawn to fill the slot CPU-Z gives the vendor logo.
///
/// Substrate, heat spreader, the chamfered corner that marks pin 1, and a row
/// of contacts down each side — the features that make a square read as a CPU
/// at thumbnail size.
fn draw_package(p: &Painter, r: Rect, vendor: Option<&str>) {
    let side = r.width().min(r.height());
    if side < 12.0 {
        return;
    }
    let c = r.center();
    let sub = snap(Rect::from_center_size(c, Vec2::splat(side)));
    let tint = vendor_tint(vendor);

    // Substrate: the green-black board the die sits on, tinted to the vendor.
    p.rect_filled(sub, 1.0, tint.gamma_multiply(0.55));
    p.rect_stroke(sub, 1.0, Stroke::new(1.0_f32, tint.gamma_multiply(0.35)));

    // Contacts along the left and right edges.
    let pin = (side * 0.07).max(1.0);
    let pins = 6;
    let step = sub.height() / (pins as f32 + 1.0);
    for i in 1..=pins {
        let y = sub.min.y + step * i as f32;
        for x in [sub.min.x + pin * 0.6, sub.max.x - pin * 1.6] {
            p.rect_filled(
                Rect::from_min_size(Pos2::new(x, y - pin * 0.3), Vec2::new(pin, pin * 0.6)),
                0.0,
                Color32::from_rgb(0xC8, 0xB0, 0x60),
            );
        }
    }

    // Heat spreader: the metal lid, brighter than the substrate.
    let lid = snap(Rect::from_center_size(c, Vec2::splat(side * 0.62)));
    p.rect_filled(lid, 1.0, tint);
    p.rect_stroke(lid, 1.0, Stroke::new(1.0_f32, tint.gamma_multiply(1.4)));
    // A highlight along the top edge, so the lid reads as metal.
    p.line_segment(
        [
            Pos2::new(lid.min.x + 2.0, lid.min.y + 1.5),
            Pos2::new(lid.max.x - 2.0, lid.min.y + 1.5),
        ],
        Stroke::new(1.0_f32, tint.gamma_multiply(1.8)),
    );

    // Pin-1 chamfer, bottom left, as every socketed package carries.
    let m = (side * 0.12).max(3.0);
    p.add(egui::Shape::convex_polygon(
        vec![
            Pos2::new(sub.min.x, sub.max.y - m),
            Pos2::new(sub.min.x + m, sub.max.y),
            Pos2::new(sub.min.x, sub.max.y),
        ],
        FACE,
        Stroke::NONE,
    ));
}

fn draw_etched(p: &Painter, r: Rect, title: &str) {
    let r = snap(r);
    if title.is_empty() {
        p.rect_stroke(r, 0.0, Stroke::new(1.0_f32, ETCH_DARK));
        p.rect_stroke(r.shrink(1.0), 0.0, Stroke::new(1.0_f32, ETCH_LIGHT));
        return;
    }

    let galley = p.layout_no_wrap(title.to_owned(), body_font(), LABEL_TEXT);
    let text_h = galley.size().y;

    // Win32 draws a group box's frame starting half a line down from the
    // control's top and the caption at the top, so the caption sits ON the
    // line without any of it leaving the control's rectangle. Centring the
    // caption on the frame instead puts half its height above the rect, where
    // the page's clip rect cuts it off — which is what happened to a group at
    // y=1 on every tab.
    let frame = Rect::from_min_max(Pos2::new(r.min.x, r.min.y + text_h * 0.5), r.max);
    let frame = snap(frame);
    p.rect_stroke(frame, 0.0, Stroke::new(1.0_f32, ETCH_DARK));
    p.rect_stroke(frame.shrink(1.0), 0.0, Stroke::new(1.0_f32, ETCH_LIGHT));

    let x = r.min.x + px_x(5.0);
    let w = galley.size().x;
    // The frame runs behind the caption, so the face colour is painted back
    // over the span the text covers: that gap in the line is what makes it read
    // as a title on the border rather than a caption floating above it.
    p.rect_filled(
        Rect::from_min_size(Pos2::new(x - 2.0, r.min.y), Vec2::new(w + 4.0, text_h)),
        0.0,
        FACE,
    );
    p.galley(Pos2::new(x, r.min.y), galley, LABEL_TEXT);
}

/// A hover text, where there is one. An empty tip would otherwise draw an
/// empty tooltip frame, which looks like a bug in the tooltip.
fn with_tip(resp: Response, tip: &str) -> Response {
    if tip.is_empty() {
        resp
    } else {
        resp.on_hover_text(tip.to_owned())
    }
}

/// One line of text, ellipsised rather than allowed to leave its box.
fn one_line(
    p: &Painter,
    text: &str,
    font: FontId,
    color: Color32,
    max_w: f32,
) -> std::sync::Arc<egui::Galley> {
    let mut job = LayoutJob::simple_singleline(text.to_owned(), font, color);
    job.wrap = TextWrapping {
        max_width: max_w,
        max_rows: 1,
        break_anywhere: true,
        overflow_character: Some('\u{2026}'),
    };
    p.layout_job(job)
}

fn draw_text(p: &Painter, r: Rect, text: &str, align: Align2, font: FontId, color: Color32) {
    let galley = one_line(p, text, font, color, r.width());
    let pos = align.align_size_within_rect(galley.size(), r).min;
    p.galley(pos, galley, color);
}

/// How a multi-line box lays its text out.
///
/// One function, so that the box on screen and the test that asks whether a
/// list fits it cannot disagree.
fn block_job(text: &str, color: Color32, inner: Vec2) -> LayoutJob {
    let mut job = LayoutJob::simple(text.to_owned(), block_font(), color, inner.x);
    job.wrap = TextWrapping {
        max_width: inner.x,
        // The template gives the box a height in whole rows; anything past them
        // would be drawn outside it.
        max_rows: (inner.y / (block_font().size * 1.3)).floor().max(1.0) as usize,
        break_anywhere: false,
        overflow_character: Some('\u{2026}'),
    };
    job
}

/// How a paragraph of explanation lays its text out: same contract as
/// [`block_job`], at the smaller size the grey notes use.
fn para_job(text: &str, inner: Vec2) -> LayoutJob {
    let mut job = LayoutJob::simple(text.to_owned(), small_font(), ABSENT_TEXT, inner.x);
    job.wrap = TextWrapping {
        max_width: inner.x,
        max_rows: (inner.y / (small_font().size * 1.3)).floor().max(1.0) as usize,
        break_anywhere: false,
        overflow_character: Some('\u{2026}'),
    };
    job
}

/// Whether `text` fits a multi-line box of `w` x `h` dialog units, laid out as
/// [`Dlg::block`] lays it out.
///
/// There is no display session here to look at the box in, and the one list
/// that goes in one is as long as the hardware's feature set. This is how that
/// gets checked.
#[cfg(test)]
pub fn block_fits(ctx: &Context, text: &str, w: f32, h: f32) -> bool {
    let inner = Vec2::new(px_x(w) - BLOCK_PAD * 2.0, px_y(h) - 2.0);
    let job = block_job(text, Color32::BLACK, inner);
    !ctx.fonts(|f| f.layout_job(job)).elided
}

/// Whether `text` fits a [`Dlg::paragraph`] of `w` x `h` dialog units.
#[cfg(test)]
pub fn paragraph_fits(ctx: &Context, text: &str, w: f32, h: f32) -> bool {
    let inner = Vec2::new(px_x(w) - BLOCK_PAD * 2.0, px_y(h) - 2.0);
    !ctx.fonts(|f| f.layout_job(para_job(text, inner))).elided
}

/// The width `text` needs, as the font actually lays it out.
#[cfg(test)]
pub fn text_px(ctx: &Context, text: &str, font: FontId) -> f32 {
    ctx.fonts(|f| {
        f.layout_no_wrap(text.to_owned(), font, Color32::BLACK)
            .size()
            .x
    })
}

/// Whether `text` fits a value box `w` dialog units wide, as [`Dlg::value`]
/// draws one.
///
/// There is no display session here to look at a box in, so this — and not a
/// screenshot — is what says whether a reading reaches the reader whole.
#[cfg(test)]
pub fn value_fits(ctx: &Context, text: &str, w: f32) -> bool {
    text_px(ctx, text, body_font()) <= px_x(w) - VALUE_PAD * 2.0
}

/// Whether `text` fits a label slot `w` dialog units wide, as [`Dlg::label`]
/// draws one, slack included.
#[cfg(test)]
pub fn label_fits(ctx: &Context, text: &str, w: f32) -> bool {
    text_px(ctx, text, body_font()) <= px_x(w + LABEL_SLACK)
}

/// Whether `text` fits a [`Dlg::note`] `w` dialog units wide: one line of the
/// small font, with no padding and nowhere for a second row to go.
#[cfg(test)]
pub fn note_fits(ctx: &Context, text: &str, w: f32) -> bool {
    text_px(ctx, text, small_font()) <= px_x(w)
}

/// Whether `text` fits the label column of the sequential [`Sheet`], which is
/// one width for every row and has no slack.
#[cfg(test)]
pub fn sheet_label_fits(ctx: &Context, text: &str) -> bool {
    text_px(ctx, text, body_font()) <= px_x(VALUE_X - LABEL_X)
}

/// What a value box of `w` dialog units would actually show for `text`.
///
/// The interesting case is an absent field whose reason is wider than the box:
/// the box keeps the em dash and the reason moves to the hover, and a test
/// should be able to say so without re-deriving the padding.
#[cfg(test)]
pub fn value_box_text(ctx: &Context, text: &str, known: bool, w: f32) -> String {
    let needed = text_px(ctx, text, body_font());
    fitted_text(text, known, px_x(w) - VALUE_PAD * 2.0, needed)
}

/// What actually goes in the box, which is not always `Field::display()`.
///
/// A value box is as narrow as CPU-Z's, and `display()` on an absent field
/// appends the reason: "— (needs driver (SPD needs SMBus access))" is several
/// times the width of the box it belongs in, and ellipsising it would leave
/// "— (needs d…", which is worse than either. So the reason moves to the
/// tooltip — which every value box has — and the box keeps the em dash that
/// marks the field as absent. Where the reason does fit, it stays on screen.
fn box_text(p: &Painter, full: &str, known: bool, avail: f32) -> String {
    let needed = p
        .layout_no_wrap(full.to_owned(), body_font(), LABEL_TEXT)
        .size()
        .x;
    fitted_text(full, known, avail, needed)
}

/// The decision [`box_text`] makes, separated from the measuring so that a test
/// with no painter can ask the same question.
fn fitted_text(full: &str, known: bool, avail: f32, needed: f32) -> String {
    if known || needed <= avail {
        full.to_owned()
    } else {
        "\u{2014}".to_owned()
    }
}

/// What a source label means. Spelling it out is the point of showing
/// provenance at all: "measured" and "hardware" deserve different amounts of
/// trust.
pub fn source_help(s: Source) -> &'static str {
    match s {
        Source::Hardware => "read from the hardware itself (CPUID, MIDR_EL1, an MSR)",
        Source::OperatingSystem => "reported by the operating system",
        Source::Firmware => "from a firmware table (SMBIOS/DMI, ACPI, device tree)",
        Source::Measured => "measured by timing, so it varies between refreshes",
        Source::Table => "looked up in X-CPU-Z's own table from a hardware identifier",
    }
}

/// The hover text for a field's box: the full value, and where it came from.
///
/// CPU-Z's value boxes are too small to carry a provenance badge beside the
/// number, so this is where provenance lives now. It is not optional
/// decoration: a clock that was measured and a clock read from a register are
/// different claims, and the box shows the same digits for both.
pub fn field_tip<T: Display>(f: &Field<T>) -> String {
    match f {
        Field::Known(v, s) => format!("{v}\n\nSource: {} \u{2014} {}", s.label(), source_help(*s)),
        Field::Unknown(Missing::NotApplicable) => {
            "No value: not applicable to this hardware".to_owned()
        }
        Field::Unknown(m) => format!("No value: {m}"),
    }
}

/// The hover text for a value this GUI composed out of several fields.
pub fn composed_tip(value: &str, note: &str) -> String {
    if note.is_empty() {
        value.to_owned()
    } else if value.is_empty() {
        note.to_owned()
    } else {
        format!("{value}\n\n{note}")
    }
}

/// What the status line's indicator says, and the legend behind it.
/// Marker for the status-bar hint.
///
/// Plain ASCII on purpose: egui's bundled proportional font has no glyph for
/// the circled-i at U+24D8, so it renders as a replacement box.
pub const TOOLTIP_HINT: &str = "(?) hover a value for its source";
pub const TOOLTIP_LEGEND: &str = "Every value box has a tooltip carrying the full value and where \
                                  it came from: hardware (a register read), OS, firmware, measured \
                                  (timed, so it moves between refreshes) or table (xcpuz's own \
                                  lookup). A box showing a grey em dash has no reading at all, and \
                                  its tooltip says why.";

// ------------------------------------------------------------------ placement

/// A dialog page: controls placed at the coordinates of the template they came
/// from.
///
/// Absolute placement rather than nested grids, because the recovered geometry
/// *is* absolute — an etched box set in the gap beside four rows, two groups
/// sharing a row, a label whose slot is narrower than the one below it. A grid
/// that reproduced all of that would be a coordinate table with extra steps.
pub struct Dlg<'u> {
    ui: &'u mut Ui,
    origin: Pos2,
}

impl<'u> Dlg<'u> {
    /// Reserve a page of `w` x `h` dialog units and place controls in it.
    ///
    /// The page is centred in whatever width it is given rather than stretched:
    /// CPU-Z's window does not resize, and a layout built to a fixed template
    /// looks like a mistake when its boxes drift apart.
    pub fn page<R>(ui: &mut Ui, w: f32, h: f32, add: impl FnOnce(&mut Dlg<'_>) -> R) -> R {
        let size = Vec2::new(px_x(w), px_y(h));
        let avail = ui.available_rect_before_wrap();
        let pad = ((avail.width() - size.x) * 0.5).max(0.0).floor();
        let rect = Rect::from_min_size(avail.min + Vec2::new(pad, 0.0), size);
        ui.allocate_new_ui(UiBuilder::new().max_rect(rect), |ui| {
            let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
            let mut d = Dlg {
                ui,
                origin: rect.min,
            };
            add(&mut d)
        })
        .inner
    }

    /// A rectangle in dialog units, in screen coordinates.
    pub fn rect(&self, x: f32, y: f32, w: f32, h: f32) -> Rect {
        snap(Rect::from_min_size(
            self.origin + Vec2::new(px_x(x), px_y(y)),
            Vec2::new(px_x(w), px_y(h)),
        ))
    }

    fn id(&self, tag: &str, x: f32, y: f32) -> egui::Id {
        self.ui.id().with((tag, x.to_bits(), y.to_bits()))
    }

    /// An etched group box. `title` may be empty, as several templates leave it.
    pub fn group(&mut self, x: f32, y: f32, w: f32, h: f32, title: &str) {
        draw_etched(self.ui.painter(), self.rect(x, y, w, h), title);
    }

    /// A plain label, left-aligned in its slot.
    pub fn label(&mut self, x: f32, y: f32, w: f32, text: &str) -> Response {
        let r = self.rect(x, y, w + LABEL_SLACK, LABEL_H);
        draw_text(
            self.ui.painter(),
            r,
            text,
            Align2::LEFT_CENTER,
            body_font(),
            LABEL_TEXT,
        );
        self.ui.interact(r, self.id("l", x, y), Sense::hover())
    }

    /// A sunken box with the field's value centred in it, and its provenance on
    /// hover.
    pub fn value<T: Display>(&mut self, x: f32, y: f32, w: f32, f: &Field<T>) -> Response {
        self.value_tip(x, y, w, f, "")
    }

    /// As [`Dlg::value`], with an extra paragraph appended to the tooltip: for a
    /// box that carries CPU-Z's label without carrying CPU-Z's meaning, or that
    /// has somewhere to put a figure the template has no box for.
    pub fn value_tip<T: Display>(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        f: &Field<T>,
        note: &str,
    ) -> Response {
        let tip = composed_tip(&field_tip(f), note);
        self.raw_value(x, y, w, &f.display(), f.is_known(), &tip)
    }

    /// A sunken box holding a value this GUI composed, so it has no single
    /// source of its own.
    pub fn text_value(&mut self, x: f32, y: f32, w: f32, text: &str, tip: &str) -> Response {
        self.raw_value(x, y, w, text, true, tip)
    }

    /// A sunken box with no reading in it, and the reason on hover.
    pub fn absent(&mut self, x: f32, y: f32, w: f32, why: &Missing) -> Response {
        let f: Field<&str> = Field::Unknown(why.clone());
        self.raw_value(x, y, w, &f.display(), false, &field_tip(&f))
    }

    /// A sunken box with no reading in it, where what is absent is not a model
    /// field and so has no [`Missing`] to quote: a score nobody has measured
    /// yet, a column that does not apply to this row.
    pub fn blank(&mut self, x: f32, y: f32, w: f32, why: &str) -> Response {
        self.raw_value(x, y, w, "\u{2014}", false, why)
    }

    fn raw_value(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        text: &str,
        known: bool,
        tip: &str,
    ) -> Response {
        let r = self.rect(x, y, w, VALUE_H);
        {
            let p = self.ui.painter();
            draw_sunken(p, r);
            let inner = r.shrink2(Vec2::new(VALUE_PAD, 0.0));
            let shown = box_text(p, text, known, inner.width());
            draw_text(
                p,
                inner,
                &shown,
                Align2::CENTER_CENTER,
                body_font(),
                if known { VALUE_TEXT } else { ABSENT_TEXT },
            );
        }
        with_tip(self.ui.interact(r, self.id("v", x, y), Sense::hover()), tip)
    }

    /// A sunken box of several lines, left-aligned: the one shape in the
    /// templates that is not centred (`SS_SUNKEN` without `SS_CENTER`), and the
    /// only one that suits a list.
    // The arguments are dialog-unit coordinates (x, y, w, h) plus the
    // control's own content; bundling them into a struct would hide the
    // template geometry rather than clarify it.
    #[allow(clippy::too_many_arguments)]
    pub fn block(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        text: &str,
        known: bool,
        tip: &str,
    ) -> Response {
        let r = self.rect(x, y, w, h);
        {
            let p = self.ui.painter();
            draw_sunken(p, r);
            let inner = r.shrink2(Vec2::new(BLOCK_PAD, 1.0));
            let color = if known { VALUE_TEXT } else { ABSENT_TEXT };
            let galley = p.layout_job(block_job(text, color, inner.size()));
            p.galley(inner.min, galley, color);
        }
        with_tip(self.ui.interact(r, self.id("b", x, y), Sense::hover()), tip)
    }

    /// The etched box the CPU tab keeps beside the top rows, where CPU-Z draws
    /// the vendor's logo. There is no logo to draw, so it holds the vendor the
    /// part reports, with the same provenance tooltip as any other value.
    pub fn emblem<T: Display>(&mut self, x: f32, y: f32, w: f32, h: f32, f: &Field<T>) -> Response {
        let r = self.rect(x, y, w, h);
        {
            let p = self.ui.painter();
            draw_etched(p, r, "");
            let inner = r.shrink(3.0);
            let vendor = f.value().map(|v| v.to_string());
            // A drawn package rather than a vendor logo. CPU-Z shows the
            // manufacturer's mark, which is their trademark to place; a chip is
            // what the box is there to say and it carries no such claim. It is
            // vector, so it stays sharp at any scale factor.
            let caption_h = px_y(LABEL_H);
            let art =
                Rect::from_min_max(inner.min, Pos2::new(inner.max.x, inner.max.y - caption_h));
            draw_package(p, art, vendor.as_deref());
            let caption =
                Rect::from_min_max(Pos2::new(inner.min.x, inner.max.y - caption_h), inner.max);
            let shown = box_text(p, &f.display(), f.is_known(), caption.width());
            draw_text(
                p,
                caption,
                &shown,
                Align2::CENTER_CENTER,
                body_font(),
                if f.is_known() {
                    VALUE_TEXT
                } else {
                    ABSENT_TEXT
                },
            );
        }
        self.ui
            .interact(r, self.id("e", x, y), Sense::hover())
            .on_hover_text(field_tip(f))
    }

    /// The slot CPU-Z keeps for a device's logo on the tabs that have one,
    /// filled with the drawn package rather than anyone's mark — the same
    /// picture [`Dlg::emblem`] draws, without its caption.
    ///
    /// The Graphics template's slot is 24 x 21 DLU: room for the picture and
    /// nothing else, so what the picture stands for — the vendor the device
    /// reports, with its provenance — is on the hover.
    pub fn logo<T: Display>(&mut self, x: f32, y: f32, w: f32, h: f32, f: &Field<T>) -> Response {
        let r = self.rect(x, y, w, h);
        let vendor = f.value().map(|v| v.to_string());
        draw_package(self.ui.painter(), r.shrink(1.0), vendor.as_deref());
        self.ui
            .interact(r, self.id("g", x, y), Sense::hover())
            .on_hover_text(field_tip(f))
    }

    /// A wrapped grey paragraph: an explanation rather than a value, so it gets
    /// no box.
    ///
    /// Where the text needs more rows than the slot has, it is ellipsised and
    /// the whole of it moves to the hover. A reason cut short enough to fit
    /// would read as a shorter, different reason, which is the one thing a
    /// paragraph of explanation must not do.
    pub fn paragraph(&mut self, x: f32, y: f32, w: f32, h: f32, text: &str) -> Response {
        let r = self.rect(x, y, w, h);
        let elided = {
            let p = self.ui.painter();
            let inner = r.shrink2(Vec2::new(BLOCK_PAD, 1.0));
            let galley = p.layout_job(para_job(text, inner.size()));
            let elided = galley.elided;
            p.galley(inner.min, galley, ABSENT_TEXT);
            elided
        };
        let resp = self.ui.interact(r, self.id("t", x, y), Sense::hover());
        if elided {
            resp.on_hover_text(text.to_owned())
        } else {
            resp
        }
    }

    /// A small grey line of explanation, where the page has room for one.
    pub fn note(&mut self, x: f32, y: f32, w: f32, text: &str, align: Align2) -> Response {
        let r = self.rect(x, y, w, LABEL_H);
        draw_text(self.ui.painter(), r, text, align, small_font(), ABSENT_TEXT);
        self.ui.interact(r, self.id("n", x, y), Sense::hover())
    }

    /// A push button.
    pub fn button(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        text: &str,
        enabled: bool,
    ) -> Response {
        let r = self.rect(x, y, w, h);
        self.ui
            .allocate_new_ui(
                UiBuilder::new()
                    .max_rect(r)
                    .layout(Layout::centered_and_justified(Direction::TopDown)),
                |ui| ui.add_enabled(enabled, egui::Button::new(text)),
            )
            .inner
    }

    /// A checkbox, as the Bench template's `BS_AUTOCHECKBOX` controls are.
    // The arguments are dialog-unit coordinates (x, y, w, h) plus the
    // control's own content; bundling them into a struct would hide the
    // template geometry rather than clarify it.
    #[allow(clippy::too_many_arguments)]
    pub fn checkbox(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        text: &str,
        on: &mut bool,
        enabled: bool,
    ) -> Response {
        let r = self.rect(x, y, w + LABEL_SLACK, h);
        self.ui
            .allocate_new_ui(
                UiBuilder::new()
                    .max_rect(r)
                    .layout(Layout::left_to_right(Align::Center)),
                |ui| ui.add_enabled(enabled, egui::Checkbox::new(on, text)),
            )
            .inner
    }

    /// A drop-down. `h` is the control's own height, not the template's list
    /// height.
    // The arguments are dialog-unit coordinates (x, y, w, h) plus the
    // control's own content; bundling them into a struct would hide the
    // template geometry rather than clarify it.
    #[allow(clippy::too_many_arguments)]
    pub fn combo<R>(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        id: &str,
        selected: &str,
        enabled: bool,
        add: impl FnOnce(&mut Ui) -> R,
    ) -> Response {
        let r = self.rect(x, y, w, 12.0);
        let mut builder = UiBuilder::new()
            .max_rect(r)
            .layout(Layout::left_to_right(Align::Center));
        if !enabled {
            builder = builder.disabled();
        }
        self.ui
            .allocate_new_ui(builder, |ui| {
                egui::ComboBox::from_id_salt(id)
                    .width(r.width() - px_x(2.0))
                    .wrap_mode(TextWrapMode::Truncate)
                    .selected_text(selected)
                    .show_ui(ui, add)
                    .response
            })
            .inner
    }

    /// A progress bar, as `msctls_progress32` draws one: a sunken track with a
    /// solid fill, and the figure it represents written across it.
    ///
    /// `fraction` of `None` means there is nothing to show rather than nothing
    /// done, so no fill is drawn at all and the caption carries the reason: an
    /// empty bar and a zero bar look identical, and only one of them is a score.
    // The arguments are dialog-unit coordinates (x, y, w, h) plus the
    // control's own content; bundling them into a struct would hide the
    // template geometry rather than clarify it.
    #[allow(clippy::too_many_arguments)]
    pub fn bar(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        fraction: Option<f32>,
        caption: &str,
        tip: &str,
    ) -> Response {
        let r = self.rect(x, y, w, h);
        {
            let p = self.ui.painter();
            let rr = snap(r);
            p.rect_filled(rr, 0.0, BAR_TRACK);
            p.rect_stroke(rr, 0.0, Stroke::new(1.0_f32, BAR_EDGE));
            if let Some(f) = fraction {
                let inner = rr.shrink(1.0);
                let width = (inner.width() * f.clamp(0.0, 1.0)).floor();
                if width >= 1.0 {
                    p.rect_filled(
                        Rect::from_min_size(inner.min, Vec2::new(width, inner.height())),
                        0.0,
                        BAR_FILL,
                    );
                }
            }
            if !caption.is_empty() {
                draw_text(
                    p,
                    rr.shrink2(Vec2::new(3.0, 0.0)),
                    caption,
                    Align2::CENTER_CENTER,
                    small_font(),
                    if fraction.is_some() {
                        LABEL_TEXT
                    } else {
                        ABSENT_TEXT
                    },
                );
            }
        }
        with_tip(self.ui.interact(r, self.id("p", x, y), Sense::hover()), tip)
    }
}

// --------------------------------------------------------------- sequential

/// A page of rows, for the tabs no template was recovered for.
///
/// One tab is in that position: CPU-Z's Caches dialog is not among the
/// resources that were extracted, and its row count depends on the part anyway.
/// Same visual language as [`Dlg`] — etched groups, sunken centred value boxes,
/// the label column at the x the CPU tab puts it — but the rows follow each
/// other instead of being placed, and a group grows to fit what is in it. The
/// alternative was inventing coordinates and calling them recovered.
///
/// Its label column is one width for every row and carries no slack, so a label
/// longer than [`VALUE_X`] less [`LABEL_X`] is ellipsised: that is what put
/// "CPU Microc…" on the Mainboard tab before the recovered templates gave each
/// label its real width. `sheet_label_fits` is the check for anything that goes
/// in it.
pub struct Sheet<'u> {
    ui: &'u mut Ui,
    /// Left edge of the page in screen coordinates.
    x0: f32,
    /// Page width in pixels.
    width: f32,
    /// Distinguishes the interaction ids of rows that share a label.
    n: usize,
}

/// One box in a multi-column row.
pub struct Cell {
    /// Width in dialog units.
    pub w: f32,
    pub text: String,
    pub known: bool,
    pub tip: String,
}

impl Cell {
    pub fn text(w: f32, text: impl Into<String>, tip: impl Into<String>) -> Self {
        Cell {
            w,
            text: text.into(),
            known: true,
            tip: tip.into(),
        }
    }

    /// A column the source may or may not have filled. The empty case keeps the
    /// em dash and the reason rather than an inviting blank box.
    pub fn maybe(
        w: f32,
        value: Option<String>,
        tip: impl Into<String>,
        why: impl Into<String>,
    ) -> Self {
        match value {
            Some(text) => Cell {
                w,
                text,
                known: true,
                tip: tip.into(),
            },
            None => Cell {
                w,
                text: "\u{2014}".to_owned(),
                known: false,
                tip: why.into(),
            },
        }
    }
}

/// Where the value column starts, matching the CPU tab's templates.
const VALUE_X: f32 = 52.0;
/// Where the label column starts.
const LABEL_X: f32 = 5.0;
/// Right-hand margin, so a value box stops short of the group border.
const RIGHT_X: f32 = 4.0;

impl<'u> Sheet<'u> {
    pub fn page<R>(ui: &mut Ui, add: impl FnOnce(&mut Sheet<'_>) -> R) -> R {
        let width = px_x(PAGE_W);
        let avail = ui.available_rect_before_wrap();
        let pad = ((avail.width() - width) * 0.5).max(0.0).floor();
        let rect = Rect::from_min_size(
            avail.min + Vec2::new(pad, 0.0),
            Vec2::new(width, avail.height().max(px_y(PAGE_H))),
        );
        ui.allocate_new_ui(UiBuilder::new().max_rect(rect), |ui| {
            ui.set_width(width);
            let x0 = ui.cursor().min.x;
            let mut s = Sheet {
                ui,
                x0,
                width,
                n: 0,
            };
            add(&mut s)
        })
        .inner
    }

    /// An etched group holding whatever the closure adds.
    ///
    /// The border is painted after the contents, because its height is not known
    /// until they have been laid out; it never overlaps them, so the order is
    /// invisible.
    pub fn group<R>(&mut self, title: &str, add: impl FnOnce(&mut Sheet<'_>) -> R) -> R {
        let top = self.ui.cursor().min.y;
        self.ui.add_space(px_y(10.0));
        let mut inner = Sheet {
            ui: self.ui,
            x0: self.x0,
            width: self.width,
            n: self.n,
        };
        let out = add(&mut inner);
        self.n = inner.n;
        self.ui.add_space(px_y(4.0));
        let bottom = self.ui.cursor().min.y;
        let rect = Rect::from_min_max(
            Pos2::new(self.x0 + px_x(2.0), top),
            Pos2::new(self.x0 + self.width - px_x(2.0), bottom),
        );
        draw_etched(self.ui.painter(), rect, title);
        self.ui.add_space(px_y(3.0));
        out
    }

    fn row(&mut self, h: f32) -> Rect {
        self.n += 1;
        let (rect, _) = self
            .ui
            .allocate_exact_size(Vec2::new(self.width, px_y(h)), Sense::hover());
        rect
    }

    fn id(&self, tag: &str) -> egui::Id {
        self.ui.id().with((tag, self.n))
    }

    fn draw_label(&self, row: Rect, text: &str, w: f32) {
        let r = Rect::from_min_size(
            Pos2::new(self.x0 + px_x(LABEL_X), row.min.y),
            Vec2::new(px_x(w), row.height()),
        );
        draw_text(
            self.ui.painter(),
            r,
            text,
            Align2::LEFT_CENTER,
            body_font(),
            LABEL_TEXT,
        );
    }

    fn draw_box(&self, row: Rect, x: f32, w: f32, text: &str, known: bool) -> Rect {
        let r = snap(Rect::from_min_size(
            Pos2::new(self.x0 + px_x(x), row.center().y - px_y(VALUE_H) * 0.5),
            Vec2::new(px_x(w), px_y(VALUE_H)),
        ));
        let p = self.ui.painter();
        draw_sunken(p, r);
        let inner = r.shrink2(Vec2::new(VALUE_PAD, 0.0));
        let shown = box_text(p, text, known, inner.width());
        draw_text(
            p,
            inner,
            &shown,
            Align2::CENTER_CENTER,
            body_font(),
            if known { VALUE_TEXT } else { ABSENT_TEXT },
        );
        r
    }

    /// A row of several boxes, for a table of narrow columns.
    pub fn cells(&mut self, label: &str, cells: &[Cell]) {
        let row = self.row(ROW);
        self.draw_label(row, label, VALUE_X - LABEL_X);
        let mut x = VALUE_X;
        for (i, c) in cells.iter().enumerate() {
            let r = self.draw_box(row, x, c.w, &c.text, c.known);
            with_tip(
                self.ui.interact(r, self.id("c").with(i), Sense::hover()),
                &c.tip,
            );
            x += c.w + 2.0;
        }
    }

    /// Captions over the cell columns: one string per column width.
    pub fn captions(&mut self, columns: &[(f32, &str)]) {
        let row = self.row(LABEL_H + 1.0);
        let mut x = VALUE_X;
        for (w, text) in columns {
            let r = Rect::from_min_size(
                Pos2::new(self.x0 + px_x(x), row.min.y),
                Vec2::new(px_x(*w), row.height()),
            );
            draw_text(
                self.ui.painter(),
                r,
                text,
                Align2::CENTER_BOTTOM,
                small_font(),
                ABSENT_TEXT,
            );
            x += w + 2.0;
        }
    }

    /// A wrapped grey paragraph: an explanation, not a value, so it gets no box.
    pub fn note(&mut self, text: &str) {
        let width = self.width - px_x(LABEL_X + RIGHT_X);
        let galley = {
            let p = self.ui.painter();
            p.layout(text.to_owned(), small_font(), ABSENT_TEXT, width)
        };
        let (rect, _) = self
            .ui
            .allocate_exact_size(Vec2::new(self.width, galley.size().y + 2.0), Sense::hover());
        self.ui.painter().galley(
            Pos2::new(self.x0 + px_x(LABEL_X), rect.min.y + 1.0),
            galley,
            ABSENT_TEXT,
        );
    }
}

// ---------------------------------------------------------------- tab strip

/// The Win32 tab control: the selected tab is raised and joins the page below
/// it, the others sit a little lower behind a dividing line.
pub fn tab_strip(ui: &mut Ui, titles: &[&str], selected: usize) -> Option<usize> {
    let height = px_y(14.0);
    let avail = ui.available_rect_before_wrap();
    let (strip, _) = ui.allocate_exact_size(Vec2::new(avail.width(), height + 1.0), Sense::hover());
    let page_w = px_x(PAGE_W);
    let pad = ((strip.width() - page_w) * 0.5).max(0.0).floor();
    let mut x = strip.min.x + pad;
    let mut clicked = None;

    // The line the unselected tabs sit behind, drawn first so the selected tab
    // can break it.
    let base_y = strip.max.y - 0.5;
    ui.painter()
        .hline(x..=(x + page_w), base_y, Stroke::new(1.0_f32, ETCH_DARK));

    for (i, title) in titles.iter().enumerate() {
        let text_w = ui
            .painter()
            .layout_no_wrap((*title).to_owned(), body_font(), LABEL_TEXT)
            .size()
            .x;
        let w = (text_w + px_x(10.0)).round();
        let on = i == selected;
        let top = strip.min.y + if on { 0.0 } else { 2.0 };
        let rect = snap(Rect::from_min_max(
            Pos2::new(x, top),
            Pos2::new(x + w, strip.max.y + if on { 1.0 } else { 0.0 }),
        ));
        let resp = ui.interact(rect, ui.id().with(("tab", i)), Sense::click());
        {
            let p = ui.painter();
            let fill = if on {
                FACE
            } else if resp.hovered() {
                BTN_HOVER
            } else {
                TAB_IDLE
            };
            p.rect_filled(rect, 0.0, fill);
            let (x0, y0, x1) = (rect.min.x + 0.5, rect.min.y + 0.5, rect.max.x - 0.5);
            let y1 = rect.max.y;
            p.hline(x0..=x1, y0, Stroke::new(1.0_f32, ETCH_DARK));
            p.vline(x0, y0..=y1, Stroke::new(1.0_f32, ETCH_DARK));
            p.vline(x1, y0..=y1, Stroke::new(1.0_f32, ETCH_DARK));
            if on {
                // Joining the page is what marks the tab as the open one.
                p.hline(x0..=x1, rect.max.y - 0.5, Stroke::new(1.0_f32, FACE));
            }
            draw_text(
                p,
                rect.shrink2(Vec2::new(3.0, 0.0)),
                title,
                Align2::CENTER_CENTER,
                body_font(),
                LABEL_TEXT,
            );
        }
        if resp.clicked() {
            clicked = Some(i);
        }
        x += w;
    }
    clicked
}

/// A frame with no border and the dialog face colour, for the panels around the
/// page.
pub fn panel_frame(margin: egui::Margin) -> egui::Frame {
    egui::Frame::none().fill(FACE).inner_margin(margin)
}
