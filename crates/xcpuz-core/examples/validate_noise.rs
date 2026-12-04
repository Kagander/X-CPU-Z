//! Check the ported kernel against values captured from CPU-Z's own code.
//!
//! The reference values come from running `cpuz_x64.exe`'s noise functions
//! through a static recompilation, so this compares the port with the original
//! rather than with a second opinion about the original.
//!
//! The gradient table is injected from the same capture rather than generated
//! here. `fract(sin(x) * 43758.5453)` amplifies any difference in `sinf`'s
//! last bits into a different fraction, so the table this build produces is
//! not bit-identical to CPU-Z's. That cannot affect a score, because the table
//! is indexed by coordinate and its contents change no operation count, but it
//! would stop the arithmetic below being comparable.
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

  gradient-table.bin     4096 little-endian f32, CPU-Z's gradient table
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
    let mut table = [0.0f32; 4096];
    for (i, slot) in table.iter_mut().enumerate() {
        *slot = f32::from_le_bytes(raw[i * 4..i * 4 + 4].try_into().unwrap());
    }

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
