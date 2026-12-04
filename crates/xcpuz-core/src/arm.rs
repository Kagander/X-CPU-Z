//! AArch64 identification.
//!
//! The architectural identity lives in MIDR_EL1 (implementer, variant,
//! architecture, part number, revision) and the ID_AA64*_EL1 feature
//! registers. How reachable those are depends on the OS:
//!
//! * Linux traps EL0 reads of MIDR_EL1 and emulates them, and also exposes the
//!   decoded fields in `/proc/cpuinfo` and per-CPU under
//!   `/sys/devices/system/cpu/cpuN/regs/identification/`.
//! * macOS does not permit EL0 access to MIDR_EL1 and offers no equivalent, so
//!   the macOS backend works from `sysctl` instead. That is why this module
//!   decodes a MIDR value handed to it rather than insisting on reading one.

use crate::model::*;

/// Decoded MIDR_EL1.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Midr {
    pub raw: u64,
    pub implementer: u8,
    pub variant: u8,
    pub architecture: u8,
    pub part_num: u16,
    pub revision: u8,
}

impl Midr {
    pub fn decode(raw: u64) -> Self {
        Midr {
            raw,
            implementer: ((raw >> 24) & 0xFF) as u8,
            variant: ((raw >> 20) & 0xF) as u8,
            architecture: ((raw >> 16) & 0xF) as u8,
            part_num: ((raw >> 4) & 0xFFF) as u16,
            revision: (raw & 0xF) as u8,
        }
    }

    pub fn implementer_name(&self) -> &'static str {
        implementer_name(self.implementer)
    }

    /// Part name, when this crate's table knows the implementer/part pair.
    pub fn part_name(&self) -> Option<&'static str> {
        crate::uarch::arm_part_name(self.implementer, self.part_num)
    }

    /// The `rNpM` form Arm uses for silicon revisions.
    pub fn revision_string(&self) -> String {
        format!("r{}p{}", self.variant, self.revision)
    }
}

/// Implementer codes are assigned in the Arm ARM; these are the registered ones.
pub fn implementer_name(code: u8) -> &'static str {
    match code {
        0x41 => "ARM",
        0x42 => "Broadcom",
        0x43 => "Cavium",
        0x44 => "DEC",
        0x46 => "Fujitsu",
        0x48 => "HiSilicon",
        0x49 => "Infineon",
        0x4D => "Motorola/Freescale",
        0x4E => "NVIDIA",
        0x50 => "Applied Micro",
        0x51 => "Qualcomm",
        0x53 => "Samsung",
        0x56 => "Marvell",
        0x61 => "Apple",
        0x66 => "Faraday",
        0x69 => "Intel",
        0x6D => "Microsoft",
        0x70 => "Phytium",
        0xC0 => "Ampere",
        _ => "unknown",
    }
}

/// Is a MIDR read plausible from userspace here?
pub const fn midr_readable() -> bool {
    cfg!(all(target_arch = "aarch64", target_os = "linux"))
}

/// Read MIDR_EL1 directly. Only attempted on Linux/aarch64, where the kernel
/// emulates the EL0 access; elsewhere this returns `None` rather than taking an
/// illegal-instruction trap.
pub fn read_midr() -> Option<u64> {
    #[cfg(all(target_arch = "aarch64", target_os = "linux"))]
    {
        let mut v: u64;
        // SAFETY: Linux emulates EL0 reads of MIDR_EL1 (see
        // Documentation/arm64/cpu-feature-registers.rst), so this is defined on
        // this target. It has no side effects and writes only to `v`.
        unsafe {
            core::arch::asm!("mrs {}, MIDR_EL1", out(reg) v, options(nomem, nostack, preserves_flags));
        }
        return Some(v);
    }
    #[allow(unreachable_code)]
    None
}

/// AArch64 ISA extensions, named the way the architecture names them.
///
/// Feature discovery on AArch64 is per-OS (HWCAP on Linux, `sysctl
/// hw.optional.*` on macOS), so backends pass in what they found and this
/// turns it into the display list.
#[derive(Clone, Debug, Default)]
pub struct ArmFeatures {
    pub asimd: bool,
    pub fp16: bool,
    pub aes: bool,
    pub sha1: bool,
    pub sha2: bool,
    pub sha3: bool,
    pub sha512: bool,
    pub crc32: bool,
    pub atomics: bool,
    pub dotprod: bool,
    pub i8mm: bool,
    pub bf16: bool,
    pub sve: bool,
    pub sve2: bool,
    pub sme: bool,
    pub pauth: bool,
    pub lse2: bool,
    pub rdm: bool,
    pub jscvt: bool,
    pub fcma: bool,
    pub flagm: bool,
    pub ssbs: bool,
}

impl ArmFeatures {
    pub fn to_list(&self) -> Vec<String> {
        let mut v = Vec::new();
        let mut p = |c: bool, n: &str| {
            if c {
                v.push(n.to_string())
            }
        };
        p(self.asimd, "NEON");
        p(self.fp16, "FP16");
        p(self.bf16, "BF16");
        p(self.aes, "AES");
        p(self.sha1, "SHA1");
        p(self.sha2, "SHA2");
        p(self.sha3, "SHA3");
        p(self.sha512, "SHA512");
        p(self.crc32, "CRC32");
        p(self.atomics, "LSE");
        p(self.lse2, "LSE2");
        p(self.rdm, "RDM");
        p(self.dotprod, "DotProd");
        p(self.i8mm, "I8MM");
        p(self.jscvt, "JSCVT");
        p(self.fcma, "FCMA");
        p(self.flagm, "FlagM");
        p(self.sve, "SVE");
        p(self.sve2, "SVE2");
        p(self.sme, "SME");
        p(self.pauth, "PAuth");
        p(self.ssbs, "SSBS");
        v
    }
}

/// Apply a decoded MIDR to a report. Backends call this when they have one.
pub fn fill_from_midr(report: &mut SystemReport, midr: Midr) {
    report.cpu.vendor = Field::hw(midr.implementer_name().to_string());
    if let Some(p) = midr.part_name() {
        if !report.cpu.name.is_known() {
            report.cpu.name = Field::table(p.to_string());
        }
        report.cpu.codename = Field::table(p.to_string());
    }
    report.cpu.revision = Field::hw(midr.revision_string());
    // AArch64 has no family/model/stepping encoding. Saying so is more useful
    // than printing the MIDR fields under x86 field names.
    report.cpu.family = Field::na();
    report.cpu.model = Field::na();
    report.cpu.stepping = Field::na();
    report.cpu.ext_family = Field::na();
    report.cpu.ext_model = Field::na();
    report.cpu.brand_id = Field::na();
    // No front-side bus and no ratio-to-bus clocking.
    report.clocks.bus_mhz = Field::na();
    report.clocks.multiplier = Field::na();
    report.clocks.rated_fsb_mhz = Field::na();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn midr_fields_split_at_the_documented_boundaries() {
        // Cortex-A72 r0p3: implementer 0x41, part 0xD08.
        let m = Midr::decode(0x410F_D083);
        assert_eq!(m.implementer, 0x41);
        assert_eq!(m.part_num, 0xD08);
        assert_eq!(m.variant, 0);
        assert_eq!(m.revision, 3);
        assert_eq!(m.architecture, 0xF);
        assert_eq!(m.implementer_name(), "ARM");
        assert_eq!(m.part_name(), Some("Cortex-A72"));
        assert_eq!(m.revision_string(), "r0p3");
    }

    #[test]
    fn apple_implementer_is_recognised() {
        let m = Midr::decode(0x6100_0000);
        assert_eq!(m.implementer_name(), "Apple");
    }

    #[test]
    fn arm_marks_x86_only_fields_not_applicable() {
        let mut r = SystemReport::default();
        fill_from_midr(&mut r, Midr::decode(0x410F_D083));
        assert_eq!(r.cpu.family, Field::na());
        assert_eq!(r.clocks.multiplier, Field::na());
        assert_eq!(r.cpu.family.display(), "\u{2014}");
    }

    #[test]
    fn feature_list_is_ordered_and_skips_absent() {
        let f = ArmFeatures {
            asimd: true,
            aes: true,
            sve: false,
            ..Default::default()
        };
        assert_eq!(f.to_list(), vec!["NEON", "AES"]);
    }
}
