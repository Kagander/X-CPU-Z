//! Platform backends.
//!
//! Each backend fills a [`crate::SystemReport`] from whatever its OS exposes.
//! The shared architectural decoding lives in [`crate::x86`] and
//! [`crate::arm`]; a backend calls into those and then adds the OS and
//! firmware parts only it can reach.

pub mod generic;

#[cfg(target_os = "macos")]
pub mod macos;

#[cfg(target_os = "linux")]
pub mod linux;

#[cfg(windows)]
pub mod windows;
