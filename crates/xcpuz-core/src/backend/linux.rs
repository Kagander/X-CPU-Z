//! Linux backend.
//!
//! Linux publishes nearly everything CPU-Z shows through two filesystems, and
//! almost all of it without privileges. The division of labour here:
//!
//! * identity — CPUID on x86, MIDR_EL1 on AArch64 (the kernel emulates the EL0
//!   read, and also decodes it under `/sys/.../regs/identification/`),
//! * topology and caches — `/sys/devices/system/cpu/`, which is authoritative
//!   where CPUID is not: it reflects what the hypervisor actually exposed, and
//!   on hybrid parts it describes each core's own caches instead of core 0's,
//! * clocks — `cpufreq`, falling back to a measurement when the governor layer
//!   is absent, as it usually is inside a VM,
//! * firmware — DMI under `/sys/class/dmi/id/`, or the device tree on the many
//!   ARM boards that have no SMBIOS at all,
//! * graphics — DRM device nodes under `/sys/class/drm/`.
//!
//! Two things are deliberately *not* done. There is no PCI device-ID database,
//! so a GPU whose driver publishes no label is named by its hex ID rather than
//! by a guess. And raw SPD is never fabricated: per-module detail comes from
//! SMBIOS type 17 when the raw tables are readable, and is reported as needing
//! privilege when they are not.
//!
//! What is left in this file is only what genuinely needs Linux: CPUID leaf
//! 0x1A executed on a chosen CPU, the MIDR_EL1 instruction, the process's own
//! uid, an MSR, and a clock measurement. The reads and the decisions they feed
//! — which file answers which field, and what each failure to read it means —
//! live in [`crate::parse::linux`] behind [`p::Root`], which compiles
//! everywhere and so can be pointed at a fixture tree and tested on any host.

use crate::model::*;
use crate::parse::linux as p;
#[cfg(feature = "msr")]
use crate::parse::linux::ReadErr;
use crate::{arm, clockmeas, x86, Backend};

// ------------------------------------------------------------- hybrid topology

/// CPUID leaf 0x1A core type for one CPU, read on that CPU.
///
/// Leaf 0x1A is per-logical-processor, so the thread has to be where the answer
/// is wanted. The affinity change happens on a thread of its own: the caller's
/// affinity is the caller's business, and a backend must not quietly pin the
/// UI thread.
fn hybrid_core_type(cpu: u32) -> Option<u32> {
    if !x86::available() || x86::max_leaf() < 0x1A {
        return None;
    }
    // libc's Linux CPU_SET indexes a fixed-size bitmap without a bounds check,
    // so a CPU id this set cannot hold has to be refused here. Kernels built
    // with CONFIG_NR_CPUS above the bound do hand out such ids; losing the
    // core type for them costs a cluster breakdown, which `finish_groups`
    // then withholds rather than reporting short.
    const SET_BITS: usize = 8 * std::mem::size_of::<libc::cpu_set_t>();
    if !p::cpu_fits_in_set(cpu, SET_BITS) {
        return None;
    }
    std::thread::spawn(move || {
        // SAFETY: cpu_set_t is a plain array of unsigned integers, so an
        // all-zero value is a valid, empty set.
        let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
        // SAFETY: `cpu` is below SET_BITS, checked above, which is what makes
        // CPU_SET's unchecked index into the bitmap in range.
        unsafe { libc::CPU_SET(cpu as usize, &mut set) };
        // SAFETY: pid 0 means this thread; `set` lives across the call and the
        // size passed is exactly its size. The thread exits immediately after.
        let rc =
            unsafe { libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set) };
        if rc != 0 {
            return None;
        }
        let eax = x86::cpuid(0x1A, 0).eax;
        // eax[31:24] is the core type; zero means the leaf is not implemented
        // on this processor even though it enumerated.
        let ty = (eax >> 24) & 0xFF;
        if ty == 0 {
            None
        } else {
            Some(ty)
        }
    })
    .join()
    .ok()
    .flatten()
}

// ------------------------------------------------------------- ARM features

#[cfg(target_arch = "aarch64")]
fn cpu_features(blocks: &[Vec<(String, String)>]) -> arm::ArmFeatures {
    // std's detection reads AT_HWCAP/AT_HWCAP2 from the auxiliary vector, which
    // is the kernel's own statement of what this CPU implements.
    arm::ArmFeatures {
        // FEAT_SME detection is still unstable in std, so this one comes from
        // the HWCAP2 token the kernel prints instead of being left false.
        sme: p::cpuinfo_has_hwcap(blocks, "sme"),
        asimd: std::arch::is_aarch64_feature_detected!("neon"),
        fp16: std::arch::is_aarch64_feature_detected!("fp16"),
        aes: std::arch::is_aarch64_feature_detected!("aes"),
        sha1: std::arch::is_aarch64_feature_detected!("sha2"),
        sha2: std::arch::is_aarch64_feature_detected!("sha2"),
        sha3: std::arch::is_aarch64_feature_detected!("sha3"),
        sha512: std::arch::is_aarch64_feature_detected!("sha3"),
        crc32: std::arch::is_aarch64_feature_detected!("crc"),
        atomics: std::arch::is_aarch64_feature_detected!("lse"),
        dotprod: std::arch::is_aarch64_feature_detected!("dotprod"),
        i8mm: std::arch::is_aarch64_feature_detected!("i8mm"),
        bf16: std::arch::is_aarch64_feature_detected!("bf16"),
        sve: std::arch::is_aarch64_feature_detected!("sve"),
        sve2: std::arch::is_aarch64_feature_detected!("sve2"),
        pauth: std::arch::is_aarch64_feature_detected!("paca"),
        lse2: std::arch::is_aarch64_feature_detected!("lse2"),
        rdm: std::arch::is_aarch64_feature_detected!("rdm"),
        jscvt: std::arch::is_aarch64_feature_detected!("jsconv"),
        fcma: std::arch::is_aarch64_feature_detected!("fcma"),
        flagm: std::arch::is_aarch64_feature_detected!("flagm"),
        ssbs: std::arch::is_aarch64_feature_detected!("ssbs"),
    }
}

#[cfg(not(target_arch = "aarch64"))]
fn cpu_features(_blocks: &[Vec<(String, String)>]) -> arm::ArmFeatures {
    arm::ArmFeatures::default()
}

// ----------------------------------------------------------------- MSR (opt)

/// Core voltage from IA32_PERF_STATUS.
///
/// Bits 47:32 hold the current core VID in 1/8192 V units on Intel parts from
/// Core 2 onwards. The field is not architectural, so the result is range
/// checked and discarded rather than reported if it lands somewhere a CPU core
/// could not actually be running.
///
/// The device node is opened directly rather than through the backend's
/// filesystem root: it is a register window on this CPU, not a sysfs
/// attribute, and a stand-in root must not be able to answer with a voltage.
#[cfg(feature = "msr")]
fn msr_core_voltage() -> Result<f64, ReadErr> {
    use std::io::ErrorKind;
    use std::os::unix::fs::FileExt;
    const IA32_PERF_STATUS: u64 = 0x198;
    let f = match std::fs::File::open("/dev/cpu/0/msr") {
        Ok(f) => f,
        // The device node is created by the msr module, so ENOENT means nobody
        // loaded it — not that this platform has no MSR interface.
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return Err(ReadErr::NoDriver("the msr kernel module (modprobe msr)"))
        }
        Err(e) => return Err(ReadErr::from_io(&e)),
    };
    let mut b = [0u8; 8];
    f.read_exact_at(&mut b, IA32_PERF_STATUS)
        .map_err(|e| ReadErr::from_io(&e))?;
    let volts = ((u64::from_le_bytes(b) >> 32) & 0xFFFF) as f64 / 8192.0;
    if (0.2..=2.0).contains(&volts) {
        Ok(volts)
    } else {
        Err(ReadErr::Unusable)
    }
}

// ------------------------------------------------------------------- backend

pub struct LinuxBackend {
    root: p::Root,
    survey: p::CpuSurvey,
}

impl LinuxBackend {
    /// Read the running kernel's own `/sys` and `/proc`.
    pub fn new() -> Self {
        Self::with_root(p::Root::system())
    }

    /// Read a tree standing in for the root filesystem.
    ///
    /// For pointing the backend at a fixture; see [`p::Root`]. Only the
    /// filesystem half moves: CPUID and MIDR_EL1 still describe the CPU that
    /// is executing, and a report collected this way says in its notes where
    /// the files came from so the two halves cannot be confused.
    ///
    /// The per-CPU probes are dropped under a stand-in root, because they
    /// would answer about this machine's cpu *N* while every file came from
    /// somewhere else — a measured clock labelled as the fixture's, or a core
    /// type that groups the fixture's CPUs by the host's hybrid layout.
    pub fn with_root(root: p::Root) -> Self {
        let live = root.is_system();
        let core_type = move |c: u32| if live { hybrid_core_type(c) } else { None };
        let survey = p::CpuSurvey::take(&root, &core_type);
        LinuxBackend { root, survey }
    }

    fn live(&self) -> bool {
        self.root.is_system()
    }
}

impl Default for LinuxBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl Backend for LinuxBackend {
    fn name(&self) -> &'static str {
        "Linux (sysfs + procfs)"
    }

    fn collect(&self) -> SystemReport {
        let mut r = SystemReport::default();
        let on_arm = cfg!(target_arch = "aarch64");
        let blocks = self.root.cpuinfo();

        // ---- architectural identification
        //
        // First, because the filesystem pass fills several of these only when
        // the hardware decode left them blank.
        x86::fill(&mut r);
        if on_arm {
            // Prefer the instruction: the kernel emulates it and it describes
            // the core this thread is on. The sysfs decode is the fallback for
            // kernels that do not trap the access.
            let midr = arm::read_midr()
                .or_else(|| {
                    self.survey
                        .cpus
                        .first()
                        .copied()
                        .and_then(|c| self.root.sysfs_midr(c))
                })
                .or_else(|| p::midr_from_cpuinfo(&blocks));
            match midr {
                Some(raw) => {
                    let m = arm::Midr::decode(raw);
                    arm::fill_from_midr(&mut r, m);
                    if !r.cpu.name.is_known() {
                        // No part table entry: name it by what was read, not by
                        // a guess at the marketing name.
                        r.cpu.name = Field::hw(format!(
                            "{} part 0x{:03X}",
                            m.implementer_name(),
                            m.part_num
                        ));
                    }
                }
                None => {
                    r.note("MIDR_EL1 could not be read by instruction, sysfs or /proc/cpuinfo.");
                    r.cpu.vendor = Field::no_api();
                }
            }
            r.cpu.instructions = cpu_features(&blocks).to_list();
        }

        // ---- everything /sys and /proc report
        // SAFETY: geteuid has no preconditions and no side effects.
        let euid = unsafe { libc::geteuid() };
        let live = self.live();
        let core_type = move |c: u32| if live { hybrid_core_type(c) } else { None };
        let measure = move || {
            if live {
                clockmeas::measure_core_mhz()
            } else {
                None
            }
        };
        let probes = p::HostProbes {
            on_arm,
            root_user: euid == 0,
            core_type: &core_type,
            measure_mhz: &measure,
        };
        p::fill_from_root(&self.root, &mut r, &self.survey, &blocks, &probes);

        // ---- the clock decomposition, which is an architecture question
        if x86::available() {
            // x86::fill derives these from leaf 0x16 when it exists; otherwise
            // they come from MSR_PLATFORM_INFO, which needs CAP_SYS_RAWIO.
            if !r.clocks.multiplier.is_known() {
                r.clocks.multiplier = Field::needs_priv("MSR_PLATFORM_INFO via /dev/cpu/*/msr");
            }
            if !r.clocks.bus_mhz.is_known() {
                r.clocks.bus_mhz = Field::needs_priv("MSR_PLATFORM_INFO via /dev/cpu/*/msr");
            }
            if !r.clocks.rated_fsb_mhz.is_known() {
                r.clocks.rated_fsb_mhz = Field::not_reported();
            }
        } else if !on_arm {
            // This backend also compiles for riscv64, ppc64le, s390x and
            // armv7. None of them clocks a core as a ratio to a bus, and none
            // has an MSR space, so naming a privilege that would reveal one
            // would promise something no kernel could deliver.
            r.clocks.multiplier = Field::na();
            r.clocks.bus_mhz = Field::na();
            r.clocks.rated_fsb_mhz = Field::na();
        }
        if !r.clocks.base_mhz.is_known() {
            r.clocks.base_mhz = if x86::available() {
                Field::needs_priv("MSR_PLATFORM_INFO via /dev/cpu/*/msr")
            } else {
                // No other architecture publishes a guaranteed base frequency:
                // cpufreq's range is the whole statement the platform makes.
                Field::no_api()
            };
        }

        // ---- core voltage
        let is_intel = r
            .cpu
            .vendor
            .value()
            .map(|v| v.contains("GenuineIntel"))
            .unwrap_or(false);
        if on_arm {
            // AArch64 has no architectural voltage register and Linux exposes
            // no generic equivalent; a board's PMIC may, through hwmon, but
            // that is board-specific and not a CPU interface.
            r.clocks.core_voltage = Field::no_api();
        } else if !x86::available() {
            // IA32_PERF_STATUS is an x86 register. On the other architectures
            // the field is not gated behind a privilege, it does not exist.
            r.clocks.core_voltage = Field::na();
        } else {
            #[cfg(feature = "msr")]
            {
                r.clocks.core_voltage = if is_intel {
                    match msr_core_voltage() {
                        Ok(v) => Field::hw(v),
                        Err(e) => Field::Unknown(e.missing("/dev/cpu/0/msr (CAP_SYS_RAWIO)")),
                    }
                } else {
                    // AMD reports voltage through SVI telemetry, not
                    // IA32_PERF_STATUS; reading the wrong MSR would produce a
                    // number, which is the thing to avoid.
                    Field::no_api()
                };
            }
            #[cfg(not(feature = "msr"))]
            {
                let _ = is_intel;
                r.clocks.core_voltage =
                    Field::needs_priv("IA32_PERF_STATUS; build with the \"msr\" feature");
            }
        }

        r
    }

    fn refresh_clocks(&self, report: &mut SystemReport) {
        // The quick variant tracks the current P-state instead of chasing the
        // peak, which is what a refresh tick wants.
        let live = self.live();
        let measure = move || {
            if live {
                clockmeas::measure_core_mhz_quick()
            } else {
                None
            }
        };
        p::refresh_clocks_from_root(&self.root, report, &self.survey, &measure);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // What this kernel's own /sys and /proc say. The mapping from a file to a
    // field and from a failed read to a `Missing` reason is tested against
    // fixture trees in `crate::parse::linux`, which runs on any host; these
    // check that the live filesystems agree with it.

    #[test]
    fn enumeration_keeps_the_online_cpus_and_counts_the_rest() {
        let root = p::Root::system();
        let (present, online) = root.enumerate_cpus();
        assert!(!online.is_empty(), "the CPU running this test is online");
        assert!(online.len() <= present);
        // Package 0 and core 0 are ordinary values, so a machine always has at
        // least one physical core and never more than it has threads.
        if let Some(n) = root.physical_cores(&online) {
            assert!(n >= 1, "every machine has a physical core");
            assert!(n <= online.len() as u32);
        }
    }

    #[test]
    fn the_reference_cpu_caches_describe_themselves_consistently() {
        let b = LinuxBackend::new();
        let Some(cpu) = b.survey.reference_cpu(&b.root) else {
            return;
        };
        for c in b.root.caches_in_scope(cpu, &b.survey.cpus) {
            assert!(c.size_bytes > 0);
            assert!(c.instances >= 1, "a cache that exists has an instance");
            if let Some(shared) = c.shared_by {
                assert!(shared >= 1);
                assert!(
                    shared <= b.survey.cpus.len() as u32,
                    "no cache is shared by more CPUs than are online"
                );
            }
        }
    }

    #[test]
    fn collect_reports_the_host_and_never_leaves_a_silent_blank() {
        let b = LinuxBackend::new();
        let r = b.collect();
        assert!(r.host.kernel.is_known());
        assert!(r.host.arch.is_known());
        assert!(r.topology.logical_cores.is_known());
        assert!(r.memory.total_bytes.is_known());
        // Every clock field either has a value or says why it does not; the
        // default NotReported is never what a reader is left with for these.
        for f in [&r.clocks.core_mhz, &r.clocks.core_voltage] {
            assert_ne!(
                *f,
                Field::default(),
                "a clock field was left at its default"
            );
        }
        let text = crate::text_report(&r);
        assert!(text.contains("Processor"));
        // The system root is the shipped one, so nothing says otherwise.
        assert!(
            !r.notes.iter().any(|n| n.contains("resolved under")),
            "a report of the running system must not claim another root"
        );
    }

    #[test]
    fn refresh_only_touches_the_clocks() {
        let b = LinuxBackend::new();
        let mut r = b.collect();
        let before = r.cpu.clone();
        b.refresh_clocks(&mut r);
        assert_eq!(before, r.cpu);
    }
}
