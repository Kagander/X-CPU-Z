//! Check the ported kernel against values captured from CPU-Z's own code.
//!
//! The reference values come from running `cpuz_x64.exe`'s noise functions
//! through a static recompilation, so this compares the port with the original
//! rather than with a second opinion about the original. The gradient table is
//! injected from the same capture: `fract(sin(x) * 43758.5453)` amplifies any
//! difference in `sinf`'s last bits into a different fraction, so the table
//! this build generates is not bit-identical — which cannot affect a score,
//! since the table is indexed by coordinate and its contents change no
//! operation count, but would stop the arithmetic below being comparable.
use std::fs;
use xcpuz_core::noise;

fn main() {
    let raw = fs::read("/tmp/grad_truth.bin").expect("captured gradient table");
    assert_eq!(raw.len(), 4096 * 4);
    let mut table = [0.0f32; 4096];
    for (i, slot) in table.iter_mut().enumerate() {
        *slot = f32::from_le_bytes(raw[i * 4..i * 4 + 4].try_into().unwrap());
    }

    let text = fs::read_to_string("/tmp/ref_out.txt").expect("captured outputs");
    let mut checked = 0;
    let mut exact = 0;
    let mut worst = 0.0f64;

    for line in text.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.is_empty() || f[0].starts_with('#') {
            continue;
        }
        let (got, want, label) = match f[0] {
            "simplex" => {
                let (x, y) = (f[1].parse().unwrap(), f[2].parse().unwrap());
                (noise::simplex(&table, x, y), f[3].parse::<f32>().unwrap(),
                 format!("simplex({x}, {y})"))
            }
            "field_a" => {
                let (x, y) = (f[1].parse().unwrap(), f[2].parse().unwrap());
                (noise::field_a(&table, x, y), f[3].parse::<f32>().unwrap(),
                 format!("field_a({x}, {y})"))
            }
            "field_b" => {
                let (x, y) = (f[1].parse().unwrap(), f[2].parse().unwrap());
                (noise::field_b(&table, x, y), f[3].parse::<f32>().unwrap(),
                 format!("field_b({x}, {y})"))
            }
            _ => continue,
        };
        checked += 1;
        let bit_equal = got.to_bits() == want.to_bits();
        if bit_equal {
            exact += 1;
        }
        let d = (got as f64 - want as f64).abs();
        if d > worst {
            worst = d;
        }
        println!(
            "{:<22} port {:>14.9}   cpu-z {:>14.9}  {}",
            label,
            got,
            want,
            if bit_equal { "bit-identical" } else { "DIFFERS" }
        );
    }
    println!("\n{exact}/{checked} bit-identical, worst absolute difference {worst:.3e}");
    if exact != checked {
        std::process::exit(1);
    }
}
