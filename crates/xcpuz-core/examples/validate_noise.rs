//! Check the ported kernel against values captured from CPU-Z's own code.
//!
//! The reference values come from running `cpuz_x64.exe`'s noise functions
//! through a static recompilation, so this compares the port with the original
//! rather than with a second opinion about the original.
//!
//! The captured gradient table is now the first thing checked, not something
//! injected to paper over a difference. `fract(sin(x) * 43758.5453)` amplifies
//! any difference in `sinf`'s last bits into a different fraction, so a table
//! built from the host's libm is not CPU-Z's. This example used to inject the
//! capture and call that harmless on the grounds that a table cannot change an
//! operation count, which is true of the score and false of everything else:
//! the port rendered a different field from the original for months, and this
//! was the check that should have said so. The table ships as data now, and
//! the capture is compared against it.
//!
//! The tolerance differs per stage, and is derived rather than tuned:
//!
//! * `simplex` must be bit-identical. It is a single evaluation with no
//!   summation order to diverge.
//! * `field_a` and `field_b` sum ten and seven octaves respectively, and
//!   CPU-Z's build vectorises those sums, which reassociates the additions.
//!   Reassociating a sum of n terms moves the result by up to about n-1 units
//!   in the last place, so each field is allowed its own octave count. That is
//!   a bound on the ordering, not a fudge factor for the arithmetic: against
//!   the captures used during the port the worst observed difference was 4 ULP
//!   on field_a and 2 on field_b, both well inside it.
//!
//! The capture files are not in this repository: producing them needs CPU-Z's
//! binary, which is not redistributable. Pass their paths as arguments.
use std::fs;
use std::process::ExitCode;

use xcpuz_core::noise;

const USAGE: &str = "usage: validate_noise <gradient-table.bin> <reference-output.txt>

  gradient-table.bin     4096 little-endian f32, CPU-Z's gradient table.
                         Checked against the one this build carries.
  reference-output.txt   lines of: <kind> <x> <y> <expected>
                         where kind is simplex, field_a or field_b";

/// How far apart two f32 may be, counted in representable values between them.
fn ulps_apart(a: f32, b: f32) -> u32 {
    if a == b {
        return 0;
    }
    if a.is_nan() || b.is_nan() || a.is_sign_negative() != b.is_sign_negative() {
        return u32::MAX;
    }
    a.to_bits().abs_diff(b.to_bits())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [grad_path, ref_path] = args.as_slice() else {
        eprintln!("{USAGE}");
        return ExitCode::FAILURE;
    };

    let raw = match fs::read(grad_path) {
        Ok(r) if r.len() == 4096 * 4 => r,
        Ok(r) => {
            eprintln!(
                "{grad_path}: expected {} bytes, found {}",
                4096 * 4,
                r.len()
            );
            return ExitCode::FAILURE;
        }
        Err(e) => {
            eprintln!("{grad_path}: {e}");
            return ExitCode::FAILURE;
        }
    };
    let mut captured = [0.0f32; 4096];
    for (i, slot) in captured.iter_mut().enumerate() {
        *slot = f32::from_le_bytes(raw[i * 4..i * 4 + 4].try_into().unwrap());
    }

    // The table the build actually uses, against the one CPU-Z actually has.
    // This is the check whose absence let a table with 2920 wrong entries ship.
    let table = *noise::grad_table_for_test();
    let wrong: Vec<usize> = (0..4096)
        .filter(|&i| table[i].to_bits() != captured[i].to_bits())
        .collect();
    if !wrong.is_empty() {
        let worst = wrong
            .iter()
            .map(|&i| (table[i] - captured[i]).abs())
            .fold(0.0f32, f32::max);
        eprintln!(
            "gradient table: {} of 4096 entries differ from the capture, worst {worst}",
            wrong.len()
        );
        eprintln!(
            "  first at {}: carried {}, captured {}",
            wrong[0], table[wrong[0]], captured[wrong[0]]
        );
        eprintln!("  the committed table must be CPU-Z's own; see assets/grad-v19.bin");
        return ExitCode::FAILURE;
    }
    println!("gradient table: 4096 entries, bit-identical to the capture");

    let text = match fs::read_to_string(ref_path) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("{ref_path}: {e}");
            return ExitCode::FAILURE;
        }
    };

    let mut checked = 0u32;
    let mut failed = 0u32;
    let mut worst_ulps = 0u32;

    for line in text.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.is_empty() || f[0].starts_with('#') {
            continue;
        }
        if f.len() < 4 {
            eprintln!("malformed line: {line}");
            return ExitCode::FAILURE;
        }
        let Ok(want) = f[3].parse::<f32>() else {
            eprintln!("malformed line: {line}");
            return ExitCode::FAILURE;
        };

        // simplex is sampled in noise space and takes floats; the two fields
        // are sampled per pixel and take integer coordinates. Each stage also
        // carries the tolerance its summation order justifies.
        let (got, allowed) = match f[0] {
            "simplex" => {
                let (Ok(x), Ok(y)) = (f[1].parse::<f32>(), f[2].parse::<f32>()) else {
                    eprintln!("malformed line: {line}");
                    return ExitCode::FAILURE;
                };
                (noise::simplex(&table, x, y), 0)
            }
            kind @ ("field_a" | "field_b") => {
                let (Ok(x), Ok(y)) = (f[1].parse::<i32>(), f[2].parse::<i32>()) else {
                    eprintln!("malformed line: {line}");
                    return ExitCode::FAILURE;
                };
                // The allowance is the octave count: see the module docs.
                if kind == "field_a" {
                    (noise::field_a(&table, x, y), 10)
                } else {
                    (noise::field_b(&table, x, y), 7)
                }
            }
            other => {
                eprintln!("unknown kind {other:?}");
                return ExitCode::FAILURE;
            }
        };

        let ulps = ulps_apart(got, want);
        checked += 1;
        worst_ulps = worst_ulps.max(ulps);
        let ok = ulps <= allowed;
        if !ok {
            failed += 1;
        }
        println!(
            "{:<8} ({:>9}, {:>9})  port {:>14.9}  cpu-z {:>14.9}  {:>2} ulp  {}",
            f[0],
            f[1],
            f[2],
            got,
            want,
            ulps,
            if ok { "ok" } else { "FAIL" }
        );
    }

    if checked == 0 {
        eprintln!("{ref_path}: no reference values");
        return ExitCode::FAILURE;
    }

    println!("\n{checked} checked, {failed} outside tolerance, worst {worst_ulps} ulp");
    if failed == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
