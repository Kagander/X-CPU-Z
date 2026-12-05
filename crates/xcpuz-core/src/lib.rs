//! Cross-platform CPU, mainboard, memory and GPU detection.
//!
//! The crate is organised as a platform-agnostic model plus one backend per
//! operating system. Architectural identification is shared: [`x86`] reads
//! CPUID and [`arm`] decodes MIDR_EL1, and both compile everywhere so backends
//! need no architecture `cfg` of their own. What is genuinely per-OS — how you
//! enumerate topology, where firmware tables live, how you reach a GPU — is
//! what a backend implements.
//!
//! ```no_run
//! let report = xcpuz_core::detect();
//! println!("{}", report.cpu.name.display());
//! ```
//!
//! Every field records where it came from and, when absent, why. See
//! [`model::Field`].

pub mod arm;
pub mod bench;
pub mod clockmeas;
pub mod model;
pub mod noise;
pub mod noise_v17;
pub mod parse;
pub mod uarch;
pub mod x86;

pub mod backend;

pub use model::{
    CacheKind, CacheLevel, Clocks, CoreCluster, CpuIdent, Field, Gpu, Host, Mainboard, Memory,
    MemoryModule, Missing, Source, SystemReport, Topology,
};

/// What every platform backend provides.
///
/// A backend is expected to fill what it can and leave the rest as explicit
/// [`Missing`] reasons rather than returning an error: a report with some
/// unavailable fields is the normal outcome, not a failure.
pub trait Backend {
    /// Short name of the backend, for the About view.
    fn name(&self) -> &'static str;

    /// Collect everything. Called once per refresh.
    fn collect(&self) -> SystemReport;

    /// Re-read only the values that change while running — clocks, and the
    /// per-cluster frequencies. Called on a timer by the UI, so it must be
    /// cheap and must not allocate per-field reasons it already reported.
    fn refresh_clocks(&self, report: &mut SystemReport);
}

/// The backend for the host this was compiled for.
pub fn backend() -> Box<dyn Backend> {
    #[cfg(target_os = "macos")]
    return Box::new(backend::macos::MacosBackend::new());
    #[cfg(target_os = "linux")]
    return Box::new(backend::linux::LinuxBackend::new());
    #[cfg(windows)]
    return Box::new(backend::windows::WindowsBackend::new());
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    return Box::new(backend::generic::GenericBackend::new());
}

/// Run one detection pass with the host backend.
pub fn detect() -> SystemReport {
    backend().collect()
}

/// The tabs the UI shows, in CPU-Z's order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tab {
    Cpu,
    Caches,
    Mainboard,
    Memory,
    Spd,
    Graphics,
    Bench,
    About,
}

impl Tab {
    pub const ALL: [Tab; 8] = [
        Tab::Cpu,
        Tab::Caches,
        Tab::Mainboard,
        Tab::Memory,
        Tab::Spd,
        Tab::Graphics,
        Tab::Bench,
        Tab::About,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Tab::Cpu => "CPU",
            Tab::Caches => "Caches",
            Tab::Mainboard => "Mainboard",
            Tab::Memory => "Memory",
            Tab::Spd => "SPD",
            Tab::Graphics => "Graphics",
            Tab::Bench => "Bench",
            Tab::About => "About",
        }
    }
}

/// A plain-text report, in the spirit of CPU-Z's "Save Report".
/// The name the program calls itself wherever a person reads it.
///
/// The crate, the binary, the bundle identifier and the on-disk history
/// folder are all still `xcpuz`: those are identifiers, and renaming them
/// would orphan saved state and break paths for no gain. This is the display
/// name alone, kept in one place so the window title, the status strip and
/// the copied report can never drift apart.
pub const DISPLAY_NAME: &str = "X-CPU-Z";

pub fn text_report(r: &SystemReport) -> String {
    use std::fmt::Write as _;
    let mut s = String::new();
    let section = |s: &mut String, t: &str| {
        let _ = writeln!(s, "\n{t}\n{}", "-".repeat(t.len()));
    };
    let row = |s: &mut String, k: &str, v: String| {
        let _ = writeln!(s, "  {k:<22} {v}");
    };
    // Provenance is part of the answer, so the text form carries it too.
    macro_rules! frow {
        ($s:expr, $k:expr, $f:expr) => {
            row($s, $k, $f.display_with_source())
        };
    }

    let _ = writeln!(s, "{DISPLAY_NAME} {}", env!("CARGO_PKG_VERSION"));

    section(&mut s, "Processor");
    frow!(&mut s, "Name", r.cpu.name);
    frow!(&mut s, "Vendor", r.cpu.vendor);
    frow!(&mut s, "Code Name", r.cpu.codename);
    frow!(&mut s, "Package", r.cpu.package);
    frow!(&mut s, "Technology", r.cpu.technology);
    row(&mut s, "Family", r.cpu.family.display());
    row(&mut s, "Model", r.cpu.model.display());
    row(&mut s, "Stepping", r.cpu.stepping.display());
    row(&mut s, "Revision", r.cpu.revision.display());
    row(
        &mut s,
        "TDP",
        r.cpu.tdp_watts.map(|w| format!("{w:.0} W")).display(),
    );
    frow!(&mut s, "Cores", r.topology.physical_cores);
    frow!(&mut s, "Threads", r.topology.logical_cores);
    if !r.cpu.instructions.is_empty() {
        row(&mut s, "Instructions", r.cpu.instructions.join(", "));
    }

    section(&mut s, "Clocks");
    frow!(
        &mut s,
        "Core Speed",
        r.clocks.core_mhz.map(|m| model::fmt_mhz(*m))
    );
    row(
        &mut s,
        "Base",
        r.clocks.base_mhz.map(|m| model::fmt_mhz(*m)).display(),
    );
    frow!(&mut s, "Max", r.clocks.max_mhz.map(|m| model::fmt_mhz(*m)));
    row(
        &mut s,
        "Multiplier",
        r.clocks.multiplier.map(|m| format!("x {m:.1}")).display(),
    );
    row(
        &mut s,
        "Bus Speed",
        r.clocks.bus_mhz.map(|m| model::fmt_mhz(*m)).display(),
    );
    row(
        &mut s,
        "Core Voltage",
        r.clocks.core_voltage.map(|v| format!("{v:.3} V")).display(),
    );
    for (name, mhz) in &r.clocks.per_cluster_mhz {
        frow!(&mut s, name, mhz.map(|m| model::fmt_mhz(*m)));
    }

    if !r.topology.clusters.is_empty() {
        section(&mut s, "Core clusters");
        for c in &r.topology.clusters {
            let mut line = match c.physical_cores {
                Some(n) => format!("{n} cores"),
                None => "cores not reported".to_string(),
            };
            if Some(c.logical_cores) != c.physical_cores {
                let _ = write!(line, " / {} threads", c.logical_cores);
            }
            if let Some(m) = c.max_mhz {
                let _ = write!(line, ", up to {}", model::fmt_mhz(m));
            }
            row(&mut s, &c.name, line);
        }
    }

    let cache_label = |c: &CacheLevel| match (c.level, c.kind) {
        (1, CacheKind::Data) => "L1 Data".to_string(),
        (1, CacheKind::Instruction) => "L1 Inst.".to_string(),
        (n, CacheKind::Unified) => format!("Level {n}"),
        (n, k) => format!("L{n} {}", k.label()),
    };
    section(&mut s, "Caches");
    if r.caches.is_empty() {
        row(&mut s, "", "not reported".into());
    } else if r.topology.clusters.iter().any(|c| !c.caches.is_empty()) {
        // Heterogeneous part: the same level differs per cluster, so an
        // unattributed list would show two conflicting "Level 2" rows.
        for cl in &r.topology.clusters {
            let _ = writeln!(s, "  [{}]", cl.name);
            for c in &cl.caches {
                row(&mut s, &format!("  {}", cache_label(c)), c.to_string());
            }
        }
    } else {
        for c in &r.caches {
            row(&mut s, &cache_label(c), c.to_string());
        }
    }

    section(&mut s, "Mainboard");
    row(&mut s, "Manufacturer", r.mainboard.manufacturer.display());
    row(&mut s, "Model", r.mainboard.model.display());
    row(&mut s, "Chipset", r.mainboard.chipset.display());
    row(&mut s, "BIOS Vendor", r.mainboard.bios_vendor.display());
    row(&mut s, "BIOS Version", r.mainboard.bios_version.display());
    row(&mut s, "BIOS Date", r.mainboard.bios_date.display());
    row(&mut s, "CPU Microcode", r.mainboard.cpu_microcode.display());

    section(&mut s, "Memory");
    row(&mut s, "Type", r.memory.kind.display());
    frow!(
        &mut s,
        "Size",
        r.memory.total_bytes.map(|b| model::fmt_bytes(*b))
    );
    row(&mut s, "Channels", r.memory.channels.display());
    row(
        &mut s,
        "DRAM Frequency",
        r.memory.dram_mhz.map(|m| model::fmt_mhz(*m)).display(),
    );
    row(&mut s, "CAS# Latency", r.memory.cas_latency.display());
    for m in &r.memory.modules {
        section(&mut s, &format!("Memory module: {}", m.slot));
        row(
            &mut s,
            "Size",
            m.size_bytes.map(|b| model::fmt_bytes(*b)).display(),
        );
        row(&mut s, "Manufacturer", m.manufacturer.display());
        row(&mut s, "Part Number", m.part_number.display());
        row(
            &mut s,
            "Rated",
            m.rated_mhz.map(|x| model::fmt_mhz(*x)).display(),
        );
    }

    for (i, g) in r.gpus.iter().enumerate() {
        section(&mut s, &format!("Graphics #{}", i + 1));
        row(&mut s, "Name", g.name.display());
        row(&mut s, "Vendor", g.vendor.display());
        row(&mut s, "Code Name", g.codename.display());
        row(&mut s, "Cores", g.cores.display());
        row(
            &mut s,
            "Memory",
            g.memory_bytes.map(|b| model::fmt_bytes(*b)).display(),
        );
        row(
            &mut s,
            "Core Clock",
            g.core_mhz.map(|m| model::fmt_mhz(*m)).display(),
        );
    }

    section(&mut s, "Host");
    row(&mut s, "OS", r.host.os_name.display());
    row(&mut s, "Version", r.host.os_version.display());
    row(&mut s, "Kernel", r.host.kernel.display());
    row(&mut s, "Architecture", r.host.arch.display());
    row(&mut s, "Elevated", r.host.elevated.display());

    if !r.notes.is_empty() {
        section(&mut s, "Notes");
        for n in &r.notes {
            let _ = writeln!(s, "  - {n}");
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_host_backend_produces_a_report() {
        let r = detect();
        // Whatever the platform, a report must come back and the text form must
        // render without panicking on any missing field.
        let t = text_report(&r);
        assert!(t.contains("Processor"));
        assert!(t.contains("Caches"));
        assert!(t.contains("Host"));
    }

    #[test]
    fn tabs_cover_cpuz_layout() {
        assert_eq!(Tab::ALL.len(), 8);
        assert_eq!(Tab::Cpu.title(), "CPU");
        assert_eq!(Tab::Spd.title(), "SPD");
    }
}
