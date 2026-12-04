//! Microarchitecture names, keyed on identifiers the hardware itself reports.
//!
//! This table is written from publicly documented identifiers: Intel's SDM
//! model lists and published CPUID signatures, AMD's APM family/model ranges,
//! and Arm's registered implementer and part numbers from the Arm ARM. It is
//! deliberately *not* extracted from any other tool's database.
//!
//! The table is also deliberately incomplete. A missing entry yields `None`,
//! which the UI renders as "not reported" — that is the honest outcome for a
//! part this table has not been taught. Guessing a neighbouring codename would
//! produce a confident wrong answer, which is the failure mode worth avoiding.

/// Intel family 6 is the long-lived line; `model` here is the display model,
/// i.e. base model with the extended model folded in.
fn intel_family6_codename(model: u32) -> Option<&'static str> {
    Some(match model {
        0x03 | 0x05 | 0x06 => "P6",
        0x07 | 0x08 | 0x0A | 0x0B => "P6 (Coppermine/Tualatin)",
        0x09 | 0x0D => "Banias/Dothan",
        0x0E => "Yonah",
        0x0F | 0x16 => "Merom",
        0x17 | 0x1D => "Penryn",
        0x1A | 0x1E | 0x1F | 0x2E => "Nehalem",
        0x25 | 0x2C | 0x2F => "Westmere",
        0x2A | 0x2D => "Sandy Bridge",
        0x3A | 0x3E => "Ivy Bridge",
        0x3C | 0x3F | 0x45 | 0x46 => "Haswell",
        0x3D | 0x47 | 0x4F | 0x56 => "Broadwell",
        0x4E | 0x5E | 0x55 => "Skylake",
        0x8E | 0x9E => "Kaby Lake / Coffee Lake",
        0xA5 | 0xA6 => "Comet Lake",
        0xA7 => "Rocket Lake",
        0x66 => "Cannon Lake",
        0x6A | 0x6C | 0x7D | 0x7E | 0x9D => "Ice Lake",
        0x8C | 0x8D => "Tiger Lake",
        0x97 | 0x9A | 0xBF => "Alder Lake",
        0xB7 | 0xBA | 0xBE => "Raptor Lake",
        0xAA | 0xAC => "Meteor Lake",
        0xBD => "Lunar Lake",
        0xC6 => "Arrow Lake",
        0xAD | 0xAE => "Granite Rapids",
        0xCF => "Emerald Rapids",
        0x8F => "Sapphire Rapids",
        // Atom-derived lines
        0x1C | 0x26 | 0x27 | 0x35 | 0x36 => "Bonnell/Saltwell",
        0x37 | 0x4A | 0x4D | 0x5A | 0x5D => "Silvermont",
        0x4C => "Airmont",
        0x5C | 0x5F => "Goldmont",
        0x7A => "Goldmont Plus",
        0x86 | 0x8A | 0x96 | 0x9C => "Tremont",
        0x57 => "Knights Landing",
        0x85 => "Knights Mill",
        _ => return None,
    })
}

fn intel_codename(family: u32, model: u32) -> Option<&'static str> {
    match family {
        3 => Some("i386"),
        4 => Some("i486"),
        5 => Some(match model {
            0x01..=0x02 => "P5",
            0x04..=0x08 => "P55C (MMX)",
            0x09..=0x0A => "Quark",
            _ => "P5",
        }),
        6 => intel_family6_codename(model),
        11 => Some("Knights Corner"),
        15 => Some("NetBurst"),
        _ => None,
    }
}

fn amd_codename(family: u32, model: u32) -> Option<&'static str> {
    Some(match family {
        4 => "Am486",
        5 => match model {
            0x00..=0x03 => "K5",
            0x06..=0x07 => "K6",
            0x08 => "K6-2",
            0x09 | 0x0D => "K6-III",
            _ => "K5/K6",
        },
        6 => "K7 (Athlon)",
        0x0F => "K8 (Hammer)",
        0x10 => "K10",
        0x11 => "K8/K10 hybrid (Turion X2)",
        0x12 => "Llano",
        0x14 => "Bobcat",
        0x15 => match model {
            0x00..=0x0F => "Bulldozer",
            0x10..=0x1F => "Piledriver",
            0x30..=0x3F => "Steamroller",
            0x60..=0x7F => "Excavator",
            _ => "Bulldozer family",
        },
        0x16 => "Jaguar/Puma",
        0x17 => match model {
            0x00..=0x0F => "Zen",
            0x10..=0x2F => "Zen/Zen+",
            0x30..=0x3F => "Zen 2",
            0x40..=0x4F => "Zen 2",
            0x60..=0x6F => "Zen 2 (Renoir)",
            0x70..=0x7F => "Zen 2 (Matisse)",
            0x90..=0x9F => "Zen 2 (Van Gogh)",
            0xA0..=0xAF => "Zen 2 (Mendocino)",
            _ => "Zen/Zen 2",
        },
        0x18 => "Zen (Hygon Dhyana)",
        0x19 => match model {
            0x00..=0x0F => "Zen 3 (Milan)",
            0x10..=0x1F => "Zen 4 (Genoa)",
            0x20..=0x2F => "Zen 3 (Vermeer)",
            0x30..=0x3F => "Zen 3",
            0x40..=0x4F => "Zen 3+ (Rembrandt)",
            0x50..=0x5F => "Zen 3 (Cezanne)",
            0x60..=0x6F => "Zen 4 (Raphael)",
            0x70..=0x7F => "Zen 4 (Phoenix)",
            0xA0..=0xAF => "Zen 4c (Bergamo)",
            _ => "Zen 3/Zen 4",
        },
        0x1A => match model {
            0x00..=0x0F => "Zen 5 (Turin)",
            0x10..=0x1F => "Zen 5",
            0x20..=0x2F => "Zen 5 (Strix Point)",
            0x40..=0x4F => "Zen 5 (Granite Ridge)",
            0x60..=0x6F => "Zen 5 (Krackan)",
            0x70..=0x7F => "Zen 5 (Strix Halo)",
            _ => "Zen 5",
        },
        _ => return None,
    })
}

fn via_codename(family: u32, model: u32) -> Option<&'static str> {
    Some(match (family, model) {
        (6, 0x09) => "Nehemiah",
        (6, 0x0A) => "Esther (C7)",
        (6, 0x0D) => "Esther (C7-M)",
        (6, 0x0F) => "Isaiah (Nano)",
        (7, _) => "ZhangJiang/Zen-class",
        _ => return None,
    })
}

/// Microarchitecture codename from the vendor string and display family/model.
///
/// `vendor` is the raw 12-character CPUID vendor string.
pub fn x86_codename(vendor: &str, family: u32, model: u32) -> Option<&'static str> {
    if vendor.contains("GenuineIntel") {
        intel_codename(family, model)
    } else if vendor.contains("AuthenticAMD") {
        amd_codename(family, model)
    } else if vendor.contains("HygonGenuine") {
        amd_codename(family.max(0x18), model)
    } else if vendor.contains("CentaurHauls") || vendor.contains("VIA VIA VIA") {
        via_codename(family, model)
    } else if vendor.contains("  Shanghai  ") {
        via_codename(7, model)
    } else if vendor.contains("GenuineTMx86") || vendor.contains("TransmetaCPU") {
        Some("Crusoe/Efficeon")
    } else {
        None
    }
}

/// Arm part names for registered implementer/part pairs.
///
/// Arm Ltd's own Cortex and Neoverse part numbers are documented in each core's
/// TRM. Apple does not document its part numbers, so Apple parts are
/// deliberately absent here: on macOS the brand string from
/// `machdep.cpu.brand_string` names the part exactly ("Apple M5"), which is a
/// better source than a guessed table.
pub fn arm_part_name(implementer: u8, part: u16) -> Option<&'static str> {
    match implementer {
        0x41 => Some(match part {
            0xD01 => "Cortex-A32",
            0xD02 => "Cortex-A34",
            0xD03 => "Cortex-A53",
            0xD04 => "Cortex-A35",
            0xD05 => "Cortex-A55",
            0xD06 => "Cortex-A65",
            0xD07 => "Cortex-A57",
            0xD08 => "Cortex-A72",
            0xD09 => "Cortex-A73",
            0xD0A => "Cortex-A75",
            0xD0B => "Cortex-A76",
            0xD0C => "Neoverse-N1",
            0xD0D => "Cortex-A77",
            0xD0E => "Cortex-A76AE",
            0xD40 => "Neoverse-V1",
            0xD41 => "Cortex-A78",
            0xD42 => "Cortex-A78AE",
            0xD43 => "Cortex-A65AE",
            0xD44 => "Cortex-X1",
            0xD46 => "Cortex-A510",
            0xD47 => "Cortex-A710",
            0xD48 => "Cortex-X2",
            0xD49 => "Neoverse-N2",
            0xD4A => "Neoverse-E1",
            0xD4B => "Cortex-A78C",
            0xD4C => "Cortex-X1C",
            0xD4D => "Cortex-A715",
            0xD4E => "Cortex-X3",
            0xD4F => "Neoverse-V2",
            0xD80 => "Cortex-A520",
            0xD81 => "Cortex-A720",
            0xD82 => "Cortex-X4",
            0xD84 => "Neoverse-V3",
            0xD85 => "Cortex-X925",
            0xD87 => "Cortex-A725",
            0xD8E => "Neoverse-N3",
            _ => return None,
        }),
        0x42 => Some(match part {
            0x00F => "Brahma-B15",
            0x100 => "Brahma-B53",
            0x516 => "ThunderX2",
            _ => return None,
        }),
        0x43 => Some(match part {
            0x0A1 => "ThunderX CN88XX",
            0x0A2 => "ThunderX 81XX",
            0x0A3 => "ThunderX 83XX",
            0x0AF => "ThunderX2 99xx",
            0x0B0 => "OcteonTX2",
            0x0B8 => "OcteonTX2 F95",
            _ => return None,
        }),
        0x46 => Some(match part {
            0x001 => "A64FX",
            0x003 => "MONAKA",
            _ => return None,
        }),
        0x48 => Some(match part {
            0xD01 => "TaiShan-v110",
            0xD40 => "Cortex-A76 (HiSilicon)",
            _ => return None,
        }),
        0x4E => Some(match part {
            0x000 => "Denver",
            0x003 => "Denver 2",
            0x004 => "Carmel",
            _ => return None,
        }),
        0x51 => Some(match part {
            0x00F | 0x02D => "Scorpion",
            0x04D | 0x06F => "Krait",
            0x201 | 0x205 | 0x211 => "Kryo",
            0x800 => "Kryo 2xx Gold",
            0x801 => "Kryo 2xx Silver",
            0x802 => "Kryo 3xx Gold",
            0x803 => "Kryo 3xx Silver",
            0x804 => "Kryo 4xx Gold",
            0x805 => "Kryo 4xx Silver",
            0xC00 => "Falkor",
            0xC01 => "Saphira",
            0x001 => "Oryon",
            _ => return None,
        }),
        0x53 => Some(match part {
            0x001 => "Exynos-M1",
            0x002 => "Exynos-M3",
            0x003 => "Exynos-M4",
            0x004 => "Exynos-M5",
            _ => return None,
        }),
        0x6D => Some(match part {
            0xD49 => "Azure Cobalt 100 (Neoverse-N2)",
            _ => return None,
        }),
        0xC0 => Some(match part {
            0xAC3 => "Ampere-1",
            0xAC4 => "Ampere-1a",
            _ => return None,
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intel_signatures_resolve_to_the_right_microarchitecture() {
        assert_eq!(x86_codename("GenuineIntel", 6, 0x5E), Some("Skylake"));
        assert_eq!(x86_codename("GenuineIntel", 6, 0x3C), Some("Haswell"));
        assert_eq!(x86_codename("GenuineIntel", 6, 0x2A), Some("Sandy Bridge"));
        assert_eq!(x86_codename("GenuineIntel", 6, 0x97), Some("Alder Lake"));
        assert_eq!(x86_codename("GenuineIntel", 6, 0xB7), Some("Raptor Lake"));
        assert_eq!(x86_codename("GenuineIntel", 6, 0xAA), Some("Meteor Lake"));
        assert_eq!(x86_codename("GenuineIntel", 15, 3), Some("NetBurst"));
        assert_eq!(x86_codename("GenuineIntel", 3, 0), Some("i386"));
    }

    #[test]
    fn amd_families_resolve_by_model_range() {
        assert_eq!(
            x86_codename("AuthenticAMD", 0x17, 0x71),
            Some("Zen 2 (Matisse)")
        );
        assert_eq!(
            x86_codename("AuthenticAMD", 0x19, 0x21),
            Some("Zen 3 (Vermeer)")
        );
        assert_eq!(
            x86_codename("AuthenticAMD", 0x19, 0x61),
            Some("Zen 4 (Raphael)")
        );
        assert_eq!(
            x86_codename("AuthenticAMD", 0x1A, 0x44),
            Some("Zen 5 (Granite Ridge)")
        );
        assert_eq!(
            x86_codename("AuthenticAMD", 0x0F, 0x04),
            Some("K8 (Hammer)")
        );
    }

    #[test]
    fn an_unknown_part_yields_none_rather_than_a_near_miss() {
        assert_eq!(x86_codename("GenuineIntel", 6, 0xFE), None);
        assert_eq!(x86_codename("SomethingElse", 6, 0x5E), None);
        assert_eq!(x86_codename("AuthenticAMD", 0x99, 0x00), None);
    }

    #[test]
    fn arm_parts_resolve_for_documented_implementers() {
        assert_eq!(arm_part_name(0x41, 0xD08), Some("Cortex-A72"));
        assert_eq!(arm_part_name(0x41, 0xD4F), Some("Neoverse-V2"));
        assert_eq!(arm_part_name(0xC0, 0xAC3), Some("Ampere-1"));
        assert_eq!(arm_part_name(0x51, 0x001), Some("Oryon"));
    }

    #[test]
    fn apple_parts_are_absent_on_purpose() {
        // Apple does not document part numbers; the brand string is the source.
        assert_eq!(arm_part_name(0x61, 0x023), None);
        assert_eq!(arm_part_name(0x61, 0x033), None);
    }
}
