//! Pure parsers for platform data formats.
//!
//! These live outside `backend` and are compiled on every target, even though
//! each one only has a caller on its own platform. The reason is testing: a
//! parser inside a `#[cfg(target_os = ...)]` module can only be compiled for
//! that target, and since tests for a cross target can be built but not run,
//! its `#[cfg(test)]` block would never execute anywhere. Keeping the parsing
//! here means `cargo test` on any host actually runs it.
//!
//! Everything in this module must therefore stay free of platform APIs: it
//! takes `&str` or `&[u8]` and returns plain data.

pub mod linux;
pub mod windows;
