//! CPU-Z benchmark **version 17**'s noise kernel, ported.
//!
//! CPU-Z's Bench tab selector picks a workload rather than an instruction set,
//! and version 17 is a different implementation from version 19 in
//! [`crate::noise`] — a different class, reached through a different branch of
//! the version dispatcher at 0x14034e220, with its own gradient table, its own
//! simplex function and its own octave fields. CPU-Z builds for ARM64 have been
//! seen offering version 17 as their only entry, which is why it is here.
//!
//! Where it came from, so a maintainer can check the work:
//!
//! | piece | address in `cpuz_x64.exe` |
//! |---|---|
//! | class vtable (`CNoise2`) | `0x14043abc8` |
//! | run methods | `0x14031ce80` single, `0x14031ca50` multi |
//! | gradient table build | `0x1400052b0` (`Init`, slot 3) |
//! | gradient hash | `0x140005380` |
//! | base simplex noise | `0x140005520` |
//! | 10-octave field | `0x140005870` |
//! | 7-octave field | `0x140005a70` |
//!
//! Every function here was checked bit-for-bit against the original executing
//! natively, through the recompiler in the sibling `cpuz-recomp` project: the
//! simplex over 20000 coordinates and both fields over 4000, with no
//! mismatches. The fixtures in the tests below are samples of those captures.
//!
//! Two things version 19 does differently, and both of them are cost rather
//! than mathematics. Version 17 evaluates each field twice, once per
//! accumulator, where version 19 shares a single sample between the two — 34
//! base-simplex evaluations per pixel against 17. And its gradient hash is an
//! out-of-line call that scrambles at lookup time, where version 19 bakes the
//! scramble into the table it builds once. A version 17 score is therefore not
//! a version 19 score measured differently; it is a different measurement.

// The float literals below are the exact f32 constants recovered from CPU-Z's
// compiled binary, at the addresses this file records.
#![allow(clippy::excessive_precision)]

/// Entries in the gradient table, allocated per object at `this + 0x30`.
const TABLE_LEN: usize = 4096;

/// Skew and unskew factors for the 2D simplex grid.
const F2: f32 = 0.366_025_418; // 0x14043ae70
const G2: f32 = 0.211_324_871; // 0x14043ae6c
const G2X2: f32 = 0.422_649_741; // 0x14043ae68

const INV_2PI: f32 = 0.159_154_952; // 0x14043ac04
#[allow(dead_code)] // documents what CPU-Z computes; the table is carried, not built
const TWO_PI: f32 = 6.283_185_01; // 0x14043ac50
const INV_1024: f32 = 0.000_976_562_5; // 0x14043ac2c
const FOUR: f32 = 4.0; // 0x14043abf8
const K1024: f32 = 1024.0; // 0x14043abfc

/// The hash multiplier from the usual GLSL noise one-liner.
///
/// Version 19 applies this when it builds its table. Version 17 applies it at
/// every lookup instead, which is part of why its kernel costs more.
const HASH: f32 = 43758.5469; // 0x14043ac48

/// The two dot-product vectors the gradient hash projects onto.
const H_X0: f32 = 127.1; // 0x14043acdc
const H_Y0: f32 = 311.700012; // 0x14043ace0
const H_X1: f32 = 269.5; // 0x14043ace8
const H_Y1: f32 = 183.300003; // 0x14043ace4

const FALLOFF: f32 = 0.5; // 0x14043ac54
const AMPLITUDE: f32 = 40.0; // 0x14043ac20
const ROT: (f32, f32) = (1.6, 1.2); // 0x14043ac24, 0x14043ac28

/// Field A's coordinate scale, and field B's two.
const FREQ_A: f32 = 1.1; // 0x14043ac3c
const FREQ_B_SIGNED: f32 = 2.2; // 0x14043ac30

/// Field B's second frequency.
///
/// Spelled as bits because it is not what it looks like: the binary holds
/// `0x40533334`, one ulp above the nearest float to 3.3, which is what a Rust
/// `3.3f32` literal would give. The difference is visible in the output.
const FREQ_B_ABS: f32 = f32::from_bits(0x4053_3334); // 0x14043aea8

const W_A_ABS: f32 = 0.8; // 0x14043aeac
const W_A_SIGNED: f32 = 0.7; // 0x14043aeb0
const W_B: f32 = 0.4; // 0x14043ac5c
const DECAY_ABS: f32 = 0.7; // 0x14043aeb0
const DECAY_SIGNED: f32 = 0.6; // 0x14043ac60

/// CPU-Z's gradient table for this version.
///
/// `Init` at 0x1400052b0 fills 4096 entries with `sinf(i * 2pi * (1/1024) * 4)`,
/// a step of `2pi/256`, so the table runs through sixteen periods rather than
/// one. The values here are the ones CPU-Z's own `sinf` produces; see
/// [`decode_table`] for why they are not recomputed.
const TABLE_BYTES: &[u8] = include_bytes!("../../../assets/grad-v17.bin");

/// Decode a committed gradient table.
///
/// The tables are carried as data rather than computed because the hash that
/// reads them multiplies by 43758.5469 and keeps the fractional part, so one
/// ulp in an entry is about 0.003 in a gradient. `sinf` differs by an ulp
/// between one platform's libm and another's, which was enough to make the
/// same build render differently on macOS and Windows - and enough that a
/// table built here never matched CPU-Z's at all.
///
/// These are CPU-Z's own values, taken by running its `sinf` at 0x1403505bc
/// through the recompiler in the sibling `cpuz-recomp` project.
fn decode_table(raw: &[u8]) -> Box<[f32; TABLE_LEN]> {
    let mut t = Box::new([0.0f32; TABLE_LEN]);
    for (slot, chunk) in t.iter_mut().zip(raw.as_chunks::<4>().0) {
        *slot = f32::from_le_bytes(*chunk);
    }
    t
}

fn grad_table() -> &'static [f32; TABLE_LEN] {
    use std::sync::OnceLock;
    static TABLE: OnceLock<Box<[f32; TABLE_LEN]>> = OnceLock::new();
    TABLE.get_or_init(|| decode_table(TABLE_BYTES))
}

/// One component of the gradient hash, at 0x140005380.
///
/// The index wraps a signed fractional part into `[0, 1)` and scales it by
/// 4096; the table entry is then scrambled and remapped. The result is not
/// confined to `[-1, 1]`: the scramble's fractional part can be negative, so
/// the remap reaches down to just above -3. That is the original's behaviour.
#[inline]
fn hash1(table: &[f32; TABLE_LEN], d: f32) -> f32 {
    let mut f = d * INV_2PI;
    f -= (f as i32) as f32;
    if 0.0 > f {
        f += 1.0;
    }
    let idx = (((f * K1024) * FOUR) as i32) as usize;
    // `f` is in [0, 1) so the index is in range; the original does not check
    // either, and a wrap here would hide a port error rather than prevent one.
    let g = table[idx.min(TABLE_LEN - 1)] * HASH;
    (g - (g as i32) as f32) * 2.0 - 1.0
}

/// The gradient at a lattice point, at 0x140005380.
///
/// The y term is the left operand of each sum, as in the binary: f32 addition
/// is not commutative once rounding is involved.
#[inline]
fn grad(table: &[f32; TABLE_LEN], px: f32, py: f32) -> (f32, f32) {
    (
        hash1(table, py * H_Y0 + px * H_X0),
        hash1(table, py * H_Y1 + px * H_X1),
    )
}

/// Floor, the way the binary spells it at 0x140005584.
///
/// There is no SSE4.1 anywhere in CPU-Z, so it truncates and corrects rather
/// than rounding down in one instruction.
#[inline]
fn floor_trunc(v: f32) -> f32 {
    let t = (v as i32) as f32;
    if t > v {
        t - 1.0
    } else {
        t
    }
}

/// 2D simplex noise, at 0x140005520.
pub fn simplex(table: &[f32; TABLE_LEN], x: f32, y: f32) -> f32 {
    let s = (x + y) * F2;
    let i = floor_trunc(x + s);
    let j = floor_trunc(y + s);
    let t = (i + j) * G2;
    let x0 = (x - i) + t;
    let y0 = (y - j) + t;

    let (i1, j1) = if x0 > y0 {
        (1.0f32, 0.0f32)
    } else {
        (0.0f32, 1.0f32)
    };
    let x1 = (x0 - i1) + G2;
    let y1 = (y0 - j1) + G2;
    // Note the second unskew is added, not the 0.57735 the constant pool also
    // holds: version 17 never reads that one.
    let x2 = (x0 - 1.0) + G2X2;
    let y2 = (y0 - 1.0) + G2X2;

    let falloff = |a: f32, b: f32| (FALLOFF - (a * a + b * b)).max(0.0);
    let quart = |v: f32| ((v * v) * v) * v;

    let g0 = grad(table, i, j);
    let g1 = grad(table, i + i1, j + j1);
    let g2 = grad(table, i + 1.0, j + 1.0);

    let n0 = quart(falloff(x0, y0)) * (g0.0 * x0 + g0.1 * y0);
    let n1 = quart(falloff(x1, y1)) * (g1.0 * x1 + g1.1 * y1);
    let n2 = quart(falloff(x2, y2)) * (g2.0 * x2 + g2.1 * y2);
    // Summed in the binary's order, which is not the corner order.
    n1 + n0 + n2
}

/// One octave sweep: the weight times the amplitude scales the sample, and the
/// coordinates rotate between octaves.
///
/// The weight is multiplied into the amplitude before it reaches the sample
/// (0x140005944-0x140005952). Scaling by the amplitude first and the weight
/// second rounds differently and shows up as a couple of ulp per pixel.
#[inline]
fn octaves(
    table: &[f32; TABLE_LEN],
    mut x: f32,
    mut y: f32,
    count: usize,
    mut weight: f32,
    decay: f32,
    absolute: bool,
) -> f32 {
    let mut acc = 0.0f32;
    for _ in 0..count {
        let n = simplex(table, x, y) * (weight * AMPLITUDE);
        let ny = x * ROT.1 + y * ROT.0;
        x = x * ROT.0 - y * ROT.1;
        y = ny;
        acc += if absolute { n.abs() } else { n };
        weight *= decay;
    }
    acc
}

/// The 10-octave field, at 0x140005870.
///
/// Two separate sweeps over the same coordinates, one per accumulator. Version
/// 19 takes one sample and feeds both, which is where half its saving comes
/// from.
pub fn field_a(table: &[f32; TABLE_LEN], px: i32, py: i32) -> f32 {
    let y = (py as f32 * FREQ_A) * INV_1024;
    let x = (px as f32 * FREQ_A) * INV_1024;
    let absolute = octaves(table, x, y, 10, W_A_ABS, DECAY_ABS, true);
    let signed = octaves(table, x, y, 10, W_A_SIGNED, DECAY_SIGNED, false);
    (((signed + absolute) * signed) * 8.0) * absolute + 0.2
}

/// The 7-octave field, at 0x140005a70.
///
/// Unlike version 19 this is genuinely two fields: the signed term is taken at
/// one frequency and the absolute term at another, so the two sweeps do not
/// even sample the same points.
pub fn field_b(table: &[f32; TABLE_LEN], px: i32, py: i32) -> f32 {
    let signed = {
        let y = (py as f32 * FREQ_B_SIGNED) * INV_1024;
        let x = (px as f32 * FREQ_B_SIGNED) * INV_1024;
        octaves(table, x, y, 7, W_B, DECAY_SIGNED, false)
    };
    let absolute = {
        let y = (py as f32 * FREQ_B_ABS) * INV_1024;
        let x = (px as f32 * FREQ_B_ABS) * INV_1024;
        octaves(table, x, y, 7, W_B, DECAY_SIGNED, true)
    };
    absolute + signed
}

fn saturate(v: f32) -> f32 {
    v.clamp(0.0, 1.0)
}

/// One pixel, as BGRA, exactly as the row kernel at 0x140005c80 writes it.
///
/// The two fields are composited over a flat background by the coverage the
/// first one gives: each channel is `saturate(shade + k1) * sum` over
/// `(1 - sum) * k2`, scaled to a byte. The constants come from the pool the
/// row kernel loads into xmm9..xmm15 on entry — 0.1, 0.2, 0.3, 0.4, 0.6, 0.9
/// and 255 — and alpha is stored as a literal 0xff at 0x140005e48.
///
/// This is part of the measurement, not decoration: it is work CPU-Z does for
/// every pixel it counts, and leaving it out would score a lighter workload
/// than the one being compared against.
pub fn pixel(table: &[f32; TABLE_LEN], x: i32, y: i32) -> [u8; 4] {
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

/// Render a tile into a frame buffer and return the pixels rendered, which is
/// the unit the score counts.
///
/// The buffer is written for the same reason the composite is computed: CPU-Z
/// stores four bytes per pixel into a 4 MiB frame, and a port that only
/// accumulated a float would be measuring less work than the thing it is
/// compared against.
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

/// The table, for cross-checking against values captured from the original.
#[doc(hidden)]
pub fn grad_table_for_test() -> &'static [f32; TABLE_LEN] {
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
        // Version 17 stores raw sine and scrambles at lookup, so a
        // regenerated table drifts by an ulp here and 0.003 per gradient.
        assert_eq!(TABLE_BYTES.len(), 4096 * 4);
        assert_eq!(
            digest(TABLE_BYTES),
            0xf578_ead0_c775_5982,
            "the gradient table changed; it must only ever come from CPU-Z's \
             own sinf, not from this host's"
        );
    }

    /// Coordinates and results captured from CPU-Z's own version 17 simplex
    /// (0x140005520) running natively through the recompiler, as raw bits so
    /// nothing is lost to decimal formatting. The full capture was 20000
    /// points; these are the first fourteen.
    const SIMPLEX_TRUTH: &[(u32, u32, u32)] = &[
        (0x42a5d380, 0x43717780, 0xbc9eb9d8),
        (0x429e7d00, 0x4307a540, 0x3c94d553),
        (0x439631c0, 0x4255f300, 0x3bb69adf),
        (0x43082040, 0x4398e0a0, 0x3ab819c8),
        (0x42b27a80, 0x42d18580, 0x3c95abcc),
        (0x42fc9900, 0x43b59340, 0x3bda5f2c),
        (0x41918200, 0x434b0e80, 0xbc5f8481),
        (0x4282c880, 0x427d8800, 0xba4afeb0),
        (0x43146540, 0x4227d500, 0xbbcb0457),
        (0x4247e300, 0x43ab9880, 0x3ca6643d),
        (0x43a57aa0, 0x432fdbc0, 0xbc5dcb1f),
        (0x43a89560, 0x4340e040, 0xbc6d0461),
        (0x434c0980, 0x42f96e00, 0xbca20906),
        (0x4246ad00, 0x4298d980, 0x3b133b96),
    ];

    /// The same, for both octave fields (0x140005870 and 0x140005a70), taken
    /// at integer pixel coordinates the way the row kernel calls them.
    const FIELD_TRUTH: &[(i32, i32, u32, u32)] = &[
        (431, 0, 0x406e7095, 0x3e1b7200),
        (531, 103, 0x3fed02d9, 0x3e7c7092),
        (714, 718, 0xc00804dc, 0xbdf62d5c),
        (54, 545, 0xbd065fd4, 0x3ea420c2),
        (607, 212, 0x4025e9d4, 0x3e976973),
        (823, 550, 0x41329f28, 0x3e5414c3),
        (727, 347, 0x3f502b1a, 0x3ea51b8a),
        (448, 768, 0x401c9f0b, 0x3f69fbba),
        (282, 42, 0xbe8cfbd6, 0x3e9113d0),
        (246, 951, 0x4087d002, 0x3f46c1ea),
        (143, 394, 0xbd515044, 0x3e859bac),
        (131, 978, 0xbffca5a4, 0x3d0a3bec),
    ];

    #[test]
    fn the_simplex_is_bit_identical_to_cpuz() {
        let table = grad_table();
        for &(xb, yb, want) in SIMPLEX_TRUTH {
            let (x, y) = (f32::from_bits(xb), f32::from_bits(yb));
            let got = simplex(table, x, y).to_bits();
            assert_eq!(
                got, want,
                "simplex({x}, {y}) = {got:08x}, CPU-Z gives {want:08x}"
            );
        }
    }

    #[test]
    fn both_fields_are_bit_identical_to_cpuz() {
        let table = grad_table();
        for &(px, py, want_a, want_b) in FIELD_TRUTH {
            assert_eq!(
                field_a(table, px, py).to_bits(),
                want_a,
                "field_a({px}, {py})"
            );
            assert_eq!(
                field_b(table, px, py).to_bits(),
                want_b,
                "field_b({px}, {py})"
            );
        }
    }

    #[test]
    fn the_gradient_table_is_cpuzs_own_sixteen_periods_of_sine() {
        let t = grad_table();
        assert_eq!(t.len(), TABLE_LEN);
        assert_eq!(t[0], 0.0);

        // A whole period every 256 entries: peaks a quarter period in, zero
        // crossings on every multiple of 128, sixteen periods in all. Version
        // 19's table covers exactly one, and has the hash folded in.
        assert!(t[64] > 0.999, "{}", t[64]);
        assert!(t[192] < -0.999, "{}", t[192]);
        assert!(t[320] > 0.999, "{}", t[320]);
        assert!(t[128].abs() < 1e-5, "{}", t[128]);

        // The carried values are CPU-Z's `sinf`, not this host's, so they do
        // not match a local `sin` to the bit - but they are the same function,
        // and a corrupted blob would not be. This version stores raw sine, so
        // nothing amplifies the difference and a tolerance check is honest.
        for i in (0..TABLE_LEN).step_by(97) {
            let want = ((i as f64) * (TWO_PI as f64) * 0.0009765625 * 4.0).sin() as f32;
            assert!(
                (t[i] - want).abs() < 1e-5,
                "entry {i}: carried {} against sin {want}",
                t[i]
            );
        }
    }

    #[test]
    fn the_gradient_hash_reaches_below_minus_one() {
        // `(fract(g) * 2) - 1` with a signed fractional part, so the range is
        // (-3, 1) rather than the [-1, 1] the name suggests. Pinned because a
        // port that "fixed" this would diverge from CPU-Z everywhere.
        let t = grad_table();
        let (gx, _) = grad(t, 0.125, 0.0625);
        let (_, hy) = grad(t, 0.125, 0.0625);
        assert!(hy < -1.0, "expected below -1, got {hy}");
        assert!(gx <= 1.0);
        // At the origin every term is zero, so both components are exactly -1.
        assert_eq!(grad(t, 0.0, 0.0), (-1.0, -1.0));
    }

    /// Bytes the row kernel at 0x140005c80 wrote, captured from the original.
    /// At these coordinates the two fields sum below zero, so coverage is nil
    /// and every pixel falls back to the flat background - which is what pins
    /// the three background constants.
    #[test]
    fn a_pixel_is_byte_identical_to_cpuz() {
        let t = grad_table();
        for x in 40..48 {
            assert_eq!(
                pixel(t, x, 103),
                [0x33, 0x66, 0x99, 0xff],
                "pixel({x}, 103)"
            );
        }
        // 0.2, 0.4 and 0.6 of full scale, and an opaque alpha.
        assert_eq!(0x33, (0.2f32 * 255.0) as u8);
        assert_eq!(0x66, (0.4f32 * 255.0) as u8);
        assert_eq!(0x99, (0.6f32 * 255.0) as u8);

        // And where the fields do cover the background, which is what pins the
        // foreground terms and the saturates rather than just the fallback.
        const COVERED: &[(i32, i32, [u8; 4])] = &[
            (300, 700, [0x89, 0xa9, 0xc6, 0xff]),
            (301, 700, [0x7e, 0xa2, 0xc1, 0xff]),
            (302, 700, [0x64, 0x8e, 0xb3, 0xff]),
            (303, 700, [0x60, 0x8c, 0xb2, 0xff]),
            (304, 700, [0x76, 0x9e, 0xbe, 0xff]),
            (305, 700, [0x7d, 0xa3, 0xc2, 0xff]),
            (306, 700, [0x8a, 0xad, 0xc8, 0xff]),
            (307, 700, [0x7d, 0xa2, 0xc1, 0xff]),
            (308, 700, [0x7a, 0xa0, 0xc0, 0xff]),
            (309, 700, [0x6e, 0x97, 0xba, 0xff]),
        ];
        for &(x, y, want) in COVERED {
            assert_eq!(pixel(t, x, y), want, "pixel({x}, {y})");
        }
    }

    #[test]
    fn a_tile_reports_the_pixels_it_rendered() {
        assert_eq!(render_tile(0, 0, 4, 4), 16);
        assert_eq!(render_tile(100, 200, 8, 2), 16);
    }
}
