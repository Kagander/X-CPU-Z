//! Fallback backend for an OS with no dedicated implementation.
//!
//! It still produces a useful report on x86 hosts, because CPUID needs no
//! operating system at all. Everything that does need one is reported as
//! unavailable with that as the reason, which is the honest answer.

use crate::model::*;
use crate::{arm, x86, Backend};

pub struct GenericBackend;

impl GenericBackend {
    pub fn new() -> Self {
        GenericBackend
    }
}

impl Default for GenericBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl Backend for GenericBackend {
    fn name(&self) -> &'static str {
        "generic"
    }

    fn collect(&self) -> SystemReport {
        let mut r = SystemReport::default();

        x86::fill(&mut r);
        if let Some(raw) = arm::read_midr() {
            arm::fill_from_midr(&mut r, arm::Midr::decode(raw));
        }

        r.host.arch = Field::os(std::env::consts::ARCH.to_string());
        r.host.os_name = Field::os(std::env::consts::OS.to_string());

        for f in [
            &mut r.mainboard.manufacturer,
            &mut r.mainboard.model,
            &mut r.mainboard.chipset,
            &mut r.mainboard.bios_vendor,
            &mut r.mainboard.bios_version,
        ] {
            *f = Field::no_api();
        }
        r.memory.total_bytes = Field::no_api();

        r.note(format!(
            "No dedicated backend for {}; only architectural identification is available.",
            std::env::consts::OS
        ));
        if !x86::available() && arm::read_midr().is_none() {
            r.note("Neither CPUID nor MIDR_EL1 is readable on this target.");
        }
        r
    }

    fn refresh_clocks(&self, _report: &mut SystemReport) {}
}
