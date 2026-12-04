//! x86/x86-64 identification via CPUID.
//!
//! Everything here is derived from the instruction itself: the vendor string,
//! the brand string, the family/model/stepping encoding, the deterministic
//! cache parameters of leaf 4 (Intel) and leaf 0x8000001D (AMD), and the
//! topology enumeration of leaf 0x1F/0xB. No vendor database is consulted
//! except this crate's own codename table in `crate::uarch`.
//!
//! The module compiles on every target. On non-x86 hosts `available()` returns
//! false and `read()` yields nothing, so callers need no `cfg` of their own.

use crate::model::*;

/// One CPUID result.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Regs {
    pub eax: u32,
    pub ebx: u32,
    pub ecx: u32,
    pub edx: u32,
}

/// Is CPUID usable on this host?
pub const fn available() -> bool {
    cfg!(any(target_arch = "x86", target_arch = "x86_64"))
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
pub fn cpuid(leaf: u32, subleaf: u32) -> Regs {
    #[cfg(target_arch = "x86")]
    use core::arch::x86::__cpuid_count;
    #[cfg(target_arch = "x86_64")]
    use core::arch::x86_64::__cpuid_count;
    // SAFETY: CPUID is unprivileged and has no side effects. Leaf 0 and
    // 0x80000000 bound the valid ranges, which `max_leaf`/`max_ext_leaf` check
    // before any caller asks for a higher leaf.
    //
    // The `unsafe` is kept for the declared 1.75 MSRV, where this intrinsic was
    // still unsafe; newer toolchains make it safe and would warn without this.
    #[allow(unused_unsafe)]
    let r = unsafe { __cpuid_count(leaf, subleaf) };
    Regs {
        eax: r.eax,
        ebx: r.ebx,
        ecx: r.ecx,
        edx: r.edx,
    }
}

#[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
pub fn cpuid(_leaf: u32, _subleaf: u32) -> Regs {
    Regs::default()
}

pub fn max_leaf() -> u32 {
    if available() {
        cpuid(0, 0).eax
    } else {
        0
    }
}

pub fn max_ext_leaf() -> u32 {
    if available() {
        cpuid(0x8000_0000, 0).eax
    } else {
        0
    }
}

/// The 12-character vendor string, in its wire order ebx, edx, ecx.
pub fn vendor_string() -> Option<String> {
    if !available() {
        return None;
    }
    let r = cpuid(0, 0);
    let mut b = [0u8; 12];
    b[0..4].copy_from_slice(&r.ebx.to_le_bytes());
    b[4..8].copy_from_slice(&r.edx.to_le_bytes());
    b[8..12].copy_from_slice(&r.ecx.to_le_bytes());
    let s: String = b.iter().map(|&c| c as char).collect();
    let s = s.trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

/// Leaves 0x80000002..4 concatenated: the marketing name.
pub fn brand_string() -> Option<String> {
    if !available() || max_ext_leaf() < 0x8000_0004 {
        return None;
    }
    let mut b = Vec::with_capacity(48);
    for leaf in 0x8000_0002u32..=0x8000_0004 {
        let r = cpuid(leaf, 0);
        for w in [r.eax, r.ebx, r.ecx, r.edx] {
            b.extend_from_slice(&w.to_le_bytes());
        }
    }
    let s: String = b
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as char)
        .collect();
    // Brand strings are right-padded and often contain runs of spaces.
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

/// The family/model/stepping encoding of leaf 1.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Signature {
    pub raw: u32,
    /// Base family field.
    pub base_family: u32,
    /// Base model field.
    pub base_model: u32,
    pub stepping: u32,
    pub ext_family: u32,
    pub ext_model: u32,
    /// Family as software should use it, after the extended-field rules.
    pub display_family: u32,
    /// Model as software should use it.
    pub display_model: u32,
}

impl Signature {
    pub fn decode(raw: u32) -> Self {
        let stepping = raw & 0xF;
        let base_model = (raw >> 4) & 0xF;
        let base_family = (raw >> 8) & 0xF;
        let ext_model = (raw >> 16) & 0xF;
        let ext_family = (raw >> 20) & 0xFF;
        // Intel SDM vol 2A and AMD APM vol 3 agree on these rules: the extended
        // family is added only for family 0xF, and the extended model is folded
        // in for families 6 and 0xF.
        let display_family = if base_family == 0xF {
            base_family + ext_family
        } else {
            base_family
        };
        let display_model = if base_family == 0x6 || base_family == 0xF {
            base_model + (ext_model << 4)
        } else {
            base_model
        };
        Signature {
            raw,
            base_family,
            base_model,
            stepping,
            ext_family,
            ext_model,
            display_family,
            display_model,
        }
    }
}

pub fn signature() -> Option<Signature> {
    if !available() || max_leaf() < 1 {
        return None;
    }
    Some(Signature::decode(cpuid(1, 0).eax))
}

/// ISA extensions, named the way CPU-Z's Instructions row names them.
pub fn features() -> Vec<String> {
    let mut v = Vec::new();
    if !available() || max_leaf() < 1 {
        return v;
    }
    let l1 = cpuid(1, 0);
    let mut push = |cond: bool, name: &str| {
        if cond {
            v.push(name.to_string());
        }
    };
    push(l1.edx & (1 << 23) != 0, "MMX");
    push(l1.edx & (1 << 25) != 0, "SSE");
    push(l1.edx & (1 << 26) != 0, "SSE2");
    push(l1.ecx & (1 << 0) != 0, "SSE3");
    push(l1.ecx & (1 << 9) != 0, "SSSE3");
    push(l1.ecx & (1 << 19) != 0, "SSE4.1");
    push(l1.ecx & (1 << 20) != 0, "SSE4.2");
    push(l1.ecx & (1 << 23) != 0, "POPCNT");
    push(l1.ecx & (1 << 25) != 0, "AES");
    push(l1.ecx & (1 << 28) != 0, "AVX");
    push(l1.ecx & (1 << 12) != 0, "FMA3");
    push(l1.ecx & (1 << 30) != 0, "RDRAND");
    push(l1.ecx & (1 << 5) != 0, "VT-x");

    if max_leaf() >= 7 {
        let l7 = cpuid(7, 0);
        push(l7.ebx & (1 << 5) != 0, "AVX2");
        push(l7.ebx & (1 << 3) != 0, "BMI1");
        push(l7.ebx & (1 << 8) != 0, "BMI2");
        push(l7.ebx & (1 << 16) != 0, "AVX512-F");
        push(l7.ebx & (1 << 30) != 0, "AVX512-BW");
        push(l7.ebx & (1 << 31) != 0, "AVX512-VL");
        push(l7.ebx & (1 << 17) != 0, "AVX512-DQ");
        push(l7.ecx & (1 << 1) != 0, "AVX512-VBMI");
        push(l7.edx & (1 << 8) != 0, "AVX512-VP2INTERSECT");
        push(l7.ebx & (1 << 29) != 0, "SHA");
        push(l7.ecx & (1 << 8) != 0, "GFNI");
        push(l7.edx & (1 << 22) != 0, "AMX-BF16");
        push(l7.edx & (1 << 24) != 0, "AMX-TILE");
        push(l7.edx & (1 << 25) != 0, "AMX-INT8");
    }
    let xl = max_ext_leaf();
    if xl >= 0x8000_0001 {
        let e1 = cpuid(0x8000_0001, 0);
        push(e1.edx & (1 << 29) != 0, "x86-64");
        push(e1.ecx & (1 << 5) != 0, "LZCNT");
        push(e1.ecx & (1 << 2) != 0, "AMD-V");
        push(e1.ecx & (1 << 6) != 0, "SSE4A");
        push(e1.edx & (1 << 31) != 0, "3DNow!");
    }
    v
}

fn kind_from_leaf4(ty: u32) -> CacheKind {
    match ty {
        1 => CacheKind::Data,
        2 => CacheKind::Instruction,
        3 => CacheKind::Unified,
        _ => CacheKind::Unified,
    }
}

/// Deterministic cache parameters. Intel uses leaf 4; AMD exposes the same
/// layout at leaf 0x8000001D when the topology-extensions bit is set.
pub fn caches() -> Vec<CacheLevel> {
    let mut out = Vec::new();
    if !available() {
        return out;
    }
    let vendor = vendor_string().unwrap_or_default();
    let is_amd = vendor.contains("AuthenticAMD") || vendor.contains("HygonGenuine");

    let (leaf, enumerable) = if is_amd {
        let has_topoext =
            max_ext_leaf() >= 0x8000_0001 && cpuid(0x8000_0001, 0).ecx & (1 << 22) != 0;
        (0x8000_001Du32, has_topoext && max_ext_leaf() >= 0x8000_001D)
    } else {
        (4u32, max_leaf() >= 4)
    };
    if !enumerable {
        return out;
    }

    for sub in 0..16u32 {
        let r = cpuid(leaf, sub);
        let ty = r.eax & 0x1F;
        if ty == 0 {
            break;
        }
        let level = ((r.eax >> 5) & 0x7) as u8;
        let shared_by = ((r.eax >> 14) & 0xFFF) + 1;
        let ways = ((r.ebx >> 22) & 0x3FF) + 1;
        let partitions = ((r.ebx >> 12) & 0x3FF) + 1;
        let line = (r.ebx & 0xFFF) + 1;
        let sets = r.ecx + 1;
        let size = u64::from(ways) * u64::from(partitions) * u64::from(line) * u64::from(sets);
        // How many instances the package has: total logical processors divided
        // by the number sharing one instance.
        let total_logical = ((r.eax >> 26) & 0x3F) + 1;
        let instances = (total_logical / shared_by.max(1)).max(1);
        out.push(CacheLevel {
            level,
            kind: kind_from_leaf4(ty),
            size_bytes: size,
            instances,
            ways: Some(ways),
            line_bytes: Some(line),
            sets: Some(sets),
            shared_by: Some(shared_by),
        });
    }
    out
}

/// Logical and physical core counts from the topology leaves.
///
/// Leaf 0x1F supersedes 0xB and is the right one on parts with more than one
/// die or module; both are enumerated the same way, by level type.
pub fn topology_counts() -> Option<(u32, u32)> {
    if !available() {
        return None;
    }
    let leaf = if max_leaf() >= 0x1F && cpuid(0x1F, 0).ebx & 0xFFFF != 0 {
        0x1F
    } else if max_leaf() >= 0xB {
        0xB
    } else {
        // Pre-topology-leaf parts: leaf 1 ebx[23:16] is the maximum addressable
        // logical count, and leaf 4's eax[31:26] gives cores per package.
        let logical = (cpuid(1, 0).ebx >> 16) & 0xFF;
        let cores = if max_leaf() >= 4 {
            ((cpuid(4, 0).eax >> 26) & 0x3F) + 1
        } else {
            1
        };
        return Some((cores.max(1), logical.max(1)));
    };

    let mut smt_width = 1u32;
    let mut core_width = 1u32;
    for sub in 0..8u32 {
        let r = cpuid(leaf, sub);
        let level_type = (r.ecx >> 8) & 0xFF;
        let count = r.ebx & 0xFFFF;
        if level_type == 0 {
            break;
        }
        match level_type {
            1 => smt_width = count.max(1),  // SMT
            2 => core_width = count.max(1), // core
            _ => {}
        }
    }
    let logical = core_width.max(smt_width);
    let threads_per_core = smt_width.max(1);
    let physical = (logical / threads_per_core).max(1);
    Some((physical, logical))
}

/// Leaf 0x16: base, max and bus frequency in MHz. Present from Skylake on.
pub fn frequency_leaf() -> Option<(f64, f64, f64)> {
    if !available() || max_leaf() < 0x16 {
        return None;
    }
    let r = cpuid(0x16, 0);
    if r.eax == 0 && r.ebx == 0 {
        return None;
    }
    Some((r.eax as f64, r.ebx as f64, r.ecx as f64))
}

/// Fill the architectural parts of a report. Platform backends call this and
/// then add what only the OS or firmware knows.
pub fn fill(report: &mut SystemReport) {
    if !available() {
        return;
    }
    let vendor = vendor_string();
    let sig = signature();

    report.cpu.vendor = Field::from_opt(vendor.clone(), Source::Hardware, Missing::NotReported);
    if let Some(b) = brand_string() {
        report.cpu.name = Field::hw(b);
    }
    if max_leaf() >= 1 {
        report.cpu.brand_id = Field::hw(cpuid(1, 0).ebx & 0xFF);
    }
    if let Some(s) = sig {
        report.cpu.family = Field::hw(s.display_family);
        report.cpu.model = Field::hw(s.display_model);
        report.cpu.stepping = Field::hw(s.stepping);
        report.cpu.ext_family = Field::hw(s.ext_family);
        report.cpu.ext_model = Field::hw(s.ext_model);
        if let Some(cn) = crate::uarch::x86_codename(
            vendor.as_deref().unwrap_or(""),
            s.display_family,
            s.display_model,
        ) {
            report.cpu.codename = Field::table(cn.to_string());
        }
    }
    report.cpu.instructions = features();

    let c = caches();
    if !c.is_empty() {
        report.caches = c;
    }
    if let Some((phys, logical)) = topology_counts() {
        report.topology.physical_cores = Field::hw(phys);
        report.topology.logical_cores = Field::hw(logical);
    }
    if let Some((base, max, bus)) = frequency_leaf() {
        if base > 0.0 {
            report.clocks.base_mhz = Field::hw(base);
        }
        if max > 0.0 {
            report.clocks.max_mhz = Field::hw(max);
        }
        if bus > 0.0 {
            report.clocks.bus_mhz = Field::hw(bus);
            if base > 0.0 {
                report.clocks.multiplier = Field::hw(base / bus);
            }
        }
    }
    // Core voltage and the live multiplier come from MSRs, which need a driver
    // on Windows and macOS and CAP_SYS_RAWIO on Linux.
    if !report.clocks.core_voltage.is_known() {
        report.clocks.core_voltage = Field::needs_priv("MSR access");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signature_decoding_follows_the_extended_field_rules() {
        // i7-6700K: family 6, model 0x5E, stepping 3.
        let s = Signature::decode(0x0005_06E3);
        assert_eq!(s.display_family, 6);
        assert_eq!(s.display_model, 0x5E);
        assert_eq!(s.stepping, 3);

        // Ryzen 9 5950X (Vermeer): base family 0xF + ext family 0xA = 0x19,
        // base model 1 + (ext model 2 << 4) = 0x21, stepping 0.
        let s = Signature::decode(0x00A2_0F10);
        assert_eq!(s.display_family, 0x19);
        assert_eq!(s.display_model, 0x21);
        assert_eq!(s.stepping, 0);
        assert_eq!(
            crate::uarch::x86_codename("AuthenticAMD", s.display_family, s.display_model),
            Some("Zen 3 (Vermeer)")
        );

        // Family 5 (Pentium): the extended model must NOT be folded in.
        let s = Signature::decode(0x0000_0521);
        assert_eq!(s.display_family, 5);
        assert_eq!(s.display_model, 2);
    }

    #[test]
    fn brand_id_comes_from_the_low_byte_of_leaf_1_ebx() {
        let mut r = SystemReport::default();
        fill(&mut r);
        if available() && max_leaf() >= 1 {
            let expected = cpuid(1, 0).ebx & 0xFF;
            assert_eq!(r.cpu.brand_id.value(), Some(&expected));
            assert!(expected <= 0xFF);
        } else {
            assert!(!r.cpu.brand_id.is_known());
        }
    }

    #[test]
    fn non_x86_hosts_degrade_rather_than_lie() {
        if !available() {
            assert!(vendor_string().is_none());
            assert!(brand_string().is_none());
            assert!(signature().is_none());
            assert!(caches().is_empty());
            assert!(features().is_empty());
        }
    }

    #[test]
    fn fill_is_a_no_op_off_x86() {
        let mut r = SystemReport::default();
        fill(&mut r);
        if !available() {
            assert!(!r.cpu.vendor.is_known());
            assert!(r.caches.is_empty());
        }
    }
}
