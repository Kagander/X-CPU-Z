//! The CPU-Z benchmark workload, ported.
//!
//! This is a faithful port of the kernel CPU-Z 3.0.2 scores its "CPU Single
//! Thread" and "CPU Multi Thread" numbers with, recovered from `cpuz_x64.exe`:
//! a tiled render of fractal Brownian motion over 2D simplex noise.
//!
//! Specifically, of **benchmark version 19**. CPU-Z's Bench tab selector picks
//! between workloads, not instruction sets, and version 17 is a different
//! implementation reached through a different class — see [`Version`]. Version
//! 17 is not ported here, so a version 17 score from CPU-Z has nothing to
//! compare against in this program and must not be read as though it did. CPU-Z
//! builds for ARM64 have been seen offering version 17 only.
//!
//! The
//! constants, octave counts, weight tables, rotation matrix, gradient hash and
//! blend are all taken from the binary rather than guessed, and the scoring
//! formula below is theirs.
//!
//! Where it came from, so a maintainer can check the work:
//!
//! | piece | address in cpuz_x64.exe |
//! |---|---|
//! | run method, scoring | `0x14031bd30` (`CNoise3` vtable slot 4) |
//! | per-tile pixel loop | `0x14031ba20` |
//! | gradient table build | `0x14031b4a0` (`NoiseImpl` constructor) |
//! | base simplex noise | `0x14031b5b0` (`NoiseImpl` slot 0) |
//! | 10-octave field | `0x14031b2f0` (`NoiseImpl` slot 2) |
//! | 7-octave field | `0x14031b1a0` (`NoiseImpl` slot 3) |
//! | weight tables | `0x1404391a8` .. `0x14043921c` |
//!
//! # What this can and cannot tell you
//!
//! CPU-Z's score is `work / elapsed_ms / 10` — the throughput of *their
//! compiled x86-64 binary*. An ARM machine cannot execute that binary, so a
//! port necessarily measures a different compilation of the same algorithm.
//! This is the same basis on which Cinebench and Geekbench compare across
//! instruction sets, and it carries the same caveat: part of any gap between
//! two platforms is the compiler and the ISA rather than the processor.
//!
//! There is a second, larger caveat. CPU-Z ships three implementations of this
//! kernel — a scalar one, `NoiseAVX2ImplV2`, and `NoiseAVX512Impl` — chosen by
//! the benchmark version in its Bench tab. The vector ones measure 256- and
//! 512-bit SIMD throughput, which has no equivalent on AArch64 (NEON is 128-bit
//! and Apple Silicon has no SVE). **This port corresponds to the scalar
//! implementation**, so a comparison is only meaningful against a Windows run
//! of the non-AVX benchmark version.

// The float literals below are the exact f32 constants recovered from CPU-Z's
// compiled binary, at the addresses this file records; truncating them would
// destroy what the file exists to document.
#![allow(clippy::excessive_precision)]

/// Entries in the gradient lookup table.
const GRAD_LEN: usize = 4096;

/// `sin(i) * 43758.5453`, the hash from the usual GLSL noise one-liner, which
/// CPU-Z tabulates once at startup instead of evaluating per sample.
#[allow(dead_code)] // documents what CPU-Z computes; the table is carried, not built
const GRAD_MAGIC: f32 = 43758.547;

/// One table step in radians: `2 * pi / 4096`.
///
/// The table covers one full period of the sine, which is why the lookup index
/// is `fract(d / 2pi) * 4096` — the division and the table length are two
/// halves of one tabulated `sin`.
#[allow(dead_code)] // documents what CPU-Z computes; the table is carried, not built
const GRAD_STEP: f32 = 0.0015339808;

/// Skew and unskew factors for the 2D simplex grid: `(sqrt(3) - 1) / 2` and
/// `(3 - sqrt(3)) / 6`.
const F2: f32 = 0.36602542;
const G2: f32 = 0.21132487;
/// `1 / sqrt(3)`: the offset of the last simplex corner, `1 - 2 * G2`.
const CORNER2: f32 = 0.57735026;

/// `1 / (2 * pi)`, which turns the hash dot product into a table index.
const INV_TWO_PI: f32 = 0.15915495;

/// The two dot-product vectors the gradient hash uses.
const HASH_A: (f32, f32) = (127.1, 311.70001);
const HASH_B: (f32, f32) = (183.3, 269.5);

/// The per-octave rotation, the standard fBm `mat2(1.6, 1.2, -1.2, 1.6)`.
const ROT: (f32, f32) = (1.6, 1.2);

/// Both fields scale the pixel coordinate by this before the first octave.
const INV_1024: f32 = 0.0009765625;

/// Octave weights of the 10-octave field, absolute-value accumulator.
const W_ABS: [f32; 10] = [
    0.8,
    0.56,
    0.392,
    0.2744,
    0.19208,
    0.1344_5599,
    0.0941_1919,
    0.0658_8344,
    0.0461_1840,
    0.0322_8288,
];
/// Octave weights of the 10-octave field, signed accumulator.
const W_SIGNED: [f32; 10] = [
    0.7,
    0.42,
    0.252,
    0.1512,
    0.0907_2002,
    0.0544_3202,
    0.0326_5921,
    0.0195_9553,
    0.0117_5732,
    0.0070_5439,
];
/// Octave weights of the 7-octave field.
const W_FBM: [f32; 7] = [
    0.4,
    0.144,
    0.0864,
    0.05184,
    0.0311_0401,
    0.0186_6240,
    0.0111_9744,
];

/// Every octave scales its sample by this before weighting.
const AMPLITUDE: f32 = 40.0;

/// CPU-Z's gradient table for this version, as data.
///
/// Its builder at 0x14031b4a0 takes `sinf(i * GRAD_STEP)`, multiplies by
/// [`GRAD_MAGIC`] and keeps `frac * 2 - 1`, so the hash multiplier is baked
/// into every entry rather than applied at lookup.
///
/// That is why this cannot be recomputed. One ulp of difference in `sinf`
/// becomes a difference of up to the full output range in the stored entry,
/// and `sinf` differs by an ulp between one platform's libm and another's.
/// Computed here instead of carried, 2920 of these 4096 entries did not match
/// CPU-Z's - so the port rendered a different field from the original, on
/// every platform, and a different one again depending on the host.
///
/// These are CPU-Z's own values, taken by running its `sinf` at 0x1403505bc
/// through the recompiler in the sibling `cpuz-recomp` project. The constants
/// above are kept because they document what the original computes.
const TABLE_BYTES: &[u8] = include_bytes!("../../../assets/grad-v19.bin");

static GRAD: std::sync::OnceLock<Box<[f32; GRAD_LEN]>> = std::sync::OnceLock::new();

fn grad_table() -> &'static [f32; GRAD_LEN] {
    GRAD.get_or_init(|| {
        let mut t = Box::new([0.0f32; GRAD_LEN]);
        for (slot, chunk) in t.iter_mut().zip(TABLE_BYTES.as_chunks::<4>().0) {
            *slot = f32::from_le_bytes(*chunk);
        }
        t
    })
}

/// `v - trunc(v)`, wrapped into `[0, 1)`, as the original computes it.
#[inline(always)]
fn fract_positive(v: f32) -> f32 {
    let f = v - (v as i32) as f32;
    if f < 0.0 {
        f + 1.0
    } else {
        f
    }
}

/// One gradient pair for an integer lattice point.
#[inline(always)]
fn gradient(table: &[f32; GRAD_LEN], i: f32, j: f32) -> (f32, f32) {
    let u = fract_positive((i * HASH_A.0 + j * HASH_A.1) * INV_TWO_PI);
    let v = fract_positive((j * HASH_B.0 + i * HASH_B.1) * INV_TWO_PI);
    // `u` and `v` are in [0, 1), so the product is in [0, 4096). The `min`
    // costs nothing measurable and makes a rounding surprise impossible.
    let ui = ((u * GRAD_LEN as f32) as usize).min(GRAD_LEN - 1);
    let vi = ((v * GRAD_LEN as f32) as usize).min(GRAD_LEN - 1);
    (table[ui], table[vi])
}

/// 2D simplex noise, the base every octave samples.
#[inline]
pub fn simplex(table: &[f32; GRAD_LEN], x: f32, y: f32) -> f32 {
    let s = (x + y) * F2;
    let i = (x + s).floor();
    let j = (y + s).floor();
    let t = (i + j) * G2;
    let x0 = (x - i) + t;
    let y0 = (y - j) + t;

    // Which half of the unit square the point fell in decides the middle
    // corner, and so which of the two simplices of this cell is in play.
    let (i1, j1) = if x0 > y0 { (1.0, 0.0) } else { (0.0, 1.0) };

    let x1 = (x0 - i1) + G2;
    let y1 = (y0 - j1) + G2;
    let x2 = x0 - CORNER2;
    let y2 = y0 - CORNER2;

    // Radial falloff per corner, clamped at zero so a corner outside the
    // kernel's support contributes nothing.
    let t0 = (0.5 - (x0 * x0 + y0 * y0)).max(0.0);
    let t1 = (0.5 - (x1 * x1 + y1 * y1)).max(0.0);
    let t2 = (0.5 - (x2 * x2 + y2 * y2)).max(0.0);

    let (gx0, gy0) = gradient(table, i, j);
    let (gx1, gy1) = gradient(table, i + i1, j + j1);
    let (gx2, gy2) = gradient(table, i + 1.0, j + 1.0);

    // The falloff is raised to the fourth as ((t*t)*t)*t, matching the original
    // association order so the rounding is the same.
    let q0 = ((t0 * t0) * t0) * t0;
    let q1 = ((t1 * t1) * t1) * t1;
    let q2 = ((t2 * t2) * t2) * t2;

    q1 * (gx1 * x1 + gy1 * y1) + q0 * (gx0 * x0 + gy0 * y0) + q2 * (gx2 * x2 + gy2 * y2)
}

/// The 10-octave field, scaled 1.1/1024, with separate signed and absolute
/// accumulators folded together at the end.
#[inline]
pub fn field_a(table: &[f32; GRAD_LEN], px: i32, py: i32) -> f32 {
    let mut y = (py as f32 * 1.1) * INV_1024;
    let mut x = (px as f32 * 1.1) * INV_1024;
    let mut signed = 0.0f32;
    let mut absolute = 0.0f32;
    for k in 0..10 {
        let n = simplex(table, x, y) * AMPLITUDE;
        let ny = x * ROT.1 + y * ROT.0;
        x = x * ROT.0 - y * ROT.1;
        y = ny;
        signed += n * W_SIGNED[k];
        absolute += (n * W_ABS[k]).abs();
    }
    (((signed + absolute) * signed) * 8.0) * absolute + 0.2
}

/// The 7-octave turbulence field, scaled 2.2/1024, accumulating `|v| + v`.
#[inline]
pub fn field_b(table: &[f32; GRAD_LEN], px: i32, py: i32) -> f32 {
    let mut y = (py as f32 * 2.2) * INV_1024;
    let mut x = (px as f32 * 2.2) * INV_1024;
    let mut acc = 0.0f32;
    for w in W_FBM {
        let v = (simplex(table, x, y) * AMPLITUDE) * w;
        let ny = x * ROT.1 + y * ROT.0;
        x = x * ROT.0 - y * ROT.1;
        y = ny;
        acc += v.abs() + v;
    }
    acc
}

#[inline(always)]
fn saturate(v: f32) -> f32 {
    v.clamp(0.0, 1.0)
}

/// One pixel: both fields, blended and clamped the way the tile loop does.
///
/// Returned as the three channel values rather than written to a buffer; the
/// caller consumes them so the computation cannot be optimised away, and no
/// framebuffer has to exist for a benchmark nobody looks at.
#[inline]
/// One pixel, as BGRA.
///
/// The composite is the one recovered byte-for-byte from version 17's row
/// kernel in [`crate::noise_v17`]: each channel is `saturate(shade + k) * sum`
/// over `(1 - sum) * k2`, scaled to a byte, with an opaque alpha. Version 19's
/// row kernel at 0x14031ba20 is the same loop reading the same constant pool
/// — 0.1, 0.2, 0.3, 0.4, 0.6, 0.9 and 255 at 0x14043ac58..0x14043ac6c — so the
/// arithmetic is shared.
///
/// Unlike version 17's, this one is not independently captured: version 19's
/// kernel reaches its table through a global its constructor fills, and the
/// constructor does not survive being called in isolation under the
/// recompiler. The composite is therefore carried across from the version that
/// was captured rather than read from this one.
pub fn pixel(table: &[f32; GRAD_LEN], x: i32, y: i32) -> [u8; 4] {
    let a = field_a(table, x, y);
    let b = field_b(table, x, y);
    let shade = saturate(b * 0.6 + 0.5);
    let sum = saturate(b + a);
    let inv = 1.0 - sum;
    let channel = |fg: f32, bg: f32| ((saturate(fg) * sum + inv * bg) * 255.0) as i32 as u8;
    [
        channel(shade + 0.1, 0.2),
        channel(shade + 0.2, 0.4),
        channel(shade * 0.9 + 0.3, 0.6),
        0xff,
    ]
}

/// Render a tile and return the pixels rendered, which is the unit CPU-Z's
/// score counts.
pub fn render_tile(x0: i32, y0: i32, w: i32, h: i32) -> u64 {
    let table = grad_table();
    thread_local! {
        static FRAME: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    FRAME.with(|f| {
        let mut buf = f.borrow_mut();
        buf.resize((w as usize) * (h as usize) * 4, 0);
        let mut at = 0usize;
        for y in y0..y0 + h {
            for x in x0..x0 + w {
                buf[at..at + 4].copy_from_slice(&pixel(table, x, y));
                at += 4;
            }
        }
        std::hint::black_box(&buf[..]);
    });
    (w as u64) * (h as u64)
}

/// The frame CPU-Z renders, and the tile height it splits it into.
///
/// The run method divides the frame height by 8 per dispatch, and each work
/// item covers the full width.
pub const FRAME_W: i32 = 1024;
pub const FRAME_H: i32 = 1024;
pub const TILE_H: i32 = FRAME_H / 8;

/// CPU-Z's score for a single-thread phase: pixels per millisecond.
///
/// Version 19 then divides by ten. Version 17 does not divide at all, which is
/// a factor of ten between the two versions' displayed numbers and nothing to
/// do with how fast the machine is.
///
/// The elapsed time is truncated to whole milliseconds before the divide, as
/// CPU-Z does: it forms `elapsed_ticks * 1000 / frequency` in integers. At ten
/// seconds that is worth well under a tenth of a point, but it is free to get
/// right and the displayed value is only one decimal wide.
///
/// Addresses: version 19 at 0x14031c0f5..0x14031c11d, version 17 at
/// 0x14031d1cd..0x14031d1fc.
pub fn score_single(kernel: Version, pixels: u64, elapsed_ms: f64) -> f64 {
    let ms = elapsed_ms.trunc();
    if ms <= 0.0 {
        return 0.0;
    }
    let rate = (pixels as f32) / (ms as f32);
    match kernel {
        Version::V17 => rate as f64,
        Version::V19 => (rate / 10.0) as f64,
    }
}

/// CPU-Z's score for a multi-thread phase.
///
/// Version 19 truncates the whole rate to an integer and then divides by ten,
/// where its single-thread phase truncates the milliseconds instead and divides
/// afterwards. The two phases genuinely are not computed the same way. Version
/// 17 uses the single-thread form for both phases and never divides by ten.
///
/// Addresses: version 19 at 0x14031c571..0x14031c59e, version 17 at
/// 0x14031ce0d..0x14031ce22.
pub fn score_multi(kernel: Version, pixels: u64, elapsed_ms: f64) -> f64 {
    match kernel {
        Version::V17 => score_single(kernel, pixels, elapsed_ms),
        Version::V19 => {
            if elapsed_ms <= 0.0 {
                return 0.0;
            }
            let rate = (pixels as f64 / elapsed_ms).trunc();
            ((rate as f32) / 10.0) as f64
        }
    }
}

/// Full-scale value of CPU-Z's score bars, per benchmark version.
///
/// Its bar position is `score * 100 / full_scale`, with the divisor held in the
/// dialog at offset 492 (`0x1ec`) and written immediately after the version is
/// selected: `cpuz_x64.exe` at 0x14034b84d stores `0x463b8000` for version 19,
/// and at 0x14034b86b — directly after `mov edx, 0x17016400` — stores
/// `0x460ca000` for version 17. Those decode to 12000 and 9000.
///
/// They are round decimal numbers rather than the round binary ones they were
/// first read as. The bars are an absolute scale, not a comparison between the
/// two runs on screen, which is why a typical score fills only part of one and
/// both bars never sit at full together.
pub const BAR_FULL_SCALE_V17: f64 = 9000.0;
pub const BAR_FULL_SCALE_V19: f64 = 12000.0;

/// Which CPU-Z benchmark a run measures.
///
/// CPU-Z's Bench tab selector does not choose an instruction set. It chooses
/// between different workloads, and the two are not comparable — which is the
/// whole reason the selector exists, and why this is recorded with every run.
///
/// The dispatcher is `cpuz_x64.exe` at 0x14034e220. It masks the selected
/// tag with `0xffffff00` and builds a different class for each version:
///
/// | version | tag | class vtable | run methods |
/// |---|---|---|---|
/// | 17 | `0x17016400` | `0x14043abc8` | `0x14031ce80`, `0x14031ca50` |
/// | 19 | `0x19016400` | `0x140439180` (`CNoise3`) | `0x14031bd30`, `0x14031c240` |
///
/// The noise factory at 0x14031c750 — which builds the scalar, AVX2 and
/// AVX-512 implementations — sits on the version 19 path only. Handed a
/// version 17 tag it destroys the existing object, writes null and returns
/// without constructing anything, so version 17's kernel is a separate
/// implementation reached through its own class.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Version {
    V17,
    V19,
}

impl Version {
    /// The versions this port implements, in the order CPU-Z lists them.
    pub const ALL: &'static [Version] = &[Version::V17, Version::V19];

    /// What CPU-Z's own selector calls it.
    ///
    /// The tag decodes directly: `0x19016400` reads as 19.01.64.
    pub fn label(self) -> &'static str {
        match self {
            Version::V17 => "Version 17.01.64",
            Version::V19 => "Version 19.01.64",
        }
    }

    /// The tag CPU-Z's selector hands to the version dispatcher.
    pub fn tag(self) -> u32 {
        match self {
            Version::V17 => 0x1701_6400,
            Version::V19 => 0x1901_6400,
        }
    }

    /// Full scale of the score bars for this version.
    pub fn bar_full_scale(self) -> f64 {
        match self {
            Version::V17 => BAR_FULL_SCALE_V17,
            Version::V19 => BAR_FULL_SCALE_V19,
        }
    }

    /// Rows of the frame one work item renders.
    ///
    /// Version 17 dispatches a single row at a time: its row index steps by
    /// one and wraps at the frame height (0x14031d15a..0x14031d168). Version
    /// 19 shifts the height right by three and dispatches that many rows
    /// (0x14031bd86), so eight items cover a frame.
    pub fn rows_per_item(self) -> i32 {
        match self {
            Version::V17 => 1,
            Version::V19 => FRAME_H / 8,
        }
    }

    /// Work items in one frame.
    pub fn items_per_frame(self) -> u64 {
        (FRAME_H / self.rows_per_item()) as u64
    }

    /// Identifies the workload in a stored run.
    ///
    /// Version 19 keeps the string earlier builds wrote, so runs kept before
    /// there was anything to choose between stay readable and keep comparing
    /// against the version they were actually measured with.
    pub fn kernel_id(self) -> &'static str {
        match self {
            Version::V17 => "cpuz-noise-v17-1",
            Version::V19 => "cpuz-noise-scalar-1",
        }
    }

    /// The version a stored run's kernel id names, if this build knows it.
    pub fn from_kernel_id(id: &str) -> Option<Version> {
        [Version::V17, Version::V19]
            .into_iter()
            .find(|v| v.kernel_id() == id)
    }
}

/// The table, for cross-checking against values captured from the original.
#[doc(hidden)]
pub fn grad_table_for_test() -> &'static [f32; GRAD_LEN] {
    grad_table()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// FNV-1a over the committed table, so a change to it has to be deliberate.
    ///
    /// These bytes are the one part of the kernel that cannot be re-derived on
    /// the machine running the tests: they came from CPU-Z's own `sinf` through
    /// the recompiler. Regenerating them from this host's libm would look
    /// harmless and would silently change every gradient, which is exactly what
    /// happened before they were carried. Pin them.
    fn digest(raw: &[u8]) -> u64 {
        let mut h = 0xcbf2_9ce4_8422_2325u64;
        for &b in raw {
            h ^= b as u64;
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        h
    }

    #[test]
    fn the_committed_table_is_the_one_that_was_captured() {
        // Version 19 folds the hash multiplier into every entry, so a
        // regenerated table is not a near miss - it is a different field.
        assert_eq!(TABLE_BYTES.len(), 4096 * 4);
        assert_eq!(
            digest(TABLE_BYTES),
            0xb3ff_0406_de2e_974a,
            "the gradient table changed; it must only ever come from CPU-Z's \
             own sinf, not from this host's"
        );
    }

    #[test]
    fn the_gradient_table_is_deterministic_and_bounded() {
        let t = grad_table();
        assert_eq!(t.len(), GRAD_LEN);
        // `fract` of a signed value lies in (-1, 1), so the mapped entry lies
        // in (-3, 1). The point of the assertion is that nothing is NaN or
        // wild, which a mis-transcribed magic constant would produce.
        for (i, &v) in t.iter().enumerate() {
            assert!(v.is_finite(), "entry {i} is {v}");
            assert!((-3.0..=1.0).contains(&v), "entry {i} out of range: {v}");
        }
        // Entry zero is the one the formula pins exactly on every platform:
        // sin(0) is 0, so the scramble leaves 0 * 2 - 1.
        let zero = ((0.0f32 * GRAD_STEP).sin() * GRAD_MAGIC).fract();
        assert_eq!(zero, 0.0);
        assert_eq!(t[0], -1.0);

        // Past that the carried values cannot be rebuilt here, and must not
        // be: the entries have GRAD_MAGIC folded in, so one ulp of difference
        // in `sinf` moves an entry by up to the full output range. Rebuilding
        // this table locally produced 2920 of 4096 entries that were not
        // CPU-Z's. The assertion is therefore that the table varies and is
        // bounded, not that it can be recomputed.
        let spread =
            t.iter().cloned().fold(f32::MIN, f32::max) - t.iter().cloned().fold(f32::MAX, f32::min);
        assert!(spread > 1.5, "table barely varies: spread {spread}");
    }

    #[test]
    fn simplex_is_deterministic_and_finite() {
        let t = grad_table();
        for (x, y) in [(0.0, 0.0), (1.5, -2.25), (-7.75, 3.125), (100.0, 100.0)] {
            let a = simplex(t, x, y);
            let b = simplex(t, x, y);
            assert_eq!(a, b, "not deterministic at ({x}, {y})");
            assert!(a.is_finite(), "non-finite at ({x}, {y}): {a}");
        }
    }

    #[test]
    fn the_two_fields_differ_and_vary_across_the_frame() {
        let t = grad_table();
        let a = field_a(t, 10, 20);
        let b = field_b(t, 10, 20);
        assert!(a.is_finite() && b.is_finite());
        assert_ne!(a, b, "the two fields should not coincide");
        assert_ne!(
            field_b(t, 10, 20),
            field_b(t, 11, 20),
            "the field should vary with x"
        );
        assert_ne!(
            field_b(t, 10, 20),
            field_b(t, 10, 21),
            "the field should vary with y"
        );
    }

    #[test]
    fn a_pixel_is_an_opaque_composite_over_the_background() {
        // Every channel is a saturated foreground over a background term, so
        // nothing can leave the byte range, and alpha is the literal 0xff the
        // row kernel stores at 0x140005e48.
        let t = grad_table();
        let mut seen_background = false;
        for y in 0..24 {
            for x in 0..24 {
                let px = pixel(t, x * 7, y * 11);
                assert_eq!(px[3], 0xff, "alpha at ({x}, {y})");
                // Where the fields do not cover, the three background terms
                // show through at 0.2, 0.4 and 0.6 of full scale.
                if px[..3] == [0x33, 0x66, 0x99] {
                    seen_background = true;
                }
            }
        }
        assert!(
            seen_background,
            "no uncovered pixel in the sample; the background terms are untested"
        );
    }

    #[test]
    fn a_tile_reports_the_pixels_it_rendered() {
        assert_eq!(render_tile(0, 0, 16, 8), 128);
        assert_eq!(render_tile(100, 200, 4, 4), 16);
    }

    #[test]
    fn each_version_is_scored_with_its_own_formula() {
        // Version 19 divides pixels per millisecond by ten. Version 17 does
        // not divide at all — a factor of ten between the two versions'
        // displayed numbers that has nothing to do with the machine, and the
        // single largest reason a v19 score read low against a v17 one.
        assert_eq!(score_single(Version::V19, 1_000_000, 100.0), 1000.0);
        assert_eq!(score_single(Version::V17, 1_000_000, 100.0), 10000.0);
        assert_eq!(score_multi(Version::V19, 1_000_000, 100.0), 1000.0);
        assert_eq!(score_multi(Version::V17, 1_000_000, 100.0), 10000.0);

        for v in [Version::V17, Version::V19] {
            assert_eq!(score_single(v, 0, 100.0), 0.0);
            assert_eq!(score_single(v, 1000, 0.0), 0.0);
            assert_eq!(score_multi(v, 0, 100.0), 0.0);
            assert_eq!(score_multi(v, 1000, 0.0), 0.0);
            // Under a millisecond of elapsed time truncates to zero, which
            // CPU-Z's integer millisecond divide would too.
            assert_eq!(score_single(v, 1000, 0.5), 0.0);
        }

        // CPU-Z truncates the elapsed milliseconds before dividing, so a
        // fractional millisecond does not move the score.
        assert_eq!(
            score_single(Version::V19, 1_000_000, 100.9),
            score_single(Version::V19, 1_000_000, 100.0)
        );
    }

    #[test]
    fn the_bar_scales_are_the_ones_the_binary_writes() {
        // Read out of cpuz_x64.exe, not chosen: 0x14034b84d stores 0x463b8000
        // for version 19 and 0x14034b86b stores 0x460ca000 for version 17,
        // both into the dialog field at offset 0x1ec. These were first taken
        // as 12288 and 9216 — plausible, round in binary, and wrong, which is
        // exactly the kind of value this project is not allowed to guess.
        assert_eq!(f32::from_bits(0x463b_8000) as f64, BAR_FULL_SCALE_V19);
        assert_eq!(f32::from_bits(0x460c_a000) as f64, BAR_FULL_SCALE_V17);
        assert_eq!(BAR_FULL_SCALE_V19, 12000.0);
        assert_eq!(BAR_FULL_SCALE_V17, 9000.0);
    }

    #[test]
    fn the_two_benchmark_versions_are_never_confused() {
        // CPU-Z's selector picks a workload, not an instruction set, and two
        // versions' scores are not comparable. Everything that distinguishes
        // them has to actually differ, or a stored run from one will quietly
        // be compared against the other.
        assert_ne!(Version::V17.kernel_id(), Version::V19.kernel_id());
        assert_ne!(Version::V17.bar_full_scale(), Version::V19.bar_full_scale());
        assert_ne!(Version::V17.tag(), Version::V19.tag());
        assert_ne!(Version::V17.label(), Version::V19.label());

        // Runs kept before there was a choice were all version 19, and say so.
        assert_eq!(Version::V19.kernel_id(), "cpuz-noise-scalar-1");
        assert_eq!(
            Version::from_kernel_id("cpuz-noise-scalar-1"),
            Some(Version::V19)
        );
        assert_eq!(Version::from_kernel_id("something else"), None);

        // The tag decodes to the label CPU-Z shows.
        assert_eq!(Version::V19.tag() >> 24, 0x19);
        assert_eq!(Version::V17.tag() >> 24, 0x17);
    }

    #[test]
    fn a_typical_score_fills_only_part_of_the_bar() {
        // CPU-Z's bars are an absolute scale. A score near the full-scale value
        // is an exceptional machine; an ordinary one sits well short, which is
        // the behaviour that makes the bar informative at a glance.
        let full = Version::V19.bar_full_scale();
        let frac = |s: f64| s / full;
        assert!(
            frac(677.0) < 0.1,
            "a single-thread score should be a short bar"
        );
        assert!(
            (0.2..0.5).contains(&frac(4000.0)),
            "multi: {}",
            frac(4000.0)
        );
        assert!(frac(full) == 1.0);
    }

    #[test]
    fn the_frame_splits_into_eight_tile_rows() {
        assert_eq!(FRAME_H / TILE_H, 8);
    }
}
