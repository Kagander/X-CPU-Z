//! macOS backend.
//!
//! On Apple Silicon this is almost entirely `sysctl`. That is not a compromise:
//! EL0 cannot read MIDR_EL1 on macOS, there is no SMBIOS, and `sysctl` is the
//! documented interface for exactly the facts CPU-Z's CPU and Caches tabs show.
//! `hw.nperflevels` and the `hw.perflevelN.*` tree describe heterogeneous cores
//! properly, which is better than anything an x86-shaped model could express.
//!
//! On Intel Macs CPUID is used for identification and `sysctl` supplies the
//! topology and firmware parts, so both architectures go down one path.
//!
//! What macOS does not offer any interface for, at any privilege level short of
//! a kernel extension: x86 MSR reads, PCI configuration space, SMBus, and SPD.
//! Those fields are reported as needing a driver rather than left blank.

use crate::model::*;
use crate::{arm, clockmeas, x86, Backend};
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_void};

// ----------------------------------------------------------------- sysctl

fn sysctl_raw(name: &str) -> Option<Vec<u8>> {
    let cname = CString::new(name).ok()?;
    let mut len: libc::size_t = 0;
    // SAFETY: a null output pointer asks only for the size, which is the
    // documented way to probe a sysctl. `cname` is a valid NUL-terminated C
    // string that outlives the call.
    let rc = unsafe {
        libc::sysctlbyname(
            cname.as_ptr(),
            std::ptr::null_mut(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || len == 0 {
        return None;
    }
    let mut buf = vec![0u8; len];
    // SAFETY: `buf` has exactly `len` bytes, which is the size the kernel just
    // reported for this name.
    let rc = unsafe {
        libc::sysctlbyname(
            cname.as_ptr(),
            buf.as_mut_ptr() as *mut c_void,
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        return None;
    }
    buf.truncate(len);
    Some(buf)
}

fn sysctl_string(name: &str) -> Option<String> {
    let b = sysctl_raw(name)?;
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    let s = String::from_utf8_lossy(&b[..end]).trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

/// Integer sysctls are 4 or 8 bytes depending on the name, so accept both.
fn sysctl_u64(name: &str) -> Option<u64> {
    let b = sysctl_raw(name)?;
    match b.len() {
        8 => Some(u64::from_le_bytes(b[..8].try_into().ok()?)),
        4 => Some(u32::from_le_bytes(b[..4].try_into().ok()?) as u64),
        2 => Some(u16::from_le_bytes(b[..2].try_into().ok()?) as u64),
        1 => Some(b[0] as u64),
        _ => None,
    }
}

fn sysctl_bool(name: &str) -> bool {
    sysctl_u64(name).unwrap_or(0) != 0
}

// ------------------------------------------------------------------ IOKit
//
// Enough of IOKit and CoreFoundation to read device-tree properties. Used for
// the GPU, where `sysctl` has nothing. Everything here fails soft: a missing
// service or property leaves the field unavailable rather than erroring out.

type IoObject = u32;
type CfTypeRef = *const c_void;

#[link(name = "IOKit", kind = "framework")]
extern "C" {
    fn IOServiceMatching(name: *const c_char) -> *mut c_void;
    fn IOServiceGetMatchingServices(
        main_port: libc::mach_port_t,
        matching: *mut c_void,
        existing: *mut IoObject,
    ) -> c_int;
    fn IOIteratorNext(iterator: IoObject) -> IoObject;
    fn IOObjectRelease(object: IoObject) -> c_int;
    fn IORegistryEntryCreateCFProperty(
        entry: IoObject,
        key: CfTypeRef,
        allocator: CfTypeRef,
        options: u32,
    ) -> CfTypeRef;
    fn IORegistryEntryGetName(entry: IoObject, name: *mut c_char) -> c_int;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFStringCreateWithCString(alloc: CfTypeRef, s: *const c_char, encoding: u32) -> CfTypeRef;
    fn CFRelease(cf: CfTypeRef);
    fn CFGetTypeID(cf: CfTypeRef) -> usize;
    fn CFNumberGetTypeID() -> usize;
    fn CFDataGetTypeID() -> usize;
    fn CFStringGetTypeID() -> usize;
    fn CFNumberGetValue(number: CfTypeRef, the_type: c_int, value_ptr: *mut c_void) -> bool;
    fn CFDataGetBytePtr(data: CfTypeRef) -> *const u8;
    fn CFDataGetLength(data: CfTypeRef) -> isize;
    fn CFStringGetCString(s: CfTypeRef, buf: *mut c_char, size: isize, encoding: u32) -> bool;
}

const KCF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
const KCF_NUMBER_SINT64_TYPE: c_int = 4;

struct CfString(CfTypeRef);

impl CfString {
    fn new(s: &str) -> Option<Self> {
        let c = CString::new(s).ok()?;
        // SAFETY: `c` is a valid NUL-terminated string living across the call;
        // the returned reference is owned by us and released in `Drop`.
        let r = unsafe {
            CFStringCreateWithCString(std::ptr::null(), c.as_ptr(), KCF_STRING_ENCODING_UTF8)
        };
        if r.is_null() {
            None
        } else {
            Some(CfString(r))
        }
    }
}

impl Drop for CfString {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: created by CFStringCreateWithCString, released once.
            unsafe { CFRelease(self.0) }
        }
    }
}

/// Decode a device-tree property. The device tree stores most values as raw
/// bytes (CFData), but IOKit drivers publish CFNumber and CFString too.
fn cf_to_u64(v: CfTypeRef) -> Option<u64> {
    if v.is_null() {
        return None;
    }
    // SAFETY: `v` is a live CF object from IORegistryEntryCreateCFProperty.
    unsafe {
        let id = CFGetTypeID(v);
        if id == CFNumberGetTypeID() {
            let mut out: i64 = 0;
            if CFNumberGetValue(
                v,
                KCF_NUMBER_SINT64_TYPE,
                &mut out as *mut i64 as *mut c_void,
            ) {
                return Some(out as u64);
            }
        } else if id == CFDataGetTypeID() {
            let len = CFDataGetLength(v);
            let p = CFDataGetBytePtr(v);
            if !p.is_null() && (1..=8).contains(&len) {
                let mut b = [0u8; 8];
                std::ptr::copy_nonoverlapping(p, b.as_mut_ptr(), len as usize);
                return Some(u64::from_le_bytes(b));
            }
        }
    }
    None
}

fn cf_to_string(v: CfTypeRef) -> Option<String> {
    if v.is_null() {
        return None;
    }
    // SAFETY: `v` is a live CF object; both branches bound their writes to the
    // local buffer size.
    unsafe {
        let id = CFGetTypeID(v);
        if id == CFStringGetTypeID() {
            let mut buf = [0i8; 256];
            if CFStringGetCString(
                v,
                buf.as_mut_ptr() as *mut c_char,
                buf.len() as isize,
                KCF_STRING_ENCODING_UTF8,
            ) {
                return Some(
                    CStr::from_ptr(buf.as_ptr() as *const c_char)
                        .to_string_lossy()
                        .trim()
                        .to_string(),
                );
            }
        } else if id == CFDataGetTypeID() {
            // Device-tree strings are NUL-terminated byte blobs.
            let len = CFDataGetLength(v);
            let p = CFDataGetBytePtr(v);
            if !p.is_null() && len > 0 {
                let bytes = std::slice::from_raw_parts(p, len as usize);
                let end = bytes.iter().position(|&c| c == 0).unwrap_or(bytes.len());
                let s = String::from_utf8_lossy(&bytes[..end]).trim().to_string();
                if !s.is_empty() {
                    return Some(s);
                }
            }
        }
    }
    None
}

/// Read one property from the first service matching `class_name`.
fn ioreg_property(class_name: &str, key: &str) -> Option<CfTypeRef> {
    let cls = CString::new(class_name).ok()?;
    let cfkey = CfString::new(key)?;
    // SAFETY: IOServiceGetMatchingServices consumes the matching dictionary.
    // The iterator and each entry are released before returning.
    unsafe {
        let matching = IOServiceMatching(cls.as_ptr());
        if matching.is_null() {
            return None;
        }
        let mut iter: IoObject = 0;
        if IOServiceGetMatchingServices(0, matching, &mut iter) != 0 {
            return None;
        }
        let mut found = None;
        loop {
            let entry = IOIteratorNext(iter);
            if entry == 0 {
                break;
            }
            let prop = IORegistryEntryCreateCFProperty(entry, cfkey.0, std::ptr::null(), 0);
            IOObjectRelease(entry);
            if !prop.is_null() {
                found = Some(prop);
                break;
            }
        }
        IOObjectRelease(iter);
        found
    }
}

fn ioreg_u64(class_name: &str, key: &str) -> Option<u64> {
    let p = ioreg_property(class_name, key)?;
    let v = cf_to_u64(p);
    // SAFETY: we own the property reference returned above.
    unsafe { CFRelease(p) };
    v
}

/// Raw bytes of a device-tree property, for the blob-valued ones.
fn ioreg_bytes(class_name: &str, key: &str) -> Option<Vec<u8>> {
    let p = ioreg_property(class_name, key)?;
    // SAFETY: `p` is a live CF object we own; released before returning.
    let out = unsafe {
        let v = if CFGetTypeID(p) == CFDataGetTypeID() {
            let len = CFDataGetLength(p);
            let ptr = CFDataGetBytePtr(p);
            if ptr.is_null() || len <= 0 {
                None
            } else {
                Some(std::slice::from_raw_parts(ptr, len as usize).to_vec())
            }
        } else {
            None
        };
        CFRelease(p);
        v
    };
    out
}

/// Classes that have carried the `voltage-states*` properties. The tables hang
/// off the power-manager node, which is an `AppleARMIODevice` (`pmgr@...`) on
/// current Apple Silicon; the platform-expert class is kept as a fallback for
/// generations that published them there.
const PMGR_CLASSES: [&str; 2] = ["AppleARMIODevice", "IOPlatformDevice"];

/// Raw bytes of a DVFS table, from whichever class exposes it.
fn dvfs_bytes(key: &str) -> Option<Vec<u8>> {
    PMGR_CLASSES.iter().find_map(|c| ioreg_bytes(c, key))
}

/// Highest frequency in an Apple `voltage-states` DVFS table.
///
/// Each entry is a pair of 32-bit words. For the GPU and ANE tables the first
/// word is a frequency in Hz; for the CPU tables it is an undocumented period
/// value that decreases as voltage rises, so this returns `None` rather than
/// inventing a scale factor for it. The plausibility window is what tells the
/// two encodings apart.
fn dvfs_max_mhz(key: &str) -> Option<f64> {
    let b = dvfs_bytes(key)?;
    if b.len() < 8 {
        return None;
    }
    let mut best = 0.0f64;
    let mut monotonic_down = true;
    let mut prev = u32::MAX;
    for ch in b.as_chunks::<8>().0 {
        let hz = u32::from_le_bytes(ch[0..4].try_into().ok()?);
        if hz == 0 {
            continue;
        }
        if hz > prev {
            monotonic_down = false;
        }
        prev = hz;
        let mhz = hz as f64 / 1e6;
        if mhz > best {
            best = mhz;
        }
    }
    // A period-encoded table counts down as voltage rises and yields absurd
    // "frequencies"; a real frequency table counts up and lands in range.
    if monotonic_down || !(50.0..=10_000.0).contains(&best) {
        return None;
    }
    Some(best)
}

fn ioreg_string(class_name: &str, key: &str) -> Option<String> {
    let p = ioreg_property(class_name, key)?;
    let v = cf_to_string(p);
    // SAFETY: we own the property reference returned above.
    unsafe { CFRelease(p) };
    v
}

/// Name of the first service of a class, e.g. the GPU's device-tree node name.
fn ioreg_entry_name(class_name: &str) -> Option<String> {
    let cls = CString::new(class_name).ok()?;
    // SAFETY: as `ioreg_property`; the iterator and entry are released.
    unsafe {
        let matching = IOServiceMatching(cls.as_ptr());
        if matching.is_null() {
            return None;
        }
        let mut iter: IoObject = 0;
        if IOServiceGetMatchingServices(0, matching, &mut iter) != 0 {
            return None;
        }
        let mut out = None;
        let entry = IOIteratorNext(iter);
        if entry != 0 {
            let mut buf = [0i8; 128];
            if IORegistryEntryGetName(entry, buf.as_mut_ptr() as *mut c_char) == 0 {
                let s = CStr::from_ptr(buf.as_ptr() as *const c_char)
                    .to_string_lossy()
                    .trim()
                    .to_string();
                if !s.is_empty() {
                    out = Some(s);
                }
            }
            IOObjectRelease(entry);
        }
        IOObjectRelease(iter);
        out
    }
}

// ------------------------------------------------------------ QoS steering
//
// macOS exposes no thread affinity on Apple Silicon, but the QoS class does
// steer placement: USER_INTERACTIVE work runs on performance cores and
// BACKGROUND work is confined to efficiency cores. That is enough to measure
// each cluster's clock, which is otherwise unobtainable.

const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;
const QOS_CLASS_BACKGROUND: u32 = 0x09;

extern "C" {
    fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: c_int) -> c_int;
}

/// Measure the core clock on a fresh thread pinned to a QoS class, so the
/// change cannot leak into the caller's thread.
fn measure_at_qos(qos: u32) -> Option<f64> {
    std::thread::spawn(move || {
        // SAFETY: documented libSystem call; it only alters this thread's QoS
        // and the thread exits immediately afterwards.
        unsafe { pthread_set_qos_class_self_np(qos, 0) };
        clockmeas::measure_core_mhz()
    })
    .join()
    .ok()
    .flatten()
}

/// As `measure_at_qos`, with the cheaper sampling used on a refresh tick.
fn measure_at_qos_quick(qos: u32) -> Option<f64> {
    std::thread::spawn(move || {
        // SAFETY: as `measure_at_qos`.
        unsafe { pthread_set_qos_class_self_np(qos, 0) };
        clockmeas::measure_core_mhz_quick()
    })
    .join()
    .ok()
    .flatten()
}

/// Name of the cluster a QoS class steers to, matched against the
/// `hw.perflevelN.name` values macOS reports.
fn cluster_for_qos(clusters: &[CoreCluster], qos: u32) -> Option<usize> {
    if clusters.is_empty() {
        return None;
    }
    // perflevel0 is the fastest level, and the last is the slowest.
    Some(if qos == QOS_CLASS_BACKGROUND {
        clusters.len() - 1
    } else {
        0
    })
}

// ----------------------------------------------------------------- backend

pub struct MacosBackend;

impl MacosBackend {
    pub fn new() -> Self {
        MacosBackend
    }
}

impl Default for MacosBackend {
    fn default() -> Self {
        Self::new()
    }
}

/// Apple Silicon reports cache sizes per performance level, so build the cache
/// list from `hw.perflevelN.*` and attribute each entry to its cluster.
fn perflevel_caches(level: u32, cores: u32, line: u32) -> Vec<CacheLevel> {
    let g = |k: &str| sysctl_u64(&format!("hw.perflevel{level}.{k}"));
    let mut out = Vec::new();
    let shared_l2 = g("cpusperl2").unwrap_or(1).max(1) as u32;

    if let Some(sz) = g("l1icachesize").filter(|&v| v > 0) {
        out.push(CacheLevel {
            level: 1,
            kind: CacheKind::Instruction,
            size_bytes: sz,
            instances: cores.max(1),
            ways: None,
            line_bytes: Some(line),
            sets: None,
            shared_by: Some(1),
        });
    }
    if let Some(sz) = g("l1dcachesize").filter(|&v| v > 0) {
        out.push(CacheLevel {
            level: 1,
            kind: CacheKind::Data,
            size_bytes: sz,
            instances: cores.max(1),
            ways: None,
            line_bytes: Some(line),
            sets: None,
            shared_by: Some(1),
        });
    }
    if let Some(sz) = g("l2cachesize").filter(|&v| v > 0) {
        let instances = (cores.max(1) / shared_l2).max(1);
        out.push(CacheLevel {
            level: 2,
            kind: CacheKind::Unified,
            size_bytes: sz,
            instances,
            ways: None,
            line_bytes: Some(line),
            sets: None,
            shared_by: Some(shared_l2),
        });
    }
    out
}

fn apple_features() -> arm::ArmFeatures {
    let o = |n: &str| sysctl_bool(&format!("hw.optional.{n}"));
    arm::ArmFeatures {
        asimd: o("neon") || o("AdvSIMD") || o("arm.FEAT_AdvSIMD"),
        fp16: o("arm.FEAT_FP16"),
        aes: o("arm.FEAT_AES"),
        sha1: o("arm.FEAT_SHA1"),
        sha2: o("arm.FEAT_SHA256"),
        sha3: o("arm.FEAT_SHA3"),
        sha512: o("arm.FEAT_SHA512"),
        crc32: o("armv8_crc32") || o("arm.FEAT_CRC32"),
        atomics: o("armv8_1_atomics") || o("arm.FEAT_LSE"),
        lse2: o("arm.FEAT_LSE2"),
        rdm: o("arm.FEAT_RDM"),
        dotprod: o("arm.FEAT_DotProd"),
        i8mm: o("arm.FEAT_I8MM"),
        bf16: o("arm.FEAT_BF16"),
        sve: o("arm.FEAT_SVE"),
        sve2: false,
        sme: o("arm.FEAT_SME"),
        pauth: o("arm.FEAT_PAuth"),
        jscvt: o("arm.FEAT_JSCVT"),
        fcma: o("arm.FEAT_FCMA"),
        flagm: o("arm.FEAT_FlagM"),
        ssbs: o("arm.FEAT_SSBS"),
    }
}

impl Backend for MacosBackend {
    fn name(&self) -> &'static str {
        "macOS (sysctl + IOKit)"
    }

    fn collect(&self) -> SystemReport {
        let mut r = SystemReport::default();
        let on_arm = cfg!(target_arch = "aarch64");
        // Set when a QoS-steered cluster measurement had to be discarded; read
        // again further down, where the per-cluster fields are filled in.
        let mut eff_migrated = false;

        // ---- host
        r.host.os_name = Field::os("macOS".to_string());
        r.host.os_version = Field::from_opt(
            sysctl_string("kern.osproductversion"),
            Source::OperatingSystem,
            Missing::NotReported,
        );
        r.host.kernel = Field::from_opt(
            sysctl_string("kern.osrelease").map(|v| format!("Darwin {v}")),
            Source::OperatingSystem,
            Missing::NotReported,
        );
        r.host.arch = Field::os(std::env::consts::ARCH.to_string());
        r.host.hostname = Field::from_opt(
            sysctl_string("kern.hostname"),
            Source::OperatingSystem,
            Missing::NotReported,
        );
        // SAFETY: geteuid has no preconditions and no side effects.
        r.host.elevated = Field::os(unsafe { libc::geteuid() } == 0);

        // ---- architectural identification
        x86::fill(&mut r);
        if on_arm {
            // EL0 cannot read MIDR_EL1 here, so mark the x86-shaped fields
            // inapplicable without pretending to have a MIDR.
            arm::fill_from_midr(&mut r, arm::Midr::decode(0x6100_0000));
            r.cpu.vendor = Field::os("Apple".to_string());
            r.cpu.revision = Field::Unknown(Missing::NoPlatformApi);
            r.cpu.instructions = apple_features().to_list();
            r.note("MIDR_EL1 is not readable from userspace on macOS; identification uses sysctl.");
        }

        if let Some(brand) = sysctl_string("machdep.cpu.brand_string") {
            r.cpu.name = Field::os(brand);
        }
        if on_arm {
            // The SoC name is the codename people use for Apple parts.
            if let Some(n) = r.cpu.name.value().cloned() {
                r.cpu.codename = Field::os(n);
            }
            r.cpu.package = Field::os("SoC (soldered)".to_string());
        }
        if let Some(m) = sysctl_string("hw.model") {
            r.mainboard.model = Field::os(m);
        }

        // ---- topology
        let logical = sysctl_u64("hw.logicalcpu").unwrap_or(0) as u32;
        let physical = sysctl_u64("hw.physicalcpu").unwrap_or(0) as u32;
        if physical > 0 {
            r.topology.physical_cores = Field::os(physical);
        }
        if logical > 0 {
            r.topology.logical_cores = Field::os(logical);
        }

        let line = sysctl_u64("hw.cachelinesize").unwrap_or(64) as u32;
        let nlevels = sysctl_u64("hw.nperflevels").unwrap_or(0) as u32;
        if nlevels > 1 {
            let mut caches = Vec::new();
            for lv in 0..nlevels {
                let name = sysctl_string(&format!("hw.perflevel{lv}.name"))
                    .unwrap_or_else(|| format!("level {lv}"));
                let pc = sysctl_u64(&format!("hw.perflevel{lv}.physicalcpu")).unwrap_or(0) as u32;
                let lc =
                    sysctl_u64(&format!("hw.perflevel{lv}.logicalcpu")).unwrap_or(pc as u64) as u32;
                let cl = perflevel_caches(lv, pc, line);
                caches.extend(cl.clone());
                r.topology.clusters.push(CoreCluster {
                    name,
                    physical_cores: Some(pc),
                    logical_cores: lc,
                    max_mhz: None,
                    caches: cl,
                });
            }
            r.caches = caches;
        } else if r.caches.is_empty() {
            // Homogeneous, or an Intel Mac where CPUID already filled caches.
            let mut caches = Vec::new();
            for (key, lvl, kind) in [
                ("hw.l1icachesize", 1u8, CacheKind::Instruction),
                ("hw.l1dcachesize", 1, CacheKind::Data),
                ("hw.l2cachesize", 2, CacheKind::Unified),
                ("hw.l3cachesize", 3, CacheKind::Unified),
            ] {
                if let Some(sz) = sysctl_u64(key).filter(|&v| v > 0) {
                    caches.push(CacheLevel {
                        level: lvl,
                        kind,
                        size_bytes: sz,
                        instances: if lvl == 1 { physical.max(1) } else { 1 },
                        ways: None,
                        line_bytes: Some(line),
                        sets: None,
                        shared_by: None,
                    });
                }
            }
            r.caches = caches;
        }

        // ---- clocks
        // Apple Silicon publishes no current-frequency interface; the nominal
        // frequency sysctls that existed on Intel are absent. Say so rather
        // than reporting a timed loop as if it were the hardware's own figure.
        if let Some(hz) = sysctl_u64("hw.cpufrequency").filter(|&v| v > 0) {
            r.clocks.core_mhz = Field::os(hz as f64 / 1e6);
        } else if on_arm {
            // No frequency sysctl exists here and the CPU DVFS tables are
            // period-encoded, so measure instead and label it as measured.
            // QoS steers placement but does not pin: under a sustained load on
            // an otherwise idle machine, macOS will migrate a BACKGROUND thread
            // onto a performance core. So the efficiency cluster is sampled with
            // the short run, which is less likely to be migrated, and the result
            // is rejected if it comes back indistinguishable from the
            // performance figure — that means the steering did not hold, and a
            // P-core clock labelled "Efficiency" would simply be wrong.
            let perf = measure_at_qos(QOS_CLASS_USER_INTERACTIVE);
            let eff_raw = measure_at_qos_quick(QOS_CLASS_BACKGROUND);
            let eff = match (perf, eff_raw) {
                (Some(p), Some(e)) if e > p * 0.9 => None,
                (_, e) => e,
            };
            eff_migrated = eff_raw.is_some() && eff.is_none();
            if let Some(mhz) = perf {
                r.clocks.core_mhz = Field::measured(mhz);
                r.clocks.max_mhz = Field::measured(mhz);
            } else if let Some(mhz) = eff {
                r.clocks.core_mhz = Field::measured(mhz);
            } else {
                r.clocks.core_mhz = Field::Unknown(Missing::NoPlatformApi);
            }
            if perf.is_some() || eff.is_some() {
                r.note("Core clocks are measured with a dependent-instruction chain, steered per cluster by thread QoS class: macOS on Apple Silicon publishes no frequency interface.");
            }
            if eff_migrated {
                r.note(
                    "No efficiency-cluster clock: macOS exposes no per-cluster frequency \
                     interface, and the QoS class that is supposed to steer a thread to the \
                     efficiency cores is advisory — sustained CPU-bound work is scheduled on \
                     the performance cores anyway, even with those cores already busy. The \
                     sample that came back was a performance-core clock, so it was discarded \
                     rather than labelled as the efficiency cluster's.",
                );
            }
            for (qos, value) in [
                (QOS_CLASS_USER_INTERACTIVE, perf),
                (QOS_CLASS_BACKGROUND, eff),
            ] {
                if let (Some(idx), Some(mhz)) = (cluster_for_qos(&r.topology.clusters, qos), value)
                {
                    if let Some(c) = r.topology.clusters.get_mut(idx) {
                        c.max_mhz = Some(mhz);
                    }
                }
            }
        }
        if let Some(hz) = sysctl_u64("hw.cpufrequency_max").filter(|&v| v > 0) {
            r.clocks.max_mhz = Field::os(hz as f64 / 1e6);
        }
        if let Some(hz) = sysctl_u64("hw.busfrequency").filter(|&v| v > 0) {
            r.clocks.bus_mhz = Field::os(hz as f64 / 1e6);
        }
        if on_arm {
            r.clocks.core_voltage = Field::Unknown(Missing::NoPlatformApi);
            for c in &r.topology.clusters {
                r.clocks.per_cluster_mhz.push((
                    c.name.clone(),
                    match c.max_mhz {
                        Some(mhz) => Field::measured(mhz),
                        // Not an error in this run: there is no interface for
                        // it and the one technique that could approximate it
                        // does not work on this OS. See the note.
                        None if eff_migrated => Field::no_api(),
                        None => Field::Unknown(Missing::NoPlatformApi),
                    },
                ));
            }
            if let Some(n) = dvfs_bytes("voltage-states5").map(|b| b.len() / 8) {
                r.note(format!(
                    "P-core DVFS table has {n} states (period-encoded, so not converted to MHz)."
                ));
            }
            if let Some(n) = dvfs_bytes("voltage-states1").map(|b| b.len() / 8) {
                r.note(format!("E-core DVFS table has {n} states."));
            }
        } else {
            r.clocks.core_voltage = Field::needs_driver("MSR access needs a kernel extension");
        }

        // ---- mainboard and firmware
        r.mainboard.manufacturer = Field::os("Apple Inc.".to_string());
        if let Some(n) = ioreg_string("IOPlatformExpertDevice", "model") {
            r.mainboard.model = Field::fw(n);
        }
        r.mainboard.serial = Field::from_opt(
            ioreg_string("IOPlatformExpertDevice", "IOPlatformSerialNumber"),
            Source::Firmware,
            Missing::NotReported,
        );
        r.mainboard.uuid = Field::from_opt(
            ioreg_string("IOPlatformExpertDevice", "IOPlatformUUID"),
            Source::Firmware,
            Missing::NotReported,
        );
        if on_arm {
            r.mainboard.bios_vendor = Field::fw("Apple (iBoot)".to_string());
            r.mainboard.bios_version = Field::from_opt(
                sysctl_string("machdep.cpu.brand_string")
                    .and(sysctl_string("kern.version"))
                    .and_then(|_| ioreg_string("IOPlatformExpertDevice", "target-type")),
                Source::Firmware,
                Missing::NotReported,
            );
            r.mainboard.chipset = r.cpu.name.clone();
            r.mainboard.southbridge = Field::na();
            r.mainboard.lpcio = Field::na();
            r.mainboard.cpu_microcode = Field::na();
        } else {
            r.mainboard.bios_vendor = Field::fw("Apple (EFI)".to_string());
            r.mainboard.chipset = Field::no_api();
            r.mainboard.southbridge = Field::no_api();
            r.mainboard.lpcio = Field::needs_driver("LPC I/O needs port access");
            r.mainboard.cpu_microcode = Field::needs_driver("microcode revision needs MSR access");
        }

        // ---- memory
        if let Some(b) = sysctl_u64("hw.memsize") {
            r.memory.total_bytes = Field::os(b);
        }
        if on_arm {
            // Just the type, as CPU-Z's Type box holds ("DDR4", "LPDDR5").
            // The on-package detail is in the notes; spelled out here it
            // overruns the box, and a truncated type reads as a wrong type.
            r.memory.kind = Field::os("LPDDR".to_string());
            // No SPD bus and no sockets: these are absent, not merely unread.
            for f in [
                &mut r.memory.cas_latency,
                &mut r.memory.trcd,
                &mut r.memory.trp,
                &mut r.memory.tras,
                &mut r.memory.trc,
            ] {
                *f = Field::na();
            }
            r.memory.channels = Field::Unknown(Missing::NotReported);
            r.memory.dram_mhz = Field::Unknown(Missing::NoPlatformApi);
            r.note("Memory is on-package: there is no SPD EEPROM or SMBus to read, so the SPD tab is empty by construction.");
        } else {
            for f in [
                &mut r.memory.cas_latency,
                &mut r.memory.trcd,
                &mut r.memory.trp,
                &mut r.memory.tras,
                &mut r.memory.trc,
                &mut r.memory.dram_mhz,
            ] {
                *f = Field::needs_driver("SPD/SMBus needs a kernel extension");
            }
        }

        // ---- graphics
        let mut gpu = Gpu::default();
        let node = ioreg_entry_name("IOGPU").or_else(|| ioreg_entry_name("AGXAccelerator"));
        if on_arm {
            gpu.vendor = Field::os("Apple".to_string());
            gpu.name = Field::from_opt(
                r.cpu.name.value().map(|n| format!("{n} GPU")),
                Source::OperatingSystem,
                Missing::NotReported,
            );
            gpu.codename = Field::from_opt(node, Source::Firmware, Missing::NotReported);
            gpu.cores = Field::from_opt(
                ioreg_u64("IOGPU", "gpu-core-count")
                    .or_else(|| ioreg_u64("AGXAccelerator", "gpu-core-count"))
                    .map(|v| v as u32),
                Source::Firmware,
                Missing::NotReported,
            );
            // Unified memory: the GPU's pool is system RAM.
            gpu.memory_bytes = r.memory.total_bytes.clone();
            gpu.memory_kind = Field::os("Unified (LPDDR)".to_string());
            gpu.bus_width_bits = Field::Unknown(Missing::NotReported);
            gpu.rops_tmus = Field::na();
            // The GPU table is frequency-encoded, unlike the CPU ones.
            gpu.core_mhz = match dvfs_max_mhz("voltage-states9") {
                Some(mhz) => Field::fw(mhz),
                None => Field::Unknown(Missing::NoPlatformApi),
            };
            gpu.shader_mhz = gpu.core_mhz.clone();
        } else {
            gpu.name = Field::from_opt(node, Source::OperatingSystem, Missing::NotReported);
            gpu.vendor = Field::Unknown(Missing::NotReported);
        }
        if gpu.name.is_known() || gpu.cores.is_known() {
            r.gpus.push(gpu);
        }

        r
    }

    fn refresh_clocks(&self, report: &mut SystemReport) {
        if let Some(hz) = sysctl_u64("hw.cpufrequency").filter(|&v| v > 0) {
            report.clocks.core_mhz = Field::os(hz as f64 / 1e6);
            return;
        }
        if !cfg!(target_arch = "aarch64") {
            return;
        }
        // Re-measure the performance cluster only: that is the figure the UI
        // shows as Core Speed, and two measurements per refresh would be a
        // noticeable load of its own.
        let Some(mhz) = measure_at_qos_quick(QOS_CLASS_USER_INTERACTIVE) else {
            // The measurement was too noisy to stand behind. Leaving the
            // previous reading in place would let a figure from seconds ago go
            // on reading as the current clock, which is the one thing a live
            // field must not do — so the absence is written out instead.
            let why =
                Missing::Error("the frequency measurement was too noisy to report".to_string());
            report.clocks.core_mhz = Field::Unknown(why.clone());
            if let Some(slot) = report.clocks.per_cluster_mhz.first_mut() {
                slot.1 = Field::Unknown(why);
            }
            return;
        };
        {
            report.clocks.core_mhz = Field::measured(mhz);
            if let Some(slot) = report.clocks.per_cluster_mhz.first_mut() {
                slot.1 = Field::measured(mhz);
            }
            // The ceiling here is the highest clock ever observed, not a rated
            // figure read from the part, so a later sample that beats it raises
            // it. Leaving it alone would show a maximum below the current
            // speed, which is self-contradictory on its face.
            let raise = match report.clocks.max_mhz {
                Field::Known(prev, Source::Measured) => mhz > prev,
                Field::Known(..) => false,
                Field::Unknown(_) => true,
            };
            if raise {
                report.clocks.max_mhz = Field::measured(mhz);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sysctl_reads_a_known_name() {
        assert!(sysctl_u64("hw.ncpu").unwrap_or(0) >= 1);
        assert!(sysctl_string("kern.ostype").is_some());
    }

    #[test]
    fn a_missing_sysctl_is_none_not_a_panic() {
        assert!(sysctl_u64("hw.definitely.not.a.real.sysctl").is_none());
        assert!(sysctl_string("kern.nope.nope").is_none());
    }

    #[test]
    fn collect_fills_the_core_facts() {
        let r = MacosBackend::new().collect();
        assert!(r.cpu.name.is_known(), "brand string should be readable");
        assert!(r.topology.logical_cores.is_known());
        assert!(r.memory.total_bytes.is_known());
        assert!(!r.caches.is_empty(), "sysctl should yield cache sizes");
        assert!(r.host.os_version.is_known());
    }

    #[test]
    fn heterogeneous_parts_get_a_cluster_breakdown() {
        let r = MacosBackend::new().collect();
        if sysctl_u64("hw.nperflevels").unwrap_or(1) > 1 {
            assert!(!r.topology.clusters.is_empty());
            let sum: u32 = r
                .topology
                .clusters
                .iter()
                .filter_map(|c| c.physical_cores)
                .sum();
            assert_eq!(Some(&sum), r.topology.physical_cores.value());
        }
    }

    #[test]
    fn the_gpu_dvfs_table_is_read_and_the_cpu_ones_are_refused() {
        if !cfg!(target_arch = "aarch64") {
            return;
        }
        // The GPU table is frequency-encoded and rises with voltage, so it
        // converts. The CPU tables are period-encoded and fall, which the
        // monotonicity check rejects rather than scaling by a made-up factor.
        if dvfs_bytes("voltage-states9").is_some() {
            let gpu = dvfs_max_mhz("voltage-states9");
            assert!(gpu.is_some(), "the GPU table should convert to MHz");
            let mhz = gpu.unwrap();
            assert!(
                (50.0..=10_000.0).contains(&mhz),
                "implausible GPU clock {mhz}"
            );
        }
        if dvfs_bytes("voltage-states5").is_some() {
            assert_eq!(
                dvfs_max_mhz("voltage-states5"),
                None,
                "the period-encoded P-core table must not be read as a frequency"
            );
        }
    }

    #[test]
    fn a_refresh_that_cannot_sample_says_so_instead_of_leaving_the_old_reading() {
        if !cfg!(target_arch = "aarch64") {
            return;
        }
        let b = MacosBackend::new();
        let mut r = b.collect();
        // Stand in a reading that must not survive a refresh which produces
        // nothing: the UI treats a reply as proof of a fresh sample, so the
        // backend has to make "could not sample" representable.
        r.clocks.core_mhz = Field::measured(1234.0);
        b.refresh_clocks(&mut r);
        match &r.clocks.core_mhz {
            Field::Known(v, Source::Measured) => {
                assert!(*v != 1234.0, "the stale reading was left in place");
            }
            Field::Unknown(Missing::Error(_)) => {}
            other => panic!("unexpected clock after refresh: {other:?}"),
        }
    }

    #[test]
    fn absent_hardware_is_marked_not_applicable_on_apple_silicon() {
        let r = MacosBackend::new().collect();
        if cfg!(target_arch = "aarch64") {
            assert_eq!(r.cpu.family, Field::na());
            assert_eq!(r.clocks.multiplier, Field::na());
            assert_eq!(r.memory.cas_latency, Field::na());
            assert!(r.memory.modules.is_empty());
        }
    }
}
