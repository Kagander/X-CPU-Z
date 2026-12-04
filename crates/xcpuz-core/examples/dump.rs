//! Print the full detection report as text.
fn main() {
    let r = xcpuz_core::detect();
    print!("{}", xcpuz_core::text_report(&r));
}
