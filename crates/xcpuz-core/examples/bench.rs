//! Run the benchmark and print the scores.
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use xcpuz_core::bench;

fn main() {
    // Pick the benchmark version the way the Bench tab's selector does.
    let kernel = match std::env::args().nth(1).as_deref() {
        Some("17") => bench::Version::V17,
        Some("19") | None => bench::Version::V19,
        Some(other) => {
            eprintln!("unknown benchmark version {other:?}; try 17 or 19");
            std::process::exit(2);
        }
    };
    let threads = bench::default_threads();
    let stop = Arc::new(AtomicBool::new(false));
    // The duration the GUI uses, so the example measures what the app does.
    let d = bench::PHASE;
    println!(
        "{} \u{2014} {threads} threads, {:?} per phase\n",
        kernel.label(),
        d
    );
    let mut last: Option<bench::Phase> = None;
    let r = bench::run(kernel, threads, d, &stop, &mut |p| {
        if last != Some(p.phase) {
            println!("  {}", p.phase.label());
            last = Some(p.phase);
        }
        if p.fraction >= 0.99 {
            println!("    {:>8.1} pts", p.score);
        }
        true
    });
    println!();
    println!("  Single Thread   {:>8.1}", r.single);
    println!("  Multi Thread    {:>8.1}", r.multi);
    println!("  Threads         {:>8}", r.threads);
    println!(
        "  Ratio           {:>8.2}x  ({:.0}% of linear)",
        r.ratio,
        r.efficiency() * 100.0
    );
}
