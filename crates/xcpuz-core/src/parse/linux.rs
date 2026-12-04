//! Linux sysfs, procfs, DMI and SMBIOS decoding, and the reads that feed it.
//!
//! This module exists because `backend::linux` only compiles on Linux, so its
//! own `#[cfg(test)]` block can be built for a cross target but executed
//! nowhere. Everything here is compiled on every target, so `cargo test` on
//! any host actually runs it. There are two layers:
//!
//! * the parsers, which open nothing: each takes the text or bytes a `/sys`,
//!   `/proc` or DMI read produced and returns plain data, so the arithmetic
//!   the backend's numbers rest on can be exercised against literal samples;
//! * [`Root`] and the readers hung off it, which decide *which* file answers a
//!   field and what each failure to read it means. Those decisions are the
//!   other half of the backend's correctness and they are not visible in a
//!   parser's output: a `Root` pointed at a fixture tree is how they get
//!   tested, on a host with no `/sys` at all. The reads themselves are
//!   `std::fs` and so portable; the parts that genuinely need Linux — CPUID
//!   pinned to a CPU, `MIDR_EL1`, `geteuid`, an MSR — stay in the backend and
//!   arrive here through [`HostProbes`].

use crate::model::*;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

// --------------------------------------------------------------- read outcome
//
// Every /sys and /proc read distinguishes five outcomes, because they mean
// different things to a reader: the interface does not exist, its provider is
// a module nobody loaded, it exists but is barred to this process, it was
// readable but held nothing usable, or the read itself failed. Collapsing
// those into one blank is how a tool stops being trustworthy.

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReadErr {
    /// No such file: the kernel does not expose this interface here.
    Absent,
    /// The interface is real, but the driver that would publish it is not
    /// loaded. The string names what to load.
    NoDriver(&'static str),
    /// EACCES/EPERM: the interface is real but needs privilege.
    Denied,
    /// Read fine, but empty or unparseable — a truncated or placeholder file.
    Unusable,
    /// Anything else, kept verbatim so it can be shown.
    Failed(String),
}

impl ReadErr {
    pub fn from_io(e: &std::io::Error) -> Self {
        use std::io::ErrorKind;
        match e.kind() {
            ErrorKind::NotFound => ReadErr::Absent,
            ErrorKind::PermissionDenied => ReadErr::Denied,
            _ => ReadErr::Failed(e.to_string()),
        }
    }

    /// `denied` names what privilege would unlock the value.
    pub fn missing(&self, denied: &'static str) -> Missing {
        match self {
            ReadErr::Absent => Missing::NoPlatformApi,
            ReadErr::NoDriver(w) => Missing::NeedsDriver(w),
            ReadErr::Denied => Missing::NeedsPrivilege(denied),
            ReadErr::Unusable => Missing::NotReported,
            ReadErr::Failed(m) => Missing::Error(m.clone()),
        }
    }
}

/// A machine-readable sysfs value: the text with its trailing newline removed.
///
/// Only an empty read is rejected. The firmware-placeholder filter must not
/// run here: sysfs numbers are frequently exactly zero — package 0, core 0, a
/// cache shared by cpu0 alone — and dropping those produces a count that is
/// one short rather than a blank.
pub fn sysfs_value(raw: &str) -> Result<String, ReadErr> {
    // Device-tree property files carry the property's terminating NUL, which
    // `str::trim` does not treat as whitespace — without this the model and
    // serial strings keep an invisible trailing NUL. Both are trimmed in one
    // pass because the NUL can sit either side of the trailing newline, and
    // stripping them in sequence leaves whichever is on the inside. sysfs
    // proper never writes a NUL, so this is a no-op for every other caller.
    let s = raw.trim_matches(|c: char| c.is_whitespace() || c == '\0');
    if s.is_empty() {
        Err(ReadErr::Unusable)
    } else {
        Ok(s.to_string())
    }
}

pub fn sysfs_u64(raw: &str) -> Result<u64, ReadErr> {
    sysfs_value(raw)?
        .parse::<u64>()
        .map_err(|_| ReadErr::Unusable)
}

/// A firmware string: trimmed, with the values vendors ship when they left the
/// field blank rejected. DMI and the device tree are full of them.
pub fn firmware_value(raw: &str) -> Result<String, ReadErr> {
    let s = sysfs_value(raw)?;
    if is_placeholder(&s) {
        Err(ReadErr::Unusable)
    } else {
        Ok(s)
    }
}

#[cfg(test)]
mod value_trim_tests {
    use super::*;

    #[test]
    fn a_device_tree_property_loses_its_nul_whichever_side_of_the_newline_it_is() {
        // The kernel writes the property's own terminating NUL; a file may or
        // may not also end with a newline. Trimming one then the other leaves
        // whichever was on the inside, which is how an invisible NUL reached
        // the Model row.
        for raw in [
            "Raspberry Pi 4 Model B Rev 1.4\0",
            "Raspberry Pi 4 Model B Rev 1.4\0\n",
            "Raspberry Pi 4 Model B Rev 1.4\n\0",
            "  Raspberry Pi 4 Model B Rev 1.4\0  ",
        ] {
            assert_eq!(
                sysfs_value(raw).unwrap(),
                "Raspberry Pi 4 Model B Rev 1.4",
                "not trimmed: {raw:?}"
            );
        }
        // A property that is only a NUL has no value.
        assert!(sysfs_value("\0").is_err());
    }
}

/// Firmware strings vendors ship when they did not fill the field in.
pub fn is_placeholder(s: &str) -> bool {
    let l = s.to_ascii_lowercase();
    l == "unknown"
        || l == "none"
        || l == "n/a"
        || l == "default string"
        || l == "not specified"
        || l == "not applicable"
        || l == "system manufacturer"
        || l == "system product name"
        || l.starts_with("to be filled by")
        || l.starts_with("o.e.m.")
        || l.chars().all(|c| c == '0' || c == '-' || c == '.')
}

// ------------------------------------------------------------- sysfs scalars

/// A sysfs cache `size`: "32K", "1024K", "8M". A bare number is already bytes —
/// no sysfs kernel writes one, but a truncated suffix must not multiply by a
/// unit that was never there.
pub fn parse_size_suffix(s: &str) -> Option<u64> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let (digits, mult) = match s.as_bytes()[s.len() - 1] {
        b'K' | b'k' => (&s[..s.len() - 1], 1024u64),
        b'M' | b'm' => (&s[..s.len() - 1], 1024 * 1024),
        b'G' | b'g' => (&s[..s.len() - 1], 1024 * 1024 * 1024),
        _ => (s, 1),
    };
    digits.trim().parse::<u64>().ok().map(|n| n * mult)
}

/// A sysfs CPU list: "0-3", "0,2,4", "0-3,8-11". Used for `shared_cpu_list`,
/// `thread_siblings_list` and the machine-wide `present`/`online` masks.
pub fn parse_cpu_list(s: &str) -> Vec<u32> {
    let mut out = Vec::new();
    for part in s.trim().split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        match part.split_once('-') {
            Some((a, b)) => {
                if let (Ok(a), Ok(b)) = (a.trim().parse::<u32>(), b.trim().parse::<u32>()) {
                    if a <= b && b - a < 4096 {
                        out.extend(a..=b);
                    }
                }
            }
            None => {
                if let Ok(n) = part.parse::<u32>() {
                    out.push(n);
                }
            }
        }
    }
    out
}

/// The CPUs sharing one cache instance, normalised so that two masks compare
/// equal exactly when they name the same CPUs.
pub fn shared_mask(list: &str) -> Vec<u32> {
    let mut v = parse_cpu_list(list);
    v.sort_unstable();
    v.dedup();
    v
}

/// `cpuN/online`: "1" or "0". A CPU whose directory has no `online` attribute
/// cannot be taken offline, so it is online — that is the usual state of cpu0.
pub fn online_flag(raw: &str) -> Option<bool> {
    match raw.trim() {
        "1" => Some(true),
        "0" => Some(false),
        _ => None,
    }
}

/// Keep only the CPUs that `/sys/devices/system/cpu/online` lists.
///
/// The `cpuN` directories are the kernel's *present* mask and survive a CPU
/// going offline, while `topology/`, `cache/` and `cpufreq/` are registered by
/// the online hotplug callbacks and disappear with it. Counting the
/// directories would therefore put a present-CPU numerator over online-CPU
/// denominators.
pub fn online_subset(present: &[u32], online_list: &str) -> Vec<u32> {
    let online = parse_cpu_list(online_list);
    present
        .iter()
        .copied()
        .filter(|c| online.contains(c))
        .collect()
}

/// A hex sysfs/PCI identifier: "0x1002", "1002".
pub fn parse_hex_id(s: &str) -> Option<u32> {
    let s = s.trim();
    let s = s
        .strip_prefix("0x")
        .or_else(|| s.strip_prefix("0X"))
        .unwrap_or(s);
    u32::from_str_radix(s, 16).ok()
}

/// Installed memory from `/proc/meminfo`'s MemTotal, in kilobytes.
pub fn meminfo_total_kb(text: &str) -> Option<u64> {
    let v = text.lines().find_map(|l| l.strip_prefix("MemTotal:"))?;
    let v = v.trim();
    v.strip_suffix("kB").unwrap_or(v).trim().parse::<u64>().ok()
}

// --------------------------------------------------------------- /proc/cpuinfo

/// `/proc/cpuinfo` as one key/value list per processor block.
///
/// The file is blank-line separated, `key\t: value`. Keys repeat across blocks
/// and differ per architecture, so no interpretation happens here.
pub fn parse_cpuinfo(text: &str) -> Vec<Vec<(String, String)>> {
    let mut blocks = Vec::new();
    let mut cur: Vec<(String, String)> = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            if !cur.is_empty() {
                blocks.push(std::mem::take(&mut cur));
            }
            continue;
        }
        if let Some((k, v)) = line.split_once(':') {
            cur.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    if !cur.is_empty() {
        blocks.push(cur);
    }
    blocks
}

pub fn block_get<'a>(block: &'a [(String, String)], key: &str) -> Option<&'a str> {
    block
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.as_str())
        .filter(|v| !v.is_empty())
}

/// First occurrence of a key anywhere in the file. Several of the interesting
/// keys ("microcode", "Hardware") appear only in some blocks.
pub fn cpuinfo_any<'a>(blocks: &'a [Vec<(String, String)>], key: &str) -> Option<&'a str> {
    blocks.iter().find_map(|b| block_get(b, key))
}

/// Does /proc/cpuinfo's "Features" line list this HWCAP token?
///
/// The line is the kernel's own rendering of AT_HWCAP/AT_HWCAP2, so it is the
/// same evidence `is_aarch64_feature_detected!` uses — needed for the few
/// features whose std detection is still unstable.
pub fn cpuinfo_has_hwcap(blocks: &[Vec<(String, String)>], token: &str) -> bool {
    cpuinfo_any(blocks, "Features")
        .map(|f| f.split_whitespace().any(|t| t.eq_ignore_ascii_case(token)))
        .unwrap_or(false)
}

/// Rebuild a MIDR from /proc/cpuinfo's decoded fields.
///
/// The last fallback: some kernels neither trap the EL0 read nor publish the
/// per-CPU register file, but /proc/cpuinfo has carried the decoded fields
/// since the arm64 port began.
pub fn midr_from_cpuinfo(blocks: &[Vec<(String, String)>]) -> Option<u64> {
    let imp = parse_hex_id(cpuinfo_any(blocks, "CPU implementer")?)?;
    let part = parse_hex_id(cpuinfo_any(blocks, "CPU part")?)?;
    let variant = cpuinfo_any(blocks, "CPU variant")
        .and_then(parse_hex_id)
        .unwrap_or(0);
    let revision = cpuinfo_any(blocks, "CPU revision")
        .and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(0);
    // The architecture nibble reads as 0xF on every AArch64 part.
    Some(
        (u64::from(imp & 0xFF) << 24)
            | (u64::from(variant & 0xF) << 20)
            | (0xF << 16)
            | (u64::from(part & 0xFFF) << 4)
            | u64::from(revision & 0xF),
    )
}

/// `/etc/os-release`: shell-style assignments, values optionally quoted.
pub fn parse_os_release(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let v = v.trim();
        let v = if v.len() >= 2
            && ((v.starts_with('"') && v.ends_with('"'))
                || (v.starts_with('\'') && v.ends_with('\'')))
        {
            &v[1..v.len() - 1]
        } else {
            v
        };
        if !v.is_empty() {
            out.push((k.trim().to_string(), v.to_string()));
        }
    }
    out
}

pub fn os_release_get<'a>(kv: &'a [(String, String)], key: &str) -> Option<&'a str> {
    kv.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

/// `/proc/device-tree/compatible` is a list of NUL-separated strings, most
/// specific first, each "vendor,board".
pub fn parse_dt_compatible(bytes: &[u8]) -> Vec<String> {
    bytes
        .split(|&b| b == 0)
        .filter_map(|s| {
            let s = String::from_utf8_lossy(s).trim().to_string();
            if s.is_empty() {
                None
            } else {
                Some(s)
            }
        })
        .collect()
}

// -------------------------------------------------------------------- caches

pub fn cache_kind(s: &str) -> Option<CacheKind> {
    match s.trim() {
        "Data" => Some(CacheKind::Data),
        "Instruction" => Some(CacheKind::Instruction),
        "Unified" => Some(CacheKind::Unified),
        _ => None,
    }
}

/// One `cpuN/cache/indexN` directory, as sysfs describes it.
///
/// The instance count is deliberately not here: it is a property of the whole
/// scope, not of one directory, and [`caches_from_entries`] works it out.
#[derive(Clone, Debug, PartialEq)]
pub struct CacheEntry {
    pub level: u8,
    pub kind: CacheKind,
    pub size_bytes: u64,
    pub ways: Option<u32>,
    pub line_bytes: Option<u32>,
    pub sets: Option<u32>,
    /// The CPUs sharing this instance, from [`shared_mask`]; empty when sysfs
    /// did not publish `shared_cpu_list`.
    pub shared: Vec<u32>,
}

/// The caches of one CPU, with each one's instance count taken from `scope`.
///
/// `own` describes the CPU the Caches tab is about; `scope` is every cache
/// entry of every CPU the count should cover — the whole machine for the
/// package-wide list, one cluster's CPUs for a cluster's own list.
pub fn caches_from_entries(own: &[CacheEntry], scope: &[CacheEntry]) -> Vec<CacheLevel> {
    let mut out: Vec<CacheLevel> = own
        .iter()
        .map(|e| CacheLevel {
            level: e.level,
            kind: e.kind,
            size_bytes: e.size_bytes,
            instances: instance_count(scope, e),
            ways: e.ways,
            line_bytes: e.line_bytes,
            sets: e.sets,
            shared_by: if e.shared.is_empty() {
                None
            } else {
                Some(e.shared.len() as u32)
            },
        })
        .collect();
    // L1 instruction before L1 data, then by level: the order the Caches tab
    // reads in.
    out.sort_by_key(|c| (c.level, c.kind == CacheKind::Data, c.kind as u8));
    out
}

/// How many instances of one cache the scope holds, counted as distinct
/// sharing masks.
///
/// Dividing the CPU count by the number of CPUs sharing one instance would
/// assume a single uniform geometry per level and that both populations count
/// the same CPUs. A hybrid part breaks the first assumption (a 12900K has
/// eight per-core P L2s beside two shared E-cluster L2s) and an offline CPU
/// breaks the second (`shared_cpu_list` names only online CPUs). Counting the
/// masks needs neither assumption.
fn instance_count(scope: &[CacheEntry], of: &CacheEntry) -> u32 {
    let mut masks: Vec<&[u32]> = Vec::new();
    for e in scope
        .iter()
        .filter(|e| e.level == of.level && e.kind == of.kind && e.size_bytes == of.size_bytes)
    {
        let m = e.shared.as_slice();
        if !m.is_empty() && !masks.contains(&m) {
            masks.push(m);
        }
    }
    // No mask anywhere: the cache exists but sysfs did not say who shares it,
    // and one instance is the only count the evidence supports.
    masks.len().max(1) as u32
}

// ------------------------------------------------------------------ topology

/// A set of CPUs that share a core design: one MIDR part number on ARM, or one
/// CPUID leaf 0x1A core type on an Intel hybrid part.
#[derive(Clone, Debug, PartialEq)]
pub struct CpuGroup {
    pub name: String,
    pub cpus: Vec<u32>,
}

/// What grouping the CPUs by core design established.
#[derive(Clone, Debug, PartialEq)]
pub enum Grouping {
    /// One design, or none that could be told apart: no cluster breakdown.
    /// A single group would just restate the core count under a redundant
    /// heading.
    Uniform,
    /// Two or more designs, together covering every CPU.
    Clusters(Vec<CpuGroup>),
    /// Two or more designs, but only `covered` of `expected` CPUs could be
    /// identified, so every group is short by an unknown amount.
    Partial { covered: usize, expected: usize },
}

/// Turn per-design CPU sets into a cluster breakdown, but only when they
/// account for every CPU.
///
/// A partial determination is worse than none: the per-cluster core counts
/// become the primary view in both the text report and the GUI, so clusters
/// that cover half the machine would quietly contradict the thread count
/// beside them.
pub fn finish_groups(by_key: BTreeMap<u64, (String, Vec<u32>)>, expected: usize) -> Grouping {
    if by_key.len() < 2 {
        return Grouping::Uniform;
    }
    let covered: usize = by_key.values().map(|(_, c)| c.len()).sum();
    if covered < expected {
        return Grouping::Partial { covered, expected };
    }
    Grouping::Clusters(
        by_key
            .into_values()
            .map(|(name, cpus)| CpuGroup { name, cpus })
            .collect(),
    )
}

pub fn intel_core_type_name(ty: u32) -> String {
    match ty {
        0x20 => "Efficiency (Atom)".to_string(),
        0x40 => "Performance (Core)".to_string(),
        other => format!("core type 0x{other:02X}"),
    }
}

/// Can `cpu` be set in a fixed-size `cpu_set_t` of `bits` bits?
///
/// glibc's `cpu_set_t` is a fixed `[c_ulong; 16]`, i.e. 1024 bits, and libc's
/// Linux `CPU_SET` indexes that array without a bounds check — a CPU id at or
/// above the bound panics inside it. Kernels built with CONFIG_NR_CPUS above
/// 1024 do hand out such ids.
pub fn cpu_fits_in_set(cpu: u32, bits: usize) -> bool {
    (cpu as usize) < bits
}

// ----------------------------------------------------------------------- PCI

pub fn pci_vendor_name(id: u32) -> Option<&'static str> {
    Some(match id {
        0x1002 => "AMD",
        0x10de => "NVIDIA",
        0x8086 => "Intel",
        0x1a03 => "ASPEED",
        _ => return None,
    })
}

// -------------------------------------------------------------------- SMBIOS

/// One SMBIOS structure: its formatted area plus its string set.
#[derive(Debug)]
pub struct DmiStruct<'a> {
    pub ty: u8,
    pub data: &'a [u8],
    pub strings: Vec<&'a str>,
}

impl<'a> DmiStruct<'a> {
    /// A string-valued field. The formatted area holds a 1-based index into the
    /// structure's own string set; 0 means the field is unset.
    pub fn string_at(&self, off: usize) -> Option<String> {
        let idx = *self.data.get(off)? as usize;
        if idx == 0 {
            return None;
        }
        let s = self.strings.get(idx - 1)?.trim();
        if s.is_empty() || is_placeholder(s) {
            None
        } else {
            Some(s.to_string())
        }
    }

    pub fn word_at(&self, off: usize) -> Option<u16> {
        Some(u16::from_le_bytes([
            *self.data.get(off)?,
            *self.data.get(off + 1)?,
        ]))
    }

    pub fn dword_at(&self, off: usize) -> Option<u32> {
        Some(u32::from_le_bytes([
            *self.data.get(off)?,
            *self.data.get(off + 1)?,
            *self.data.get(off + 2)?,
            *self.data.get(off + 3)?,
        ]))
    }
}

/// Walk a raw SMBIOS structure table.
///
/// Each structure is a 4-byte header (type, length, handle) plus a formatted
/// area of `length` bytes, followed by a double-NUL-terminated set of strings.
/// A structure with no strings is still followed by two NUL bytes. Type 127
/// ends the table. A truncated table stops the walk rather than failing: the
/// structures already decoded are good.
pub fn dmi_structs(buf: &[u8]) -> Vec<DmiStruct<'_>> {
    let mut out = Vec::new();
    let mut p = 0usize;
    while p + 4 <= buf.len() {
        let ty = buf[p];
        let flen = buf[p + 1] as usize;
        if flen < 4 || p + flen > buf.len() {
            break;
        }
        if ty == 127 {
            break;
        }
        let data = &buf[p..p + flen];
        let mut q = p + flen;
        let mut strings: Vec<&str> = Vec::new();
        if q + 1 < buf.len() && buf[q] == 0 && buf[q + 1] == 0 {
            q += 2;
        } else {
            let mut terminated = false;
            while q < buf.len() {
                let start = q;
                while q < buf.len() && buf[q] != 0 {
                    q += 1;
                }
                if q >= buf.len() {
                    break; // truncated mid-string
                }
                strings.push(std::str::from_utf8(&buf[start..q]).unwrap_or(""));
                q += 1;
                if q < buf.len() && buf[q] == 0 {
                    q += 1;
                    terminated = true;
                    break;
                }
            }
            if !terminated && q >= buf.len() {
                out.push(DmiStruct { ty, data, strings });
                break;
            }
        }
        out.push(DmiStruct { ty, data, strings });
        p = q;
    }
    out
}

/// SMBIOS 7.18.2 memory types, for the ones that still ship.
pub fn dmi_memory_type(code: u8) -> Option<&'static str> {
    Some(match code {
        0x0F => "SDRAM",
        0x11 => "RDRAM",
        0x12 => "DDR",
        0x13 => "DDR2",
        0x14 => "DDR2 FB-DIMM",
        0x18 => "DDR3",
        0x1A => "DDR4",
        0x1B => "LPDDR",
        0x1C => "LPDDR2",
        0x1D => "LPDDR3",
        0x1E => "LPDDR4",
        0x20 => "HBM",
        0x21 => "HBM2",
        0x22 => "DDR5",
        0x23 => "LPDDR5",
        0x24 => "HBM3",
        // 0x01 Other and 0x02 Unknown carry no information; so does anything
        // this table has not seen.
        _ => return None,
    })
}

/// Transfers per clock for a memory type, which is what turns type 17's MT/s
/// figures into a clock.
///
/// SDR SDRAM transfers once per clock, so a PC133 module's 133 MT/s *is* 133
/// MHz; everything else this decoder recognises is double-pumped. An
/// unrecognised code gets no divisor at all rather than an assumed one, which
/// is why the clock is dropped and the module's other fields are kept.
pub fn transfers_per_clock(code: u8) -> Option<f64> {
    match code {
        0x0F => Some(1.0),
        _ if dmi_memory_type(code).is_some() => Some(2.0),
        _ => None,
    }
}

/// What the decoded type 17 structures told us, beyond the modules themselves.
pub struct MemoryDevices {
    /// Devices whose record was decoded and which hold memory.
    pub modules: Vec<MemoryModule>,
    /// Slots whose record could not be read, so whether they hold memory is
    /// unknown. Never counted as populated.
    pub locked: Vec<MemoryModule>,
    /// Configured clock in MHz, from the fastest populated device.
    pub configured_mhz: Option<f64>,
    /// How many type 17 structures existed, populated or not.
    pub slots: usize,
}

/// Decode every SMBIOS type 17 (Memory Device) in a raw structure table.
///
/// Size needs care: the 16-bit field at 0x0C is in megabytes unless bit 15 is
/// set, in which case it is kilobytes; 0x7FFF escapes to the 32-bit extended
/// size at 0x1C; 0xFFFF means the firmware does not know; and 0 means the slot
/// is empty, which is not a module at all.
pub fn parse_memory_devices(buf: &[u8]) -> MemoryDevices {
    let mut modules = Vec::new();
    let mut configured_mhz: Option<f64> = None;
    let mut slots = 0usize;

    for (n, s) in dmi_structs(buf).iter().filter(|s| s.ty == 17).enumerate() {
        slots += 1;
        let Some(size_w) = s.word_at(0x0C) else {
            continue;
        };
        if size_w == 0 {
            continue; // empty slot
        }

        let size_bytes = if size_w == 0xFFFF {
            Field::not_reported()
        } else if size_w == 0x7FFF {
            match s.dword_at(0x1C) {
                // The extended field is in megabytes, bit 31 reserved.
                Some(ext) if ext & 0x7FFF_FFFF != 0 => {
                    Field::fw(u64::from(ext & 0x7FFF_FFFF) * 1024 * 1024)
                }
                _ => Field::not_reported(),
            }
        } else if size_w & 0x8000 != 0 {
            Field::fw(u64::from(size_w & 0x7FFF) * 1024)
        } else {
            Field::fw(u64::from(size_w) * 1024 * 1024)
        };

        let slot = s
            .string_at(0x10)
            .or_else(|| s.string_at(0x11))
            .unwrap_or_else(|| format!("memory device {n}"));

        let type_code = s.data.get(0x12).copied();
        let kind = match type_code.and_then(dmi_memory_type) {
            Some(k) => Field::fw(k.to_string()),
            None => Field::not_reported(),
        };
        // The divisor belongs to the memory type two fields away, not to the
        // speed field.
        let per_clock = type_code.and_then(transfers_per_clock);

        // Type detail bit 13 is Registered (Buffered), bit 14 Unregistered.
        let detail = s.word_at(0x13);
        let registered = match detail {
            Some(d) if d & (1 << 13) != 0 => Field::fw(true),
            Some(d) if d & (1 << 14) != 0 => Field::fw(false),
            _ => Field::not_reported(),
        };

        // ECC is not a flag: it is the extra bits in the total width.
        let ecc = match (s.word_at(0x08), s.word_at(0x0A)) {
            (Some(total), Some(data))
                if total != 0 && total != 0xFFFF && data != 0 && data != 0xFFFF =>
            {
                Field::fw(total > data)
            }
            _ => Field::not_reported(),
        };

        // Speeds are transfer rates; dividing them by the transfers per clock
        // is what makes them a clock.
        let rated_mts = match s.word_at(0x15) {
            Some(0xFFFF) => s.dword_at(0x54).filter(|&v| v != 0).map(|v| v as f64),
            Some(v) if v != 0 => Some(f64::from(v)),
            _ => None,
        };
        let configured_mts = s
            .word_at(0x20)
            .filter(|&v| v != 0 && v != 0xFFFF)
            .map(f64::from);
        if let (Some(mts), Some(div)) = (configured_mts, per_clock) {
            let mhz = mts / div;
            if configured_mhz.is_none_or(|best| mhz > best) {
                configured_mhz = Some(mhz);
            }
        }

        modules.push(MemoryModule {
            slot,
            size_bytes,
            kind,
            manufacturer: Field::from_opt(
                s.string_at(0x17),
                Source::Firmware,
                Missing::NotReported,
            ),
            part_number: Field::from_opt(s.string_at(0x1A), Source::Firmware, Missing::NotReported),
            serial: Field::from_opt(s.string_at(0x18), Source::Firmware, Missing::NotReported),
            // SMBIOS carries no manufacture date for a memory device; the week
            // and year live in the SPD EEPROM, which DMI does not relay.
            week_year: Field::no_api(),
            rated_mhz: Field::from_opt(
                rated_mts.zip(per_clock).map(|(m, div)| m / div),
                Source::Firmware,
                Missing::NotReported,
            ),
            voltage: Field::from_opt(
                s.word_at(0x26)
                    .filter(|&v| v != 0)
                    .map(|mv| f64::from(mv) / 1000.0),
                Source::Firmware,
                Missing::NotReported,
            ),
            ecc,
            registered,
        });
    }

    MemoryDevices {
        modules,
        locked: Vec::new(),
        configured_mhz,
        slots,
    }
}

/// A slot we know exists but may not read.
///
/// Every field says the same thing — the record is there and root would decode
/// it — except the manufacture date, which DMI does not carry for a memory
/// device at all, so no privilege would reveal it.
pub fn locked_module(entry: &str) -> MemoryModule {
    const WHY: &str = "raw DMI tables";
    MemoryModule {
        slot: format!("SMBIOS {entry}"),
        size_bytes: Field::needs_priv(WHY),
        kind: Field::needs_priv(WHY),
        manufacturer: Field::needs_priv(WHY),
        part_number: Field::needs_priv(WHY),
        serial: Field::needs_priv(WHY),
        week_year: Field::no_api(),
        rated_mhz: Field::needs_priv(WHY),
        voltage: Field::needs_priv(WHY),
        ecc: Field::needs_priv(WHY),
        registered: Field::needs_priv(WHY),
    }
}

/// Socket designation from SMBIOS type 4 (Processor Information).
///
/// This is the only interface on Linux that names the socket, and the raw
/// tables it lives in are root-only, so most runs will not see it.
pub fn dmi_socket_designation(buf: &[u8]) -> Option<String> {
    dmi_structs(buf)
        .iter()
        .find(|s| s.ty == 4)
        .and_then(|s| s.string_at(0x04))
}

// ============================================================ filesystem root

/// The filesystem that the `/sys` and `/proc` readers resolve their paths
/// against.
///
/// Reading a file is the easy half of this backend. The half that can be wrong
/// is what each outcome *means*: which file answers which field, and which
/// [`ReadErr`] — and so which [`Missing`] reason — an absent, barred,
/// truncated or merely incomplete source produces. That mapping is only
/// observable by running the readers, and a running kernel offers exactly one
/// arrangement of those files. Pointing a `Root` at a directory tree laid out
/// like `/sys` and `/proc` makes every arrangement reachable, on any host.
///
/// It is a test seam and nothing more. [`Root::system`] resolves to `/` and is
/// what the shipped backend uses; the readers behave identically under it. A
/// report collected under any other root carries
/// [`Root::alternate_root_note`], so a fixture's output cannot be mistaken for
/// a description of the running machine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Root {
    base: PathBuf,
}

impl Default for Root {
    fn default() -> Self {
        Root::system()
    }
}

impl Root {
    /// The running kernel's own filesystems.
    pub fn system() -> Self {
        Root {
            base: PathBuf::from("/"),
        }
    }

    /// A tree standing in for the root filesystem.
    pub fn new(base: impl Into<PathBuf>) -> Self {
        Root { base: base.into() }
    }

    pub fn is_system(&self) -> bool {
        self.base == Path::new("/")
    }

    /// The note a report collected under a stand-in root must carry.
    ///
    /// Without it a fixture's output would read exactly like a real machine's,
    /// which would turn a test seam into a way to fabricate a report.
    pub fn alternate_root_note(&self) -> Option<String> {
        if self.is_system() {
            return None;
        }
        Some(format!(
            "Every /sys and /proc path was resolved under {}, so this report describes that \
             tree and not the running system.",
            self.base.display()
        ))
    }

    /// An absolute kernel path, resolved against this root.
    ///
    /// `Path::join` would discard the base for an absolute argument, which
    /// would silently read the live `/sys` from under a fixture.
    fn at(&self, abs: &str) -> PathBuf {
        self.base.join(abs.strip_prefix('/').unwrap_or(abs))
    }

    pub fn exists(&self, abs: &str) -> bool {
        self.at(abs).exists()
    }

    /// A whole file as text.
    pub fn text(&self, abs: &str) -> Result<String, ReadErr> {
        match fs::read(self.at(abs)) {
            // sysfs occasionally holds non-UTF-8 vendor strings; lossy is
            // better than discarding the whole value.
            Ok(b) => Ok(String::from_utf8_lossy(&b).into_owned()),
            Err(e) => Err(ReadErr::from_io(&e)),
        }
    }

    /// A whole file as bytes. An empty one is unusable rather than a value:
    /// every binary source read through here is a firmware table.
    pub fn bytes(&self, abs: &str) -> Result<Vec<u8>, ReadErr> {
        match fs::read(self.at(abs)) {
            Ok(b) if b.is_empty() => Err(ReadErr::Unusable),
            Ok(b) => Ok(b),
            Err(e) => Err(ReadErr::from_io(&e)),
        }
    }

    /// A machine-readable sysfs value. Zero is a value here, not a blank.
    pub fn value(&self, abs: &str) -> Result<String, ReadErr> {
        sysfs_value(&self.text(abs)?)
    }

    pub fn number(&self, abs: &str) -> Result<u64, ReadErr> {
        sysfs_u64(&self.text(abs)?)
    }

    /// A firmware string, with the placeholders vendors ship rejected.
    ///
    /// Only for DMI and the device tree. Running the filter over a value the
    /// kernel generated would throw away every legitimate zero, which is a
    /// count that is short rather than a blank.
    pub fn firmware(&self, abs: &str) -> Result<String, ReadErr> {
        firmware_value(&self.text(abs)?)
    }

    pub fn field_str(&self, abs: &str, src: Source, denied: &'static str) -> Field<String> {
        match self.value(abs) {
            Ok(v) => Field::Known(v, src),
            Err(e) => Field::Unknown(e.missing(denied)),
        }
    }

    pub fn field_fw(&self, abs: &str, denied: &'static str) -> Field<String> {
        match self.firmware(abs) {
            Ok(v) => Field::fw(v),
            Err(e) => Field::Unknown(e.missing(denied)),
        }
    }

    /// Directory entry names, sorted, so nothing downstream depends on
    /// readdir order.
    fn dir_names(&self, abs: &str) -> Option<Vec<String>> {
        let rd = fs::read_dir(self.at(abs)).ok()?;
        let mut v: Vec<String> = rd
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        Some(v)
    }

    /// The last component of a symlink's target: a `driver` link names the
    /// driver.
    fn link_name(&self, abs: &str) -> Option<String> {
        let t = fs::read_link(self.at(abs)).ok()?;
        Some(t.file_name()?.to_string_lossy().into_owned())
    }

    /// `/proc/cpuinfo` as one key/value list per processor block.
    ///
    /// An unreadable file yields no blocks rather than an error: every caller
    /// already treats each key as optional, because which keys exist depends
    /// on the architecture.
    pub fn cpuinfo(&self) -> Vec<Vec<(String, String)>> {
        match self.text("/proc/cpuinfo") {
            Ok(t) => parse_cpuinfo(&t),
            Err(_) => Vec::new(),
        }
    }
}

// --------------------------------------------------------------- host probes

/// The facts a report needs that no file under `/sys` or `/proc` reports.
///
/// They come from the executing CPU, the build target or the process itself,
/// so a fixture tree cannot carry them and a test supplies them directly.
pub struct HostProbes<'a> {
    /// Whether this binary targets AArch64. It decides whether a field is
    /// absent because the architecture has no such concept or because a
    /// privilege is in the way, which is a statement about the CPU rather
    /// than a reading from a file.
    pub on_arm: bool,
    /// Whether the process is uid 0, which is what separates "root would show
    /// you this" from "root saw nothing either".
    pub root_user: bool,
    /// CPUID leaf 0x1A core type for one logical CPU, read on that CPU.
    pub core_type: &'a dyn Fn(u32) -> Option<u32>,
    /// A measured core clock. Called at most once, and only when there is no
    /// cpufreq interface, because measuring costs real time.
    pub measure_mhz: &'a dyn Fn() -> Option<f64>,
}

impl HostProbes<'static> {
    /// Probes for a host with no hybrid topology to discover and no clock to
    /// measure: what a fixture tree can be read with on its own.
    pub fn filesystem_only(on_arm: bool, root_user: bool) -> Self {
        HostProbes {
            on_arm,
            root_user,
            core_type: &|_| None,
            measure_mhz: &|| None,
        }
    }
}

// ------------------------------------------------------------ CPU enumeration

const CPU_BASE: &str = "/sys/devices/system/cpu";
const CPU_ONLINE: &str = "/sys/devices/system/cpu/online";
const DMI_ID: &str = "/sys/class/dmi/id";
const DMI_TABLE: &str = "/sys/firmware/dmi/tables/DMI";
const DMI_ENTRIES: &str = "/sys/firmware/dmi/entries";
/// The directory `CONFIG_DMI_SYSFS` creates. Several distributions ship that
/// as a module with no autoload rule, so this can be absent on a machine whose
/// `/sys/class/dmi/id` is fully populated — the tables are a modprobe away
/// rather than a privilege away, and saying "needs root" there sends the reader
/// after something root cannot give them.
const DMI_FIRMWARE: &str = "/sys/firmware/dmi";
const DRM_BASE: &str = "/sys/class/drm";
const PCI_DEVICES: &str = "/sys/bus/pci/devices";
const RAPL_ZONE: &str = "/sys/class/powercap/intel-rapl:0";

fn cpu_path(cpu: u32, rest: &str) -> String {
    format!("{CPU_BASE}/cpu{cpu}/{rest}")
}

/// What one enumeration of `/sys/devices/system/cpu` established.
///
/// Taken once per backend, because neither the online set nor the core designs
/// change while a report is on screen, and re-deriving the hybrid grouping
/// means pinning a thread to every CPU in turn.
#[derive(Clone, Debug, PartialEq)]
pub struct CpuSurvey {
    /// Online logical CPUs, ascending.
    pub cpus: Vec<u32>,
    /// Present CPUs the kernel has not brought up. Nothing per-CPU can be read
    /// for these, so they are counted rather than listed as threads.
    pub offline: usize,
    /// Core-design groups; empty on a homogeneous part, and empty too when the
    /// designs found did not account for every CPU.
    pub groups: Vec<CpuGroup>,
    /// Why a cluster breakdown was found but withheld.
    pub grouping_note: Option<String>,
    /// Whether any online CPU has a cpufreq interface.
    pub cpufreq: bool,
}

impl CpuSurvey {
    /// Enumerate the CPUs once and settle the grouping.
    ///
    /// `core_type` is called at most once per online CPU, which is why this is
    /// not repeated per field: on an Intel hybrid part each call pins a thread
    /// to that CPU to execute CPUID leaf 0x1A.
    pub fn take(root: &Root, core_type: &dyn Fn(u32) -> Option<u32>) -> Self {
        let (present, cpus) = root.enumerate_cpus();
        let (groups, grouping_note) = match root.core_groups(&cpus, core_type) {
            Grouping::Uniform => (Vec::new(), None),
            Grouping::Clusters(g) => (g, None),
            Grouping::Partial { covered, expected } => (
                Vec::new(),
                Some(format!(
                    "More than one kind of core is present, but only {covered} of {expected} \
                     CPUs could be identified, so no cluster breakdown is reported."
                )),
            ),
        };
        let cpufreq = root.has_cpufreq(&cpus);
        CpuSurvey {
            offline: present.saturating_sub(cpus.len()),
            cpus,
            groups,
            grouping_note,
            cpufreq,
        }
    }

    /// The CPU whose live clock stands for "Core Speed": the first one in the
    /// fastest group, so a hybrid part does not report an E-core as the
    /// machine's clock.
    pub fn reference_cpu(&self, root: &Root) -> Option<u32> {
        if let Some(g) = self
            .groups
            .iter()
            .max_by(|a, b| {
                let ka = root
                    .max_cpufreq_mhz(&a.cpus, "cpuinfo_max_freq")
                    .unwrap_or(0.0);
                let kb = root
                    .max_cpufreq_mhz(&b.cpus, "cpuinfo_max_freq")
                    .unwrap_or(0.0);
                ka.total_cmp(&kb)
            })
            .filter(|g| !g.cpus.is_empty())
        {
            return g.cpus.first().copied();
        }
        self.cpus.first().copied()
    }
}

impl Root {
    /// The present CPU count, and the logical CPUs the kernel has brought
    /// online.
    ///
    /// The `cpuN` directories are the kernel's *present* mask and survive a
    /// CPU going offline — the `online` attribute inside one is how you bring
    /// it back. Everything else this backend reads per CPU (`topology/`,
    /// `cache/`, `cpufreq/`) is registered by the online hotplug callbacks and
    /// removed on offline, so counting directories would report threads the
    /// rest of the report cannot describe, and would divide online populations
    /// by a present count.
    pub fn enumerate_cpus(&self) -> (usize, Vec<u32>) {
        let mut present: Vec<u32> = self
            .dir_names(CPU_BASE)
            .unwrap_or_default()
            .iter()
            .filter_map(|name| {
                let n = name.strip_prefix("cpu")?;
                if n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                n.parse::<u32>().ok()
            })
            .collect();
        present.sort_unstable();
        present.dedup();

        if present.is_empty() {
            // No cpu topology directory at all: fall back to counting
            // /proc/cpuinfo blocks, which exists even on kernels built without
            // CONFIG_SYSFS and lists only the CPUs that are up.
            let n = self.cpuinfo().len() as u32;
            let v: Vec<u32> = (0..n).collect();
            return (v.len(), v);
        }

        let online = match self.value(CPU_ONLINE) {
            Ok(list) => online_subset(&present, &list),
            // Without the machine-wide mask, ask each CPU in turn.
            Err(_) => present
                .iter()
                .copied()
                .filter(|&c| self.cpu_is_online(c))
                .collect(),
        };
        if online.is_empty() {
            // The CPU running this code is online by definition, so an empty
            // mask is a misread rather than a fact; the present list is the
            // better of the two answers available.
            return (present.len(), present);
        }
        (present.len(), online)
    }

    fn cpu_is_online(&self, cpu: u32) -> bool {
        // A CPU whose directory has no `online` attribute cannot be taken
        // offline and so is up; that is cpu0's usual state. An unreadable
        // attribute is not evidence of absence either.
        self.value(&cpu_path(cpu, "online"))
            .ok()
            .and_then(|v| online_flag(&v))
            .unwrap_or(true)
    }

    /// Distinct (package, core) pairs among `cpus` — the physical core count.
    ///
    /// `core_id` is only unique within a package, so the pair matters: two
    /// sockets both number their cores from zero.
    pub fn physical_cores(&self, cpus: &[u32]) -> Option<u32> {
        let mut seen: Vec<(u64, u64)> = Vec::new();
        let mut any = false;
        for &c in cpus {
            let pkg = self.number(&cpu_path(c, "topology/physical_package_id"));
            let core = self.number(&cpu_path(c, "topology/core_id"));
            if let (Ok(pkg), Ok(core)) = (pkg, core) {
                any = true;
                if !seen.contains(&(pkg, core)) {
                    seen.push((pkg, core));
                }
            }
        }
        if any {
            return Some(seen.len() as u32);
        }
        // No core_id: count distinct sibling sets instead. One set per
        // physical core, whatever the kernel chose to call them.
        let mut sets: Vec<Vec<u32>> = Vec::new();
        for &c in cpus {
            if let Ok(s) = self.value(&cpu_path(c, "topology/thread_siblings_list")) {
                let l = shared_mask(&s);
                if !l.is_empty() && !sets.contains(&l) {
                    sets.push(l);
                }
            }
        }
        if sets.is_empty() {
            None
        } else {
            Some(sets.len() as u32)
        }
    }

    /// MIDR_EL1 for one CPU, from the kernel's per-CPU decode.
    pub fn sysfs_midr(&self, cpu: u32) -> Option<u64> {
        let s = self
            .value(&cpu_path(cpu, "regs/identification/midr_el1"))
            .ok()?;
        let t = s
            .strip_prefix("0x")
            .or_else(|| s.strip_prefix("0X"))
            .unwrap_or(&s);
        u64::from_str_radix(t, 16).ok()
    }

    /// Group CPUs by core design.
    ///
    /// ARM states the design in MIDR_EL1, which the kernel publishes per CPU.
    /// Nothing in sysfs tells an Intel P core from an E core, so that core
    /// type comes from CPUID leaf 0x1A executed on the CPU itself — which is
    /// why it is supplied by the caller instead of read here.
    pub fn core_groups(&self, cpus: &[u32], core_type: &dyn Fn(u32) -> Option<u32>) -> Grouping {
        let mut by_key: BTreeMap<u64, (String, Vec<u32>)> = BTreeMap::new();

        let mut arm_seen = false;
        for &c in cpus {
            if let Some(raw) = self.sysfs_midr(c) {
                arm_seen = true;
                let m = crate::arm::Midr::decode(raw);
                let name = m
                    .part_name()
                    .map(str::to_string)
                    .or_else(|| {
                        crate::uarch::arm_part_name(m.implementer, m.part_num).map(str::to_string)
                    })
                    .unwrap_or_else(|| {
                        format!("{} part 0x{:03X}", m.implementer_name(), m.part_num)
                    });
                by_key
                    .entry(u64::from(m.part_num))
                    .or_insert_with(|| (name, Vec::new()))
                    .1
                    .push(c);
            }
        }
        if arm_seen {
            return finish_groups(by_key, cpus.len());
        }

        for &c in cpus {
            if let Some(ty) = core_type(c) {
                by_key
                    .entry(u64::from(ty))
                    .or_insert_with(|| (intel_core_type_name(ty), Vec::new()))
                    .1
                    .push(c);
            }
        }
        finish_groups(by_key, cpus.len())
    }

    // ---------------------------------------------------------------- caches

    /// Every cache sysfs describes for one CPU.
    fn cpu_cache_entries(&self, cpu: u32) -> Vec<CacheEntry> {
        let dir = cpu_path(cpu, "cache");
        let Some(names) = self.dir_names(&dir) else {
            return Vec::new();
        };
        let mut idx: Vec<u32> = names
            .iter()
            .filter_map(|n| n.strip_prefix("index")?.parse::<u32>().ok())
            .collect();
        idx.sort_unstable();

        let mut out = Vec::new();
        for i in idx {
            let leaf = |l: &str| format!("{dir}/index{i}/{l}");
            let Ok(level) = self.number(&leaf("level")) else {
                continue;
            };
            let Ok(kind) = self.value(&leaf("type")) else {
                continue;
            };
            let Some(kind) = cache_kind(&kind) else {
                continue;
            };
            let Some(size) = self
                .value(&leaf("size"))
                .ok()
                .and_then(|s| parse_size_suffix(&s))
            else {
                continue;
            };
            out.push(CacheEntry {
                level: level.min(u64::from(u8::MAX)) as u8,
                kind,
                size_bytes: size,
                ways: self
                    .number(&leaf("ways_of_associativity"))
                    .ok()
                    .map(|v| v as u32),
                line_bytes: self
                    .number(&leaf("coherency_line_size"))
                    .ok()
                    .map(|v| v as u32),
                sets: self.number(&leaf("number_of_sets")).ok().map(|v| v as u32),
                shared: self
                    .value(&leaf("shared_cpu_list"))
                    .ok()
                    .map(|s| shared_mask(&s))
                    .unwrap_or_default(),
            });
        }
        out
    }

    /// Caches as seen from `reference`, with instance counts covering `scope`.
    ///
    /// Every CPU in the scope is read, because the instance count is the
    /// number of distinct cache instances in it and no arithmetic on the CPU
    /// count can recover that on a hybrid part or next to an offline CPU.
    pub fn caches_in_scope(&self, reference: u32, scope: &[u32]) -> Vec<CacheLevel> {
        let own = self.cpu_cache_entries(reference);
        let mut all = own.clone();
        for &c in scope.iter().filter(|&&c| c != reference) {
            all.extend(self.cpu_cache_entries(c));
        }
        caches_from_entries(&own, &all)
    }

    // ---------------------------------------------------------------- clocks

    pub fn cpufreq_khz(&self, cpu: u32, leaf: &str) -> Option<u64> {
        self.number(&cpu_path(cpu, &format!("cpufreq/{leaf}"))).ok()
    }

    pub fn has_cpufreq(&self, cpus: &[u32]) -> bool {
        cpus.iter()
            .any(|&c| self.exists(&cpu_path(c, "cpufreq/scaling_cur_freq")))
    }

    /// Highest `leaf` value across a set of CPUs, in MHz.
    pub fn max_cpufreq_mhz(&self, cpus: &[u32], leaf: &str) -> Option<f64> {
        cpus.iter()
            .filter_map(|&c| self.cpufreq_khz(c, leaf))
            .filter(|&v| v > 0)
            .max()
            .map(|khz| khz as f64 / 1000.0)
    }

    /// Package TDP from the RAPL powercap driver.
    ///
    /// Constraint 0 is the long-term power limit, which is the package TDP;
    /// the short-term limit is a boost budget and would be the wrong number,
    /// so the constraint's own name is checked before the value is believed.
    fn rapl_tdp_watts(&self) -> Result<f64, ReadErr> {
        let name = self.value(&format!("{RAPL_ZONE}/constraint_0_name"))?;
        if name != "long_term" {
            return Err(ReadErr::Unusable);
        }
        let uw = self.number(&format!("{RAPL_ZONE}/constraint_0_max_power_uw"))?;
        if uw == 0 {
            return Err(ReadErr::Unusable);
        }
        Ok(uw as f64 / 1e6)
    }

    // ------------------------------------------------------------------- PCI

    /// vendor:device of the first PCI function whose class matches
    /// `class_prefix`.
    ///
    /// The hex pair is the whole answer: naming a chipset from it would need a
    /// PCI device-ID database, and this crate deliberately ships none.
    fn pci_id_of_class(&self, class_prefix: &str) -> Option<String> {
        let names = self.dir_names(PCI_DEVICES)?;
        // Lowest PCI address first, so the result does not depend on readdir
        // order; dir_names already sorted them.
        for name in names {
            // A device that went away mid-scan — a hot-remove, an SR-IOV VF
            // teardown — or one attribute that will not read must not discard
            // the devices already collected: skip that device, not the scan.
            let dir = format!("{PCI_DEVICES}/{name}");
            let Ok(class) = self.value(&format!("{dir}/class")) else {
                continue;
            };
            if !class.trim_start_matches("0x").starts_with(class_prefix) {
                continue;
            }
            let Ok(vendor) = self.value(&format!("{dir}/vendor")) else {
                continue;
            };
            let Ok(device) = self.value(&format!("{dir}/device")) else {
                continue;
            };
            let (Some(vid), Some(did)) = (parse_hex_id(&vendor), parse_hex_id(&device)) else {
                continue;
            };
            return Some(format!("{vid:04x}:{did:04x}"));
        }
        None
    }

    // -------------------------------------------------------------- graphics

    /// DRM primary nodes: `card0`, not `card0-HDMI-A-1`.
    fn drm_cards(&self) -> Vec<String> {
        self.dir_names(DRM_BASE)
            .unwrap_or_default()
            .into_iter()
            .filter(|n| {
                n.strip_prefix("card")
                    .is_some_and(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_digit()))
            })
            .collect()
    }

    fn collect_gpu(&self, card: &str) -> (Gpu, Option<String>) {
        let dev = format!("{DRM_BASE}/{card}/device");
        let mut g = Gpu::default();

        let vendor_id = self
            .value(&format!("{dev}/vendor"))
            .ok()
            .and_then(|s| parse_hex_id(&s));
        let device_id = self
            .value(&format!("{dev}/device"))
            .ok()
            .and_then(|s| parse_hex_id(&s));
        let driver = self.link_name(&format!("{DRM_BASE}/{card}/device/driver"));

        g.vendor = match vendor_id {
            Some(id) => Field::os(
                pci_vendor_name(id)
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| format!("PCI vendor 0x{id:04x}")),
            ),
            None => Field::not_reported(),
        };

        // Preference order: a label the firmware or driver published, then the
        // DRM driver plus the hex device ID, then the ID alone. Never a
        // guessed name.
        g.name = match self.firmware(&format!("{dev}/label")) {
            Ok(label) => Field::fw(label),
            Err(_) => match (driver.as_deref(), device_id) {
                (Some(d), Some(id)) => Field::os(format!("{d} device 0x{id:04x}")),
                (Some(d), None) => Field::os(d.to_string()),
                (None, Some(id)) => Field::os(format!("device 0x{id:04x}")),
                (None, None) => Field::not_reported(),
            },
        };

        g.revision = match self.value(&format!("{dev}/revision")) {
            Ok(r) => Field::os(r),
            Err(e) => Field::Unknown(e.missing("PCI configuration space")),
        };

        // The add-in board vendor, as its own PCI subsystem ID. Hex again: no
        // database, so no name.
        g.board_manufacturer = match self
            .value(&format!("{dev}/subsystem_vendor"))
            .ok()
            .and_then(|s| parse_hex_id(&s))
        {
            Some(id) => Field::os(
                pci_vendor_name(id)
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| format!("PCI vendor 0x{id:04x}")),
            ),
            None => Field::not_reported(),
        };

        g.memory_bytes = match self.number(&format!("{dev}/mem_info_vram_total")) {
            Ok(b) if b > 0 => Field::os(b),
            Ok(_) => Field::not_reported(),
            // Only some drivers (amdgpu, and lately others) publish this at
            // all.
            Err(ReadErr::Absent) => Field::Unknown(Missing::NotReported),
            Err(e) => Field::Unknown(e.missing("DRM VRAM accounting")),
        };

        // Everything below needs either a device-ID database or a
        // driver-specific interface that DRM does not standardise.
        g.codename = Field::not_reported();
        g.technology = Field::not_reported();
        g.memory_kind = Field::not_reported();
        g.cores = Field::not_reported();
        g.tdp_watts = Field::not_reported();
        g.bus_width_bits = Field::not_reported();
        // DRM standardises no clock attribute: the drivers that publish one do
        // it through their own interface (amdgpu's pp_dpm_sclk, nouveau's
        // pstate), under names and units that differ per driver.
        g.core_mhz = Field::not_reported();
        g.shader_mhz = Field::not_reported();
        g.memory_mhz = Field::not_reported();
        g.rops_tmus = Field::no_api();

        (g, driver)
    }

    /// Memory devices from `/sys/firmware/dmi/entries/17-*/raw`.
    ///
    /// Each `raw` is one structure plus its strings, and is mode 0400. When
    /// the read is barred the slot is still known to exist, so it is reported
    /// as a locked slot — not as a module, because a type 17 structure exists
    /// for every socket whether or not anything is plugged into it.
    fn dmi_entry_devices(&self) -> Option<MemoryDevices> {
        let names: Vec<String> = self
            .dir_names(DMI_ENTRIES)?
            .into_iter()
            .filter(|n| n.starts_with("17-"))
            .collect();
        if names.is_empty() {
            return None;
        }

        let mut modules = Vec::new();
        let mut locked = Vec::new();
        let mut configured_mhz: Option<f64> = None;
        let slots = names.len();

        for n in &names {
            match self.bytes(&format!("{DMI_ENTRIES}/{n}/raw")) {
                Ok(buf) => {
                    let d = parse_memory_devices(&buf);
                    if let Some(mhz) = d.configured_mhz {
                        if configured_mhz.is_none_or(|best| mhz > best) {
                            configured_mhz = Some(mhz);
                        }
                    }
                    modules.extend(d.modules);
                }
                Err(ReadErr::Denied) => locked.push(locked_module(n)),
                Err(_) => {}
            }
        }

        Some(MemoryDevices {
            modules,
            locked,
            configured_mhz,
            slots,
        })
    }
}

// ------------------------------------------------------------ report filling

/// Fill everything a `/sys` and `/proc` tree can supply.
///
/// `r` is expected to already carry whatever the architectural decode
/// established, because several fields here are filled only when that left
/// them blank. What this pass deliberately does not touch is any field whose
/// answer depends on the architecture the binary was built for — the
/// bus/multiplier decomposition, the core voltage, the guaranteed base clock —
/// since those are statements about the CPU rather than readings from a file,
/// and a fixture cannot change them.
pub fn fill_from_root(
    root: &Root,
    r: &mut SystemReport,
    s: &CpuSurvey,
    blocks: &[Vec<(String, String)>],
    probes: &HostProbes,
) {
    if let Some(note) = root.alternate_root_note() {
        r.note(note);
    }

    fill_host(root, r, probes);

    if !probes.on_arm && !r.cpu.name.is_known() {
        // Off x86 there is no brand string, and on an x86 whose hypervisor
        // masked leaf 0x80000004 there is no readable one; /proc/cpuinfo's
        // "model name" is then the only name the kernel offers.
        if let Some(n) = cpuinfo_any(blocks, "model name") {
            r.cpu.name = Field::os(n.to_string());
        }
    }

    fill_topology(root, r, s);
    fill_caches(root, r, s);
    fill_clocks(root, r, s, blocks, probes);
    fill_mainboard(root, r, blocks, probes.on_arm);
    fill_memory(root, r, probes.root_user);

    // Nothing in /sys or /proc names the process node; it is a datasheet fact,
    // and this crate ships no part database to look it up in.
    r.cpu.technology = Field::no_api();
    // The powercap driver synthesises this attribute, so it is an OS reading
    // and not the MSR behind it.
    r.cpu.tdp_watts = match root.rapl_tdp_watts() {
        Ok(w) => Field::os(w),
        Err(e) => Field::Unknown(e.missing("RAPL powercap zone")),
    };
    if !r.cpu.package.is_known() {
        r.cpu.package = match root.bytes(DMI_TABLE) {
            Ok(buf) => match dmi_socket_designation(&buf) {
                Some(sock) => Field::fw(sock),
                // The table was read and type 4 does not name a socket, or
                // names a placeholder: no privilege would add one.
                None => Field::not_reported(),
            },
            // Absent here means a device-tree system with no table that
            // describes the package at all.
            Err(e) => Field::Unknown(e.missing("SMBIOS type 4 in the raw DMI tables")),
        };
    }
    if !r.clocks.max_mhz.is_known() {
        r.clocks.max_mhz = Field::not_reported();
    }

    fill_graphics(root, r);
}

fn fill_host(root: &Root, r: &mut SystemReport, probes: &HostProbes) {
    r.host.arch = Field::os(std::env::consts::ARCH.to_string());
    match root.text("/etc/os-release") {
        Ok(text) => {
            let kv = parse_os_release(&text);
            r.host.os_name = Field::from_opt(
                os_release_get(&kv, "NAME")
                    .or_else(|| os_release_get(&kv, "PRETTY_NAME"))
                    .map(str::to_string),
                Source::OperatingSystem,
                Missing::NotReported,
            );
            r.host.os_version = Field::from_opt(
                os_release_get(&kv, "VERSION")
                    .or_else(|| os_release_get(&kv, "VERSION_ID"))
                    .map(str::to_string),
                Source::OperatingSystem,
                Missing::NotReported,
            );
        }
        Err(e) => {
            // A distribution-less system (initramfs, container scratch image)
            // still runs Linux; name what is actually known.
            r.host.os_name = Field::os("Linux".to_string());
            r.host.os_version = Field::Unknown(e.missing("/etc/os-release"));
        }
    }
    r.host.kernel = match root.value("/proc/sys/kernel/osrelease") {
        Ok(v) => Field::os(format!("Linux {v}")),
        Err(e) => Field::Unknown(e.missing("/proc/sys/kernel/osrelease")),
    };
    r.host.hostname = root.field_str(
        "/proc/sys/kernel/hostname",
        Source::OperatingSystem,
        "/proc/sys/kernel/hostname",
    );
    r.host.elevated = Field::os(probes.root_user);
}

fn fill_topology(root: &Root, r: &mut SystemReport, s: &CpuSurvey) {
    let logical = s.cpus.len() as u32;
    if logical > 0 {
        // sysfs beats CPUID here: it reports what this kernel actually brought
        // up, including the odd core counts a hypervisor hands out.
        r.topology.logical_cores = Field::os(logical);
    }
    if s.offline > 0 {
        r.note(format!(
            "{} further CPUs are present but offline; topology, caches and clocks describe \
             only the {logical} that are up.",
            s.offline
        ));
    }
    if let Some(n) = root.physical_cores(&s.cpus) {
        r.topology.physical_cores = Field::os(n);
    }

    if let Some(why) = &s.grouping_note {
        r.note(why.clone());
    }
    for g in &s.groups {
        let lc = g.cpus.len() as u32;
        // Not `unwrap_or(lc)`: with no topology/ to read, the thread count is
        // not the core count, and saying so beside a machine-wide count that
        // correctly reads "not reported" would be the one substitution this
        // project does not make.
        let pc = root.physical_cores(&g.cpus);
        let caches = match g.cpus.first() {
            Some(&c) => root.caches_in_scope(c, &g.cpus),
            None => Vec::new(),
        };
        r.topology.clusters.push(CoreCluster {
            name: g.name.clone(),
            physical_cores: pc,
            logical_cores: lc,
            max_mhz: root.max_cpufreq_mhz(&g.cpus, "cpuinfo_max_freq"),
            caches,
        });
    }
}

fn fill_caches(root: &Root, r: &mut SystemReport, s: &CpuSurvey) {
    // sysfs describes the cache hierarchy of each CPU individually, which is
    // what a hybrid part needs; CPUID leaf 4 only ever describes the one the
    // enumerating thread happens to run on.
    if let Some(cpu0) = s.reference_cpu(root) {
        let c = root.caches_in_scope(cpu0, &s.cpus);
        if !c.is_empty() {
            r.caches = c;
        }
    }
    if r.caches.is_empty() {
        r.note("No cache topology under /sys/devices/system/cpu/cpu*/cache.");
    }
}

fn fill_clocks(
    root: &Root,
    r: &mut SystemReport,
    s: &CpuSurvey,
    blocks: &[Vec<(String, String)>],
    probes: &HostProbes,
) {
    if s.cpufreq {
        let cur = s
            .reference_cpu(root)
            .and_then(|c| root.cpufreq_khz(c, "scaling_cur_freq"))
            .filter(|&v| v > 0);
        r.clocks.core_mhz = match cur {
            Some(khz) => Field::os(khz as f64 / 1000.0),
            None => Field::not_reported(),
        };
        if let Some(mhz) = root.max_cpufreq_mhz(&s.cpus, "cpuinfo_max_freq") {
            // The driver's own ceiling for this part, which is a better answer
            // than CPUID leaf 0x16's nominal turbo figure.
            r.clocks.max_mhz = Field::os(mhz);
        }
        // intel_pstate publishes the guaranteed base frequency; other drivers
        // do not, so this only sometimes improves on leaf 0x16.
        if let Some(cpu) = s.reference_cpu(root) {
            if let Some(khz) = root.cpufreq_khz(cpu, "base_frequency").filter(|&v| v > 0) {
                r.clocks.base_mhz = Field::os(khz as f64 / 1000.0);
            }
            let lo = root.cpufreq_khz(cpu, "cpuinfo_min_freq").filter(|&v| v > 0);
            let hi = root.cpufreq_khz(cpu, "cpuinfo_max_freq").filter(|&v| v > 0);
            if let (Some(lo), Some(hi)) = (lo, hi) {
                r.note(format!(
                    "cpufreq range on cpu{cpu}: {:.0}-{:.0} MHz.",
                    lo as f64 / 1000.0,
                    hi as f64 / 1000.0
                ));
            }
        }
        for g in &s.groups {
            r.clocks.per_cluster_mhz.push((
                g.name.clone(),
                match root.max_cpufreq_mhz(&g.cpus, "scaling_cur_freq") {
                    Some(mhz) => Field::os(mhz),
                    None => Field::not_reported(),
                },
            ));
        }
        return;
    }

    // No cpufreq at all, which is the normal state inside a VM: the host owns
    // the P-states. Measure, and say that it is a measurement.
    match (probes.measure_mhz)() {
        Some(mhz) => {
            r.clocks.core_mhz = Field::measured(mhz);
            r.note(
                "No cpufreq interface; the core clock is measured with a dependent-instruction \
                 chain.",
            );
        }
        None => {
            // /proc/cpuinfo's "cpu MHz" is the kernel's own figure. On x86
            // without cpufreq it is usually the invariant TSC rate rather than
            // the live clock, so it is a fallback, not a preference.
            let from_cpuinfo = cpuinfo_any(blocks, "cpu MHz")
                .and_then(|v| v.parse::<f64>().ok())
                .filter(|&v| v > 0.0);
            r.clocks.core_mhz = match from_cpuinfo {
                Some(mhz) => {
                    r.note(
                        "Core clock is /proc/cpuinfo's \"cpu MHz\": there is no cpufreq \
                         interface and the measurement was too noisy to report.",
                    );
                    Field::os(mhz)
                }
                None => Field::no_api(),
            };
        }
    }
    for g in &s.groups {
        r.clocks
            .per_cluster_mhz
            .push((g.name.clone(), Field::no_api()));
    }
}

fn fill_mainboard(
    root: &Root,
    r: &mut SystemReport,
    blocks: &[Vec<(String, String)>],
    on_arm: bool,
) {
    let dmi = |leaf: &str| format!("{DMI_ID}/{leaf}");
    let have_dmi = root.exists(DMI_ID);

    if have_dmi {
        r.mainboard.manufacturer = root.field_fw(&dmi("board_vendor"), "DMI board_vendor");
        if !r.mainboard.manufacturer.is_known() {
            r.mainboard.manufacturer = root.field_fw(&dmi("sys_vendor"), "DMI sys_vendor");
        }
        r.mainboard.model = root.field_fw(&dmi("board_name"), "DMI board_name");
        if !r.mainboard.model.is_known() {
            r.mainboard.model = root.field_fw(&dmi("product_name"), "DMI product_name");
        }
        r.mainboard.revision = root.field_fw(&dmi("board_version"), "DMI board_version");
        r.mainboard.bios_vendor = root.field_fw(&dmi("bios_vendor"), "DMI bios_vendor");
        r.mainboard.bios_version = root.field_fw(&dmi("bios_version"), "DMI bios_version");
        r.mainboard.bios_date = root.field_fw(&dmi("bios_date"), "DMI bios_date");
        // These two are mode 0400: an EACCES here means the value exists and
        // root would see it, which is a different statement from "absent".
        r.mainboard.uuid = root.field_fw(
            &dmi("product_uuid"),
            "DMI product_uuid is readable only by root",
        );
        r.mainboard.serial = root.field_fw(
            &dmi("board_serial"),
            "DMI board_serial is readable only by root",
        );
    } else {
        // No SMBIOS: almost every ARM board, and some embedded x86. The device
        // tree describes the board instead.
        let model = root.firmware("/proc/device-tree/model").ok();
        let compatible = root
            .bytes("/proc/device-tree/compatible")
            .ok()
            .map(|b| parse_dt_compatible(&b))
            .unwrap_or_default();
        if model.is_none() && compatible.is_empty() {
            for f in [
                &mut r.mainboard.manufacturer,
                &mut r.mainboard.model,
                &mut r.mainboard.revision,
                &mut r.mainboard.bios_vendor,
                &mut r.mainboard.bios_version,
                &mut r.mainboard.bios_date,
                &mut r.mainboard.uuid,
                &mut r.mainboard.serial,
            ] {
                *f = Field::no_api();
            }
            r.note("Neither DMI nor a device tree is present, so the board cannot be identified.");
        } else {
            r.mainboard.model = Field::from_opt(model, Source::Firmware, Missing::NotReported);
            // "vendor,board" — the part before the comma is the vendor's
            // device-tree prefix, which is as close to a manufacturer as the
            // device tree gets.
            r.mainboard.manufacturer = Field::from_opt(
                compatible
                    .first()
                    .and_then(|c| c.split(',').next())
                    .filter(|v| !v.is_empty())
                    .map(str::to_string),
                Source::Firmware,
                Missing::NotReported,
            );
            // No property read here carries a board revision. `compatible` is
            // an identifier — and its vendor prefix is already the
            // manufacturer above, so putting it here would show one datum
            // twice under two labels, one of them wrong.
            r.mainboard.revision = Field::not_reported();
            for f in [
                &mut r.mainboard.bios_vendor,
                &mut r.mainboard.bios_version,
                &mut r.mainboard.bios_date,
            ] {
                *f = Field::no_api();
            }
            r.mainboard.uuid = Field::no_api();
            r.mainboard.serial = root.field_fw(
                "/proc/device-tree/serial-number",
                "device-tree serial-number",
            );
            r.note("No DMI tables; the board is identified from the device tree.");
        }
    }

    // Chipset and southbridge as PCI IDs: a host bridge is class 0x0600 and an
    // ISA bridge 0x0601. Hex, because naming them needs a database.
    let have_pci = root.exists(PCI_DEVICES);
    r.mainboard.chipset = match root.pci_id_of_class("0600") {
        Some(id) => Field::os(format!("PCI host bridge {id}")),
        // Most ARM SoCs have no PCI root complex at all, and then there is no
        // northbridge to name rather than one we failed to read.
        None if !have_pci => Field::na(),
        None => Field::not_reported(),
    };
    r.mainboard.southbridge = match root.pci_id_of_class("0601") {
        Some(id) => Field::os(format!("PCI ISA bridge {id}")),
        None if !have_pci => Field::na(),
        None => Field::not_reported(),
    };
    // Super-I/O lives behind ioport 0x2e/0x4e; reaching it needs CAP_SYS_RAWIO
    // and a vendor-specific unlock sequence.
    r.mainboard.lpcio = if have_pci {
        Field::needs_driver("Super-I/O probing needs port I/O")
    } else {
        Field::na()
    };

    r.mainboard.cpu_microcode = if on_arm {
        // ARM cores have no field-updatable microcode layer.
        Field::na()
    } else {
        match cpuinfo_any(blocks, "microcode") {
            Some(v) => Field::os(v.to_string()),
            None => Field::not_reported(),
        }
    };
    if !on_arm && !r.cpu.revision.is_known() {
        // The model documents CpuIdent::revision as the microcode revision on
        // x86, which is the same value the Mainboard tab shows.
        r.cpu.revision = r.mainboard.cpu_microcode.clone();
    }
}

fn fill_memory(root: &Root, r: &mut SystemReport, root_user: bool) {
    // MemTotal is what the kernel can hand out, which is slightly less than
    // the installed total; the installed figure comes from DMI type 17 when it
    // is readable.
    r.memory.total_bytes = match root.text("/proc/meminfo") {
        Ok(text) => match meminfo_total_kb(&text) {
            Some(kb) => Field::os(kb * 1024),
            None => Field::not_reported(),
        },
        Err(e) => Field::Unknown(e.missing("/proc/meminfo")),
    };

    // Timings are in the SPD EEPROM, reachable only over the memory
    // controller's SMBus through a driver (i2c-i801 plus ee1004/at24).
    for f in [
        &mut r.memory.cas_latency,
        &mut r.memory.trcd,
        &mut r.memory.trp,
        &mut r.memory.tras,
        &mut r.memory.trc,
    ] {
        *f = Field::needs_driver("SPD over SMBus (i2c-dev plus ee1004)");
    }
    r.memory.command_rate = Field::needs_driver("SPD over SMBus (i2c-dev plus ee1004)");
    r.memory.bandwidth_mb_s = Field::not_reported();
    r.memory.channels = Field::not_reported();

    // Whether this machine has SMBIOS at all, which is what separates "root
    // would show you the memory type" from "there is nothing to show".
    let have_dmi = root.exists(DMI_ID) || root.exists(DMI_ENTRIES);
    let table = root.bytes(DMI_TABLE);
    let devices = match &table {
        Ok(buf) => Some(parse_memory_devices(buf)),
        Err(ReadErr::Denied) | Err(ReadErr::Absent) => {
            // Per-entry files carry the same structures. The directory listing
            // is world-readable even though each `raw` is 0400, so the slot
            // count is knowable without being root.
            root.dmi_entry_devices()
        }
        Err(e) => {
            r.note(format!("{DMI_TABLE}: {}", e.missing("raw DMI tables")));
            None
        }
    };

    match devices {
        Some(d) if !d.modules.is_empty() || !d.locked.is_empty() => {
            let populated = d.modules.len();
            let locked = d.locked.len();
            r.memory.kind = match d.modules.iter().find_map(|m| m.kind.value().cloned()) {
                Some(k) => Field::fw(k),
                // A slot whose record is locked may be the one holding memory,
                // so this is a privilege away, not unreported.
                None if locked > 0 => Field::needs_priv("raw DMI tables"),
                None => Field::not_reported(),
            };
            r.memory.dram_mhz = match d.configured_mhz {
                Some(mhz) => Field::fw(mhz),
                None if locked > 0 => Field::needs_priv("raw DMI tables"),
                None => Field::not_reported(),
            };
            if locked == 0 {
                r.note(format!(
                    "SMBIOS type 17 reports {populated} populated of {} memory device slots.",
                    d.slots
                ));
            } else {
                // A type 17 structure exists per socket whether or not it
                // holds a module, so an unreadable record says nothing about
                // whether its slot is populated.
                r.note(format!(
                    "{} memory device slots are listed under {DMI_ENTRIES}; {locked} of their \
                     SMBIOS records {}, so how many slots hold memory is not known.",
                    d.slots,
                    if root_user {
                        "could not be read even as root"
                    } else {
                        "need root to read"
                    }
                ));
                if populated > 0 {
                    r.note(format!(
                        "{populated} of those records did decode and describe installed memory."
                    ));
                }
            }
            r.memory.modules = d.modules;
            r.memory.modules.extend(d.locked);
        }
        Some(d) => {
            r.memory.kind = Field::not_reported();
            r.memory.dram_mhz = Field::not_reported();
            if d.slots > 0 {
                r.note(format!(
                    "SMBIOS reports {} memory device slots, all empty.",
                    d.slots
                ));
            }
        }
        None => {
            let why = match &table {
                // Readable but empty, or a read that failed outright:
                // privilege is not what stands in the way.
                Err(ReadErr::Unusable) => Missing::NotReported,
                Err(ReadErr::Failed(m)) => Missing::Error(m.clone()),
                // A device-tree board has no SMBIOS, so no privilege would
                // reveal a memory type that was never described.
                _ if !have_dmi => Missing::NoPlatformApi,
                // The interface itself is missing, not the permission for it.
                _ if !root.exists(DMI_FIRMWARE) => {
                    Missing::NeedsDriver("the dmi-sysfs kernel module (modprobe dmi-sysfs)")
                }
                _ if root_user => Missing::NotReported,
                _ => Missing::NeedsPrivilege("raw DMI tables"),
            };
            r.memory.kind = Field::Unknown(why.clone());
            r.memory.dram_mhz = Field::Unknown(why);
        }
    }
}

fn fill_graphics(root: &Root, r: &mut SystemReport) {
    for card in root.drm_cards() {
        let (gpu, driver) = root.collect_gpu(&card);
        if let Some(d) = driver {
            r.note(format!("{card} is driven by the {d} DRM driver."));
        }
        if gpu.name.is_known() || gpu.vendor.is_known() {
            r.gpus.push(gpu);
        }
    }
    if r.gpus.is_empty() {
        r.note("No DRM device under /sys/class/drm; this kernel exposes no graphics device.");
    }
}

/// Re-read only the clocks, under the same root.
///
/// `measure_mhz` is consulted only when there is no cpufreq interface, and the
/// quick variant belongs there: a refresh tick wants the current P-state, not
/// a hunt for the peak.
pub fn refresh_clocks_from_root(
    root: &Root,
    r: &mut SystemReport,
    s: &CpuSurvey,
    measure_mhz: &dyn Fn() -> Option<f64>,
) {
    if s.cpufreq {
        if let Some(khz) = s
            .reference_cpu(root)
            .and_then(|c| root.cpufreq_khz(c, "scaling_cur_freq"))
            .filter(|&v| v > 0)
        {
            r.clocks.core_mhz = Field::os(khz as f64 / 1000.0);
        }
        for (name, slot) in r.clocks.per_cluster_mhz.iter_mut() {
            if let Some(g) = s.groups.iter().find(|g| &g.name == name) {
                if let Some(mhz) = root.max_cpufreq_mhz(&g.cpus, "scaling_cur_freq") {
                    *slot = Field::os(mhz);
                }
            }
        }
        return;
    }
    if let Some(mhz) = measure_mhz() {
        r.clocks.core_mhz = Field::measured(mhz);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arm;

    // ---- read outcomes

    #[test]
    fn missing_reasons_distinguish_absent_denied_and_truncated() {
        assert_eq!(
            ReadErr::Absent.missing("root"),
            Missing::NoPlatformApi,
            "a file that is not there means the interface is not there"
        );
        assert_eq!(
            ReadErr::Denied.missing("root"),
            Missing::NeedsPrivilege("root")
        );
        assert_eq!(ReadErr::Unusable.missing("root"), Missing::NotReported);
        assert_eq!(
            ReadErr::NoDriver("modprobe msr").missing("root"),
            Missing::NeedsDriver("modprobe msr"),
            "an unloaded module is not an absent interface"
        );
        assert!(matches!(
            ReadErr::Failed("EIO".into()).missing("root"),
            Missing::Error(_)
        ));
    }

    #[test]
    fn a_sysfs_zero_is_a_value_and_only_firmware_strings_are_filtered() {
        // The regression this pins: "0" is a firmware placeholder but a
        // perfectly good package id, core id or CPU list. Rejecting it in the
        // numeric readers cost a physical core and a cache instance count.
        assert_eq!(sysfs_u64("0\n"), Ok(0));
        assert_eq!(sysfs_value("0\n").as_deref(), Ok("0"));
        assert_eq!(sysfs_value("0-0\n").as_deref(), Ok("0-0"));
        assert_eq!(sysfs_u64("12\n"), Ok(12));
        assert_eq!(sysfs_value("  \n"), Err(ReadErr::Unusable));
        assert_eq!(sysfs_u64("Data\n"), Err(ReadErr::Unusable));

        assert_eq!(firmware_value("0\n"), Err(ReadErr::Unusable));
        assert_eq!(
            firmware_value("To be filled by O.E.M."),
            Err(ReadErr::Unusable)
        );
        assert_eq!(
            firmware_value("ASUSTeK COMPUTER INC.\n").as_deref(),
            Ok("ASUSTeK COMPUTER INC.")
        );
    }

    #[test]
    fn firmware_placeholders_are_not_values() {
        assert!(is_placeholder("To be filled by O.E.M."));
        assert!(is_placeholder("Default string"));
        assert!(is_placeholder("Unknown"));
        assert!(is_placeholder("0000000000"));
        assert!(!is_placeholder("ASUSTeK COMPUTER INC."));
    }

    // ---- sysfs scalars

    #[test]
    fn cache_sizes_parse_their_suffix() {
        assert_eq!(parse_size_suffix("32K"), Some(32 * 1024));
        assert_eq!(parse_size_suffix("1024K"), Some(1024 * 1024));
        assert_eq!(parse_size_suffix("8M"), Some(8 * 1024 * 1024));
        assert_eq!(parse_size_suffix("  512K\n"), Some(512 * 1024));
        assert_eq!(parse_size_suffix("2G"), Some(2 * 1024 * 1024 * 1024));
        // A bare number is bytes, not an assumed unit.
        assert_eq!(parse_size_suffix("4096"), Some(4096));
        assert_eq!(parse_size_suffix(""), None);
        assert_eq!(parse_size_suffix("K"), None);
        assert_eq!(parse_size_suffix("eight megs"), None);
    }

    #[test]
    fn cpu_lists_expand_ranges_and_singletons() {
        assert_eq!(parse_cpu_list("0-3"), vec![0, 1, 2, 3]);
        assert_eq!(parse_cpu_list("0,2,4"), vec![0, 2, 4]);
        assert_eq!(parse_cpu_list("0-1,8-9\n"), vec![0, 1, 8, 9]);
        assert_eq!(parse_cpu_list("7"), vec![7]);
        assert_eq!(parse_cpu_list("0"), vec![0]);
        assert!(parse_cpu_list("").is_empty());
        // A reversed or absurd range is a corrupt read, not a huge machine.
        assert!(parse_cpu_list("9-2").is_empty());
        assert!(parse_cpu_list("0-99999").is_empty());
    }

    #[test]
    fn sharing_masks_compare_equal_when_they_name_the_same_cpus() {
        assert_eq!(shared_mask("0"), vec![0]);
        assert_eq!(shared_mask("8,0"), shared_mask("0,8"));
        assert_eq!(shared_mask("0-1"), shared_mask("1,0,1"));
        assert!(shared_mask("").is_empty());
    }

    #[test]
    fn only_online_cpus_are_kept() {
        let present: Vec<u32> = (0..16).collect();
        // nosmt: the sibling threads are present but never brought up.
        assert_eq!(online_subset(&present, "0-7\n"), (0..8).collect::<Vec<_>>());
        assert_eq!(online_subset(&present, "0\n"), vec![0]);
        assert_eq!(online_subset(&present, "0-15"), present);
        // An unreadable or empty mask keeps nothing, which is why the backend
        // falls back to the per-CPU attribute instead of trusting this.
        assert!(online_subset(&present, "").is_empty());

        assert_eq!(online_flag("1\n"), Some(true));
        assert_eq!(online_flag("0\n"), Some(false));
        assert_eq!(online_flag(""), None);
    }

    #[test]
    fn hex_ids_parse_with_or_without_the_prefix() {
        assert_eq!(parse_hex_id("0x1002"), Some(0x1002));
        assert_eq!(parse_hex_id("10de"), Some(0x10de));
        assert_eq!(parse_hex_id(" 0xd08\n"), Some(0xd08));
        assert_eq!(parse_hex_id("zz"), None);
    }

    #[test]
    fn meminfo_total_is_read_in_kilobytes() {
        let text = "MemTotal:       32817884 kB\nMemFree:         1234 kB\n";
        assert_eq!(meminfo_total_kb(text), Some(32_817_884));
        assert_eq!(meminfo_total_kb("MemFree: 1 kB\n"), None);
        assert_eq!(meminfo_total_kb("MemTotal:  nonsense\n"), None);
    }

    // ---- /proc/cpuinfo

    const CPUINFO_ARM: &str = "\
processor\t: 0
BogoMIPS\t: 48.00
Features\t: fp asimd evtstrm aes pmull sha1 sha2 crc32
CPU implementer\t: 0x41
CPU architecture: 8
CPU variant\t: 0x0
CPU part\t: 0xd08
CPU revision\t: 3

processor\t: 1
CPU implementer\t: 0x41
CPU part\t: 0xd03
CPU revision\t: 4
";

    const CPUINFO_X86: &str = "\
processor\t: 0
vendor_id\t: GenuineIntel
cpu family\t: 6
model\t\t: 158
model name\t: Intel(R) Core(TM) i7-8700K CPU @ 3.70GHz
stepping\t: 10
microcode\t: 0xf4
cpu MHz\t\t: 4100.123
cache size\t: 12288 KB

processor\t: 1
cpu MHz\t\t: 3700.000
";

    #[test]
    fn cpuinfo_splits_into_per_processor_blocks() {
        let b = parse_cpuinfo(CPUINFO_ARM);
        assert_eq!(b.len(), 2);
        assert_eq!(block_get(&b[0], "CPU part"), Some("0xd08"));
        assert_eq!(block_get(&b[1], "CPU part"), Some("0xd03"));
        assert_eq!(block_get(&b[1], "BogoMIPS"), None);
        // Lookups are case-insensitive because the keys are not consistent
        // across architectures.
        assert_eq!(block_get(&b[0], "cpu implementer"), Some("0x41"));
    }

    #[test]
    fn cpuinfo_finds_keys_that_appear_in_only_one_block() {
        let b = parse_cpuinfo(CPUINFO_X86);
        assert_eq!(cpuinfo_any(&b, "microcode"), Some("0xf4"));
        assert_eq!(cpuinfo_any(&b, "cpu MHz"), Some("4100.123"));
        assert_eq!(
            cpuinfo_any(&b, "model name"),
            Some("Intel(R) Core(TM) i7-8700K CPU @ 3.70GHz")
        );
        assert_eq!(cpuinfo_any(&b, "not a key"), None);
    }

    #[test]
    fn a_midr_is_rebuilt_from_the_decoded_cpuinfo_fields() {
        let b = parse_cpuinfo(CPUINFO_ARM);
        let raw = midr_from_cpuinfo(&b).expect("implementer and part are present");
        let m = arm::Midr::decode(raw);
        assert_eq!(m.implementer, 0x41);
        assert_eq!(m.part_num, 0xD08);
        assert_eq!(m.revision, 3);
        assert_eq!(m.part_name(), Some("Cortex-A72"));
        // An x86 /proc/cpuinfo has no MIDR to rebuild.
        assert_eq!(midr_from_cpuinfo(&parse_cpuinfo(CPUINFO_X86)), None);
    }

    #[test]
    fn hwcap_tokens_are_matched_whole() {
        let b = parse_cpuinfo(CPUINFO_ARM);
        assert!(cpuinfo_has_hwcap(&b, "asimd"));
        assert!(cpuinfo_has_hwcap(&b, "pmull"));
        // "sha1" is listed but "sha" alone is not a token on that line.
        assert!(cpuinfo_has_hwcap(&b, "sha1"));
        assert!(!cpuinfo_has_hwcap(&b, "sha"));
        assert!(!cpuinfo_has_hwcap(&b, "sme"));
        assert!(!cpuinfo_has_hwcap(&parse_cpuinfo(CPUINFO_X86), "asimd"));
    }

    #[test]
    fn os_release_strips_quotes_and_comments() {
        let kv = parse_os_release(
            "# a comment\nNAME=\"Debian GNU/Linux\"\nVERSION=\"12 (bookworm)\"\nID=debian\nVERSION_ID=\"12\"\nEMPTY=\n",
        );
        assert_eq!(os_release_get(&kv, "NAME"), Some("Debian GNU/Linux"));
        assert_eq!(os_release_get(&kv, "VERSION"), Some("12 (bookworm)"));
        assert_eq!(os_release_get(&kv, "ID"), Some("debian"));
        assert_eq!(os_release_get(&kv, "EMPTY"), None);
        assert_eq!(os_release_get(&kv, "PRETTY_NAME"), None);
    }

    #[test]
    fn device_tree_compatible_is_a_nul_separated_list() {
        let v = parse_dt_compatible(b"raspberrypi,4-model-b\0brcm,bcm2711\0");
        assert_eq!(v, vec!["raspberrypi,4-model-b", "brcm,bcm2711"]);
        assert!(parse_dt_compatible(b"").is_empty());
    }

    // ---- caches

    #[test]
    fn cache_type_strings_map_to_the_model_kinds() {
        assert_eq!(cache_kind("Data"), Some(CacheKind::Data));
        assert_eq!(cache_kind("Instruction\n"), Some(CacheKind::Instruction));
        assert_eq!(cache_kind("Unified"), Some(CacheKind::Unified));
        assert_eq!(cache_kind("Nonsense"), None);
    }

    /// One cache entry, named by the CPUs that share it.
    fn entry(level: u8, kind: CacheKind, size_bytes: u64, shared: &str) -> CacheEntry {
        CacheEntry {
            level,
            kind,
            size_bytes,
            ways: Some(8),
            line_bytes: Some(64),
            sets: None,
            shared: shared_mask(shared),
        }
    }

    #[test]
    fn private_caches_are_counted_once_per_core() {
        // Eight cores, no SMT: each L1d is shared by one CPU, so cpu0's mask is
        // the single-element list "0" — which an earlier placeholder filter
        // threw away, collapsing the count to 1.
        let all: Vec<CacheEntry> = (0..8)
            .map(|c| entry(1, CacheKind::Data, 32 * 1024, &c.to_string()))
            .collect();
        let own = vec![all[0].clone()];
        let out = caches_from_entries(&own, &all);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].instances, 8, "one L1d per core");
        assert_eq!(out[0].shared_by, Some(1));
    }

    #[test]
    fn offline_siblings_do_not_inflate_the_instance_count() {
        // 8c/16t booted with nosmt: all 16 CPUs are present, 8 are online, and
        // only the online ones appear in a sharing mask. Scaling the present
        // count by the share count would have said 16 L1d instances.
        let all: Vec<CacheEntry> = (0..8)
            .map(|c| entry(1, CacheKind::Data, 32 * 1024, &c.to_string()))
            .collect();
        let out = caches_from_entries(&all[..1], &all);
        assert_eq!(out[0].instances, 8);
    }

    #[test]
    fn a_hybrid_part_counts_each_geometry_separately() {
        // 8 P cores with SMT (per-core 1.25 MB L2) plus two 4-core E clusters
        // (2 MB shared L2), the layout of a 12900K.
        let mut all = Vec::new();
        for core in 0..8u32 {
            let threads = format!("{},{}", core * 2, core * 2 + 1);
            // Both threads of the core see the same L2 instance.
            for _ in 0..2 {
                all.push(entry(2, CacheKind::Unified, 1280 * 1024, &threads));
            }
        }
        for cluster in 0..2u32 {
            let cpus = format!("{}-{}", 16 + cluster * 4, 19 + cluster * 4);
            for _ in 0..4 {
                all.push(entry(2, CacheKind::Unified, 2048 * 1024, &cpus));
            }
        }
        // Read from a P core: the P-core L2 geometry is what gets described.
        let out = caches_from_entries(&all[..1], &all);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].size_bytes, 1280 * 1024);
        assert_eq!(
            out[0].instances, 8,
            "eight P-core L2s; dividing 24 logical CPUs by 2 would have said 12"
        );
        assert_eq!(out[0].shared_by, Some(2));

        // And from an E core, the other geometry, counted on its own terms.
        let e = all.last().cloned().expect("the E clusters were pushed");
        let out = caches_from_entries(&[e], &all);
        assert_eq!(out[0].size_bytes, 2048 * 1024);
        assert_eq!(out[0].instances, 2);
        assert_eq!(out[0].shared_by, Some(4));
    }

    #[test]
    fn a_cache_with_no_sharing_mask_claims_one_instance() {
        let bare = entry(3, CacheKind::Unified, 32 * 1024 * 1024, "");
        let out = caches_from_entries(std::slice::from_ref(&bare), std::slice::from_ref(&bare));
        assert_eq!(out[0].instances, 1);
        assert_eq!(out[0].shared_by, None, "no mask is not a share count of 0");
    }

    #[test]
    fn caches_are_ordered_the_way_the_tab_reads() {
        let all = vec![
            entry(3, CacheKind::Unified, 16 * 1024 * 1024, "0-7"),
            entry(1, CacheKind::Data, 32 * 1024, "0"),
            entry(2, CacheKind::Unified, 512 * 1024, "0"),
            entry(1, CacheKind::Instruction, 32 * 1024, "0"),
        ];
        let out = caches_from_entries(&all, &all);
        let order: Vec<(u8, CacheKind)> = out.iter().map(|c| (c.level, c.kind)).collect();
        assert_eq!(
            order,
            vec![
                (1, CacheKind::Instruction),
                (1, CacheKind::Data),
                (2, CacheKind::Unified),
                (3, CacheKind::Unified),
            ]
        );
    }

    // ---- topology

    #[test]
    fn intel_core_types_are_named_and_unknown_ones_are_shown_raw() {
        assert_eq!(intel_core_type_name(0x40), "Performance (Core)");
        assert_eq!(intel_core_type_name(0x20), "Efficiency (Atom)");
        assert_eq!(intel_core_type_name(0x7), "core type 0x07");
    }

    #[test]
    fn a_single_group_is_not_a_cluster_breakdown() {
        let mut one = BTreeMap::new();
        one.insert(0xD08u64, ("Cortex-A72".to_string(), vec![0, 1]));
        assert_eq!(finish_groups(one, 2), Grouping::Uniform);

        let mut two = BTreeMap::new();
        two.insert(0xD03u64, ("Cortex-A53".to_string(), vec![0, 1, 2, 3]));
        two.insert(0xD08u64, ("Cortex-A72".to_string(), vec![4, 5]));
        let Grouping::Clusters(g) = finish_groups(two, 6) else {
            panic!("two designs covering every CPU is a cluster breakdown");
        };
        assert_eq!(g.len(), 2);
        assert_eq!(g[0].name, "Cortex-A53");
        assert_eq!(g[1].cpus, vec![4, 5]);
    }

    #[test]
    fn a_grouping_that_misses_cpus_is_not_reported_as_one() {
        // A container pinned to two P and two E CPUs of a 24-thread hybrid
        // part: both designs appear, but the counts would be a quarter of the
        // truth and would still be shown beside "24 threads".
        let mut partial = BTreeMap::new();
        partial.insert(0x40u64, ("Performance (Core)".to_string(), vec![0, 1]));
        partial.insert(0x20u64, ("Efficiency (Atom)".to_string(), vec![16, 17]));
        assert_eq!(
            finish_groups(partial, 24),
            Grouping::Partial {
                covered: 4,
                expected: 24
            }
        );
    }

    #[test]
    fn a_cpu_id_past_the_fixed_set_is_refused_rather_than_set() {
        // libc's Linux CPU_SET indexes its bitmap array unchecked, so this
        // bound is the only thing that keeps the index in range.
        assert!(cpu_fits_in_set(0, 1024));
        assert!(cpu_fits_in_set(1023, 1024));
        assert!(!cpu_fits_in_set(1024, 1024));
        assert!(!cpu_fits_in_set(u32::MAX, 1024));
    }

    // ---- PCI

    #[test]
    fn known_pci_vendors_are_named_and_others_are_not_guessed() {
        assert_eq!(pci_vendor_name(0x1002), Some("AMD"));
        assert_eq!(pci_vendor_name(0x10de), Some("NVIDIA"));
        assert_eq!(pci_vendor_name(0x8086), Some("Intel"));
        assert_eq!(pci_vendor_name(0x1a03), Some("ASPEED"));
        assert_eq!(pci_vendor_name(0x1234), None);
    }

    // ---- SMBIOS

    /// Build one type 17 structure with the given 16-bit size field.
    fn type17(size_w: u16, ext_mb: u32, locator: &str) -> Vec<u8> {
        type17_of_kind(size_w, ext_mb, locator, 0x1A, 3200, 2933)
    }

    fn type17_of_kind(
        size_w: u16,
        ext_mb: u32,
        locator: &str,
        kind: u8,
        rated_mts: u16,
        configured_mts: u16,
    ) -> Vec<u8> {
        let mut d = vec![0u8; 0x28];
        d[0] = 17;
        d[1] = 0x28;
        d[2..4].copy_from_slice(&0x1100u16.to_le_bytes());
        d[0x08..0x0A].copy_from_slice(&72u16.to_le_bytes()); // total width: ECC
        d[0x0A..0x0C].copy_from_slice(&64u16.to_le_bytes()); // data width
        d[0x0C..0x0E].copy_from_slice(&size_w.to_le_bytes());
        d[0x10] = 1; // device locator
        d[0x11] = 2; // bank locator
        d[0x12] = kind;
        d[0x13..0x15].copy_from_slice(&(1u16 << 14).to_le_bytes()); // unbuffered
        d[0x15..0x17].copy_from_slice(&rated_mts.to_le_bytes());
        d[0x17] = 3; // manufacturer
        d[0x18] = 4; // serial
        d[0x19] = 5; // asset tag
        d[0x1A] = 6; // part number
        d[0x1C..0x20].copy_from_slice(&ext_mb.to_le_bytes());
        d[0x20..0x22].copy_from_slice(&configured_mts.to_le_bytes());
        d[0x26..0x28].copy_from_slice(&1200u16.to_le_bytes()); // configured mV

        let mut out = d;
        for s in [
            locator,
            "BANK 0",
            "Corsair",
            "DEADBEEF",
            "Not Specified",
            "CMK32GX4M2",
        ] {
            out.extend_from_slice(s.as_bytes());
            out.push(0);
        }
        out.push(0);
        out
    }

    fn end_of_table() -> Vec<u8> {
        vec![127, 4, 0x00, 0x7F, 0, 0]
    }

    #[test]
    fn the_structure_walker_follows_the_string_table() {
        let mut buf = type17(0x7FFF, 32768, "DIMM_A1");
        buf.extend(end_of_table());
        let s = dmi_structs(&buf);
        assert_eq!(s.len(), 1, "the end-of-table marker stops the walk");
        assert_eq!(s[0].ty, 17);
        assert_eq!(s[0].strings.len(), 6);
        assert_eq!(s[0].string_at(0x10).as_deref(), Some("DIMM_A1"));
        assert_eq!(s[0].string_at(0x1A).as_deref(), Some("CMK32GX4M2"));
        // Index 0 means unset, and a vendor placeholder is not a value.
        assert_eq!(s[0].string_at(0x19), None);
        assert_eq!(s[0].string_at(0x0F), None);
    }

    #[test]
    fn a_structure_with_no_strings_is_still_walked() {
        // Type 4, length 4, then the two NULs that stand in for an empty set.
        let buf = [4u8, 4, 0, 1, 0, 0, 17, 4, 0, 2, 0, 0];
        let s = dmi_structs(&buf);
        assert_eq!(s.len(), 2);
        assert_eq!(s[0].ty, 4);
        assert_eq!(s[1].ty, 17);
        assert!(s[0].strings.is_empty());
    }

    #[test]
    fn extended_size_and_the_kilobyte_flag_both_decode() {
        let d = parse_memory_devices(&type17(0x7FFF, 32768, "DIMM_A1"));
        assert_eq!(d.modules.len(), 1);
        assert_eq!(
            d.modules[0].size_bytes.value().copied(),
            Some(32 * 1024 * 1024 * 1024),
            "0x7FFF escapes to the extended 32-bit field, in megabytes"
        );

        // Bit 15 set: the remaining bits are kilobytes.
        let d = parse_memory_devices(&type17(0x8000 | 512, 0, "DIMM_A1"));
        assert_eq!(d.modules[0].size_bytes.value().copied(), Some(512 * 1024));

        // Plain value: megabytes.
        let d = parse_memory_devices(&type17(8192, 0, "DIMM_A1"));
        assert_eq!(
            d.modules[0].size_bytes.value().copied(),
            Some(8192 * 1024 * 1024)
        );

        // Firmware does not know.
        let d = parse_memory_devices(&type17(0xFFFF, 0, "DIMM_A1"));
        assert_eq!(d.modules[0].size_bytes, Field::not_reported());
    }

    #[test]
    fn empty_slots_are_counted_but_not_reported_as_modules() {
        let mut buf = type17(0x7FFF, 16384, "DIMM_A1");
        buf.extend(type17(0, 0, "DIMM_A2"));
        buf.extend(type17(0, 0, "DIMM_B2"));
        buf.extend(end_of_table());
        let d = parse_memory_devices(&buf);
        assert_eq!(d.slots, 3);
        assert_eq!(d.modules.len(), 1);
        assert_eq!(d.modules[0].slot, "DIMM_A1");
        assert!(d.locked.is_empty(), "a decoded table locks nothing");
    }

    #[test]
    fn type17_details_decode_to_the_right_units() {
        let d = parse_memory_devices(&type17(0x7FFF, 32768, "DIMM_A1"));
        let m = &d.modules[0];
        assert_eq!(m.kind.value().map(String::as_str), Some("DDR4"));
        assert_eq!(m.manufacturer.value().map(String::as_str), Some("Corsair"));
        assert_eq!(
            m.part_number.value().map(String::as_str),
            Some("CMK32GX4M2")
        );
        assert_eq!(m.serial.value().map(String::as_str), Some("DEADBEEF"));
        // 3200 MT/s is a 1600 MHz clock.
        assert_eq!(m.rated_mhz.value().copied(), Some(1600.0));
        assert_eq!(m.voltage.value().copied(), Some(1.2));
        assert_eq!(m.ecc.value().copied(), Some(true), "72 bits over 64 is ECC");
        assert_eq!(m.registered.value().copied(), Some(false));
        // DMI has no manufacture date for a memory device.
        assert_eq!(m.week_year, Field::no_api());
        assert_eq!(d.configured_mhz, Some(2933.0 / 2.0));
    }

    #[test]
    fn single_data_rate_memory_is_not_halved() {
        // A PC133 module: SMBIOS type 0x0F, 133 MT/s, which is a 133 MHz clock
        // and not the 66.5 MHz an unconditional halving produced.
        let d = parse_memory_devices(&type17_of_kind(256, 0, "DIMM0", 0x0F, 133, 133));
        let m = &d.modules[0];
        assert_eq!(m.kind.value().map(String::as_str), Some("SDRAM"));
        assert_eq!(m.rated_mhz.value().copied(), Some(133.0));
        assert_eq!(d.configured_mhz, Some(133.0));

        // An unrecognised type code gives no divisor, so the clock is withheld
        // rather than guessed; the module itself is still reported.
        let d = parse_memory_devices(&type17_of_kind(8192, 0, "DIMM0", 0x02, 6400, 6400));
        assert_eq!(d.modules.len(), 1);
        assert_eq!(d.modules[0].rated_mhz, Field::not_reported());
        assert_eq!(d.configured_mhz, None);
        assert_eq!(transfers_per_clock(0x02), None);
        assert_eq!(transfers_per_clock(0x22), Some(2.0));
    }

    #[test]
    fn a_locked_slot_promises_only_what_root_could_actually_read() {
        let m = locked_module("17-3");
        assert_eq!(m.slot, "SMBIOS 17-3");
        assert_eq!(m.size_bytes, Field::needs_priv("raw DMI tables"));
        // DMI carries no manufacture date at all, so root would not reveal one.
        assert_eq!(m.week_year, Field::no_api());
    }

    #[test]
    fn a_truncated_table_yields_what_was_complete_and_does_not_panic() {
        let full = type17(0x7FFF, 32768, "DIMM_A1");
        for cut in 1..full.len() {
            let d = parse_memory_devices(&full[..cut]);
            assert!(d.modules.len() <= 1);
        }
        assert!(parse_memory_devices(&[]).modules.is_empty());
        assert!(parse_memory_devices(&[17, 2, 0, 0]).modules.is_empty());
        assert!(dmi_structs(&[0xFF; 3]).is_empty());
    }

    #[test]
    fn the_socket_designation_comes_from_type_4() {
        // Type 4, length 0x2A, socket designation = string 1.
        let mut d = vec![0u8; 0x2A];
        d[0] = 4;
        d[1] = 0x2A;
        d[0x04] = 1;
        let mut buf = d;
        buf.extend_from_slice(b"LGA1700\0\0");
        buf.extend(type17(0x7FFF, 16384, "DIMM_A1"));
        assert_eq!(dmi_socket_designation(&buf).as_deref(), Some("LGA1700"));
        // Type 17 alone says nothing about the socket.
        assert_eq!(dmi_socket_designation(&type17(8192, 0, "DIMM_A1")), None);
    }

    #[test]
    fn memory_type_codes_map_only_where_they_are_known() {
        assert_eq!(dmi_memory_type(0x1A), Some("DDR4"));
        assert_eq!(dmi_memory_type(0x22), Some("DDR5"));
        assert_eq!(dmi_memory_type(0x23), Some("LPDDR5"));
        // 0x02 is SMBIOS's own "Unknown": carrying it forward as a value would
        // put the word "Unknown" in the Type row as if it were a memory kind.
        assert_eq!(dmi_memory_type(0x02), None);
        assert_eq!(dmi_memory_type(0xFE), None);
    }

    // ========================================================== fixture trees
    //
    // Everything below runs the real readers against a directory tree laid out
    // like `/sys` and `/proc`, built here from the layouts the kernel
    // documents (Documentation/ABI/testing/sysfs-devices-system-cpu,
    // sysfs-platform-dmi, the DRM and powercap ABI files). That is the only
    // way to see the half of this backend a parser test cannot reach: which
    // file is consulted for which field, and which `Missing` reason an absent,
    // barred, truncated or incomplete source produces. The trees are code
    // rather than checked-in blobs so that a reader can see what each one
    // claims the machine is.

    // Everything below builds a filesystem fixture, and is compiled off
    // Windows only. The sysfs names these trees must create contain colons -
    // PCI addresses like 0000:00:02.0, powercap zones like intel-rapl:0 - and
    // Windows cannot put a colon in a filename. Those names are the data under
    // test, so rewriting them would test something other than what runs on a
    // Linux machine. The pure text parsers above stay host-independent.
    #[cfg(not(windows))]
    use std::sync::atomic::{AtomicU32, Ordering};
    #[cfg(not(windows))]
    use std::time::{SystemTime, UNIX_EPOCH};

    /// A throwaway filesystem root.
    #[cfg(not(windows))]
    struct Tree {
        base: PathBuf,
    }

    #[cfg(not(windows))]
    impl Tree {
        fn new(tag: &str) -> Tree {
            static SEQ: AtomicU32 = AtomicU32::new(0);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.subsec_nanos())
                .unwrap_or(0);
            let base = std::env::temp_dir().join(format!(
                "xcpuz-{tag}-{}-{nanos}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&base).expect("a temp directory");
            Tree { base }
        }

        fn at(&self, abs: &str) -> PathBuf {
            self.base.join(abs.strip_prefix('/').unwrap_or(abs))
        }

        fn dir(&self, abs: &str) -> &Tree {
            fs::create_dir_all(self.at(abs)).expect("a fixture directory");
            self
        }

        fn raw(&self, abs: &str, contents: &[u8]) -> &Tree {
            let p = self.at(abs);
            if let Some(parent) = p.parent() {
                fs::create_dir_all(parent).expect("a fixture directory");
            }
            fs::write(&p, contents).expect("a fixture file");
            self
        }

        /// A sysfs attribute, with the trailing newline sysfs always writes.
        fn file(&self, abs: &str, contents: &str) -> &Tree {
            self.raw(abs, format!("{contents}\n").as_bytes())
        }

        fn root(&self) -> Root {
            Root::new(&self.base)
        }
    }

    #[cfg(not(windows))]
    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.base);
        }
    }

    /// One `cpuN/cache/indexM` directory.
    #[cfg(not(windows))]
    fn cache_index(t: &Tree, cpu: u32, idx: u32, level: u8, kind: &str, size: &str, shared: &str) {
        let d = format!("/sys/devices/system/cpu/cpu{cpu}/cache/index{idx}");
        t.file(&format!("{d}/level"), &level.to_string());
        t.file(&format!("{d}/type"), kind);
        t.file(&format!("{d}/size"), size);
        t.file(&format!("{d}/shared_cpu_list"), shared);
        t.file(&format!("{d}/ways_of_associativity"), "12");
        t.file(&format!("{d}/coherency_line_size"), "64");
    }

    #[cfg(not(windows))]
    fn topology(t: &Tree, cpu: u32, package: u32, core: u32, siblings: &str) {
        let d = format!("/sys/devices/system/cpu/cpu{cpu}/topology");
        t.file(&format!("{d}/physical_package_id"), &package.to_string());
        t.file(&format!("{d}/core_id"), &core.to_string());
        t.file(&format!("{d}/thread_siblings_list"), siblings);
    }

    #[cfg(not(windows))]
    fn cpufreq(
        t: &Tree,
        cpu: u32,
        cur_khz: u64,
        min_khz: u64,
        max_khz: u64,
        base_khz: Option<u64>,
    ) {
        let d = format!("/sys/devices/system/cpu/cpu{cpu}/cpufreq");
        t.file(&format!("{d}/scaling_cur_freq"), &cur_khz.to_string());
        t.file(&format!("{d}/cpuinfo_min_freq"), &min_khz.to_string());
        t.file(&format!("{d}/cpuinfo_max_freq"), &max_khz.to_string());
        if let Some(b) = base_khz {
            t.file(&format!("{d}/base_frequency"), &b.to_string());
        }
    }

    /// The common `/proc` and `/etc` files every tree needs.
    #[cfg(not(windows))]
    fn base_host(t: &Tree, cpuinfo: &str, mem_total_kb: u64) {
        t.raw("/proc/cpuinfo", cpuinfo.as_bytes());
        t.file(
            "/proc/meminfo",
            &format!("MemTotal:       {mem_total_kb} kB\nMemFree: 100 kB"),
        );
        t.file("/proc/sys/kernel/osrelease", "6.12.9-arch1-1");
        t.file("/proc/sys/kernel/hostname", "fixture");
        t.raw(
            "/etc/os-release",
            b"NAME=\"Debian GNU/Linux\"\nVERSION=\"12 (bookworm)\"\nID=debian\n",
        );
    }

    #[cfg(not(windows))]
    fn full_dmi(t: &Tree) {
        let d = "/sys/class/dmi/id";
        t.file(&format!("{d}/board_vendor"), "ASUSTeK COMPUTER INC.");
        t.file(&format!("{d}/board_name"), "ROG STRIX Z690-A");
        t.file(&format!("{d}/board_version"), "Rev 1.xx");
        t.file(&format!("{d}/sys_vendor"), "ASUS");
        t.file(&format!("{d}/product_name"), "System Product Name");
        t.file(
            &format!("{d}/bios_vendor"),
            "American Megatrends International, LLC.",
        );
        t.file(&format!("{d}/bios_version"), "2103");
        t.file(&format!("{d}/bios_date"), "05/16/2023");
    }

    /// Collect a whole report from a tree, with no live probe standing in for
    /// anything the tree does not state.
    #[cfg(not(windows))]
    fn survey_and_report(root: &Root, on_arm: bool, root_user: bool) -> (CpuSurvey, SystemReport) {
        let probes = HostProbes::filesystem_only(on_arm, root_user);
        let survey = CpuSurvey::take(root, probes.core_type);
        let blocks = root.cpuinfo();
        let mut r = SystemReport::default();
        fill_from_root(root, &mut r, &survey, &blocks, &probes);
        (survey, r)
    }

    #[cfg(not(windows))]
    fn cluster<'a>(r: &'a SystemReport, name: &str) -> &'a CoreCluster {
        r.topology
            .clusters
            .iter()
            .find(|c| c.name == name)
            .unwrap_or_else(|| panic!("no cluster named {name:?}"))
    }

    #[cfg(not(windows))]
    fn cache_of(list: &[CacheLevel], level: u8, kind: CacheKind) -> &CacheLevel {
        list.iter()
            .find(|c| c.level == level && c.kind == kind)
            .unwrap_or_else(|| panic!("no L{level} {:?}", kind))
    }

    // ---------------------------------------------- a hybrid Intel desktop

    /// A 12900K's arrangement: 8 P cores with SMT on CPUs 0-15, pairwise
    /// siblings, and 8 E cores with one thread each on CPUs 16-23. The E cores
    /// come in two four-core clusters sharing one L2, which is the geometry a
    /// per-level cache count has to get right.
    #[cfg(not(windows))]
    fn hybrid_intel_desktop() -> Tree {
        let t = Tree::new("hybrid");
        base_host(
            &t,
            "processor\t: 0\nvendor_id\t: GenuineIntel\nmodel name\t: 12th Gen Intel(R) Core(TM) \
             i9-12900K\nmicrocode\t: 0x35\ncpu MHz\t\t: 4800.000\n\nprocessor\t: 1\n",
            32_817_884,
        );
        t.file("/sys/devices/system/cpu/online", "0-23");
        full_dmi(&t);

        for cpu in 0..16u32 {
            let core = cpu / 2;
            let pair = format!("{},{}", core * 2, core * 2 + 1);
            topology(&t, cpu, 0, core, &pair);
            // L1 and L2 are per physical core, so both threads see the same
            // instance and name each other in its mask.
            cache_index(&t, cpu, 0, 1, "Data", "48K", &pair);
            cache_index(&t, cpu, 1, 1, "Instruction", "32K", &pair);
            cache_index(&t, cpu, 2, 2, "Unified", "1280K", &pair);
            cache_index(&t, cpu, 3, 3, "Unified", "30M", "0-23");
            cpufreq(&t, cpu, 4_800_000, 800_000, 5_200_000, Some(3_200_000));
        }
        for cpu in 16..24u32 {
            let module = (cpu - 16) / 4;
            let four = format!("{}-{}", 16 + module * 4, 19 + module * 4);
            topology(&t, cpu, 0, cpu - 8, &cpu.to_string());
            cache_index(&t, cpu, 0, 1, "Data", "32K", &cpu.to_string());
            cache_index(&t, cpu, 1, 1, "Instruction", "64K", &cpu.to_string());
            // One L2 per four-core module, not per core.
            cache_index(&t, cpu, 2, 2, "Unified", "2048K", &four);
            cache_index(&t, cpu, 3, 3, "Unified", "30M", "0-23");
            cpufreq(&t, cpu, 3_000_000, 800_000, 3_900_000, None);
        }
        t
    }

    /// CPUID leaf 0x1A core types for the tree above. Nothing in sysfs
    /// distinguishes a P core from an E core, so this is what the backend gets
    /// by executing the leaf on each CPU.
    #[cfg(not(windows))]
    fn intel_hybrid_core_type(cpu: u32) -> Option<u32> {
        Some(if cpu < 16 { 0x40 } else { 0x20 })
    }

    #[test]
    #[cfg(not(windows))]
    fn a_hybrid_desktop_counts_cores_threads_and_cache_instances_per_geometry() {
        let t = hybrid_intel_desktop();
        let root = t.root();
        let probes = HostProbes {
            on_arm: false,
            root_user: false,
            core_type: &intel_hybrid_core_type,
            measure_mhz: &|| None,
        };
        let survey = CpuSurvey::take(&root, probes.core_type);
        let blocks = root.cpuinfo();
        let mut r = SystemReport::default();
        fill_from_root(&root, &mut r, &survey, &blocks, &probes);

        assert_eq!(survey.cpus.len(), 24);
        assert_eq!(survey.offline, 0);
        assert_eq!(r.topology.logical_cores.value().copied(), Some(24));
        assert_eq!(
            r.topology.physical_cores.value().copied(),
            Some(16),
            "8 P cores plus 8 E cores; counting threads would say 24"
        );

        // The reference CPU is in the fastest group, so the package-wide list
        // describes the P cores.
        assert_eq!(survey.reference_cpu(&root), Some(0));
        let l1i = cache_of(&r.caches, 1, CacheKind::Instruction);
        assert_eq!(l1i.size_bytes, 32 * 1024);
        assert_eq!(l1i.instances, 8, "one L1i per P core, not per thread");
        assert_eq!(l1i.shared_by, Some(2));
        let l2 = cache_of(&r.caches, 2, CacheKind::Unified);
        assert_eq!(l2.size_bytes, 1280 * 1024);
        assert_eq!(l2.instances, 8);
        let l3 = cache_of(&r.caches, 3, CacheKind::Unified);
        assert_eq!(l3.instances, 1, "one L3 shared by the package");
        assert_eq!(l3.shared_by, Some(24));

        // Two designs covering every CPU: a cluster breakdown, named from the
        // leaf 0x1A core types.
        assert_eq!(r.topology.clusters.len(), 2);
        let p = cluster(&r, "Performance (Core)");
        assert_eq!((p.physical_cores, p.logical_cores), (Some(8), 16));
        assert_eq!(p.max_mhz, Some(5200.0));
        let e = cluster(&r, "Efficiency (Atom)");
        assert_eq!((e.physical_cores, e.logical_cores), (Some(8), 8));
        assert_eq!(e.max_mhz, Some(3900.0));
        // The E cluster's own L2 count is two, one per four-core module —
        // dividing eight CPUs by the four sharing one instance happens to
        // agree here, but the P cluster's eight do not divide the same way.
        let e_l2 = cache_of(&e.caches, 2, CacheKind::Unified);
        assert_eq!(e_l2.size_bytes, 2048 * 1024);
        assert_eq!(e_l2.instances, 2);
        assert_eq!(e_l2.shared_by, Some(4));

        // cpufreq is present, so the clock is the governor's and not measured.
        assert_eq!(r.clocks.core_mhz, Field::os(4800.0));
        assert_eq!(r.clocks.max_mhz, Field::os(5200.0));
        assert_eq!(r.clocks.base_mhz, Field::os(3200.0));
        assert_eq!(
            r.clocks.per_cluster_mhz,
            vec![
                ("Efficiency (Atom)".to_string(), Field::os(3000.0)),
                ("Performance (Core)".to_string(), Field::os(4800.0)),
            ]
        );
        assert!(r
            .notes
            .iter()
            .any(|n| n == "cpufreq range on cpu0: 800-5200 MHz."));

        // DMI is present and real, and the board vendor wins over the system
        // vendor.
        assert_eq!(
            r.mainboard.manufacturer.value().map(String::as_str),
            Some("ASUSTeK COMPUTER INC.")
        );
        assert_eq!(
            r.mainboard.model.value().map(String::as_str),
            Some("ROG STRIX Z690-A")
        );
        assert_eq!(
            r.mainboard.bios_version.value().map(String::as_str),
            Some("2103")
        );
        assert_eq!(
            r.mainboard.cpu_microcode.value().map(String::as_str),
            Some("0x35")
        );

        // And the report says the files did not come from this machine.
        assert!(r.notes.iter().any(|n| n.contains("resolved under")));
        assert!(crate::text_report(&r).contains("Processor"));
    }

    #[test]
    #[cfg(not(windows))]
    fn without_the_core_types_a_hybrid_part_reports_no_clusters() {
        // sysfs alone cannot tell a P core from an E core. The counts stay
        // right and the breakdown is simply absent, rather than being invented
        // from the cache sizes.
        let t = hybrid_intel_desktop();
        let root = t.root();
        let (survey, r) = survey_and_report(&root, false, false);
        assert_eq!(survey.groups, Vec::new());
        assert!(r.topology.clusters.is_empty());
        assert_eq!(r.topology.physical_cores.value().copied(), Some(16));
        assert!(r.clocks.per_cluster_mhz.is_empty());
    }

    // ------------------------------------------------- an ARM board with no DMI

    /// A single-cluster Cortex-A72 board: four cores, no SMT, no SMBIOS and no
    /// cpufreq — a device tree and `/proc/cpuinfo` are the whole story.
    #[cfg(not(windows))]
    fn arm_board() -> Tree {
        let t = Tree::new("arm");
        base_host(
            &t,
            "processor\t: 0\nBogoMIPS\t: 108.00\nFeatures\t: fp asimd evtstrm crc32 cpuid\n\
             CPU implementer\t: 0x41\nCPU architecture: 8\nCPU variant\t: 0x0\n\
             CPU part\t: 0xd08\nCPU revision\t: 3\n",
            4_051_072,
        );
        t.file("/sys/devices/system/cpu/online", "0-3");
        for cpu in 0..4u32 {
            topology(&t, cpu, 0, cpu, &cpu.to_string());
            t.file(
                &format!("/sys/devices/system/cpu/cpu{cpu}/regs/identification/midr_el1"),
                "0x00000000410fd083",
            );
            cache_index(&t, cpu, 0, 1, "Data", "32K", &cpu.to_string());
            cache_index(&t, cpu, 1, 1, "Instruction", "48K", &cpu.to_string());
            cache_index(&t, cpu, 2, 2, "Unified", "1024K", "0-3");
        }
        t.file(
            "/proc/device-tree/model",
            "Raspberry Pi 4 Model B Rev 1.4\0",
        );
        t.raw(
            "/proc/device-tree/compatible",
            b"raspberrypi,4-model-b\0brcm,bcm2711\0",
        );
        t.file("/proc/device-tree/serial-number", "10000000abcdef12\0");
        t
    }

    #[test]
    #[cfg(not(windows))]
    fn an_arm_board_with_no_dmi_is_identified_from_the_device_tree() {
        let t = arm_board();
        let root = t.root();
        let (survey, r) = survey_and_report(&root, true, false);

        assert_eq!(survey.cpus, vec![0, 1, 2, 3]);
        assert_eq!(r.topology.logical_cores.value().copied(), Some(4));
        assert_eq!(r.topology.physical_cores.value().copied(), Some(4));
        assert!(
            r.topology.clusters.is_empty(),
            "one core design is not a cluster breakdown"
        );

        // The board comes from the device tree, and the vendor prefix of the
        // first compatible string is as close to a manufacturer as it gets.
        assert_eq!(
            r.mainboard.model.value().map(String::as_str),
            Some("Raspberry Pi 4 Model B Rev 1.4")
        );
        assert_eq!(
            r.mainboard.manufacturer.value().map(String::as_str),
            Some("raspberrypi")
        );
        // `compatible` is a board identifier, not a revision, and its vendor
        // prefix is already the manufacturer above. Reporting it here showed
        // one datum twice, once under a label it does not answer.
        assert_eq!(r.mainboard.revision, Field::not_reported());
        // There is no SMBIOS, so these are not a privilege away: nothing
        // describes them at all.
        assert_eq!(r.mainboard.bios_vendor, Field::no_api());
        assert_eq!(r.mainboard.bios_date, Field::no_api());
        assert_eq!(r.mainboard.uuid, Field::no_api());
        assert_eq!(r.memory.kind, Field::Unknown(Missing::NoPlatformApi));
        assert_eq!(r.memory.dram_mhz, Field::Unknown(Missing::NoPlatformApi));
        // The socket comes from SMBIOS type 4 on every architecture, so on a
        // board with no tables at all it is the interface that is missing.
        assert_eq!(r.cpu.package, Field::Unknown(Missing::NoPlatformApi));
        // No PCI root complex either, so there is no bridge to fail to read.
        assert_eq!(r.mainboard.chipset, Field::na());
        assert_eq!(r.mainboard.southbridge, Field::na());
        assert_eq!(r.mainboard.lpcio, Field::na());

        // No cpufreq and nothing measured, and an ARM /proc/cpuinfo carries no
        // "cpu MHz" line: the clock is unavailable rather than guessed.
        assert!(!survey.cpufreq);
        assert_eq!(r.clocks.core_mhz, Field::no_api());
        assert_eq!(r.memory.total_bytes, Field::os(4_051_072 * 1024));
        assert!(r.gpus.is_empty());
        assert!(crate::text_report(&r).contains("Mainboard"));
    }

    #[test]
    #[cfg(not(windows))]
    fn arm_clusters_are_named_from_the_midr_the_kernel_publishes() {
        // The same board turned big.LITTLE: four A53s and two A72s. Here the
        // designs do come from the tree, so the breakdown and its names are
        // fixture-determined.
        let t = Tree::new("arm-biglittle");
        base_host(&t, "processor\t: 0\n", 2_000_000);
        t.file("/sys/devices/system/cpu/online", "0-5");
        for cpu in 0..6u32 {
            topology(&t, cpu, 0, cpu, &cpu.to_string());
            let midr = if cpu < 4 { "0x410fd034" } else { "0x410fd083" };
            t.file(
                &format!("/sys/devices/system/cpu/cpu{cpu}/regs/identification/midr_el1"),
                midr,
            );
            cache_index(&t, cpu, 0, 1, "Data", "32K", &cpu.to_string());
        }
        let root = t.root();
        let (_, r) = survey_and_report(&root, true, false);
        let names: Vec<&str> = r
            .topology
            .clusters
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(names, vec!["Cortex-A53", "Cortex-A72"]);
        assert_eq!(cluster(&r, "Cortex-A53").logical_cores, 4);
        assert_eq!(cluster(&r, "Cortex-A72").logical_cores, 2);
        // No cpufreq anywhere, so a per-cluster clock has no source at all.
        assert_eq!(
            r.clocks.per_cluster_mhz,
            vec![
                ("Cortex-A53".to_string(), Field::no_api()),
                ("Cortex-A72".to_string(), Field::no_api()),
            ]
        );
    }

    // ------------------------------------------------------------------- a VM

    #[test]
    #[cfg(not(windows))]
    fn in_a_vm_the_clock_falls_back_to_cpuinfo_and_firmware_placeholders_are_refused() {
        let t = Tree::new("vm");
        base_host(
            &t,
            "processor\t: 0\nvendor_id\t: GenuineIntel\nmodel name\t: Intel(R) Xeon(R) \
             Platinum 8375C CPU @ 2.90GHz\nmicrocode\t: 0xffffffff\ncpu MHz\t\t: 2494.140\n\n\
             processor\t: 1\ncpu MHz\t\t: 2494.140\n",
            8_123_456,
        );
        t.file("/sys/devices/system/cpu/online", "0-3");
        for cpu in 0..4u32 {
            // A hypervisor exposes one thread per core and no cpufreq: the
            // host owns the P-states.
            topology(&t, cpu, 0, cpu, &cpu.to_string());
            cache_index(&t, cpu, 0, 1, "Data", "32K", &cpu.to_string());
            cache_index(&t, cpu, 1, 2, "Unified", "1024K", &cpu.to_string());
        }
        // DMI exists, and every string in it is a placeholder the board vendor
        // never filled in.
        let d = "/sys/class/dmi/id";
        t.file(&format!("{d}/board_vendor"), "To be filled by O.E.M.");
        t.file(&format!("{d}/sys_vendor"), "Default string");
        t.file(&format!("{d}/board_name"), "Not Specified");
        t.file(&format!("{d}/product_name"), "System Product Name");
        t.file(&format!("{d}/bios_vendor"), "SeaBIOS");
        t.file(&format!("{d}/bios_version"), "1.16.2-debian-1.16.2-1");

        let root = t.root();
        let (survey, r) = survey_and_report(&root, false, false);

        assert!(!survey.cpufreq);
        // No cpufreq and no measurement: /proc/cpuinfo's own figure, tagged as
        // the OS's reading and never as a measurement.
        assert_eq!(r.clocks.core_mhz, Field::os(2494.14));
        assert_eq!(r.clocks.core_mhz.source(), Some(Source::OperatingSystem));
        assert!(r
            .notes
            .iter()
            .any(|n| n.contains("/proc/cpuinfo's \"cpu MHz\"")));
        // cpufreq is what publishes a ceiling; without it there is none to
        // report, and leaf 0x16 is not a filesystem reading.
        assert_eq!(r.clocks.max_mhz, Field::not_reported());

        // A placeholder is not a value: the vendor fields read fine and still
        // name nothing, which is "not reported" and not a privilege problem.
        assert_eq!(r.mainboard.manufacturer, Field::not_reported());
        assert_eq!(r.mainboard.model, Field::not_reported());
        assert_eq!(
            r.mainboard.bios_vendor.value().map(String::as_str),
            Some("SeaBIOS")
        );
        // /sys/class/dmi/id is populated but /sys/firmware/dmi does not exist
        // at all, which is what a kernel with dmi-sysfs unloaded looks like.
        // Root would not help, so the reason names the module instead.
        assert_eq!(
            r.memory.kind,
            Field::needs_driver("the dmi-sysfs kernel module (modprobe dmi-sysfs)")
        );
        assert_eq!(r.topology.physical_cores.value().copied(), Some(4));
        assert_eq!(r.topology.logical_cores.value().copied(), Some(4));
    }

    #[test]
    #[cfg(not(windows))]
    fn a_cluster_without_topology_reports_no_core_count_rather_than_its_threads() {
        // A big.LITTLE tree that publishes MIDR_EL1 per CPU, so the clusters are
        // identifiable, but no topology/ directory, so nothing says how many
        // cores back those threads. Substituting the thread count would print
        // SMT siblings as cores under the right label, beside a machine-wide
        // count that correctly says it does not know.
        let t = Tree::new("arm-no-topology");
        base_host(&t, "processor\t: 0\n", 2_000_000);
        t.file("/sys/devices/system/cpu/online", "0-5");
        for cpu in 0..6u32 {
            let midr = if cpu < 4 { "0x410fd034" } else { "0x410fd083" };
            t.file(
                &format!("/sys/devices/system/cpu/cpu{cpu}/regs/identification/midr_el1"),
                midr,
            );
        }
        let (_, r) = survey_and_report(&t.root(), true, false);
        assert_eq!(r.topology.physical_cores, Field::not_reported());
        assert_eq!(r.topology.clusters.len(), 2);
        for c in &r.topology.clusters {
            assert_eq!(
                c.physical_cores, None,
                "{} claimed a core count with no topology to read it from",
                c.name
            );
            assert!(c.logical_cores > 0, "the threads are still countable");
        }
        // And the rendering says so rather than printing a bare number.
        assert!(crate::text_report(&r).contains("cores not reported"));
    }

    #[test]
    #[cfg(not(windows))]
    fn a_present_but_unreadable_dmi_table_is_a_privilege_not_a_missing_module() {
        // The other side of the branch above: dmi-sysfs is loaded, so the
        // directory is there and the table is simply not readable as this user.
        let t = Tree::new("dmi-loaded");
        base_host(&t, "processor\t: 0\n\n", 500_000);
        t.file("/sys/class/dmi/id/board_vendor", "ASUSTeK COMPUTER INC.");
        // The interface exists; the table itself does not come back.
        t.dir("/sys/firmware/dmi");
        let (_survey, r) = survey_and_report(&t.root(), false, false);
        assert_eq!(r.memory.kind, Field::needs_priv("raw DMI tables"));
    }

    // -------------------------------------------------------- offline CPUs

    #[test]
    #[cfg(not(windows))]
    fn offline_cpus_are_counted_but_never_described() {
        // Eight CPUs present, booted with only four online: the sibling
        // threads of cpu0 and cpu1's cores are up, cpu4-7 are not. An offline
        // CPU keeps its directory but loses topology, cache and cpufreq, which
        // is why counting directories would report threads nothing else can
        // describe.
        let t = Tree::new("offline");
        base_host(
            &t,
            "processor\t: 0\nvendor_id\t: GenuineIntel\n",
            16_000_000,
        );
        t.file("/sys/devices/system/cpu/online", "0-3");
        for cpu in 0..4u32 {
            let core = cpu / 2;
            let pair = format!("{},{}", core * 2, core * 2 + 1);
            topology(&t, cpu, 0, core, &pair);
            cache_index(&t, cpu, 0, 1, "Data", "32K", &pair);
            cache_index(&t, cpu, 1, 3, "Unified", "8M", "0-3");
            cpufreq(&t, cpu, 2_400_000, 800_000, 4_000_000, None);
        }
        for cpu in 4..8u32 {
            t.file(&format!("/sys/devices/system/cpu/cpu{cpu}/online"), "0");
        }

        let root = t.root();
        let (present, online) = root.enumerate_cpus();
        assert_eq!(present, 8);
        assert_eq!(online, vec![0, 1, 2, 3]);

        let (survey, r) = survey_and_report(&root, false, false);
        assert_eq!(survey.offline, 4);
        assert_eq!(r.topology.logical_cores.value().copied(), Some(4));
        assert_eq!(
            r.topology.physical_cores.value().copied(),
            Some(2),
            "two cores with SMT; the siblings must not count twice"
        );
        assert!(r
            .notes
            .iter()
            .any(|n| n.contains("4 further CPUs are present but offline")));
        // The sharing masks name only online CPUs, so the instance count comes
        // from them rather than from the present count.
        let l1d = cache_of(&r.caches, 1, CacheKind::Data);
        assert_eq!(l1d.instances, 2);
        assert_eq!(l1d.shared_by, Some(2));
        assert_eq!(cache_of(&r.caches, 3, CacheKind::Unified).instances, 1);
    }

    #[test]
    #[cfg(not(windows))]
    fn a_machine_wide_mask_that_will_not_read_falls_back_to_the_per_cpu_flag() {
        // Without /sys/devices/system/cpu/online there is still an `online`
        // attribute inside each directory; cpu0's is absent on most kernels
        // because it cannot be taken down.
        let t = Tree::new("per-cpu-online");
        base_host(&t, "processor\t: 0\n", 1_000_000);
        for cpu in 0..4u32 {
            t.dir(&format!("/sys/devices/system/cpu/cpu{cpu}"));
        }
        t.file("/sys/devices/system/cpu/cpu1/online", "1");
        t.file("/sys/devices/system/cpu/cpu2/online", "0");
        t.file("/sys/devices/system/cpu/cpu3/online", "0");
        let (present, online) = t.root().enumerate_cpus();
        assert_eq!(present, 4);
        assert_eq!(online, vec![0, 1], "cpu0 has no attribute and so is up");
    }

    #[test]
    #[cfg(not(windows))]
    fn with_no_cpu_directories_at_all_the_count_comes_from_cpuinfo() {
        // A kernel built without CONFIG_SYSFS: /proc/cpuinfo lists only the
        // CPUs that are up, so present and online are the same set.
        let t = Tree::new("no-sysfs");
        base_host(
            &t,
            "processor\t: 0\n\nprocessor\t: 1\n\nprocessor\t: 2\n",
            500_000,
        );
        let (present, online) = t.root().enumerate_cpus();
        assert_eq!((present, online), (3, vec![0, 1, 2]));
    }

    // ------------------------------------------------------- reason mapping

    #[test]
    #[cfg(not(windows))]
    fn an_absent_file_and_an_incomplete_one_are_different_reasons() {
        let t = Tree::new("reasons");
        let d = "/sys/class/dmi/id";
        t.file(&format!("{d}/board_vendor"), "ASUSTeK COMPUTER INC.");
        // Readable, and holding the string a vendor ships when the field was
        // never filled in.
        t.file(&format!("{d}/board_name"), "To be filled by O.E.M.");
        // Readable and empty, which is what a truncated sysfs read looks like.
        t.raw(&format!("{d}/bios_version"), b"\n");
        // board_version is simply not created.
        let r = t.root();

        assert_eq!(
            r.field_fw(&format!("{d}/board_vendor"), "root")
                .value()
                .map(String::as_str),
            Some("ASUSTeK COMPUTER INC.")
        );
        assert_eq!(
            r.field_fw(&format!("{d}/board_name"), "root"),
            Field::Unknown(Missing::NotReported),
            "a source that was readable but held nothing usable is not an absent interface"
        );
        assert_eq!(
            r.field_fw(&format!("{d}/bios_version"), "root"),
            Field::Unknown(Missing::NotReported)
        );
        assert_eq!(
            r.field_fw(&format!("{d}/board_version"), "root"),
            Field::Unknown(Missing::NoPlatformApi),
            "no file means the kernel exposes no such interface here"
        );
    }

    #[test]
    #[cfg(not(windows))]
    fn a_source_that_lacks_the_field_is_not_reported_rather_than_absent() {
        // /proc/meminfo exists and reads fine but has no MemTotal line, and
        // /proc/cpuinfo exists with no "cpu MHz". Both are "the source did not
        // carry it", which is a different claim from "there is no source".
        let t = Tree::new("incomplete");
        t.file("/proc/meminfo", "MemFree:  1024 kB\nBuffers:  0 kB");
        t.file("/proc/cpuinfo", "processor\t: 0\nvendor_id\t: GenuineIntel");
        t.file("/sys/devices/system/cpu/online", "0");
        t.dir("/sys/devices/system/cpu/cpu0");
        let root = t.root();
        let (_, r) = survey_and_report(&root, false, false);
        assert_eq!(r.memory.total_bytes, Field::not_reported());
        assert_eq!(r.clocks.core_mhz, Field::no_api());
        // And with no /proc/meminfo at all the reason changes.
        let bare = Tree::new("no-meminfo");
        bare.file("/proc/cpuinfo", "processor\t: 0");
        let (_, r) = survey_and_report(&bare.root(), false, false);
        assert_eq!(
            r.memory.total_bytes,
            Field::Unknown(Missing::NoPlatformApi),
            "a /proc that does not exist is not a /proc that came up short"
        );
    }

    /// Can this process still be refused a file it owns?
    ///
    /// Mode 000 is refused to an ordinary user on both Linux and macOS, but
    /// root ignores it and so do a few filesystems. When the probe reads back,
    /// there is no denial to assert and the caller has nothing to test.
    #[cfg(unix)]
    #[cfg(not(windows))]
    fn denial_is_enforced(t: &Tree) -> bool {
        use std::os::unix::fs::PermissionsExt;
        t.raw("/denial-probe", b"x");
        let p = t.at("/denial-probe");
        if fs::set_permissions(&p, fs::Permissions::from_mode(0o000)).is_err() {
            return false;
        }
        fs::read(&p).is_err()
    }

    #[cfg(unix)]
    #[test]
    #[cfg(not(windows))]
    fn a_read_the_kernel_refuses_names_the_privilege_that_would_lift_it() {
        use std::os::unix::fs::PermissionsExt;
        let t = Tree::new("denied");
        if !denial_is_enforced(&t) {
            // Running as root, or on a filesystem that ignores modes: EACCES
            // cannot be staged here, so there is nothing to assert.
            return;
        }
        let d = "/sys/class/dmi/id";
        t.file(&format!("{d}/board_vendor"), "ASUSTeK COMPUTER INC.");
        // product_uuid and board_serial are mode 0400 on a real system.
        for leaf in ["product_uuid", "board_serial"] {
            let p = t.at(&format!("{d}/{leaf}"));
            fs::write(&p, b"26a1b2c3-0000-0000-0000-00000000abcd\n").expect("a fixture file");
            fs::set_permissions(&p, fs::Permissions::from_mode(0o000)).expect("mode 000");
        }
        base_host(&t, "processor\t: 0\nvendor_id\t: GenuineIntel", 8_000_000);
        t.file("/sys/devices/system/cpu/online", "0");
        t.dir("/sys/devices/system/cpu/cpu0");

        let root = t.root();
        let (_, r) = survey_and_report(&root, false, false);
        assert_eq!(
            r.mainboard.uuid,
            Field::needs_priv("DMI product_uuid is readable only by root"),
            "a refused read is a privilege away, not absent and not unreported"
        );
        assert_eq!(
            r.mainboard.serial,
            Field::needs_priv("DMI board_serial is readable only by root")
        );
        // The value that was readable is unaffected.
        assert_eq!(
            r.mainboard.manufacturer.value().map(String::as_str),
            Some("ASUSTeK COMPUTER INC.")
        );
    }

    #[cfg(unix)]
    #[test]
    #[cfg(not(windows))]
    fn a_barred_dmi_record_leaves_a_slot_known_but_undescribed() {
        use std::os::unix::fs::PermissionsExt;
        let t = Tree::new("dmi-entries");
        if !denial_is_enforced(&t) {
            return;
        }
        base_host(&t, "processor\t: 0\nvendor_id\t: GenuineIntel", 32_000_000);
        t.file("/sys/devices/system/cpu/online", "0");
        t.dir("/sys/devices/system/cpu/cpu0");
        t.dir("/sys/class/dmi/id");
        // The raw table is root-only; the per-entry directory listing is not,
        // so the slot count is knowable while each record is not.
        for n in 0..2u32 {
            let p = t.at(&format!("/sys/firmware/dmi/entries/17-{n}/raw"));
            fs::create_dir_all(p.parent().expect("a parent")).expect("a fixture directory");
            fs::write(&p, type17(8192, 0, "DIMM_A1")).expect("a fixture file");
            fs::set_permissions(&p, fs::Permissions::from_mode(0o000)).expect("mode 000");
        }

        let root = t.root();
        let (_, r) = survey_and_report(&root, false, false);
        assert_eq!(r.memory.modules.len(), 2);
        for m in &r.memory.modules {
            assert_eq!(m.size_bytes, Field::needs_priv("raw DMI tables"));
            // DMI carries no manufacture date for a memory device, so root
            // would not reveal one.
            assert_eq!(m.week_year, Field::no_api());
        }
        assert_eq!(r.memory.kind, Field::needs_priv("raw DMI tables"));
        assert!(r.notes.iter().any(|n| n.contains("need root to read")));
        assert!(
            !r.notes.iter().any(|n| n.contains("populated of")),
            "an unreadable record says nothing about whether its slot is populated"
        );
    }

    #[test]
    #[cfg(not(windows))]
    fn a_readable_dmi_table_decodes_the_modules_and_the_socket() {
        let t = Tree::new("dmi-table");
        base_host(&t, "processor\t: 0\nvendor_id\t: GenuineIntel", 32_000_000);
        t.file("/sys/devices/system/cpu/online", "0");
        t.dir("/sys/devices/system/cpu/cpu0");
        t.dir("/sys/class/dmi/id");
        let mut table = {
            let mut d = vec![0u8; 0x2A];
            d[0] = 4;
            d[1] = 0x2A;
            d[0x04] = 1;
            let mut buf = d;
            buf.extend_from_slice(b"LGA1700\0\0");
            buf
        };
        table.extend(type17(0x7FFF, 32768, "DIMM_A1"));
        table.extend(type17(0, 0, "DIMM_A2"));
        table.extend(end_of_table());
        t.raw("/sys/firmware/dmi/tables/DMI", &table);

        let root = t.root();
        let (_, r) = survey_and_report(&root, false, true);
        assert_eq!(r.cpu.package.value().map(String::as_str), Some("LGA1700"));
        assert_eq!(r.memory.kind.value().map(String::as_str), Some("DDR4"));
        assert_eq!(r.memory.dram_mhz, Field::fw(2933.0 / 2.0));
        assert_eq!(r.memory.modules.len(), 1, "an empty slot is not a module");
        assert!(r
            .notes
            .iter()
            .any(|n| n == "SMBIOS type 17 reports 1 populated of 2 memory device slots."));
        // Timings need the SPD bus whatever the DMI tables say.
        assert_eq!(
            r.memory.cas_latency,
            Field::needs_driver("SPD over SMBus (i2c-dev plus ee1004)")
        );
        assert!(r.host.elevated.value().copied().unwrap_or(false));
    }

    // ---------------------------------------------------- PCI and graphics

    #[test]
    #[cfg(not(windows))]
    fn bridges_and_gpus_are_named_by_id_and_never_guessed() {
        let t = Tree::new("pci");
        base_host(&t, "processor\t: 0\nvendor_id\t: GenuineIntel", 8_000_000);
        t.file("/sys/devices/system/cpu/online", "0");
        t.dir("/sys/devices/system/cpu/cpu0");
        let host = "/sys/bus/pci/devices/0000:00:00.0";
        t.file(&format!("{host}/class"), "0x060000");
        t.file(&format!("{host}/vendor"), "0x8086");
        t.file(&format!("{host}/device"), "0x4660");
        let isa = "/sys/bus/pci/devices/0000:00:1f.0";
        t.file(&format!("{isa}/class"), "0x060100");
        t.file(&format!("{isa}/vendor"), "0x8086");
        t.file(&format!("{isa}/device"), "0x7a84");
        let gpu = "/sys/class/drm/card0/device";
        t.file(&format!("{gpu}/vendor"), "0x1002");
        t.file(&format!("{gpu}/device"), "0x744c");
        t.file(&format!("{gpu}/revision"), "0xc8");
        t.file(&format!("{gpu}/subsystem_vendor"), "0x1234");
        t.file(&format!("{gpu}/mem_info_vram_total"), "25753026560");
        // A connector directory is not a card.
        t.dir("/sys/class/drm/card0-DP-1");

        let root = t.root();
        let (_, r) = survey_and_report(&root, false, false);
        assert_eq!(
            r.mainboard.chipset.value().map(String::as_str),
            Some("PCI host bridge 8086:4660")
        );
        assert_eq!(
            r.mainboard.southbridge.value().map(String::as_str),
            Some("PCI ISA bridge 8086:7a84")
        );
        assert_eq!(
            r.mainboard.lpcio,
            Field::needs_driver("Super-I/O probing needs port I/O")
        );
        assert_eq!(r.gpus.len(), 1, "card0-DP-1 is a connector, not a card");
        let g = &r.gpus[0];
        assert_eq!(g.vendor.value().map(String::as_str), Some("AMD"));
        assert_eq!(
            g.name.value().map(String::as_str),
            Some("device 0x744c"),
            "no device-ID database, so the hex id is the whole answer"
        );
        assert_eq!(
            g.board_manufacturer.value().map(String::as_str),
            Some("PCI vendor 0x1234"),
            "an unknown subsystem vendor is shown as its id, not guessed"
        );
        assert_eq!(g.memory_bytes, Field::os(25_753_026_560));
        assert_eq!(g.core_mhz, Field::not_reported());
    }

    #[cfg(unix)]
    #[test]
    #[cfg(not(windows))]
    fn a_gpu_with_a_driver_link_is_named_after_the_driver() {
        let t = Tree::new("drm-driver");
        base_host(&t, "processor\t: 0", 8_000_000);
        t.file("/sys/devices/system/cpu/online", "0");
        t.dir("/sys/devices/system/cpu/cpu0");
        let gpu = "/sys/class/drm/card0/device";
        t.file(&format!("{gpu}/vendor"), "0x10de");
        t.file(&format!("{gpu}/device"), "0x2684");
        t.dir("/sys/bus/pci/drivers/nouveau");
        std::os::unix::fs::symlink(
            t.at("/sys/bus/pci/drivers/nouveau"),
            t.at("/sys/class/drm/card0/device/driver"),
        )
        .expect("a driver symlink");

        let root = t.root();
        let (_, r) = survey_and_report(&root, false, false);
        assert_eq!(r.gpus.len(), 1);
        assert_eq!(
            r.gpus[0].name.value().map(String::as_str),
            Some("nouveau device 0x2684")
        );
        assert!(r
            .notes
            .iter()
            .any(|n| n == "card0 is driven by the nouveau DRM driver."));
    }

    // ------------------------------------------------------- the seam itself

    #[test]
    #[cfg(not(windows))]
    fn the_system_root_is_the_default_and_says_nothing_about_itself() {
        assert!(Root::system().is_system());
        assert!(Root::default().is_system());
        assert_eq!(Root::system().alternate_root_note(), None);
        let other = Root::new("/tmp/xcpuz-not-a-real-tree");
        assert!(!other.is_system());
        let note = other
            .alternate_root_note()
            .expect("a stand-in root must announce itself");
        assert!(note.contains("/tmp/xcpuz-not-a-real-tree"));
        assert!(note.contains("not the running system"));
    }

    #[test]
    #[cfg(not(windows))]
    fn an_absolute_path_is_resolved_under_the_root_and_not_against_it() {
        // `Path::join` discards the base when given an absolute path, which
        // would read the live /sys from under a fixture.
        let t = Tree::new("joining");
        t.file("/sys/devices/system/cpu/online", "0-1");
        let r = t.root();
        assert_eq!(
            r.value("/sys/devices/system/cpu/online").as_deref(),
            Ok("0-1")
        );
        assert!(r.exists("/sys/devices/system/cpu"));
        assert!(!r.exists("/etc"), "the fixture has no /etc of its own");
    }

    #[test]
    #[cfg(not(windows))]
    fn an_empty_tree_leaves_every_field_with_a_reason() {
        // The degenerate case: a root with nothing in it. Nothing may be
        // invented, and nothing may be left at the model's default.
        let t = Tree::new("empty");
        let root = t.root();
        let (survey, r) = survey_and_report(&root, false, false);
        assert!(survey.cpus.is_empty());
        assert!(!r.topology.logical_cores.is_known());
        assert_eq!(r.host.kernel, Field::Unknown(Missing::NoPlatformApi));
        assert_eq!(r.host.os_name, Field::os("Linux".to_string()));
        assert_eq!(r.host.os_version, Field::Unknown(Missing::NoPlatformApi));
        assert_eq!(r.clocks.core_mhz, Field::no_api());
        assert_eq!(r.cpu.technology, Field::no_api());
        assert_eq!(r.cpu.tdp_watts, Field::Unknown(Missing::NoPlatformApi));
        assert!(r.caches.is_empty());
        assert!(r.gpus.is_empty());
        assert!(r
            .notes
            .iter()
            .any(|n| n.contains("Neither DMI nor a device tree")));
        // It still renders, because every field says why it is blank.
        let text = crate::text_report(&r);
        assert!(text.contains("no platform API"));
    }
}
