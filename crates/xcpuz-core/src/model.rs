//! The data model.
//!
//! The field set mirrors CPU-Z's tabs, because that layout is the thing people
//! recognise and it is a good decomposition on its own. Every value carries its
//! provenance: a field is either a real reading from a named source, or it is
//! explicitly unavailable with a reason. Nothing is inferred silently and
//! nothing is filled with a plausible-looking default, because a wrong clock
//! speed or cache size that looks confident is worse than a blank.

use std::fmt;

/// Where a value came from, so the UI can show it and a reader can judge it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// Read straight out of the hardware: CPUID, MIDR_EL1, an MSR.
    Hardware,
    /// Reported by the OS: sysctl, /proc, /sys, registry.
    OperatingSystem,
    /// Firmware tables: SMBIOS/DMI, ACPI, the device tree.
    Firmware,
    /// Measured by timing something.
    Measured,
    /// Looked up in this crate's own table from a hardware identifier.
    Table,
}

impl Source {
    pub fn label(self) -> &'static str {
        match self {
            Source::Hardware => "hardware",
            Source::OperatingSystem => "OS",
            Source::Firmware => "firmware",
            Source::Measured => "measured",
            Source::Table => "table",
        }
    }
}

/// Why a field has no value. Being specific here is the difference between a
/// tool you can trust and one that just shows blanks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Missing {
    /// The concept does not exist on this hardware (x86 bus multiplier on ARM).
    NotApplicable,
    /// Real on this hardware but needs privileges this process lacks.
    NeedsPrivilege(&'static str),
    /// Real on this hardware but needs a kernel driver that is not present.
    NeedsDriver(&'static str),
    /// The platform exposes no interface for it.
    NoPlatformApi,
    /// The source was readable but did not contain this field.
    NotReported,
    /// Reading it failed.
    Error(String),
}

impl fmt::Display for Missing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Missing::NotApplicable => write!(f, "n/a"),
            Missing::NeedsPrivilege(w) => write!(f, "needs privilege ({w})"),
            Missing::NeedsDriver(w) => write!(f, "needs driver ({w})"),
            Missing::NoPlatformApi => write!(f, "no platform API"),
            Missing::NotReported => write!(f, "not reported"),
            Missing::Error(e) => write!(f, "error: {e}"),
        }
    }
}

/// A field: a value with provenance, or a reason there is none.
#[derive(Clone, Debug, PartialEq)]
pub enum Field<T> {
    Known(T, Source),
    Unknown(Missing),
}

impl<T> Field<T> {
    pub fn hw(v: T) -> Self {
        Field::Known(v, Source::Hardware)
    }
    pub fn os(v: T) -> Self {
        Field::Known(v, Source::OperatingSystem)
    }
    pub fn fw(v: T) -> Self {
        Field::Known(v, Source::Firmware)
    }
    pub fn measured(v: T) -> Self {
        Field::Known(v, Source::Measured)
    }
    pub fn table(v: T) -> Self {
        Field::Known(v, Source::Table)
    }
    pub fn na() -> Self {
        Field::Unknown(Missing::NotApplicable)
    }
    pub fn no_api() -> Self {
        Field::Unknown(Missing::NoPlatformApi)
    }
    pub fn not_reported() -> Self {
        Field::Unknown(Missing::NotReported)
    }
    pub fn needs_driver(w: &'static str) -> Self {
        Field::Unknown(Missing::NeedsDriver(w))
    }
    pub fn needs_priv(w: &'static str) -> Self {
        Field::Unknown(Missing::NeedsPrivilege(w))
    }

    pub fn value(&self) -> Option<&T> {
        match self {
            Field::Known(v, _) => Some(v),
            Field::Unknown(_) => None,
        }
    }
    pub fn source(&self) -> Option<Source> {
        match self {
            Field::Known(_, s) => Some(*s),
            Field::Unknown(_) => None,
        }
    }
    pub fn is_known(&self) -> bool {
        matches!(self, Field::Known(..))
    }
    pub fn map<U>(&self, f: impl FnOnce(&T) -> U) -> Field<U> {
        match self {
            Field::Known(v, s) => Field::Known(f(v), *s),
            Field::Unknown(m) => Field::Unknown(m.clone()),
        }
    }
    /// From an `Option`, with a reason for the `None` case.
    pub fn from_opt(v: Option<T>, src: Source, why: Missing) -> Self {
        match v {
            Some(v) => Field::Known(v, src),
            None => Field::Unknown(why),
        }
    }
}

impl<T> Default for Field<T> {
    fn default() -> Self {
        Field::Unknown(Missing::NotReported)
    }
}

impl<T: fmt::Display> Field<T> {
    /// How the field renders in a UI cell.
    pub fn display(&self) -> String {
        match self {
            Field::Known(v, _) => v.to_string(),
            Field::Unknown(Missing::NotApplicable) => "\u{2014}".into(),
            Field::Unknown(m) => format!("\u{2014} ({m})"),
        }
    }

    /// As [`Field::display`], but with the provenance of a known value.
    ///
    /// Worth showing wherever the reader might act on the number: "4522 MHz
    /// (measured)" and "4522 MHz (hardware)" are different claims, and only one
    /// of them is a register read.
    pub fn display_with_source(&self) -> String {
        match self {
            Field::Known(v, s) => format!("{v}  [{}]", s.label()),
            other => other.display(),
        }
    }
}

// ---------------------------------------------------------------- identifiers

/// The architectural identity of the part, as the silicon reports it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CpuIdent {
    /// x86: the 12-char CPUID vendor string. ARM: the implementer name.
    pub vendor: Field<String>,
    /// Marketing string: x86 brand string, or the OS/table name on ARM.
    pub name: Field<String>,
    /// Microarchitecture codename, from this crate's table.
    pub codename: Field<String>,
    pub family: Field<u32>,
    pub model: Field<u32>,
    pub stepping: Field<u32>,
    pub ext_family: Field<u32>,
    pub ext_model: Field<u32>,
    /// x86: microcode revision. ARM: the revision/variant pair.
    pub revision: Field<String>,
    /// Process node, when firmware or a table reports it.
    pub technology: Field<String>,
    /// Socket or package description.
    pub package: Field<String>,
    /// Thermal design power in watts.
    pub tdp_watts: Field<f64>,
    /// x86 brand index, CPUID leaf 1 EBX bits 7:0. Zero means the part uses the
    /// brand string instead, which every CPU since the Pentium 4 does, so a
    /// present-but-zero value is reported rather than hidden. No ARM equivalent.
    pub brand_id: Field<u32>,
    /// ISA extensions the part reports.
    pub instructions: Vec<String>,
}

/// One level of cache. CPU-Z shows L1 data and instruction separately, then a
/// unified line per deeper level.
#[derive(Clone, Debug, PartialEq)]
pub struct CacheLevel {
    pub level: u8,
    pub kind: CacheKind,
    /// Size of one instance, in bytes.
    pub size_bytes: u64,
    /// How many instances the whole package has.
    pub instances: u32,
    pub ways: Option<u32>,
    pub line_bytes: Option<u32>,
    pub sets: Option<u32>,
    /// How many logical processors share one instance.
    pub shared_by: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CacheKind {
    Data,
    Instruction,
    Unified,
    Trace,
}

impl CacheKind {
    pub fn label(self) -> &'static str {
        match self {
            CacheKind::Data => "D",
            CacheKind::Instruction => "I",
            CacheKind::Unified => "unified",
            CacheKind::Trace => "trace",
        }
    }
}

impl fmt::Display for CacheLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = fmt_bytes(self.size_bytes);
        if self.instances > 1 {
            write!(f, "{} x {}", self.instances, s)?;
        } else {
            write!(f, "{s}")?;
        }
        if let Some(w) = self.ways {
            write!(f, ", {w}-way")?;
        }
        Ok(())
    }
}

/// Core and thread counts. Heterogeneous parts (Apple P/E, Intel P/E) get a
/// cluster breakdown instead of a single misleading number.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Topology {
    pub physical_cores: Field<u32>,
    pub logical_cores: Field<u32>,
    /// Non-empty when the part has more than one kind of core.
    pub clusters: Vec<CoreCluster>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CoreCluster {
    /// "Performance", "Efficiency", or whatever the platform calls it.
    pub name: String,
    /// `None` when the platform did not say. A cluster's core count is not
    /// derivable from its thread count — substituting one for the other
    /// reports SMT siblings as cores, which is a wrong number wearing the right
    /// label. It sits beside `max_mhz`, which is optional for the same reason.
    pub physical_cores: Option<u32>,
    pub logical_cores: u32,
    pub max_mhz: Option<f64>,
    pub caches: Vec<CacheLevel>,
}

/// Clocks. On ARM there is no bus/multiplier decomposition, so those are
/// `NotApplicable` rather than zero.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Clocks {
    pub core_mhz: Field<f64>,
    pub multiplier: Field<f64>,
    pub bus_mhz: Field<f64>,
    pub rated_fsb_mhz: Field<f64>,
    pub core_voltage: Field<f64>,
    pub base_mhz: Field<f64>,
    pub max_mhz: Field<f64>,
    /// Per-cluster current clock, for heterogeneous parts.
    pub per_cluster_mhz: Vec<(String, Field<f64>)>,
}

/// CPU-Z's Mainboard tab.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Mainboard {
    pub manufacturer: Field<String>,
    pub model: Field<String>,
    pub revision: Field<String>,
    pub chipset: Field<String>,
    pub southbridge: Field<String>,
    pub lpcio: Field<String>,
    pub bios_vendor: Field<String>,
    pub bios_version: Field<String>,
    pub bios_date: Field<String>,
    pub cpu_microcode: Field<String>,
    pub serial: Field<String>,
    pub uuid: Field<String>,
}

/// CPU-Z's Memory tab, plus per-module SPD where it is readable.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Memory {
    pub kind: Field<String>,
    pub total_bytes: Field<u64>,
    pub channels: Field<u32>,
    pub dram_mhz: Field<f64>,
    pub cas_latency: Field<f64>,
    pub trcd: Field<f64>,
    pub trp: Field<f64>,
    pub tras: Field<f64>,
    pub trc: Field<f64>,
    pub command_rate: Field<u32>,
    pub bandwidth_mb_s: Field<f64>,
    pub modules: Vec<MemoryModule>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MemoryModule {
    pub slot: String,
    pub size_bytes: Field<u64>,
    pub kind: Field<String>,
    pub manufacturer: Field<String>,
    pub part_number: Field<String>,
    pub serial: Field<String>,
    pub week_year: Field<String>,
    pub rated_mhz: Field<f64>,
    pub voltage: Field<f64>,
    pub ecc: Field<bool>,
    pub registered: Field<bool>,
}

/// CPU-Z's Graphics tab.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Gpu {
    pub name: Field<String>,
    pub vendor: Field<String>,
    pub codename: Field<String>,
    pub revision: Field<String>,
    pub technology: Field<String>,
    pub tdp_watts: Field<f64>,
    pub core_mhz: Field<f64>,
    pub shader_mhz: Field<f64>,
    pub memory_mhz: Field<f64>,
    pub memory_kind: Field<String>,
    pub memory_bytes: Field<u64>,
    pub bus_width_bits: Field<u32>,
    pub cores: Field<u32>,
    pub board_manufacturer: Field<String>,
    /// Apple Silicon reports GPU core count but no ROP/TMU figures.
    pub rops_tmus: Field<String>,
}

/// Host OS and the tool's own view of itself.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Host {
    pub os_name: Field<String>,
    pub os_version: Field<String>,
    pub kernel: Field<String>,
    pub arch: Field<String>,
    pub hostname: Field<String>,
    /// True when the process has the privileges needed for MSR-class reads.
    pub elevated: Field<bool>,
}

/// Everything one detection pass produced.
#[derive(Clone, Debug, Default)]
pub struct SystemReport {
    pub cpu: CpuIdent,
    pub topology: Topology,
    pub clocks: Clocks,
    pub caches: Vec<CacheLevel>,
    pub mainboard: Mainboard,
    pub memory: Memory,
    pub gpus: Vec<Gpu>,
    pub host: Host,
    /// Notes worth surfacing: a source that was unreadable, a value that had to
    /// be derived, a privilege that would unlock more.
    pub notes: Vec<String>,
}

impl SystemReport {
    pub fn note(&mut self, s: impl Into<String>) {
        self.notes.push(s.into());
    }

    /// True when the part has more than one kind of core, so a single figure
    /// for cores, cache geometry or clock would describe only part of it.
    pub fn is_heterogeneous(&self) -> bool {
        self.topology.clusters.len() > 1
    }

    /// Every cache of this level and kind, in cluster order.
    ///
    /// On a heterogeneous part there is genuinely more than one answer: an
    /// Apple M-series or Intel hybrid package has a different L1 and L2 per
    /// cluster. Callers that show a single row must either pick a cluster and
    /// say which, or show them all.
    pub fn caches_at(&self, level: u8, kind: CacheKind) -> Vec<&CacheLevel> {
        self.caches
            .iter()
            .filter(|c| c.level == level && c.kind == kind)
            .collect()
    }

    /// The first cache of this level and kind.
    ///
    /// Only unambiguous on a homogeneous part. When [`Self::is_heterogeneous`]
    /// is true this returns the fastest cluster's cache, which is not the
    /// machine's — use [`Self::caches_at`] there, or read the per-cluster lists
    /// in [`Topology::clusters`].
    pub fn cache_at(&self, level: u8, kind: CacheKind) -> Option<&CacheLevel> {
        self.caches
            .iter()
            .find(|c| c.level == level && c.kind == kind)
    }

    /// The first unified cache of this level. Carries the same caveat as
    /// [`Self::cache_at`] on heterogeneous parts.
    pub fn unified_cache_at(&self, level: u8) -> Option<&CacheLevel> {
        self.cache_at(level, CacheKind::Unified)
    }
}

/// Human-readable byte sizes, in the units CPU-Z uses.
pub fn fmt_bytes(b: u64) -> String {
    const K: u64 = 1024;
    if b >= 4 * K * K * K {
        format!("{:.0} GB", b as f64 / (K * K * K) as f64)
    } else if b >= K * K {
        let mb = b as f64 / (K * K) as f64;
        if (mb - mb.round()).abs() < 0.05 {
            format!("{mb:.0} MB")
        } else {
            format!("{mb:.1} MB")
        }
    } else if b >= K {
        format!("{} KB", b / K)
    } else {
        format!("{b} B")
    }
}

/// MHz the way CPU-Z shows it: two decimals under a GHz, none above.
pub fn fmt_mhz(m: f64) -> String {
    if m >= 1000.0 {
        format!("{m:.1} MHz")
    } else {
        format!("{m:.2} MHz")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_fields_say_why() {
        let f: Field<u32> = Field::needs_driver("cpuz168");
        assert_eq!(f.display(), "\u{2014} (needs driver (cpuz168))");
        let n: Field<u32> = Field::na();
        assert_eq!(n.display(), "\u{2014}");
    }

    #[test]
    fn known_fields_keep_provenance() {
        let f = Field::hw(42u32);
        assert_eq!(f.value(), Some(&42));
        assert_eq!(f.source(), Some(Source::Hardware));
        assert_eq!(f.display(), "42");
    }

    #[test]
    fn byte_formatting_matches_cpuz_units() {
        assert_eq!(fmt_bytes(32 * 1024), "32 KB");
        assert_eq!(fmt_bytes(256 * 1024), "256 KB");
        assert_eq!(fmt_bytes(8 * 1024 * 1024), "8 MB");
        assert_eq!(fmt_bytes(16 * 1024 * 1024 * 1024), "16 GB");
    }

    #[test]
    fn caches_at_returns_every_cluster_not_just_the_first() {
        let mk = |level, size| CacheLevel {
            level,
            kind: CacheKind::Unified,
            size_bytes: size,
            instances: 1,
            ways: None,
            line_bytes: None,
            sets: None,
            shared_by: None,
        };
        let mut r = SystemReport {
            caches: vec![mk(2, 16 << 20), mk(2, 6 << 20)],
            ..Default::default()
        };
        r.topology.clusters = vec![
            CoreCluster {
                name: "P".into(),
                physical_cores: Some(4),
                logical_cores: 4,
                max_mhz: None,
                caches: vec![mk(2, 16 << 20)],
            },
            CoreCluster {
                name: "E".into(),
                physical_cores: Some(6),
                logical_cores: 6,
                max_mhz: None,
                caches: vec![mk(2, 6 << 20)],
            },
        ];
        assert!(r.is_heterogeneous());
        // The convenience accessor sees only the fastest cluster...
        assert_eq!(r.unified_cache_at(2).unwrap().size_bytes, 16 << 20);
        // ...so a UI must use this one, which sees both.
        let all = r.caches_at(2, CacheKind::Unified);
        assert_eq!(all.len(), 2);
        assert_eq!(all[1].size_bytes, 6 << 20);
    }

    #[test]
    fn a_homogeneous_part_is_not_heterogeneous() {
        let r = SystemReport::default();
        assert!(!r.is_heterogeneous());
    }

    #[test]
    fn map_preserves_the_missing_reason() {
        let f: Field<u64> = Field::no_api();
        let g = f.map(|v| *v as u32);
        assert!(!g.is_known());
        assert_eq!(g.display(), "\u{2014} (no platform API)");
    }
}
