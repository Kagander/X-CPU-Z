//! Pure parsing and aggregation for the Windows backend.
//!
//! Everything here takes bytes, strings or plain integers and gives back plain
//! data: the value forms Windows writes into the registry, the
//! variable-length record list `GetLogicalProcessorInformationEx` returns, and
//! the aggregation that turns those records into report rows. No Win32 call,
//! no registry, no filesystem — so it compiles on every target and its tests
//! run wherever `cargo test` runs.
//!
//! The record layout constants below describe the 64-bit Windows ABI. They are
//! not assumed: `backend::windows` statically asserts every one of them
//! against the `windows-sys` definition, so a target whose layout differs
//! fails to build instead of misreading the records.

use crate::model::{
    CacheKind, CacheLevel, CoreCluster, Field, MemoryModule, Missing, SystemReport,
};

// ------------------------------------------------------------ registry values
//
// The decoders are deliberately strict: a value whose length or type does not
// match the form being asked for is refused, because a misread clock or
// microcode revision is indistinguishable from a real one.

/// Value types as `RegQueryValueExW` reports them.
pub const REG_SZ: u32 = 1;
pub const REG_EXPAND_SZ: u32 = 2;
pub const REG_BINARY: u32 = 3;
pub const REG_DWORD: u32 = 4;
pub const REG_QWORD: u32 = 11;

/// The Win32 error codes a registry read distinguishes.
pub const ERROR_FILE_NOT_FOUND: u32 = 2;
pub const ERROR_PATH_NOT_FOUND: u32 = 3;
pub const ERROR_ACCESS_DENIED: u32 = 5;

/// A NUL-terminated UTF-16 string, the form every `*W` entry point takes.
pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Translate a Win32 registry error into the reason a field has no value.
///
/// An absent key and a denied one mean very different things to someone
/// reading the report: one says the mirror does not carry the fact, the other
/// says running elevated would produce it.
pub fn reg_missing(code: u32) -> Missing {
    match code {
        ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => Missing::NotReported,
        ERROR_ACCESS_DENIED => Missing::NeedsPrivilege("registry key is not readable by this user"),
        other => Missing::Error(format!("registry error {other}")),
    }
}

/// REG_SZ / REG_EXPAND_SZ: UTF-16LE, usually NUL-terminated, sometimes padded.
pub fn decode_sz(bytes: &[u8]) -> Option<String> {
    if bytes.len() < 2 {
        return None;
    }
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    let end = units.iter().position(|&u| u == 0).unwrap_or(units.len());
    let s = String::from_utf16_lossy(&units[..end]).trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

pub fn decode_dword(bytes: &[u8]) -> Option<u32> {
    if bytes.len() < 4 {
        return None;
    }
    Some(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

pub fn decode_qword(bytes: &[u8]) -> Option<u64> {
    if bytes.len() < 8 {
        return None;
    }
    let mut b = [0u8; 8];
    b.copy_from_slice(&bytes[..8]);
    Some(u64::from_le_bytes(b))
}

/// A value a driver may have stored as a DWORD, a QWORD, a byte blob or even a
/// decimal string; the display-adapter keys do all four.
pub fn decode_number(ty: u32, bytes: &[u8]) -> Option<u64> {
    match ty {
        REG_DWORD => decode_dword(bytes).map(u64::from),
        REG_QWORD => decode_qword(bytes),
        REG_BINARY => match bytes.len() {
            8 => decode_qword(bytes),
            4 => decode_dword(bytes).map(u64::from),
            _ => None,
        },
        REG_SZ | REG_EXPAND_SZ => decode_sz(bytes)?.trim().parse().ok(),
        _ => None,
    }
}

/// `CentralProcessor\0\Update Revision` is REG_BINARY holding the value of
/// IA32_BIOS_SIGN_ID (MSR 0x8B) as a little-endian 64-bit quantity. The
/// revision is the high dword — `edx` after `rdmsr` — and the low dword is
/// reserved and reads as zero. Accept a 4-byte form, and fall back to the low
/// dword when the high one is zero, so a part that fills the other half is
/// still read correctly. Anything of another length is refused rather than
/// reinterpreted, because a misread microcode revision is indistinguishable
/// from a real one.
pub fn decode_microcode_revision(bytes: &[u8]) -> Option<String> {
    let rev = match bytes.len() {
        4 => decode_dword(bytes)?,
        8 => {
            let v = decode_qword(bytes)?;
            let high = (v >> 32) as u32;
            if high != 0 {
                high
            } else {
                v as u32
            }
        }
        _ => return None,
    };
    if rev == 0 {
        return None;
    }
    Some(format!("0x{rev:08X}"))
}

/// The microcode revision field, from the raw `Update Revision` value or the
/// reason it could not be read.
///
/// The reason the read failed *is* the answer: the value simply absent, the
/// key denied, or a read error. None of those is a missing driver — on x86 the
/// registry hands this value over unprivileged — so the reason is carried
/// through rather than replaced.
pub fn microcode_revision_field(read: Result<Vec<u8>, Missing>) -> Field<String> {
    match read {
        Ok(bytes) => match decode_microcode_revision(&bytes) {
            Some(rev) => Field::os(rev),
            None => Field::not_reported(),
        },
        Err(m) => Field::Unknown(m),
    }
}

/// The `Identifier` value of a `CentralProcessor` key.
///
/// Windows writes it in one shape on every architecture: a description, then
/// `Family`/`Model` and a `Stepping` (x86) or `Revision` (ARM) term, all in
/// decimal. On ARM64 the numbers are not the x86 family/model encoding, so the
/// caller decides what they mean; this only splits the string.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RegIdentifier {
    pub description: String,
    pub family: Option<u32>,
    pub model: Option<u32>,
    pub stepping: Option<u32>,
    pub revision: Option<u32>,
}

pub fn parse_identifier(s: &str) -> RegIdentifier {
    let mut out = RegIdentifier::default();
    let tokens: Vec<&str> = s.split_whitespace().collect();
    let mut first_keyword = tokens.len();
    for (i, t) in tokens.iter().enumerate() {
        let value = tokens.get(i + 1).and_then(|v| v.parse::<u32>().ok());
        let slot = match *t {
            "Family" => &mut out.family,
            "Model" => &mut out.model,
            "Stepping" => &mut out.stepping,
            "Revision" => &mut out.revision,
            _ => continue,
        };
        if value.is_some() {
            *slot = value;
            first_keyword = first_keyword.min(i);
        }
    }
    out.description = tokens[..first_keyword].join(" ");
    out
}

/// The PCI revision out of a device ID such as
/// `PCI\VEN_10DE&DEV_2504&SUBSYS_...&REV_A1`. Absent from most
/// `MatchingDeviceId` values, which is why this returns an `Option`.
pub fn parse_pci_revision(id: &str) -> Option<String> {
    let lower = id.to_ascii_lowercase();
    let at = lower.find("rev_")? + 4;
    let hex: String = lower[at..]
        .chars()
        .take_while(|c| c.is_ascii_hexdigit())
        .collect();
    if hex.is_empty() {
        None
    } else {
        Some(hex.to_ascii_uppercase())
    }
}

/// Is a display-class subkey an adapter instance (`0000`, `0001`, ...) rather
/// than one of the sibling keys the class holds (`Properties`, ...)?
pub fn is_adapter_subkey(name: &str) -> bool {
    name.len() == 4 && name.chars().all(|c| c.is_ascii_digit())
}

/// Pick a VRAM size from the two names drivers publish it under.
///
/// The qword form is the one that survives past 4 GB, so it wins when it holds
/// a size. A zero is not a size: several WDDM drivers write both names and
/// zero one of them, so a present-but-zero qword has to fall through to the
/// legacy name rather than settle the question. When neither name yields a
/// size the reason is kept, and a value that was read but was zero is reported
/// as not reported rather than as a denial.
pub fn vram_bytes(qword: Result<u64, Missing>, legacy: Result<u64, Missing>) -> Field<u64> {
    for v in [&qword, &legacy].into_iter().flatten() {
        if *v > 0 {
            return Field::os(*v);
        }
    }
    match (qword, legacy) {
        // Read, but zero: the key carries the name and not the size.
        (Ok(_), _) | (_, Ok(_)) => Field::not_reported(),
        // Both unreadable. Prefer whichever reason says more than "absent".
        (Err(Missing::NotReported), Err(other)) => Field::Unknown(other),
        (Err(first), _) => Field::Unknown(first),
    }
}

// ----------------------------------------------- processor-information layout
//
// `GetLogicalProcessorInformationEx` returns a byte stream of variable-length
// records, each one declaring its own length. Walking it by
// `size_of::<SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX>()` would stop part-way
// through on a machine whose cores or caches span more than one processor
// group, which is exactly the kind of truncation that produces a confident
// wrong core count — so the walk below follows each record's own `Size`, and
// refuses a record too short to hold the struct it claims to carry.

/// Byte offset of the relationship union in
/// `SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX`, which is also the length of the
/// fixed header every record begins with.
pub const RECORD_HEADER: usize = 8;
const RECORD_RELATIONSHIP: usize = 0;
/// Byte offset of a record's own `Size`, which is what the walk advances by.
pub const RECORD_SIZE_FIELD: usize = 4;

pub const RELATION_PROCESSOR_CORE: i32 = 0;
pub const RELATION_CACHE: i32 = 2;

pub const GROUP_AFFINITY_SIZE: usize = 16;
const GROUP_AFFINITY_MASK: usize = 0;
const GROUP_AFFINITY_GROUP: usize = 8;

pub const PROCESSOR_RELATIONSHIP_SIZE: usize = 40;
pub const PROCESSOR_RELATIONSHIP_GROUP_MASK: usize = 24;
const PR_FLAGS: usize = 0;
const PR_EFFICIENCY_CLASS: usize = 1;
const PR_GROUP_COUNT: usize = 22;

pub const CACHE_RELATIONSHIP_SIZE: usize = 48;
pub const CACHE_RELATIONSHIP_GROUP_MASK: usize = 32;
const CR_LEVEL: usize = 0;
const CR_ASSOCIATIVITY: usize = 1;
const CR_LINE_SIZE: usize = 2;
const CR_CACHE_SIZE: usize = 4;
const CR_TYPE: usize = 8;
const CR_GROUP_COUNT: usize = 30;

/// `LTP_PC_SMT`: the core presents more than one logical processor.
const LTP_PC_SMT: u8 = 1;

/// `PROCESSOR_CACHE_TYPE`. Windows has grown a `CacheUnknown` since these four
/// were defined, so an unrecognised value is carried through as a number
/// rather than folded into one of them.
pub const CACHE_UNIFIED: i32 = 0;
pub const CACHE_INSTRUCTION: i32 = 1;
pub const CACHE_DATA: i32 = 2;
pub const CACHE_TRACE: i32 = 3;

/// The associativity byte's escape value for a fully associative cache.
pub const CACHE_FULLY_ASSOCIATIVE: u8 = 0xFF;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Affinity {
    pub group: u16,
    pub mask: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CoreRecord {
    pub efficiency_class: u8,
    pub smt: bool,
    pub affinity: Vec<Affinity>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CacheRecord {
    pub level: u8,
    pub kind_raw: i32,
    pub size_bytes: u32,
    /// 0xFF means fully associative, which is a way count of "all of them".
    pub associativity: u8,
    pub line_bytes: u16,
    pub affinity: Vec<Affinity>,
}

// The slice is bounds-checked by the caller before these are used, so the
// indexing below cannot be out of range.
fn u16_at(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    let mut v = [0u8; 8];
    v.copy_from_slice(&b[at..at + 8]);
    u64::from_le_bytes(v)
}

/// The trailing `GROUP_AFFINITY` array of a record.
///
/// `tail` is everything the record has left after the fixed part of its
/// relationship struct, so the count is clamped to what actually fits: a
/// `GroupCount` that disagrees with the record's own length cannot make this
/// read beyond it.
fn group_affinities(tail: &[u8], count: u16) -> Vec<Affinity> {
    let room = tail.len() / GROUP_AFFINITY_SIZE;
    // A record with GroupCount 0 still carries one mask: the field was
    // reserved before Windows 10 1709 and older kernels leave it zero.
    let n = usize::from(count).max(1).min(room);
    (0..n)
        .map(|i| {
            let at = i * GROUP_AFFINITY_SIZE;
            Affinity {
                group: u16_at(tail, at + GROUP_AFFINITY_GROUP),
                mask: u64_at(tail, at + GROUP_AFFINITY_MASK),
            }
        })
        .collect()
}

/// Walk the record list, handing each record's payload to `parse`.
///
/// A record is only passed on once it is known to hold a whole `body` bytes of
/// fixed struct, so a short record — a shim with a different layout, or a
/// truncated buffer — is reported as an error rather than parsed from whatever
/// bytes happen to follow it. Partial results are not returned: an
/// under-reported machine that looks complete is worse than a stated failure.
fn walk_records<T>(
    buf: &[u8],
    relationship: i32,
    body: usize,
    what: &str,
    mut parse: impl FnMut(&[u8]) -> T,
) -> Result<Vec<T>, Missing> {
    let mut out = Vec::new();
    let mut off = 0usize;
    while off + RECORD_HEADER <= buf.len() {
        let rec = &buf[off..];
        let rel = u32_at(rec, RECORD_RELATIONSHIP) as i32;
        let size = u32_at(rec, RECORD_SIZE_FIELD) as usize;
        if rel != relationship {
            return Err(Missing::Error(format!(
                "{what}: record {} is relationship {rel}, not {relationship}",
                out.len()
            )));
        }
        if size < RECORD_HEADER + body {
            return Err(Missing::Error(format!(
                "{what}: record {} declares {size} bytes, too few for its {} byte payload",
                out.len(),
                body
            )));
        }
        if size > rec.len() {
            return Err(Missing::Error(format!(
                "{what}: record {} declares {size} bytes but only {} remain",
                out.len(),
                rec.len()
            )));
        }
        out.push(parse(&rec[RECORD_HEADER..size]));
        off += size;
    }
    if out.is_empty() {
        return Err(Missing::Error(format!("{what}: no records")));
    }
    Ok(out)
}

/// Decode a `RelationProcessorCore` record list: one record per physical core.
pub fn parse_core_records(buf: &[u8]) -> Result<Vec<CoreRecord>, Missing> {
    walk_records(
        buf,
        RELATION_PROCESSOR_CORE,
        PROCESSOR_RELATIONSHIP_SIZE,
        "RelationProcessorCore",
        |body| CoreRecord {
            efficiency_class: body[PR_EFFICIENCY_CLASS],
            smt: body[PR_FLAGS] & LTP_PC_SMT != 0,
            affinity: group_affinities(
                &body[PROCESSOR_RELATIONSHIP_GROUP_MASK..],
                u16_at(body, PR_GROUP_COUNT),
            ),
        },
    )
}

/// Decode a `RelationCache` record list: one record per cache instance.
pub fn parse_cache_records(buf: &[u8]) -> Result<Vec<CacheRecord>, Missing> {
    walk_records(
        buf,
        RELATION_CACHE,
        CACHE_RELATIONSHIP_SIZE,
        "RelationCache",
        |body| CacheRecord {
            level: body[CR_LEVEL],
            kind_raw: u32_at(body, CR_TYPE) as i32,
            size_bytes: u32_at(body, CR_CACHE_SIZE),
            associativity: body[CR_ASSOCIATIVITY],
            line_bytes: u16_at(body, CR_LINE_SIZE),
            affinity: group_affinities(
                &body[CACHE_RELATIONSHIP_GROUP_MASK..],
                u16_at(body, CR_GROUP_COUNT),
            ),
        },
    )
}

// ------------------------------------------------------------- aggregation

pub fn affinity_threads(a: &[Affinity]) -> u32 {
    a.iter().map(|x| x.mask.count_ones()).sum()
}

pub fn affinity_overlaps(a: &[Affinity], b: &[Affinity]) -> bool {
    a.iter()
        .any(|x| b.iter().any(|y| y.group == x.group && y.mask & x.mask != 0))
}

/// True when any core sits in a processor group other than the first.
pub fn spans_multiple_groups(cores: &[CoreRecord]) -> bool {
    cores
        .iter()
        .flat_map(|c| c.affinity.iter())
        .any(|a| a.group != 0)
}

/// The first flat processor number of each group, from the per-group active
/// processor counts.
///
/// Windows does not pack groups to 64 processors — it keeps NUMA nodes whole,
/// so an 80-processor two-socket machine has two groups of 40 and group 1
/// starts at 40, not at 64. Deriving a flat number from a fixed stride would
/// name the wrong processors on such a machine.
pub fn group_bases(counts: &[u32]) -> Vec<u32> {
    let mut base = 0u32;
    counts
        .iter()
        .map(|&n| {
            let at = base;
            base += n;
            at
        })
        .collect()
}

/// The flat processor numbers an affinity set covers, given each group's base.
///
/// A mask in a group with no known base is dropped rather than placed at a
/// guessed offset: naming the wrong processors would misattribute whatever is
/// read for them.
pub fn affinity_processors(a: &[Affinity], bases: &[u32]) -> Vec<u32> {
    let mut out = Vec::new();
    for x in a {
        let Some(&base) = bases.get(usize::from(x.group)) else {
            continue;
        };
        for bit in 0..u64::BITS {
            if x.mask & (1u64 << bit) != 0 {
                out.push(base + bit);
            }
        }
    }
    out.sort_unstable();
    out
}

/// The cache kind, or `None` for a `PROCESSOR_CACHE_TYPE` this does not know.
///
/// Folding an unrecognised value into one of the four would put a made-up
/// attribute on the Caches tab, so it stays unrecognised and the record is
/// dropped with a note naming the number.
pub fn cache_kind(raw: i32) -> Option<CacheKind> {
    match raw {
        CACHE_DATA => Some(CacheKind::Data),
        CACHE_INSTRUCTION => Some(CacheKind::Instruction),
        CACHE_TRACE => Some(CacheKind::Trace),
        CACHE_UNIFIED => Some(CacheKind::Unified),
        _ => None,
    }
}

fn kind_order(k: CacheKind) -> u8 {
    match k {
        CacheKind::Data => 0,
        CacheKind::Instruction => 1,
        CacheKind::Unified => 2,
        CacheKind::Trace => 3,
    }
}

/// The distinct `PROCESSOR_CACHE_TYPE` values [`fold_caches`] had to drop.
pub fn unknown_cache_kinds(recs: &[CacheRecord]) -> Vec<i32> {
    let mut out: Vec<i32> = recs
        .iter()
        .map(|r| r.kind_raw)
        .filter(|&raw| cache_kind(raw).is_none())
        .collect();
    out.sort_unstable();
    out.dedup();
    out
}

/// Collapse one record per cache instance into one row per distinct cache,
/// carrying the instance count — the shape CPU-Z's Caches tab shows.
pub fn fold_caches(recs: &[CacheRecord]) -> Vec<CacheLevel> {
    let mut out: Vec<CacheLevel> = Vec::new();
    for rec in recs {
        let Some(kind) = cache_kind(rec.kind_raw) else {
            continue;
        };
        let ways = match rec.associativity {
            0 | CACHE_FULLY_ASSOCIATIVE => None,
            n => Some(u32::from(n)),
        };
        let line = if rec.line_bytes == 0 {
            None
        } else {
            Some(u32::from(rec.line_bytes))
        };
        let shared = affinity_threads(&rec.affinity);
        let shared_by = if shared == 0 { None } else { Some(shared) };
        // Sets follow from the other three only when they divide exactly; a
        // remainder means one of them was not what we assumed.
        let sets = match (ways, line) {
            (Some(w), Some(l)) => {
                let d = u64::from(w) * u64::from(l);
                let size = u64::from(rec.size_bytes);
                if d > 0 && size % d == 0 && size > 0 {
                    Some((size / d) as u32)
                } else {
                    None
                }
            }
            _ => None,
        };
        let size_bytes = u64::from(rec.size_bytes);
        if let Some(existing) = out.iter_mut().find(|e| {
            e.level == rec.level
                && e.kind == kind
                && e.size_bytes == size_bytes
                && e.ways == ways
                && e.line_bytes == line
                && e.shared_by == shared_by
        }) {
            existing.instances += 1;
            continue;
        }
        out.push(CacheLevel {
            level: rec.level,
            kind,
            size_bytes,
            instances: 1,
            ways,
            line_bytes: line,
            sets,
            shared_by,
        });
    }
    out.sort_by_key(|c| (c.level, kind_order(c.kind)));
    out
}

/// A cluster plus the processor numbers in it, which the clock readings need
/// in order to attribute a frequency to the right set of cores.
#[derive(Clone, Debug, PartialEq)]
pub struct ClusterInfo {
    pub cluster: CoreCluster,
    pub processors: Vec<u32>,
}

/// Windows orders `EfficiencyClass` so that a higher value is a faster core.
pub fn cluster_label(class: u8, classes: &[u8]) -> String {
    let (lo, hi) = match (classes.iter().min(), classes.iter().max()) {
        (Some(&lo), Some(&hi)) => (lo, hi),
        _ => return format!("Class {class}"),
    };
    if class == hi {
        "Performance".to_string()
    } else if class == lo {
        "Efficiency".to_string()
    } else {
        format!("Class {class}")
    }
}

/// Group cores by efficiency class. A part with one class is homogeneous, and
/// an unattributed single "cluster" would say nothing, so that yields none —
/// which is also what the UI uses to decide whether to show the breakdown.
pub fn build_clusters(
    cores: &[CoreRecord],
    caches: &[CacheRecord],
    bases: &[u32],
) -> Vec<ClusterInfo> {
    let mut classes: Vec<u8> = cores.iter().map(|c| c.efficiency_class).collect();
    classes.sort_unstable();
    classes.dedup();
    if classes.len() < 2 {
        return Vec::new();
    }
    // Fastest first, matching the order the other backends use.
    let mut out = Vec::with_capacity(classes.len());
    for &class in classes.iter().rev() {
        let members: Vec<&CoreRecord> = cores
            .iter()
            .filter(|c| c.efficiency_class == class)
            .collect();
        let affinity: Vec<Affinity> = members.iter().flat_map(|c| c.affinity.clone()).collect();
        let own_caches: Vec<CacheRecord> = caches
            .iter()
            .filter(|c| affinity_overlaps(&c.affinity, &affinity))
            .cloned()
            .collect();
        out.push(ClusterInfo {
            cluster: CoreCluster {
                name: cluster_label(class, &classes),
                physical_cores: Some(members.len() as u32),
                logical_cores: affinity_threads(&affinity),
                max_mhz: None,
                caches: fold_caches(&own_caches),
            },
            processors: affinity_processors(&affinity, bases),
        });
    }
    out
}

// ------------------------------------------------------------------- clocks

/// One `PROCESSOR_POWER_INFORMATION` entry, as plain numbers.
///
/// `number` is the entry's position in the array rather than its `Number`
/// field: the array is one entry per logical processor in order, which the
/// kernel always fills, while `Number` is informational and some builds leave
/// it zero — and every entry claiming to be processor 0 would attribute the
/// whole machine's clocks to whichever cluster holds processor 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PowerEntry {
    pub number: u32,
    pub max_mhz: u32,
    pub current_mhz: u32,
    pub mhz_limit: u32,
}

fn entries_for<'a>(
    info: &'a [PowerEntry],
    processors: &'a [u32],
) -> impl Iterator<Item = &'a PowerEntry> + 'a {
    info.iter().filter(|e| processors.contains(&e.number))
}

/// The highest `CurrentMhz` over the whole machine: CPU-Z shows one Core
/// Speed, and the busiest core is the one that figure is about.
pub fn peak_current_mhz(info: &[PowerEntry]) -> Option<f64> {
    nonzero(info.iter().map(|e| e.current_mhz).max()?)
}

/// As [`peak_current_mhz`], over one set of logical processors. An empty set
/// yields no figure: it means nothing was attributable, not "all of them".
pub fn peak_current_mhz_of(info: &[PowerEntry], processors: &[u32]) -> Option<f64> {
    nonzero(entries_for(info, processors).map(|e| e.current_mhz).max()?)
}

/// The nominal maximum over one set of logical processors.
pub fn max_mhz_of(info: &[PowerEntry], processors: &[u32]) -> Option<f64> {
    nonzero(entries_for(info, processors).map(|e| e.max_mhz).max()?)
}

/// The nominal maximum over the whole machine.
pub fn max_mhz(info: &[PowerEntry]) -> Option<f64> {
    nonzero(info.iter().map(|e| e.max_mhz).max()?)
}

fn nonzero(mhz: u32) -> Option<f64> {
    if mhz == 0 {
        None
    } else {
        Some(f64::from(mhz))
    }
}

/// A processor whose frequency is capped below its own nominal maximum.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Throttle {
    pub processor: u32,
    pub limit_mhz: u32,
    pub max_mhz: u32,
}

/// The most severely capped processor, if any is capped.
///
/// `MhzLimit` and `MaxMhz` are per-processor, so they are only comparable
/// within one entry. Comparing the lowest limit on the machine against the
/// highest maximum would report a cap on every hybrid part, whose efficiency
/// cores have a lower maximum than its performance cores by design.
pub fn throttle(info: &[PowerEntry]) -> Option<Throttle> {
    info.iter()
        .filter(|e| e.mhz_limit > 0 && e.max_mhz > 0 && e.mhz_limit < e.max_mhz)
        .min_by_key(|e| e.mhz_limit)
        .map(|e| Throttle {
            processor: e.number,
            limit_mhz: e.mhz_limit,
            max_mhz: e.max_mhz,
        })
}

// ------------------------------------------------------------------- SMBIOS
//
// `GetSystemFirmwareTable('RSMB', 0, ..)` hands an unprivileged process the
// machine's entire SMBIOS structure table behind a short header. It is the
// only generally available Windows interface that names the socket, the memory
// type and the per-slot module inventory: the `HARDWARE\DESCRIPTION` registry
// mirror carries a few type 0/1/2 strings and nothing else.
//
// Firmware authors these structures, and writes them badly often enough that
// every read below goes through a bounds-checked accessor, and every escape
// value the specification defines is treated as "the firmware does not know"
// rather than as a number. A structure that does not decode is dropped and its
// fields stay absent; the backend turns an absence into a reason, never into a
// value.
//
// The Linux backend decodes the same structures out of /sys/firmware/dmi,
// where each one is its own root-only file and a failed read means a slot
// exists that privilege would describe. Here the whole table arrives in one
// unprivileged call or not at all, so the container, the termination rules and
// the meaning of a failure all differ, and the two decoders are separate.

/// The `RawSMBIOSData` header: calling method, major and minor version, DMI
/// revision, then the table length as a DWORD. The table follows it.
pub const RAW_SMBIOS_HEADER: usize = 8;

/// Type, length and a 16-bit handle, in front of every structure.
const SMBIOS_HEADER: usize = 4;

/// Type 127 closes the table.
const SMBIOS_END_OF_TABLE: u8 = 127;

const TYPE_BIOS: u8 = 0;
const TYPE_SYSTEM: u8 = 1;
const TYPE_BASEBOARD: u8 = 2;
const TYPE_PROCESSOR: u8 = 4;
const TYPE_MEMORY_DEVICE: u8 = 17;

/// One SMBIOS structure: its formatted area, including the four header bytes,
/// plus its own string set.
#[derive(Clone, Debug, PartialEq, Eq)]
struct SmbiosStruct<'a> {
    ty: u8,
    data: &'a [u8],
    strings: Vec<&'a str>,
}

impl<'a> SmbiosStruct<'a> {
    /// A string-valued field. The formatted area holds a 1-based index into
    /// this structure's own string set, and 0 means the field is unset.
    ///
    /// Firmware placeholders are filtered here rather than at the call sites,
    /// because "To Be Filled By O.E.M." in a Manufacturer cell is a wrong
    /// answer, not a terse one.
    fn string_at(&self, off: usize) -> Option<String> {
        let idx = usize::from(*self.data.get(off)?);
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

    fn byte_at(&self, off: usize) -> Option<u8> {
        self.data.get(off).copied()
    }

    fn word_at(&self, off: usize) -> Option<u16> {
        Some(u16::from_le_bytes([
            *self.data.get(off)?,
            *self.data.get(off + 1)?,
        ]))
    }

    fn dword_at(&self, off: usize) -> Option<u32> {
        Some(u32::from_le_bytes([
            *self.data.get(off)?,
            *self.data.get(off + 1)?,
            *self.data.get(off + 2)?,
            *self.data.get(off + 3)?,
        ]))
    }

    fn bytes_at(&self, off: usize, len: usize) -> Option<&'a [u8]> {
        self.data.get(off..off + len)
    }
}

/// Strings firmware writes when it has nothing to write. Carrying one through
/// as a value would put it on the Mainboard tab as if it were a board name.
fn is_placeholder(s: &str) -> bool {
    let l = s.to_ascii_lowercase();
    l == "unknown"
        || l == "none"
        || l == "n/a"
        || l == "na"
        || l == "default string"
        || l == "not specified"
        || l == "not applicable"
        || l == "not available"
        || l == "system manufacturer"
        || l == "system product name"
        || l == "system serial number"
        || l == "system version"
        || l == "base board manufacturer"
        || l == "base board product name"
        || l == "filled by oem"
        || l.starts_with("to be filled by")
        || l.starts_with("o.e.m.")
        || l.starts_with("oem_")
        || l.chars().all(|c| c == '0' || c == '-' || c == '.')
}

/// Walk a structure table, returning the structures and whether the walk ran
/// out of buffer before the table ended.
///
/// Each structure is a four-byte header plus a formatted area of its declared
/// `length`, followed by a set of NUL-terminated strings closed by one further
/// NUL — so the set ends at the first pair of NUL bytes, which for a structure
/// with no strings at all is the whole of it. Advancing by anything other than
/// the end of that set is the classic way to truncate the table silently and
/// lose every structure after the first stringless one.
fn smbios_structs(table: &[u8]) -> (Vec<SmbiosStruct<'_>>, bool) {
    let mut out = Vec::new();
    let mut at = 0usize;
    let mut complete = false;
    while at + SMBIOS_HEADER <= table.len() {
        let ty = table[at];
        let len = usize::from(table[at + 1]);
        if ty == SMBIOS_END_OF_TABLE {
            complete = true;
            break;
        }
        // A length that cannot hold the header, or that runs past the buffer,
        // leaves no way to find the next structure: the walk cannot continue
        // past what it cannot measure.
        if len < SMBIOS_HEADER || at + len > table.len() {
            break;
        }
        let data = &table[at..at + len];
        let set = at + len;
        let Some(end) = find_double_nul(table, set) else {
            // The string set is unterminated, so this structure's string
            // indexes resolve into bytes that were never read. Its numbers
            // would have to be shown against a locator that means nothing, so
            // the structure is dropped whole.
            break;
        };
        out.push(SmbiosStruct {
            ty,
            strings: split_strings(&table[set..end]),
            data,
        });
        at = end + 2;
    }
    // Trailing bytes too few to hold a header are padding, not a truncation.
    let truncated = !complete && table.len() - at >= SMBIOS_HEADER;
    (out, truncated)
}

fn find_double_nul(buf: &[u8], from: usize) -> Option<usize> {
    (from..buf.len().saturating_sub(1)).find(|&at| buf[at] == 0 && buf[at + 1] == 0)
}

fn split_strings(set: &[u8]) -> Vec<&str> {
    if set.is_empty() {
        return Vec::new();
    }
    set.split(|&b| b == 0)
        // A string that is not UTF-8 still has to occupy its index, or every
        // later index in the structure would shift by one.
        .map(|s| std::str::from_utf8(s).unwrap_or(""))
        .collect()
}

/// SMBIOS 7.18.2 memory types, for the ones that still ship. An unrecognised
/// code yields nothing: "Other" and "Unknown" are codes for having nothing to
/// say, and a type this does not know is not a type to invent a name for.
pub fn smbios_memory_type(code: u8) -> Option<&'static str> {
    Some(match code {
        0x0F => "SDRAM",
        0x11 => "RDRAM",
        0x12 => "DDR",
        0x13 => "DDR2",
        0x14 => "DDR2 FB-DIMM",
        0x18 => "DDR3",
        0x19 => "FBD2",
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
        _ => return None,
    })
}

/// Transfers per clock, which is what turns type 17's MT/s figures into a
/// clock.
///
/// SDR SDRAM transfers once per clock, so a PC133 module's 133 MT/s *is* a 133
/// MHz clock and halving it would report a part that never existed. Everything
/// else here is double-pumped. An unrecognised type gets no divisor rather than
/// an assumed one, which costs the clock and keeps the rest of the module.
pub fn smbios_transfers_per_clock(code: u8) -> Option<f64> {
    match code {
        0x0F => Some(1.0),
        _ if smbios_memory_type(code).is_some() => Some(2.0),
        _ => None,
    }
}

/// Type 0 (BIOS), type 1 (System) and type 2 (Baseboard): the Mainboard tab's
/// firmware strings. Each is `None` when its structure is absent, or its string
/// index unset, or the string a placeholder.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SmbiosBoard {
    pub manufacturer: Option<String>,
    pub product: Option<String>,
    pub version: Option<String>,
    pub serial: Option<String>,
    pub uuid: Option<String>,
    pub bios_vendor: Option<String>,
    pub bios_version: Option<String>,
    pub bios_date: Option<String>,
}

/// One populated processor socket, from type 4 (Processor Information).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SmbiosProcessor {
    /// Socket Designation: the board's own name for the socket, which is what
    /// CPU-Z's Package cell shows.
    pub socket: Option<String>,
    pub manufacturer: Option<String>,
    /// Processor Version, which on nearly every x86 firmware is the brand
    /// string.
    pub version: Option<String>,
    /// The Processor Family code, with the 0xFE escape to the 16-bit field
    /// resolved. Reported as a code and not a name: the code-to-name table
    /// runs to several hundred entries, a mistaken one would put a wrong part
    /// name on the CPU tab, and `version` already carries the brand string.
    pub family_code: Option<u32>,
    pub max_mhz: Option<f64>,
    pub current_mhz: Option<f64>,
    /// External Clock: the base clock the part is driven from.
    pub external_mhz: Option<f64>,
    pub cores: Option<u32>,
    pub enabled_cores: Option<u32>,
    pub threads: Option<u32>,
}

/// What type 17 (Memory Device) came to across every slot.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SmbiosMemory {
    /// Devices whose record decoded and which hold memory.
    pub modules: Vec<MemoryModule>,
    /// How many type 17 structures there were, populated or not.
    pub slots: usize,
    /// Slots whose structure was too short to say even how much memory is in
    /// it. Not counted as empty: an unreadable record says nothing either way.
    pub unreadable: usize,
    /// The fastest configured clock over the populated devices, in MHz.
    pub configured_mhz: Option<f64>,
    /// The distinct memory types the populated devices reported. More than one
    /// is a mixed machine, which is a fact rather than a reason to pick one.
    pub kinds: Vec<String>,
}

/// Everything this decoder takes from one SMBIOS table.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SmbiosFacts {
    pub major: u8,
    pub minor: u8,
    pub dmi_revision: u8,
    /// Structures the walk accepted.
    pub structures: usize,
    /// True when the walk stopped on a structure it could not measure, or the
    /// header promised more table than the call delivered. What was decoded
    /// still stands; what follows the stopping point was not read.
    pub truncated: bool,
    /// One per populated socket, in table order.
    pub processors: Vec<SmbiosProcessor>,
    /// Sockets whose type 4 structure says nothing is in them.
    pub empty_sockets: usize,
    pub board: SmbiosBoard,
    pub memory: SmbiosMemory,
}

impl SmbiosFacts {
    /// The table's version, for the note that says where these fields came
    /// from. A 0.0 header is a firmware that did not fill the field in.
    pub fn version(&self) -> Option<String> {
        if self.major == 0 && self.minor == 0 {
            None
        } else {
            Some(format!("{}.{}", self.major, self.minor))
        }
    }
}

/// Decode the buffer `GetSystemFirmwareTable('RSMB', 0, ..)` returned.
///
/// The error cases are kept apart on purpose: a buffer too short to hold the
/// header is a failed read, while a header that declares no table is a
/// firmware that published nothing — the first is worth reporting as an error
/// and the second is not.
pub fn decode_smbios(raw: &[u8]) -> Result<SmbiosFacts, Missing> {
    if raw.len() < RAW_SMBIOS_HEADER {
        return Err(Missing::Error(format!(
            "the RSMB firmware table is {} bytes, too few for the RawSMBIOSData header",
            raw.len()
        )));
    }
    let declared = u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]) as usize;
    let available = raw.len() - RAW_SMBIOS_HEADER;
    if declared == 0 || available == 0 {
        return Err(Missing::NotReported);
    }
    let table = &raw[RAW_SMBIOS_HEADER..RAW_SMBIOS_HEADER + declared.min(available)];
    let (structs, ran_out) = smbios_structs(table);
    let (major, minor) = (raw[1], raw[2]);

    let mut facts = SmbiosFacts {
        major,
        minor,
        dmi_revision: raw[3],
        structures: structs.len(),
        truncated: ran_out || declared > available,
        ..Default::default()
    };
    // A table may hold more than one structure of a type — a chassis with two
    // baseboards, a machine with two sockets — so the first one to carry a
    // value keeps it rather than being overwritten by a later blank.
    fn keep_first(slot: &mut Option<String>, v: Option<String>) {
        if slot.is_none() {
            *slot = v;
        }
    }
    for s in &structs {
        match s.ty {
            TYPE_BIOS => {
                keep_first(&mut facts.board.bios_vendor, s.string_at(0x04));
                keep_first(&mut facts.board.bios_version, s.string_at(0x05));
                keep_first(&mut facts.board.bios_date, s.string_at(0x08));
            }
            TYPE_SYSTEM => keep_first(
                &mut facts.board.uuid,
                s.bytes_at(0x08, 16).and_then(|b| {
                    // `None` when the header stated no version, matching
                    // `SmbiosFacts::version`, which treats 0.0 the same way.
                    let v = (major != 0 || minor != 0).then_some((major, minor));
                    uuid_text(b, v)
                }),
            ),
            TYPE_BASEBOARD => {
                // Type 2 is the board itself. Type 1's manufacturer is the
                // system vendor, which is a different claim about a different
                // thing, so it is not a fallback for this one.
                keep_first(&mut facts.board.manufacturer, s.string_at(0x04));
                keep_first(&mut facts.board.product, s.string_at(0x05));
                keep_first(&mut facts.board.version, s.string_at(0x06));
                keep_first(&mut facts.board.serial, s.string_at(0x07));
            }
            TYPE_PROCESSOR => match decode_processor(s) {
                Socket::Cpu(cpu) => facts.processors.push(cpu),
                Socket::Empty => facts.empty_sockets += 1,
                Socket::Ignore => {}
            },
            TYPE_MEMORY_DEVICE => {
                facts.memory.slots += 1;
                match decode_memory_device(s, facts.memory.slots - 1) {
                    Slot::Module {
                        module,
                        configured_mhz,
                    } => {
                        if let Some(mhz) = configured_mhz {
                            let best = facts.memory.configured_mhz.map_or(mhz, |b: f64| b.max(mhz));
                            facts.memory.configured_mhz = Some(best);
                        }
                        if let Some(kind) = module.kind.value() {
                            if !facts.memory.kinds.iter().any(|k| k == kind) {
                                facts.memory.kinds.push(kind.clone());
                            }
                        }
                        facts.memory.modules.push(*module);
                    }
                    Slot::Empty => {}
                    Slot::Unreadable => facts.memory.unreadable += 1,
                }
            }
            _ => {}
        }
    }
    Ok(facts)
}

/// Type 1's UUID in the canonical text form.
///
/// SMBIOS 2.6 changed the encoding of this field without changing the field:
/// from 2.6 on the first three groups are little-endian, and a decoder that
/// ignores the table version prints a modern machine's UUID with its first
/// eight bytes in the wrong order — a plausible-looking identifier for a
/// machine that does not exist. All-zero and all-0xFF both mean the firmware
/// has none to give.
fn uuid_text(b: &[u8], version: Option<(u8, u8)>) -> Option<String> {
    if b.len() < 16 || b.iter().all(|&x| x == 0) || b.iter().all(|&x| x == 0xFF) {
        return None;
    }
    // The first three groups are little-endian from SMBIOS 2.6 and big-endian
    // before it, so without a version there is no way to know which. The rest
    // of this module already treats 0.0 as "firmware stated no version"; a UUID
    // printed in a guessed order would be a wrong value, not a partial one.
    let (major, minor) = version?;
    let little_endian = major > 2 || (major == 2 && minor >= 6);
    let group = |bytes: &[u8]| -> String {
        if little_endian {
            bytes.iter().rev().map(|x| format!("{x:02x}")).collect()
        } else {
            bytes.iter().map(|x| format!("{x:02x}")).collect()
        }
    };
    let tail: String = b[8..16].iter().map(|x| format!("{x:02x}")).collect();
    Some(format!(
        "{}-{}-{}-{}-{}",
        group(&b[0..4]),
        group(&b[4..6]),
        group(&b[6..8]),
        &tail[..4],
        &tail[4..]
    ))
}

/// The minimum length of a type 4 structure since SMBIOS 2.0, which is every
/// machine Windows has ever run on. Anything shorter has none of the fields
/// read here, not even the one that says whether the socket is populated.
const PROCESSOR_MIN_LEN: usize = 0x1A;

/// The smallest type 17 the specification defines.
///
/// A shorter structure is out of spec, so nothing in it is trusted — not
/// because the Size field is necessarily missing (it sits at 0x0C and a 0x10
/// structure still holds it) but because a record that does not meet its own
/// minimum says nothing reliable about the slot.
const MEMORY_DEVICE_MIN_LEN: usize = 0x15;

/// What a type 4 structure turned out to describe.
enum Socket {
    /// A populated socket holding a general-purpose CPU.
    Cpu(SmbiosProcessor),
    /// A socket the board has and nothing is in.
    Empty,
    /// Not this machine's CPU socket, or too short to read: either way it is
    /// neither a processor to report nor a socket to count.
    Ignore,
}

/// Type 4 (Processor Information) for one socket.
///
/// Processor Type 3 is a central processor; a math, DSP or video processor gets
/// a type 4 structure of its own and is not a socket this tool should report.
/// An Unknown kind is accepted because some firmware never fills the field in,
/// and losing the only socket on the machine to a zero byte would be worse.
///
/// Status bit 6 is CPU Socket Populated. A board reports a type 4 structure for
/// every socket it has, whether or not a part is in it, so an empty socket
/// arrives with a designation and zeroed counts — reporting it as a processor
/// would put cores on the CPU tab that are not installed.
fn decode_processor(s: &SmbiosStruct<'_>) -> Socket {
    if s.data.len() < PROCESSOR_MIN_LEN {
        return Socket::Ignore;
    }
    match s.byte_at(0x05) {
        Some(2) | Some(3) => {}
        _ => return Socket::Ignore,
    }
    if !s.byte_at(0x18).is_some_and(|status| status & 0x40 != 0) {
        return Socket::Empty;
    }
    // 0xFE escapes to the 16-bit Processor Family 2; 0x01 Other and 0x02
    // Unknown are codes for having nothing to report.
    let family_code = match s.byte_at(0x06) {
        Some(0xFE) => s.word_at(0x28).map(u32::from),
        Some(code) if code > 0x02 => Some(u32::from(code)),
        _ => None,
    }
    .filter(|&c| c != 0 && c != 0x01 && c != 0x02);
    // A count of 0 is unknown, and 0xFF escapes to the 16-bit field a part
    // with more than 255 of them uses.
    let count = |narrow: usize, wide: usize| -> Option<u32> {
        match s.byte_at(narrow) {
            Some(0xFF) => s.word_at(wide).map(u32::from),
            Some(n) if n > 0 => Some(u32::from(n)),
            _ => None,
        }
        .filter(|&n| n != 0 && n != 0xFFFF)
    };
    Socket::Cpu(SmbiosProcessor {
        socket: s.string_at(0x04),
        manufacturer: s.string_at(0x07),
        version: s.string_at(0x10),
        family_code,
        max_mhz: speed_mhz(s.word_at(0x14)),
        current_mhz: speed_mhz(s.word_at(0x16)),
        external_mhz: speed_mhz(s.word_at(0x12)),
        cores: count(0x23, 0x2A),
        enabled_cores: count(0x24, 0x2C),
        threads: count(0x25, 0x2E),
    })
}

/// A type 4 speed field in MHz. Zero is "unknown" by the specification, and
/// 0xFFFF is what firmware writes when it means the same thing.
fn speed_mhz(raw: Option<u16>) -> Option<f64> {
    raw.filter(|&v| v != 0 && v != 0xFFFF).map(f64::from)
}

/// What a type 17 structure turned out to describe.
enum Slot {
    /// A populated slot, with the configured clock the device reported.
    Module {
        module: Box<MemoryModule>,
        configured_mhz: Option<f64>,
    },
    /// A slot with nothing in it.
    Empty,
    /// A structure too short to say how much memory is in the slot. Reporting
    /// it as empty would claim something the record does not say.
    Unreadable,
}

/// Type 17 (Memory Device) for one slot.
///
/// Size needs care: the 16-bit field at 0x0C is in megabytes unless bit 15 is
/// set, in which case it is kilobytes; 0x7FFF escapes to the 32-bit extended
/// size at 0x1C; 0xFFFF means the firmware does not know; and 0 means the slot
/// is empty, which is not a module at all and must not be listed as a 0-byte
/// one.
fn decode_memory_device(s: &SmbiosStruct<'_>, index: usize) -> Slot {
    if s.data.len() < MEMORY_DEVICE_MIN_LEN {
        return Slot::Unreadable;
    }
    let Some(size_word) = s.word_at(0x0C) else {
        return Slot::Unreadable;
    };
    if size_word == 0 {
        return Slot::Empty;
    }
    let size_bytes = if size_word == 0xFFFF {
        Field::not_reported()
    } else if size_word == 0x7FFF {
        match s.dword_at(0x1C) {
            // The extended size is in megabytes, with bit 31 reserved.
            Some(ext) if ext & 0x7FFF_FFFF != 0 => {
                Field::fw(u64::from(ext & 0x7FFF_FFFF) * 1024 * 1024)
            }
            _ => Field::not_reported(),
        }
    } else if size_word & 0x8000 != 0 {
        // Kilobytes. Zero of them is not a size: 0x8000 is firmware that set
        // the flag and left the value, and a 0-byte module on the SPD tab
        // would be a slot that looks populated and holds nothing.
        match u64::from(size_word & 0x7FFF) {
            0 => Field::not_reported(),
            kb => Field::fw(kb * 1024),
        }
    } else {
        Field::fw(u64::from(size_word) * 1024 * 1024)
    };

    let type_code = s.byte_at(0x12);
    let kind = match type_code.and_then(smbios_memory_type) {
        Some(k) => Field::fw(k.to_string()),
        None => Field::not_reported(),
    };
    // The divisor belongs to the memory type, not to the speed field two
    // fields away from it, so an unrecognised type costs the clock and nothing
    // else.
    let per_clock = type_code.and_then(smbios_transfers_per_clock);

    // Type Detail bit 13 is Registered (Buffered) and bit 14 Unbuffered. Bit
    // 15 is LRDIMM, which is buffered too — reporting one as unregistered
    // because it does not set bit 13 would be wrong about the module.
    let registered = match s.word_at(0x13) {
        Some(d) if d & (1 << 13) != 0 || d & (1 << 15) != 0 => Field::fw(true),
        Some(d) if d & (1 << 14) != 0 => Field::fw(false),
        _ => Field::not_reported(),
    };

    // ECC is not a flag: it is the extra bits the total width has over the
    // data width. 0xFFFF is the unknown escape for both.
    let ecc = match (s.word_at(0x08), s.word_at(0x0A)) {
        (Some(total), Some(data))
            if total != 0 && total != 0xFFFF && data != 0 && data != 0xFFFF =>
        {
            Field::fw(total > data)
        }
        _ => Field::not_reported(),
    };

    // Both speeds are transfer rates, and 0xFFFF escapes to a 32-bit field
    // for the parts that run past 65535 MT/s. Dividing by the transfers per
    // clock is what makes either of them a clock.
    let transfer_rate = |narrow: usize, wide: usize| match s.word_at(narrow) {
        // Bit 31 of both extended-speed DWORDs is reserved and must be zero
        // (DSP0134 7.18); firmware that sets it anyway would otherwise publish
        // a clock of about a billion MHz. Masked the same way Extended Size is.
        Some(0xFFFF) => s
            .dword_at(wide)
            .map(|v| v & 0x7FFF_FFFF)
            .filter(|&v| v != 0)
            .map(f64::from),
        Some(v) if v != 0 => Some(f64::from(v)),
        _ => None,
    };
    let rated_mts = transfer_rate(0x15, 0x54);
    let configured_mts = transfer_rate(0x20, 0x58);
    let configured_mhz = configured_mts.zip(per_clock).map(|(mts, div)| mts / div);

    let module = MemoryModule {
        slot: s
            .string_at(0x10)
            .or_else(|| s.string_at(0x11))
            .unwrap_or_else(|| format!("memory device {index}")),
        size_bytes,
        kind,
        manufacturer: opt_fw(s.string_at(0x17)),
        part_number: opt_fw(s.string_at(0x1A)),
        serial: opt_fw(s.string_at(0x18)),
        // The week and year live in the SPD EEPROM, which the SMBIOS table does
        // not relay — but the EEPROM itself is readable over SMBus with a
        // driver, exactly like the timings this backend already reports that
        // way. Calling it "no interface" would say the datum is unreachable
        // when it is merely gated.
        week_year: Field::needs_driver("SPD needs SMBus access via a kernel driver"),
        rated_mhz: opt_fw(rated_mts.zip(per_clock).map(|(mts, div)| mts / div)),
        voltage: opt_fw(
            s.word_at(0x26)
                .filter(|&v| v != 0)
                .map(|mv| f64::from(mv) / 1000.0),
        ),
        ecc,
        registered,
    };
    Slot::Module {
        module: Box::new(module),
        configured_mhz,
    }
}

fn opt_fw<T>(v: Option<T>) -> Field<T> {
    match v {
        Some(v) => Field::fw(v),
        None => Field::not_reported(),
    }
}

/// A machine-wide total over every populated socket, or `None` when any one of
/// them did not report the figure.
///
/// Type 4 describes one socket, so a two-socket machine's core count is the sum
/// of two structures. A sum over only the sockets that answered would be a
/// count of part of the machine presented as all of it, which is exactly the
/// kind of confident wrong number a blank is better than.
pub fn socket_total(
    processors: &[SmbiosProcessor],
    pick: impl Fn(&SmbiosProcessor) -> Option<u32>,
) -> Option<u32> {
    if processors.is_empty() {
        return None;
    }
    processors
        .iter()
        .map(pick)
        .sum::<Option<u32>>()
        .filter(|&n| n > 0)
}

/// A firmware string and the registry's copy of it, reconciled.
#[derive(Clone, Debug, PartialEq)]
pub struct CrossChecked {
    pub field: Field<String>,
    /// The two readings when they differ, registry first.
    pub disagreement: Option<(String, String)>,
}

/// Merge the registry's mirror of a firmware string with the table's own.
///
/// The registry wins where both carry a value: Windows writes that mirror from
/// these very structures, it is what every other tool on the machine reports,
/// and a value that silently disagreed with it would make this one look wrong.
/// The disagreement is not swallowed though — the two differing is itself a
/// fact about the firmware, so it is handed back for a note. Where the
/// registry had nothing the table's value stands on its own, and where neither
/// has one the registry's reason is kept, because it names what was tried.
pub fn cross_check(registry: Field<String>, firmware: Option<String>) -> CrossChecked {
    // A placeholder in the mirror is not a value: the integrator left the
    // field alone, the firmware wrote a stock string and Windows copied it. It
    // is dropped here rather than at the registry read, which also serves the
    // graphics keys, where these strings are not placeholders.
    let registry = match registry {
        Field::Known(v, _) if is_placeholder(&v) => Field::not_reported(),
        other => other,
    };
    match (registry, firmware) {
        (Field::Known(reg, src), Some(fw)) => {
            let disagreement = (!same_text(&reg, &fw)).then(|| (reg.clone(), fw));
            CrossChecked {
                field: Field::Known(reg, src),
                disagreement,
            }
        }
        (Field::Known(reg, src), None) => CrossChecked {
            field: Field::Known(reg, src),
            disagreement: None,
        },
        (Field::Unknown(_), Some(fw)) => CrossChecked {
            field: Field::fw(fw),
            disagreement: None,
        },
        (Field::Unknown(why), None) => CrossChecked {
            field: Field::Unknown(why),
            disagreement: None,
        },
    }
}

/// Whether two firmware strings say the same thing. The registry mirror and
/// the table differ in spacing and case often enough that comparing them byte
/// for byte would report a disagreement on most machines.
fn same_text(a: &str, b: &str) -> bool {
    let mut x = a.split_whitespace();
    let mut y = b.split_whitespace();
    loop {
        match (x.next(), y.next()) {
            (None, None) => return true,
            (Some(p), Some(q)) if p.eq_ignore_ascii_case(q) => continue,
            _ => return false,
        }
    }
}

// --------------------------------------------------- SMBIOS into the report

/// Publish what the SMBIOS table carried, and reconcile it with what the other
/// interfaces already said.
///
/// The precedence runs both ways on purpose. The registry wins the firmware
/// strings, because Windows writes that mirror from these very structures and
/// it is what every other tool on the machine shows. The processor enumeration
/// wins the core and thread counts, because type 4 is the firmware's
/// description of a socket while the enumeration is what the scheduler itself
/// runs on. Where two sources disagree, the disagreement becomes a note rather
/// than being resolved out of sight.
pub fn apply_smbios(r: &mut SystemReport, f: &SmbiosFacts, on_x86: bool) {
    r.note(match f.version() {
        Some(v) => format!(
            "SMBIOS {v} tables, {} structures, read unprivileged through \
             GetSystemFirmwareTable('RSMB').",
            f.structures
        ),
        None => format!(
            "SMBIOS tables of an unstated version, {} structures, read unprivileged through \
             GetSystemFirmwareTable('RSMB').",
            f.structures
        ),
    });
    if f.truncated {
        r.note(
            "The SMBIOS structure table ran out before its end-of-table marker, so it was \
             walked only as far as each structure could be measured. Whatever a later structure \
             would have carried is absent rather than read out of the bytes that were there."
                .to_string(),
        );
    }

    // ---- type 4 (Processor Information)
    let cpu = f.processors.first();
    // The first socket that names itself, which on a single-socket machine is
    // the only one there is.
    r.cpu.package = match f.processors.iter().find_map(|c| c.socket.clone()) {
        Some(socket) => Field::fw(socket),
        // The table was read and type 4 named no socket, or named a
        // placeholder: no privilege or driver would add one.
        None => Field::not_reported(),
    };
    if f.processors.len() > 1 || f.empty_sockets > 0 {
        r.note(format!(
            "SMBIOS type 4 reports {} populated and {} empty processor sockets; Package names \
             the first populated one.",
            f.processors.len(),
            f.empty_sockets
        ));
    }
    if let Some(cpu) = cpu {
        // The registry's ProcessorNameString is the better name where it
        // exists; type 4's Version is the same brand string by another route.
        if !r.cpu.name.is_known() {
            if let Some(name) = &cpu.version {
                r.cpu.name = Field::fw(name.clone());
            }
        }
        if !r.cpu.vendor.is_known() {
            if let Some(vendor) = &cpu.manufacturer {
                r.cpu.vendor = Field::fw(vendor.clone());
            }
        }
        if let Some(code) = cpu.family_code {
            r.note(format!(
                "SMBIOS type 4 processor family code: 0x{code:02X}."
            ));
        }
        if !r.clocks.max_mhz.is_known() {
            if let Some(mhz) = cpu.max_mhz {
                r.clocks.max_mhz = Field::fw(mhz);
                r.note(
                    "Max frequency is SMBIOS type 4's Max Speed: the firmware's nominal rating \
                     for the part, which is neither a turbo ceiling nor a measurement."
                        .to_string(),
                );
            }
        }
        if !r.clocks.base_mhz.is_known() {
            if let Some(mhz) = cpu.current_mhz {
                r.clocks.base_mhz = Field::fw(mhz);
                r.note(
                    "Base is SMBIOS type 4's Current Speed, the clock the firmware recorded at \
                     boot. It is the same figure the registry's ~MHz is written from, taken from \
                     the table because that value was not readable."
                        .to_string(),
                );
            }
        }
        // On x86 the external clock is the BCLK the part is multiplied up
        // from, and this is the only interface that states it without an MSR.
        // On AArch64 there is no such decomposition, and `collect` has already
        // marked the field inapplicable, so it is left alone.
        if on_x86 && !r.clocks.bus_mhz.is_known() {
            r.clocks.bus_mhz = match cpu.external_mhz {
                Some(mhz) => {
                    r.note(
                        "Bus Speed is SMBIOS type 4's External Clock: the firmware's statement \
                         of the base clock, not a measurement of it."
                            .to_string(),
                    );
                    Field::fw(mhz)
                }
                // The table was read and External Clock is zero. Measuring the
                // base clock needs an MSR, but that is a different field's
                // reason: this one was simply not filled in.
                None => Field::not_reported(),
            };
        }
    }
    reconcile_count(
        &mut r.topology.physical_cores,
        socket_total(&f.processors, |c| c.cores),
        "physical cores",
        &mut r.notes,
    );
    reconcile_count(
        &mut r.topology.logical_cores,
        socket_total(&f.processors, |c| c.threads),
        "threads",
        &mut r.notes,
    );

    // ---- types 0 and 2 (BIOS, Baseboard), against the registry's mirror of
    // the same fields
    let mut differ: Vec<String> = Vec::new();
    let mut merge = |field: &mut Field<String>, firmware: Option<String>, what: &str| {
        let checked = cross_check(field.clone(), firmware);
        *field = checked.field;
        if let Some((registry, firmware)) = checked.disagreement {
            differ.push(format!(
                "{what}: registry \"{registry}\", SMBIOS \"{firmware}\""
            ));
        }
    };
    merge(
        &mut r.mainboard.manufacturer,
        f.board.manufacturer.clone(),
        "board manufacturer",
    );
    merge(
        &mut r.mainboard.model,
        f.board.product.clone(),
        "board model",
    );
    merge(
        &mut r.mainboard.revision,
        f.board.version.clone(),
        "board revision",
    );
    merge(
        &mut r.mainboard.bios_vendor,
        f.board.bios_vendor.clone(),
        "BIOS vendor",
    );
    merge(
        &mut r.mainboard.bios_version,
        f.board.bios_version.clone(),
        "BIOS version",
    );
    merge(
        &mut r.mainboard.bios_date,
        f.board.bios_date.clone(),
        "BIOS date",
    );
    if !differ.is_empty() {
        r.note(format!(
            "The registry mirror and the SMBIOS tables disagree ({}). The registry value is the \
             one shown: Windows writes that mirror from these structures, and it is what other \
             tools on this machine report.",
            differ.join("; ")
        ));
    }
    // The HARDWARE\DESCRIPTION mirror carries neither of these, so the table
    // is their only source here and there is nothing to check them against.
    r.mainboard.serial = match &f.board.serial {
        Some(serial) => Field::fw(serial.clone()),
        None => Field::not_reported(),
    };
    r.mainboard.uuid = match &f.board.uuid {
        Some(uuid) => Field::fw(uuid.clone()),
        None => Field::not_reported(),
    };

    // ---- type 17 (Memory Device)
    r.memory.kind = match f.memory.kinds.len() {
        0 => Field::not_reported(),
        1 => Field::fw(f.memory.kinds[0].clone()),
        _ => {
            // Mixed modules are a fact about the machine, not a tie to break
            // by taking whichever slot the firmware listed first.
            r.note(format!(
                "The populated memory devices do not all report the same type ({}).",
                f.memory.kinds.join(", ")
            ));
            Field::fw(f.memory.kinds.join(" + "))
        }
    };
    r.memory.dram_mhz = match f.memory.configured_mhz {
        // Type 17 states transfer rates. This is the configured rate converted
        // to a clock, which is halving it for everything but SDR.
        Some(mhz) => Field::fw(mhz),
        None => Field::not_reported(),
    };
    r.memory.modules = f.memory.modules.clone();
    if f.memory.slots == 0 {
        r.note(
            "The SMBIOS tables describe no memory devices, so there is no module inventory to \
             show. Nothing is listed rather than a slot count being assumed."
                .to_string(),
        );
    } else {
        r.note(format!(
            "SMBIOS type 17 reports {} populated of {} memory device slots. An empty slot is \
             skipped rather than listed as a module of no size.",
            f.memory.modules.len(),
            f.memory.slots
        ));
    }
    if f.memory.unreadable > 0 {
        r.note(format!(
            "{} memory device structure(s) were too short to say how much memory is in their \
             slot. Those slots are neither listed nor counted as empty, because the record does \
             not say which they are.",
            f.memory.unreadable
        ));
    }
}

/// Reconcile a count the processor enumeration produced with type 4's claim.
///
/// The enumeration wins where both have an answer: it is the one the scheduler
/// runs on, and a firmware description of a socket can be contradicted by a
/// disabled core or a hypervisor. Where the enumeration failed outright the
/// firmware's figure is better than nothing, and it says it came from firmware.
fn reconcile_count(
    field: &mut Field<u32>,
    firmware: Option<u32>,
    what: &str,
    notes: &mut Vec<String>,
) {
    match (field.value().copied(), firmware) {
        (Some(enumerated), Some(fw)) if enumerated != fw => notes.push(format!(
            "The processor enumeration counts {enumerated} {what} and SMBIOS type 4 reports \
             {fw}. The enumeration is what the scheduler uses, and it is the figure shown."
        )),
        (None, Some(fw)) => {
            *field = Field::fw(fw);
            notes.push(format!(
                "The {what} figure comes from SMBIOS type 4, the processor enumeration having \
                 failed."
            ));
        }
        _ => {}
    }
}

/// The fields the firmware tables are the only source of on Windows, when the
/// tables could not be read.
///
/// The reason the table failed *is* each field's reason: none of them is
/// driver-gated, and naming a driver would send a reader after one that would
/// not produce them. The module list stays empty rather than holding one
/// all-unavailable entry, because how many slots exist is itself one of the
/// facts that went unread — a placeholder slot would be a wrong answer dressed
/// as a blank one.
pub fn smbios_unavailable(r: &mut SystemReport, why: &Missing) {
    r.cpu.package = Field::Unknown(why.clone());
    r.memory.kind = Field::Unknown(why.clone());
    r.memory.dram_mhz = Field::Unknown(why.clone());
    r.mainboard.serial = Field::Unknown(why.clone());
    r.mainboard.uuid = Field::Unknown(why.clone());
    r.note(format!(
        "The SMBIOS tables could not be read ({why}), so the socket designation, the memory \
         type and configured speed, the board serial, the system UUID and the per-slot module \
         list have no source: GetSystemFirmwareTable('RSMB') is the only unprivileged interface \
         on Windows that carries them."
    ));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Source;

    #[test]
    fn reg_sz_decoding_handles_termination_and_padding() {
        // "Intel" as UTF-16LE with a NUL and trailing junk the API would not
        // have included, to prove the scan stops at the terminator.
        let bytes = b"I\0n\0t\0e\0l\0\0\0X\0";
        assert_eq!(decode_sz(bytes).as_deref(), Some("Intel"));
        // Leading and trailing spaces are trimmed, as brand strings carry them.
        assert_eq!(decode_sz(b" \0A\0 \0\0\0").as_deref(), Some("A"));
        // An empty or truncated value is absent, not an empty string.
        assert!(decode_sz(b"\0\0").is_none());
        assert!(decode_sz(b"\0").is_none());
        assert!(decode_sz(b"").is_none());
    }

    #[test]
    fn numeric_values_decode_from_every_form_a_driver_uses() {
        assert_eq!(decode_dword(&[0xE8, 0x0B, 0x00, 0x00]), Some(3048));
        assert_eq!(decode_dword(&[0x01, 0x02]), None);
        assert_eq!(
            decode_number(REG_DWORD, &[0x00, 0x10, 0x00, 0x00]),
            Some(4096)
        );
        // 8 GB of VRAM as a REG_QWORD.
        assert_eq!(
            decode_number(REG_QWORD, &[0, 0, 0, 0, 2, 0, 0, 0]),
            Some(8 * 1024 * 1024 * 1024)
        );
        // The same value as a REG_BINARY blob, which older drivers write.
        assert_eq!(
            decode_number(REG_BINARY, &[0, 0, 0, 0, 2, 0, 0, 0]),
            Some(8 * 1024 * 1024 * 1024)
        );
        assert_eq!(
            decode_number(REG_BINARY, &[0x00, 0x00, 0x00, 0x40]),
            Some(1 << 30)
        );
        // A decimal string, which a few drivers use for MemorySize.
        assert_eq!(
            decode_number(REG_SZ, b"2\x004\x000\x000\x00\0\0"),
            Some(2400)
        );
        // Lengths that match no form are refused rather than zero-extended.
        assert_eq!(decode_number(REG_BINARY, &[1, 2, 3]), None);
    }

    #[test]
    fn microcode_revision_comes_out_of_the_high_dword() {
        // The shape Windows writes on x86: low dword reserved, revision in the
        // high dword, as IA32_BIOS_SIGN_ID reports it.
        assert_eq!(
            decode_microcode_revision(&[0, 0, 0, 0, 0xEA, 0x00, 0x00, 0x00]).as_deref(),
            Some("0x000000EA")
        );
        // A part that fills the low dword instead is still read correctly.
        assert_eq!(
            decode_microcode_revision(&[0x0D, 0x08, 0xA2, 0x0A, 0, 0, 0, 0]).as_deref(),
            Some("0x0AA2080D")
        );
        // Four bytes alone are a plain revision.
        assert_eq!(
            decode_microcode_revision(&[0x3F, 0x00, 0x00, 0x00]).as_deref(),
            Some("0x0000003F")
        );
        // All zero means the value was present but says nothing.
        assert!(decode_microcode_revision(&[0; 8]).is_none());
        // An unexpected length is refused, not reinterpreted.
        assert!(decode_microcode_revision(&[1, 2, 3, 4, 5, 6]).is_none());
    }

    #[test]
    fn an_unreadable_microcode_revision_keeps_the_reason_it_failed_with() {
        assert_eq!(
            microcode_revision_field(Ok(vec![0, 0, 0, 0, 0xEA, 0, 0, 0])),
            Field::os("0x000000EA".to_string())
        );
        // Read, but says nothing: zero, or a length this does not decode.
        assert_eq!(
            microcode_revision_field(Ok(vec![0; 8])),
            Field::not_reported()
        );
        assert_eq!(
            microcode_revision_field(Ok(vec![1, 2, 3])),
            Field::not_reported()
        );
        // A denial is a privilege problem, not a missing driver, and an absent
        // value is neither. Replacing either with "needs driver" would send a
        // reader after a driver that would not produce the value.
        assert_eq!(
            microcode_revision_field(Err(Missing::NeedsPrivilege("denied"))),
            Field::needs_priv("denied")
        );
        assert_eq!(
            microcode_revision_field(Err(Missing::NotReported)),
            Field::not_reported()
        );
        assert!(matches!(
            microcode_revision_field(Err(Missing::Error("read failed".into()))),
            Field::Unknown(Missing::Error(_))
        ));
    }

    #[test]
    fn processor_identifier_splits_on_both_architectures() {
        let x = parse_identifier("Intel64 Family 6 Model 158 Stepping 9");
        assert_eq!(x.description, "Intel64");
        assert_eq!(
            (x.family, x.model, x.stepping),
            (Some(6), Some(158), Some(9))
        );
        assert_eq!(x.revision, None);

        let a = parse_identifier("ARMv8 (64-bit) Family 8 Model 0 Revision 3");
        assert_eq!(a.description, "ARMv8 (64-bit)");
        assert_eq!((a.family, a.model, a.revision), (Some(8), Some(0), Some(3)));
        assert_eq!(a.stepping, None);

        // Nothing recognisable: no numbers invented, description is the lot.
        let n = parse_identifier("some unexpected string");
        assert_eq!(
            n,
            RegIdentifier {
                description: "some unexpected string".into(),
                ..Default::default()
            }
        );
        assert_eq!(parse_identifier(""), RegIdentifier::default());
        // A keyword with no number after it must not produce a value.
        let t = parse_identifier("x86 Family Model Stepping");
        assert_eq!((t.family, t.model, t.stepping), (None, None, None));
    }

    #[test]
    fn pci_revision_is_read_only_when_present() {
        assert_eq!(
            parse_pci_revision(r"PCI\VEN_10DE&DEV_2504&SUBSYS_40BF1458&REV_A1").as_deref(),
            Some("A1")
        );
        assert_eq!(parse_pci_revision(r"PCI\VEN_8086&DEV_9A49"), None);
        assert_eq!(parse_pci_revision("REV_"), None);
    }

    #[test]
    fn adapter_subkeys_are_told_from_the_class_keys_siblings() {
        assert!(is_adapter_subkey("0000"));
        assert!(is_adapter_subkey("0012"));
        assert!(!is_adapter_subkey("Properties"));
        assert!(!is_adapter_subkey("00"));
        assert!(!is_adapter_subkey("000a"));
    }

    #[test]
    fn registry_errors_become_the_right_reason() {
        assert_eq!(reg_missing(ERROR_FILE_NOT_FOUND), Missing::NotReported);
        assert_eq!(reg_missing(ERROR_PATH_NOT_FOUND), Missing::NotReported);
        assert!(matches!(
            reg_missing(ERROR_ACCESS_DENIED),
            Missing::NeedsPrivilege(_)
        ));
        assert!(matches!(reg_missing(1234), Missing::Error(_)));
    }

    #[test]
    fn wide_strings_are_nul_terminated() {
        assert_eq!(wide("ab"), vec![0x61, 0x62, 0]);
        assert_eq!(wide(""), vec![0]);
    }

    #[test]
    fn a_zeroed_vram_name_falls_through_to_the_other_one() {
        // The qword form wins when it holds a size.
        assert_eq!(vram_bytes(Ok(1 << 33), Ok(1 << 30)), Field::os(1 << 33));
        // A driver that writes both and zeroes the qword still reports VRAM.
        assert_eq!(vram_bytes(Ok(0), Ok(1 << 30)), Field::os(1 << 30));
        assert_eq!(
            vram_bytes(Err(Missing::NotReported), Ok(1 << 30)),
            Field::os(1 << 30)
        );
        // Present but zero under both names: read, and says nothing.
        assert_eq!(vram_bytes(Ok(0), Ok(0)), Field::not_reported());
        assert_eq!(
            vram_bytes(Ok(0), Err(Missing::NotReported)),
            Field::not_reported()
        );
        // Neither readable: the reason survives, and a denial outranks a
        // plain absence, since it is the one worth acting on.
        assert_eq!(
            vram_bytes(Err(Missing::NotReported), Err(Missing::NotReported)),
            Field::not_reported()
        );
        assert_eq!(
            vram_bytes(
                Err(Missing::NotReported),
                Err(Missing::NeedsPrivilege("denied"))
            ),
            Field::needs_priv("denied")
        );
    }

    // ---- the record walk, over buffers built to the documented layout.

    /// One `RelationProcessorCore` record. `group_count` is written as given so
    /// a count that disagrees with the length can be exercised.
    fn core_record(class: u8, smt: bool, masks: &[(u16, u64)], group_count: u16) -> Vec<u8> {
        let n = masks.len().max(1);
        let size = RECORD_HEADER + PROCESSOR_RELATIONSHIP_GROUP_MASK + n * GROUP_AFFINITY_SIZE;
        let mut r = vec![0u8; size];
        r[RECORD_RELATIONSHIP..][..4]
            .copy_from_slice(&(RELATION_PROCESSOR_CORE as u32).to_le_bytes());
        r[RECORD_SIZE_FIELD..][..4].copy_from_slice(&(size as u32).to_le_bytes());
        let b = RECORD_HEADER;
        r[b + PR_FLAGS] = u8::from(smt);
        r[b + PR_EFFICIENCY_CLASS] = class;
        r[b + PR_GROUP_COUNT..][..2].copy_from_slice(&group_count.to_le_bytes());
        for (i, (group, mask)) in masks.iter().enumerate() {
            let at = b + PROCESSOR_RELATIONSHIP_GROUP_MASK + i * GROUP_AFFINITY_SIZE;
            r[at + GROUP_AFFINITY_MASK..][..8].copy_from_slice(&mask.to_le_bytes());
            r[at + GROUP_AFFINITY_GROUP..][..2].copy_from_slice(&group.to_le_bytes());
        }
        r
    }

    fn cache_record(
        level: u8,
        kind: i32,
        size_bytes: u32,
        assoc: u8,
        masks: &[(u16, u64)],
    ) -> Vec<u8> {
        let n = masks.len().max(1);
        let size = RECORD_HEADER + CACHE_RELATIONSHIP_GROUP_MASK + n * GROUP_AFFINITY_SIZE;
        let mut r = vec![0u8; size];
        r[RECORD_RELATIONSHIP..][..4].copy_from_slice(&(RELATION_CACHE as u32).to_le_bytes());
        r[RECORD_SIZE_FIELD..][..4].copy_from_slice(&(size as u32).to_le_bytes());
        let b = RECORD_HEADER;
        r[b + CR_LEVEL] = level;
        r[b + CR_ASSOCIATIVITY] = assoc;
        r[b + CR_LINE_SIZE..][..2].copy_from_slice(&64u16.to_le_bytes());
        r[b + CR_CACHE_SIZE..][..4].copy_from_slice(&size_bytes.to_le_bytes());
        r[b + CR_TYPE..][..4].copy_from_slice(&(kind as u32).to_le_bytes());
        r[b + CR_GROUP_COUNT..][..2].copy_from_slice(&(masks.len() as u16).to_le_bytes());
        for (i, (group, mask)) in masks.iter().enumerate() {
            let at = b + CACHE_RELATIONSHIP_GROUP_MASK + i * GROUP_AFFINITY_SIZE;
            r[at + GROUP_AFFINITY_MASK..][..8].copy_from_slice(&mask.to_le_bytes());
            r[at + GROUP_AFFINITY_GROUP..][..2].copy_from_slice(&group.to_le_bytes());
        }
        r
    }

    #[test]
    fn the_walk_follows_each_records_own_size() {
        // A single-group core, then one spanning two groups: the second record
        // is 16 bytes longer, so a fixed stride would land mid-record.
        let mut buf = core_record(1, true, &[(0, 0b11)], 1);
        buf.extend(core_record(0, false, &[(0, 0b100), (1, 0b1)], 2));
        buf.extend(core_record(0, false, &[(1, 0b10)], 1));
        let cores = parse_core_records(&buf).expect("three well-formed records");
        assert_eq!(cores.len(), 3);
        assert_eq!(cores[0].efficiency_class, 1);
        assert!(cores[0].smt);
        assert_eq!(
            cores[0].affinity,
            vec![Affinity {
                group: 0,
                mask: 0b11
            }]
        );
        assert_eq!(
            cores[1].affinity,
            vec![
                Affinity {
                    group: 0,
                    mask: 0b100
                },
                Affinity {
                    group: 1,
                    mask: 0b1
                },
            ]
        );
        assert!(!cores[1].smt);
        assert_eq!(
            cores[2].affinity,
            vec![Affinity {
                group: 1,
                mask: 0b10
            }]
        );
        assert!(spans_multiple_groups(&cores));
    }

    #[test]
    fn a_record_shorter_than_its_payload_is_refused_rather_than_read_past() {
        // A record whose Size covers the header and no more. Reading a whole
        // PROCESSOR_RELATIONSHIP out of it would run off the end of the buffer.
        let mut buf = core_record(0, false, &[(0, 0b1)], 1);
        let short = buf.len();
        buf[RECORD_SIZE_FIELD..][..4].copy_from_slice(&(RECORD_HEADER as u32).to_le_bytes());
        buf.truncate(short);
        assert!(matches!(parse_core_records(&buf), Err(Missing::Error(_))));

        // One byte short of a full payload is still short.
        let mut buf = core_record(0, false, &[(0, 0b1)], 1);
        let size = RECORD_HEADER + PROCESSOR_RELATIONSHIP_SIZE - 1;
        buf[RECORD_SIZE_FIELD..][..4].copy_from_slice(&(size as u32).to_le_bytes());
        assert!(matches!(parse_core_records(&buf), Err(Missing::Error(_))));

        // Exactly a full payload is accepted: that is the real single-group
        // record, and it must not be rejected by an off-by-one.
        let buf = core_record(0, false, &[(0, 0b1)], 1);
        assert_eq!(buf.len(), RECORD_HEADER + PROCESSOR_RELATIONSHIP_SIZE);
        assert_eq!(parse_core_records(&buf).unwrap().len(), 1);

        let buf = cache_record(1, CACHE_DATA, 49152, 12, &[(0, 0b1)]);
        assert_eq!(buf.len(), RECORD_HEADER + CACHE_RELATIONSHIP_SIZE);
        assert_eq!(parse_cache_records(&buf).unwrap().len(), 1);
    }

    #[test]
    fn a_record_claiming_more_than_the_buffer_holds_is_refused() {
        let mut buf = core_record(0, false, &[(0, 0b1)], 1);
        let over = (buf.len() + GROUP_AFFINITY_SIZE) as u32;
        buf[RECORD_SIZE_FIELD..][..4].copy_from_slice(&over.to_le_bytes());
        assert!(matches!(parse_core_records(&buf), Err(Missing::Error(_))));

        // A buffer cut off mid-record fails rather than reporting the cores it
        // did manage to read: a truncated count that looks complete is the
        // failure this walk exists to avoid.
        let mut buf = core_record(1, true, &[(0, 0b11)], 1);
        buf.extend(core_record(0, false, &[(0, 0b100)], 1));
        buf.truncate(buf.len() - 8);
        assert!(matches!(parse_core_records(&buf), Err(Missing::Error(_))));
    }

    #[test]
    fn an_empty_record_list_is_an_error_not_an_empty_machine() {
        // Nothing to walk: a report must say the enumeration produced nothing
        // rather than publish zero cores as a reading.
        assert!(matches!(parse_core_records(&[]), Err(Missing::Error(_))));
        assert!(matches!(
            parse_core_records(&[0; 4]),
            Err(Missing::Error(_))
        ));
        assert!(matches!(parse_cache_records(&[]), Err(Missing::Error(_))));
    }

    #[test]
    fn a_record_of_the_wrong_relationship_is_refused() {
        // Applying the cache offsets to a core record would decode a cache
        // size out of an affinity mask, so a mismatch stops the walk.
        let buf = core_record(0, false, &[(0, 0b1)], 1);
        assert!(matches!(parse_cache_records(&buf), Err(Missing::Error(_))));
    }

    #[test]
    fn a_group_count_the_record_cannot_hold_is_clamped() {
        // Pre-1709 kernels leave GroupCount zero on a record that still
        // carries one mask.
        let buf = core_record(0, false, &[(0, 0b1010)], 0);
        let cores = parse_core_records(&buf).unwrap();
        assert_eq!(
            cores[0].affinity,
            vec![Affinity {
                group: 0,
                mask: 0b1010
            }]
        );

        // A count larger than the record's own length is not believed.
        let buf = core_record(0, false, &[(0, 0b1)], 9);
        let cores = parse_core_records(&buf).unwrap();
        assert_eq!(cores[0].affinity.len(), 1);
    }

    #[test]
    fn cache_records_decode_every_field() {
        let buf = cache_record(2, CACHE_UNIFIED, 2 * 1024 * 1024, 16, &[(0, 0b11)]);
        let recs = parse_cache_records(&buf).unwrap();
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].level, 2);
        assert_eq!(recs[0].kind_raw, CACHE_UNIFIED);
        assert_eq!(recs[0].size_bytes, 2 * 1024 * 1024);
        assert_eq!(recs[0].associativity, 16);
        assert_eq!(recs[0].line_bytes, 64);
        assert_eq!(
            recs[0].affinity,
            vec![Affinity {
                group: 0,
                mask: 0b11
            }]
        );
    }

    // ---- aggregation

    fn aff(mask: u64) -> Vec<Affinity> {
        vec![Affinity { group: 0, mask }]
    }

    #[test]
    fn affinity_arithmetic_counts_threads_and_overlap() {
        assert_eq!(affinity_threads(&aff(0b1111)), 4);
        assert_eq!(
            affinity_threads(&[
                Affinity {
                    group: 0,
                    mask: u64::MAX
                },
                Affinity {
                    group: 1,
                    mask: 0b11
                },
            ]),
            66
        );
        assert!(affinity_overlaps(&aff(0b0110), &aff(0b0100)));
        assert!(!affinity_overlaps(&aff(0b0011), &aff(0b1100)));
        // A mask in another group is not an overlap, however it looks.
        assert!(!affinity_overlaps(
            &[Affinity {
                group: 0,
                mask: 0b1
            }],
            &[Affinity {
                group: 1,
                mask: 0b1
            }]
        ));
    }

    #[test]
    fn processor_numbers_follow_the_real_group_sizes() {
        assert_eq!(group_bases(&[64, 64]), vec![0, 64]);
        // The case a fixed stride gets wrong: two groups of 40.
        let bases = group_bases(&[40, 40]);
        assert_eq!(bases, vec![0, 40]);
        assert_eq!(affinity_processors(&aff(0b1001), &bases), vec![0, 3]);
        assert_eq!(
            affinity_processors(
                &[Affinity {
                    group: 1,
                    mask: 0b101
                }],
                &bases
            ),
            vec![40, 42]
        );
        // Three uneven groups, as a machine with odd NUMA nodes reports.
        assert_eq!(group_bases(&[20, 24, 20]), vec![0, 20, 44]);
        assert_eq!(group_bases(&[]), Vec::<u32>::new());
        // A group with no known base is dropped rather than placed at a guess.
        assert_eq!(
            affinity_processors(
                &[Affinity {
                    group: 3,
                    mask: 0b1
                }],
                &bases
            ),
            Vec::<u32>::new()
        );
    }

    fn cache(level: u8, kind: i32, size: u32, assoc: u8, mask: u64) -> CacheRecord {
        CacheRecord {
            level,
            kind_raw: kind,
            size_bytes: size,
            associativity: assoc,
            line_bytes: 64,
            affinity: aff(mask),
        }
    }

    #[test]
    fn identical_cache_instances_collapse_and_keep_their_count() {
        let recs = vec![
            cache(1, CACHE_DATA, 48 * 1024, 12, 0b0011),
            cache(1, CACHE_DATA, 48 * 1024, 12, 0b1100),
            cache(1, CACHE_INSTRUCTION, 32 * 1024, 8, 0b0011),
            cache(3, CACHE_UNIFIED, 12 * 1024 * 1024, 12, 0b1111),
        ];
        let out = fold_caches(&recs);
        assert_eq!(out.len(), 3);
        // Level order first, then data before instruction within a level.
        assert_eq!((out[0].level, out[0].kind), (1, CacheKind::Data));
        assert_eq!(out[0].instances, 2);
        assert_eq!(out[0].shared_by, Some(2));
        assert_eq!(out[0].ways, Some(12));
        assert_eq!(out[0].line_bytes, Some(64));
        // 48 KB / (12 ways * 64 B) = 64 sets.
        assert_eq!(out[0].sets, Some(64));
        assert_eq!((out[1].level, out[1].kind), (1, CacheKind::Instruction));
        assert_eq!(out[2].level, 3);
        assert_eq!(out[2].instances, 1);
        assert_eq!(out[2].shared_by, Some(4));
    }

    #[test]
    fn a_fully_associative_cache_reports_no_way_count_rather_than_255() {
        let out = fold_caches(&[cache(2, CACHE_UNIFIED, 2048, CACHE_FULLY_ASSOCIATIVE, 0b1)]);
        assert_eq!(out[0].ways, None);
        // Without a way count the set count does not follow either.
        assert_eq!(out[0].sets, None);
    }

    #[test]
    fn sets_are_left_unknown_when_the_numbers_do_not_divide() {
        // 100 kB is not a multiple of 7 ways * 64 B, so no set count is claimed.
        let out = fold_caches(&[cache(2, CACHE_UNIFIED, 100_000, 7, 0b1)]);
        assert_eq!(out[0].ways, Some(7));
        assert_eq!(out[0].sets, None);
    }

    #[test]
    fn cache_type_mapping_follows_the_win32_enumeration() {
        assert_eq!(cache_kind(CACHE_DATA), Some(CacheKind::Data));
        assert_eq!(cache_kind(CACHE_INSTRUCTION), Some(CacheKind::Instruction));
        assert_eq!(cache_kind(CACHE_UNIFIED), Some(CacheKind::Unified));
        assert_eq!(cache_kind(CACHE_TRACE), Some(CacheKind::Trace));
    }

    #[test]
    fn an_unrecognised_cache_type_is_dropped_not_called_unified() {
        // CacheUnknown (4) and anything later: labelling one of these
        // "unified" would put an invented attribute on the Caches tab.
        let recs = vec![
            cache(1, CACHE_DATA, 32 * 1024, 8, 0b1),
            cache(2, 4, 512 * 1024, 8, 0b1),
            cache(3, 99, 8 * 1024 * 1024, 16, 0b1),
        ];
        let out = fold_caches(&recs);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].kind, CacheKind::Data);
        assert_eq!(unknown_cache_kinds(&recs), vec![4, 99]);
        assert!(unknown_cache_kinds(&recs[..1]).is_empty());
    }

    fn core(class: u8, mask: u64) -> CoreRecord {
        CoreRecord {
            efficiency_class: class,
            smt: mask.count_ones() > 1,
            affinity: aff(mask),
        }
    }

    #[test]
    fn a_homogeneous_part_gets_no_cluster_breakdown() {
        let cores = vec![core(0, 0b0011), core(0, 0b1100)];
        assert!(build_clusters(&cores, &[], &[0]).is_empty());
    }

    #[test]
    fn hybrid_cores_group_by_efficiency_class_fastest_first() {
        // Two SMT performance cores (class 1) and four efficiency cores
        // (class 0), as an Intel hybrid part enumerates.
        let cores = vec![
            core(1, 0b0000_0011),
            core(1, 0b0000_1100),
            core(0, 0b0001_0000),
            core(0, 0b0010_0000),
            core(0, 0b0100_0000),
            core(0, 0b1000_0000),
        ];
        let caches = vec![
            // 2 MB L2 per performance core, 4 MB shared by the E-core module.
            cache(2, CACHE_UNIFIED, 2 * 1024 * 1024, 16, 0b0000_0011),
            cache(2, CACHE_UNIFIED, 2 * 1024 * 1024, 16, 0b0000_1100),
            cache(2, CACHE_UNIFIED, 4 * 1024 * 1024, 16, 0b1111_0000),
            cache(3, CACHE_UNIFIED, 24 * 1024 * 1024, 12, 0b1111_1111),
        ];
        let clusters = build_clusters(&cores, &caches, &[0]);
        assert_eq!(clusters.len(), 2);

        assert_eq!(clusters[0].cluster.name, "Performance");
        assert_eq!(clusters[0].cluster.physical_cores, Some(2));
        assert_eq!(clusters[0].cluster.logical_cores, 4);
        assert_eq!(clusters[0].processors, vec![0, 1, 2, 3]);
        // The P-cluster sees its own 2 MB L2 twice, plus the shared L3 — and
        // not the E-cluster's 4 MB L2.
        let p_l2: Vec<_> = clusters[0]
            .cluster
            .caches
            .iter()
            .filter(|c| c.level == 2)
            .collect();
        assert_eq!(p_l2.len(), 1);
        assert_eq!(p_l2[0].size_bytes, 2 * 1024 * 1024);
        assert_eq!(p_l2[0].instances, 2);

        assert_eq!(clusters[1].cluster.name, "Efficiency");
        assert_eq!(clusters[1].cluster.physical_cores, Some(4));
        assert_eq!(clusters[1].cluster.logical_cores, 4);
        assert_eq!(clusters[1].processors, vec![4, 5, 6, 7]);
        let e_l2: Vec<_> = clusters[1]
            .cluster
            .caches
            .iter()
            .filter(|c| c.level == 2)
            .collect();
        assert_eq!(e_l2.len(), 1);
        assert_eq!(e_l2[0].size_bytes, 4 * 1024 * 1024);
        assert_eq!(e_l2[0].shared_by, Some(4));
    }

    #[test]
    fn a_middle_efficiency_class_is_named_by_its_number() {
        let classes = [0u8, 1, 2];
        assert_eq!(cluster_label(2, &classes), "Performance");
        assert_eq!(cluster_label(0, &classes), "Efficiency");
        assert_eq!(cluster_label(1, &classes), "Class 1");
    }

    #[test]
    fn three_class_parts_yield_three_clusters_in_descending_order() {
        let cores = vec![
            core(2, 0b0000_0011),
            core(1, 0b0000_0100),
            core(0, 0b0000_1000),
        ];
        let names: Vec<String> = build_clusters(&cores, &[], &[0])
            .into_iter()
            .map(|c| c.cluster.name)
            .collect();
        assert_eq!(names, vec!["Performance", "Class 1", "Efficiency"]);
    }

    // ---- clocks

    fn power(number: u32, max: u32, current: u32) -> PowerEntry {
        PowerEntry {
            number,
            max_mhz: max,
            current_mhz: current,
            mhz_limit: max,
        }
    }

    /// A hybrid part at rest: four P-core threads rated 3800 MHz and two
    /// E-cores rated 2900, none of them capped below its own maximum.
    fn hybrid() -> Vec<PowerEntry> {
        vec![
            power(0, 3800, 1200),
            power(1, 3800, 4700),
            power(2, 3800, 1100),
            power(3, 3800, 1000),
            power(4, 2900, 2100),
            power(5, 2900, 900),
        ]
    }

    #[test]
    fn the_peak_clock_is_taken_over_the_right_processors() {
        let info = hybrid();
        assert_eq!(peak_current_mhz(&info), Some(4700.0));
        assert_eq!(peak_current_mhz_of(&info, &[0, 1, 2, 3]), Some(4700.0));
        assert_eq!(peak_current_mhz_of(&info, &[4, 5]), Some(2100.0));
        assert_eq!(max_mhz_of(&info, &[4, 5]), Some(2900.0));
        assert_eq!(max_mhz(&info), Some(3800.0));
        // A processor set that matches nothing yields no figure rather than 0.
        assert_eq!(peak_current_mhz_of(&info, &[9]), None);
        // An empty set is "nothing attributable", not "the whole machine":
        // answering with the machine peak would label it as one cluster's.
        assert_eq!(peak_current_mhz_of(&info, &[]), None);
        assert_eq!(max_mhz_of(&info, &[]), None);
        assert_eq!(peak_current_mhz_of(&[power(0, 3800, 0)], &[0]), None);
        assert_eq!(peak_current_mhz(&[]), None);
        assert_eq!(max_mhz(&[]), None);
    }

    #[test]
    fn a_cap_is_only_claimed_when_one_processor_is_under_its_own_maximum() {
        // An E-core's 2900 MHz maximum is not a cap on the P-cores' 3800, so
        // an idle hybrid part has nothing to report.
        assert_eq!(throttle(&hybrid()), None);
        // A real cap: processor 2 is held below what it is rated for.
        let mut info = hybrid();
        info[2].mhz_limit = 2400;
        assert_eq!(
            throttle(&info),
            Some(Throttle {
                processor: 2,
                limit_mhz: 2400,
                max_mhz: 3800
            })
        );
        // The most severe cap is the one reported.
        info[5].mhz_limit = 1800;
        assert_eq!(throttle(&info).map(|t| t.processor), Some(5));
        // A zero limit is "not reported", not a cap to a standstill.
        let zeroed: Vec<PowerEntry> = hybrid()
            .into_iter()
            .map(|e| PowerEntry { mhz_limit: 0, ..e })
            .collect();
        assert_eq!(throttle(&zeroed), None);
        assert_eq!(throttle(&[]), None);
    }

    // ---- SMBIOS
    //
    // Hand-built structures, because the failure modes this decoder has to be
    // held to are silent ones: a walk that loses the rest of the table after a
    // structure with no strings, a size escape read as a literal, a transfer
    // rate halved for memory that does not double-pump. None of those shows up
    // as an error, only as a confident wrong number.

    /// One SMBIOS structure as firmware lays it out: a zeroed formatted area of
    /// the declared length with named fields written into it, then the string
    /// set, closed by the extra NUL the specification requires.
    fn structure(ty: u8, len: usize, fields: &[(usize, Vec<u8>)], strings: &[&str]) -> Vec<u8> {
        let mut out = vec![0u8; len];
        out[0] = ty;
        out[1] = len as u8;
        out[2..4].copy_from_slice(&0x0010u16.to_le_bytes());
        for (at, bytes) in fields {
            assert!(
                at + bytes.len() <= len,
                "a field at {at:#x} does not fit a {len:#x}-byte structure"
            );
            out[*at..*at + bytes.len()].copy_from_slice(bytes);
        }
        for s in strings {
            out.extend_from_slice(s.as_bytes());
            out.push(0);
        }
        if strings.is_empty() {
            // A structure with no strings is still followed by two NUL bytes.
            out.push(0);
        }
        out.push(0);
        out
    }

    /// The `RawSMBIOSData` buffer `GetSystemFirmwareTable` returns, around a
    /// table closed by a type 127 structure.
    fn raw_table(major: u8, minor: u8, structs: &[Vec<u8>]) -> Vec<u8> {
        let mut table: Vec<u8> = structs.concat();
        table.extend_from_slice(&structure(SMBIOS_END_OF_TABLE, 4, &[], &[]));
        let mut out = vec![0u8, major, minor, 3];
        out.extend_from_slice(&(table.len() as u32).to_le_bytes());
        out.extend_from_slice(&table);
        out
    }

    fn b(v: u8) -> Vec<u8> {
        vec![v]
    }
    fn w(v: u16) -> Vec<u8> {
        v.to_le_bytes().to_vec()
    }
    fn dw(v: u32) -> Vec<u8> {
        v.to_le_bytes().to_vec()
    }

    /// A 64-bit-wide non-ECC memory device whose locator is string 1.
    fn dimm(size_word: u16, kind: u8, mts: u16, configured: u16) -> Vec<(usize, Vec<u8>)> {
        vec![
            (0x08, w(64)),
            (0x0A, w(64)),
            (0x0C, w(size_word)),
            (0x10, b(1)),
            (0x12, b(kind)),
            (0x15, w(mts)),
            (0x20, w(configured)),
        ]
    }

    /// A populated LGA1700 socket with 16 cores and 24 threads.
    fn socket() -> Vec<u8> {
        structure(
            TYPE_PROCESSOR,
            0x30,
            &[
                (0x04, b(1)),
                (0x05, b(3)),
                (0x06, b(0xC6)),
                (0x07, b(2)),
                (0x10, b(3)),
                (0x12, w(100)),
                (0x14, w(5600)),
                (0x16, w(3400)),
                (0x18, b(0x41)),
                (0x23, b(16)),
                (0x24, b(16)),
                (0x25, b(24)),
            ],
            &["LGA1700", "GenuineIntel", "Core i7-14700K"],
        )
    }

    #[test]
    fn a_stringless_structure_does_not_swallow_the_next_one() {
        // The walk has to step over a string set it took nothing from, and a
        // structure with no strings is exactly two NUL bytes. Counting one
        // would start the next read inside the following structure's length
        // field, and every structure after it would be lost without an error.
        let raw = raw_table(
            3,
            4,
            &[
                structure(TYPE_BASEBOARD, 0x0F, &[], &[]),
                structure(
                    TYPE_BIOS,
                    0x18,
                    &[(0x04, b(1)), (0x05, b(2)), (0x08, b(3))],
                    &["American Megatrends", "1.2.3", "01/02/2026"],
                ),
            ],
        );
        let f = decode_smbios(&raw).expect("a well-formed table must decode");
        assert!(!f.truncated);
        assert_eq!(f.structures, 2);
        assert_eq!(f.board.bios_vendor.as_deref(), Some("American Megatrends"));
        assert_eq!(f.board.bios_version.as_deref(), Some("1.2.3"));
        assert_eq!(f.board.bios_date.as_deref(), Some("01/02/2026"));
        // The stringless structure's own string fields stay unset rather than
        // resolving through an index into someone else's string set.
        assert_eq!(f.board.manufacturer, None);
        assert_eq!(f.board.product, None);
    }

    #[test]
    fn the_end_of_table_marker_stops_the_walk() {
        let mut raw = raw_table(
            3,
            4,
            &[structure(TYPE_BIOS, 0x18, &[(0x04, b(1))], &["Vendor"])],
        );
        // Whatever follows the marker is not a structure, and a walk that kept
        // going would decode it as one.
        let after = structure(TYPE_BASEBOARD, 0x0F, &[(0x04, b(1))], &["Not a board"]);
        let grown = (raw.len() - RAW_SMBIOS_HEADER + after.len()) as u32;
        raw[4..8].copy_from_slice(&grown.to_le_bytes());
        raw.extend_from_slice(&after);
        let f = decode_smbios(&raw).expect("the table before the marker is good");
        assert_eq!(f.structures, 1);
        assert_eq!(f.board.manufacturer, None);
        assert!(!f.truncated);
    }

    #[test]
    fn a_truncated_table_is_never_read_past_its_end_or_invented() {
        let full = raw_table(
            3,
            4,
            &[
                socket(),
                structure(
                    TYPE_MEMORY_DEVICE,
                    0x28,
                    &dimm(16384, 0x1A, 3200, 3200),
                    &["DIMM A1"],
                ),
            ],
        );
        for cut in 0..full.len() {
            match decode_smbios(&full[..cut]) {
                Ok(f) => {
                    // The header promises more table than a cut buffer holds,
                    // so a decode that claims otherwise has lost its bearings.
                    assert!(f.truncated, "a {cut}-byte buffer did not report truncation");
                    // Nothing may appear that its own record did not carry.
                    assert!(f.memory.modules.len() <= 1);
                    assert!(f.memory.modules.len() <= f.memory.slots);
                    assert!(f.processors.len() <= 1);
                    for m in &f.memory.modules {
                        assert!(!m.slot.is_empty());
                    }
                }
                // A buffer too short for the header, or one with no table
                // behind it, is a read that produced nothing.
                Err(Missing::Error(_)) | Err(Missing::NotReported) => {}
                Err(other) => panic!("a short buffer must not report {other}"),
            }
        }
        // The whole thing still decodes, so the loop above was cutting
        // something that works.
        let f = decode_smbios(&full).unwrap();
        assert!(!f.truncated);
        assert_eq!(f.processors.len(), 1);
        assert_eq!(f.memory.modules.len(), 1);
    }

    #[test]
    fn a_structure_longer_than_the_buffer_stops_the_walk_without_reading_it() {
        // A length field is the only way to find the next structure, so one
        // that overruns the buffer ends the walk. The structures already
        // decoded are still good.
        let mut raw = raw_table(
            3,
            4,
            &[
                structure(TYPE_BIOS, 0x18, &[(0x04, b(1))], &["Vendor"]),
                structure(TYPE_BASEBOARD, 0x0F, &[(0x04, b(1))], &["Board"]),
            ],
        );
        let second = RAW_SMBIOS_HEADER + 0x18 + "Vendor".len() + 2;
        raw[second + 1] = 0xFF;
        let f = decode_smbios(&raw).unwrap();
        assert_eq!(f.board.bios_vendor.as_deref(), Some("Vendor"));
        assert_eq!(f.board.manufacturer, None);
        assert!(f.truncated);
    }

    #[test]
    fn an_empty_slot_is_not_a_zero_byte_module() {
        // Firmware reports a type 17 structure per socket whether or not
        // anything is in it. A size of 0 is an empty slot, and listing it
        // would put a 0 MB module on the SPD tab.
        let raw = raw_table(
            3,
            4,
            &[
                structure(TYPE_MEMORY_DEVICE, 0x28, &dimm(0, 0x02, 0, 0), &["DIMM A1"]),
                structure(
                    TYPE_MEMORY_DEVICE,
                    0x28,
                    &dimm(16384, 0x1A, 3200, 3200),
                    &["DIMM A2"],
                ),
            ],
        );
        let f = decode_smbios(&raw).unwrap();
        assert_eq!(f.memory.slots, 2);
        assert_eq!(f.memory.modules.len(), 1);
        assert_eq!(f.memory.modules[0].slot, "DIMM A2");
        assert_eq!(f.memory.modules[0].size_bytes, Field::fw(16 << 30));
    }

    #[test]
    fn module_sizes_follow_every_escape_the_specification_defines() {
        let raw = raw_table(
            3,
            4,
            &[
                // Megabytes by default.
                structure(
                    TYPE_MEMORY_DEVICE,
                    0x28,
                    &dimm(16384, 0x1A, 3200, 3200),
                    &["plain"],
                ),
                // Bit 15 set: the value is kilobytes, so 512 is half a
                // megabyte and not half a gigabyte.
                structure(
                    TYPE_MEMORY_DEVICE,
                    0x28,
                    &dimm(0x8000 | 512, 0x1A, 3200, 3200),
                    &["kilobytes"],
                ),
                // 0x7FFF escapes to the 32-bit extended size, in megabytes.
                structure(
                    TYPE_MEMORY_DEVICE,
                    0x28,
                    &[dimm(0x7FFF, 0x22, 5600, 5600), vec![(0x1C, dw(65536))]].concat(),
                    &["extended"],
                ),
                // 0xFFFF is the firmware saying it does not know. The module
                // exists, so it is listed — with no size rather than a wrong
                // one.
                structure(
                    TYPE_MEMORY_DEVICE,
                    0x28,
                    &dimm(0xFFFF, 0x1A, 3200, 3200),
                    &["no size"],
                ),
            ],
        );
        let f = decode_smbios(&raw).unwrap();
        let by = |slot: &str| {
            f.memory
                .modules
                .iter()
                .find(|m| m.slot == slot)
                .unwrap_or_else(|| panic!("{slot} is missing"))
        };
        assert_eq!(by("plain").size_bytes, Field::fw(16 * 1024 * 1024 * 1024));
        assert_eq!(by("kilobytes").size_bytes, Field::fw(512 * 1024));
        assert_eq!(
            by("extended").size_bytes,
            Field::fw(64 * 1024 * 1024 * 1024)
        );
        assert_eq!(by("no size").size_bytes, Field::not_reported());
        // A structure that stops before the extended size field escapes to a
        // field that is not there, which is not a size either.
        let none = raw_table(
            3,
            4,
            &[structure(
                TYPE_MEMORY_DEVICE,
                0x1C,
                &[
                    (0x08, w(64)),
                    (0x0A, w(64)),
                    (0x0C, w(0x7FFF)),
                    (0x10, b(1)),
                    (0x12, b(0x1A)),
                    (0x15, w(3200)),
                ],
                &["no extended field"],
            )],
        );
        let f = decode_smbios(&none).unwrap();
        assert_eq!(f.memory.modules[0].size_bytes, Field::not_reported());
    }

    #[test]
    fn sdr_memory_is_not_halved_but_everything_later_is() {
        // SDR SDRAM transfers once per clock, so a PC133 module's 133 MT/s is
        // a 133 MHz clock. Halving every speed field would report a 66 MHz
        // part that never shipped.
        let sdr = raw_table(
            3,
            4,
            &[structure(
                TYPE_MEMORY_DEVICE,
                0x28,
                &dimm(256, 0x0F, 133, 133),
                &["DIMM0"],
            )],
        );
        let f = decode_smbios(&sdr).unwrap();
        assert_eq!(f.memory.configured_mhz, Some(133.0));
        assert_eq!(f.memory.modules[0].rated_mhz, Field::fw(133.0));
        assert_eq!(f.memory.kinds, vec!["SDRAM".to_string()]);

        let ddr5 = raw_table(
            3,
            4,
            &[structure(
                TYPE_MEMORY_DEVICE,
                0x28,
                &dimm(16384, 0x22, 6000, 5600),
                &["DIMM A1"],
            )],
        );
        let f = decode_smbios(&ddr5).unwrap();
        assert_eq!(f.memory.configured_mhz, Some(2800.0));
        assert_eq!(f.memory.modules[0].rated_mhz, Field::fw(3000.0));
        assert_eq!(f.memory.kinds, vec!["DDR5".to_string()]);
    }

    #[test]
    fn an_unknown_memory_type_costs_the_clock_and_keeps_the_module() {
        // 0x02 is SMBIOS's own "Unknown". Naming it would invent a
        // technology, and dividing its transfer rate by an assumed 2 would
        // publish a clock derived from that guess.
        let raw = raw_table(
            3,
            4,
            &[structure(
                TYPE_MEMORY_DEVICE,
                0x28,
                &dimm(16384, 0x02, 4800, 4800),
                &["DIMM A1"],
            )],
        );
        let f = decode_smbios(&raw).unwrap();
        assert_eq!(f.memory.modules.len(), 1);
        assert!(f.memory.modules[0].size_bytes.is_known());
        assert_eq!(f.memory.modules[0].kind, Field::not_reported());
        assert_eq!(f.memory.modules[0].rated_mhz, Field::not_reported());
        assert_eq!(f.memory.configured_mhz, None);
        assert!(f.memory.kinds.is_empty());
    }

    #[test]
    fn the_extended_speed_fields_take_over_past_the_16_bit_ones() {
        let raw = raw_table(
            3,
            7,
            &[structure(
                TYPE_MEMORY_DEVICE,
                0x5C,
                &[
                    dimm(16384, 0x22, 0xFFFF, 0xFFFF),
                    vec![(0x54, dw(70000)), (0x58, dw(68000))],
                ]
                .concat(),
                &["DIMM A1"],
            )],
        );
        let f = decode_smbios(&raw).unwrap();
        assert_eq!(f.memory.modules[0].rated_mhz, Field::fw(35000.0));
        assert_eq!(f.memory.configured_mhz, Some(34000.0));
    }

    #[test]
    fn ecc_comes_from_the_width_pair_and_not_from_a_flag() {
        let widths = |total: u16, data: u16| {
            let raw = raw_table(
                3,
                4,
                &[structure(
                    TYPE_MEMORY_DEVICE,
                    0x28,
                    &[
                        dimm(16384, 0x1A, 3200, 3200),
                        vec![(0x08, w(total)), (0x0A, w(data))],
                    ]
                    .concat(),
                    &["DIMM A1"],
                )],
            );
            decode_smbios(&raw).unwrap().memory.modules[0].ecc.clone()
        };
        // Eight check bits on a 64-bit module is ECC.
        assert_eq!(widths(72, 64), Field::fw(true));
        assert_eq!(widths(64, 64), Field::fw(false));
        // Either width unknown says nothing either way.
        assert_eq!(widths(0xFFFF, 64), Field::not_reported());
        assert_eq!(widths(0, 0), Field::not_reported());
    }

    #[test]
    fn an_lrdimm_is_buffered_even_though_it_does_not_set_the_registered_bit() {
        let detail = |bits: u16| {
            let raw = raw_table(
                3,
                4,
                &[structure(
                    TYPE_MEMORY_DEVICE,
                    0x28,
                    &[dimm(16384, 0x1A, 3200, 3200), vec![(0x13, w(bits))]].concat(),
                    &["DIMM A1"],
                )],
            );
            decode_smbios(&raw).unwrap().memory.modules[0]
                .registered
                .clone()
        };
        assert_eq!(detail(1 << 13), Field::fw(true));
        assert_eq!(detail(1 << 15), Field::fw(true));
        assert_eq!(detail(1 << 14), Field::fw(false));
        assert_eq!(detail(1 << 7), Field::not_reported());
    }

    #[test]
    fn a_populated_socket_names_itself_and_an_empty_one_is_only_counted() {
        let raw = raw_table(
            3,
            4,
            &[
                socket(),
                // Status bit 6 clear: the socket exists and holds nothing.
                structure(
                    TYPE_PROCESSOR,
                    0x30,
                    &[(0x04, b(1)), (0x05, b(3)), (0x18, b(0x00))],
                    &["LGA1700"],
                ),
            ],
        );
        let f = decode_smbios(&raw).unwrap();
        assert_eq!(f.processors.len(), 1);
        assert_eq!(f.empty_sockets, 1);
        let cpu = &f.processors[0];
        assert_eq!(cpu.socket.as_deref(), Some("LGA1700"));
        assert_eq!(cpu.manufacturer.as_deref(), Some("GenuineIntel"));
        assert_eq!(cpu.version.as_deref(), Some("Core i7-14700K"));
        assert_eq!(cpu.family_code, Some(0xC6));
        assert_eq!(
            (cpu.cores, cpu.enabled_cores, cpu.threads),
            (Some(16), Some(16), Some(24))
        );
        assert_eq!(cpu.max_mhz, Some(5600.0));
        assert_eq!(cpu.current_mhz, Some(3400.0));
        assert_eq!(cpu.external_mhz, Some(100.0));
    }

    #[test]
    fn processor_counts_and_family_escape_to_the_wide_fields() {
        // 0xFF in a count means "read the 16-bit field"; 0xFE in the family
        // means the same for Processor Family 2. A part with 128 cores read
        // from the narrow field would be reported as 255.
        let raw = raw_table(
            3,
            4,
            &[structure(
                TYPE_PROCESSOR,
                0x30,
                &[
                    (0x04, b(1)),
                    (0x05, b(3)),
                    (0x06, b(0xFE)),
                    (0x18, b(0x41)),
                    (0x23, b(0xFF)),
                    (0x24, b(0xFF)),
                    (0x25, b(0xFF)),
                    (0x28, w(0x0102)),
                    (0x2A, w(128)),
                    (0x2C, w(128)),
                    (0x2E, w(256)),
                ],
                &["Socket 0"],
            )],
        );
        let f = decode_smbios(&raw).unwrap();
        let cpu = &f.processors[0];
        assert_eq!(cpu.family_code, Some(0x0102));
        assert_eq!(
            (cpu.cores, cpu.enabled_cores, cpu.threads),
            (Some(128), Some(128), Some(256))
        );
        // Speeds the firmware did not fill in stay absent.
        assert_eq!(cpu.max_mhz, None);
        assert_eq!(cpu.external_mhz, None);
    }

    #[test]
    fn a_video_processor_is_not_a_cpu_socket() {
        // Type 4 describes any processor, and a board can report one for a
        // video or DSP part. Counting it would add a socket the machine does
        // not have.
        let raw = raw_table(
            3,
            4,
            &[structure(
                TYPE_PROCESSOR,
                0x30,
                &[(0x04, b(1)), (0x05, b(6)), (0x18, b(0x41)), (0x23, b(8))],
                &["VIDEO"],
            )],
        );
        let f = decode_smbios(&raw).unwrap();
        assert!(f.processors.is_empty());
        assert_eq!(f.empty_sockets, 0);
    }

    #[test]
    fn placeholder_firmware_strings_are_not_values() {
        // These are what firmware writes when the integrator left the field
        // alone. "To Be Filled By O.E.M." in a Manufacturer cell is a wrong
        // answer, not a terse one.
        let raw = raw_table(
            3,
            4,
            &[structure(
                TYPE_BASEBOARD,
                0x0F,
                &[(0x04, b(1)), (0x05, b(2)), (0x06, b(3)), (0x07, b(4))],
                &[
                    "To Be Filled By O.E.M.",
                    "Default string",
                    "   ",
                    "ASUSTeK COMPUTER INC.",
                ],
            )],
        );
        let f = decode_smbios(&raw).unwrap();
        assert_eq!(f.board.manufacturer, None);
        assert_eq!(f.board.product, None);
        assert_eq!(f.board.version, None);
        // A real value in the same structure still comes through.
        assert_eq!(f.board.serial.as_deref(), Some("ASUSTeK COMPUTER INC."));
    }

    #[test]
    fn the_uuid_byte_order_follows_the_table_version() {
        let bytes: Vec<u8> = vec![
            0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE,
            0xFF, 0x00,
        ];
        let table = |major: u8, minor: u8, uuid: &[u8]| {
            let raw = raw_table(
                major,
                minor,
                &[structure(
                    TYPE_SYSTEM,
                    0x1B,
                    &[(0x08, uuid.to_vec())],
                    &["vendor"],
                )],
            );
            decode_smbios(&raw).unwrap().board.uuid
        };
        // SMBIOS 2.6 made the first three groups little-endian without
        // changing the field, so a decoder that ignores the version prints a
        // modern machine's first eight bytes reversed.
        assert_eq!(
            table(3, 4, &bytes).as_deref(),
            Some("44332211-6655-8877-99aa-bbccddeeff00")
        );
        assert_eq!(
            table(2, 5, &bytes).as_deref(),
            Some("11223344-5566-7788-99aa-bbccddeeff00")
        );
        // All-zero and all-0xFF both mean the firmware has none to give.
        assert_eq!(table(3, 4, &[0u8; 16]), None);
        assert_eq!(table(3, 4, &[0xFFu8; 16]), None);
    }

    #[test]
    fn a_header_with_no_table_behind_it_is_an_absent_read_not_an_error() {
        // Length 0: the provider answered and published nothing.
        assert_eq!(
            decode_smbios(&[0, 3, 4, 3, 0, 0, 0, 0]),
            Err(Missing::NotReported)
        );
        // Too short to hold the header: the read itself did not work.
        assert!(matches!(decode_smbios(&[0, 3, 4]), Err(Missing::Error(_))));
        assert!(matches!(decode_smbios(&[]), Err(Missing::Error(_))));
    }

    #[test]
    fn the_table_version_is_reported_only_when_the_firmware_filled_it_in() {
        let raw = raw_table(3, 4, &[socket()]);
        assert_eq!(
            decode_smbios(&raw).unwrap().version().as_deref(),
            Some("3.4")
        );
        let raw = raw_table(0, 0, &[socket()]);
        assert_eq!(decode_smbios(&raw).unwrap().version(), None);
    }

    #[test]
    fn the_registry_wins_a_cross_check_and_the_disagreement_is_kept() {
        // Windows writes the registry mirror from these same structures, so it
        // is the value every other tool on the machine shows.
        let c = cross_check(Field::fw("B650E".into()), Some("B650E-F".into()));
        assert_eq!(c.field, Field::fw("B650E".to_string()));
        assert_eq!(
            c.disagreement,
            Some(("B650E".to_string(), "B650E-F".to_string()))
        );
        // Spacing and case are not a disagreement worth a note.
        let c = cross_check(
            Field::fw("ASUSTeK  COMPUTER inc.".into()),
            Some("ASUSTeK COMPUTER INC.".into()),
        );
        assert_eq!(c.disagreement, None);
        // Where the registry had nothing, the table's value stands on its own
        // and carries firmware provenance.
        let c = cross_check(Field::not_reported(), Some("P2.60".into()));
        assert_eq!(c.field, Field::fw("P2.60".to_string()));
        assert_eq!(c.field.source(), Some(Source::Firmware));
        // Where neither has one, the reason the registry gave is what the
        // reader needs: it names what was tried.
        let c = cross_check(Field::needs_priv("registry key is not readable"), None);
        assert!(matches!(
            c.field,
            Field::Unknown(Missing::NeedsPrivilege(_))
        ));
        assert_eq!(c.disagreement, None);
    }

    #[test]
    fn a_socket_total_needs_every_socket_to_have_answered() {
        let with = |cores: &[Option<u32>]| -> Vec<SmbiosProcessor> {
            cores
                .iter()
                .map(|&c| SmbiosProcessor {
                    cores: c,
                    ..Default::default()
                })
                .collect()
        };
        assert_eq!(socket_total(&with(&[Some(16)]), |c| c.cores), Some(16));
        assert_eq!(
            socket_total(&with(&[Some(28), Some(28)]), |c| c.cores),
            Some(56)
        );
        // One socket silent means the machine's total is not knowable: 28 would
        // describe half the machine as if it were the whole of it.
        assert_eq!(socket_total(&with(&[Some(28), None]), |c| c.cores), None);
        assert_eq!(socket_total(&with(&[]), |c| c.cores), None);
    }

    #[test]
    fn a_structure_too_short_to_read_is_not_an_empty_slot() {
        // A type 17 below the specification's minimum length says nothing
        // reliable about its slot even when the Size field happens to fall
        // inside it, and a type 4 too short for its Status byte says nothing
        // about whether the socket is populated. Counting either as empty
        // would state something the record does not.
        let raw = raw_table(
            3,
            4,
            &[
                structure(TYPE_MEMORY_DEVICE, 0x10, &[(0x0C, w(16384))], &["DIMM A1"]),
                structure(
                    TYPE_PROCESSOR,
                    0x10,
                    &[(0x04, b(1)), (0x05, b(3))],
                    &["CPU0"],
                ),
            ],
        );
        let f = decode_smbios(&raw).unwrap();
        assert_eq!(f.memory.slots, 1);
        assert_eq!(f.memory.unreadable, 1);
        assert!(f.memory.modules.is_empty());
        assert!(f.processors.is_empty());
        assert_eq!(f.empty_sockets, 0);
    }

    #[test]
    fn a_placeholder_in_the_registry_mirror_loses_to_a_real_firmware_string() {
        // Windows copies the mirror from these structures, placeholder and
        // all, so "Default string" in the registry is not a value to prefer.
        let c = cross_check(
            Field::os("Default string".into()),
            Some("PRIME B650".into()),
        );
        assert_eq!(c.field, Field::fw("PRIME B650".to_string()));
        assert_eq!(c.disagreement, None);
        // With nothing better to show, the field is absent rather than holding
        // the placeholder.
        let c = cross_check(Field::os("To Be Filled By O.E.M.".into()), None);
        assert_eq!(c.field, Field::not_reported());
    }

    /// A whole machine's table: BIOS, system, baseboard, one populated socket
    /// and two DDR5 modules in four slots.
    fn whole_machine() -> Vec<u8> {
        raw_table(
            3,
            4,
            &[
                structure(
                    TYPE_BIOS,
                    0x18,
                    &[(0x04, b(1)), (0x05, b(2)), (0x08, b(3))],
                    &["American Megatrends Inc.", "2.21", "09/18/2026"],
                ),
                structure(
                    TYPE_SYSTEM,
                    0x1B,
                    &[(0x08, vec![1u8; 16])],
                    &["ASUSTeK COMPUTER INC."],
                ),
                structure(
                    TYPE_BASEBOARD,
                    0x0F,
                    &[(0x04, b(1)), (0x05, b(2)), (0x06, b(3)), (0x07, b(4))],
                    &[
                        "ASUSTeK COMPUTER INC.",
                        "PRIME B650",
                        "Rev 1.xx",
                        "M3M0AS1234",
                    ],
                ),
                socket(),
                structure(
                    TYPE_MEMORY_DEVICE,
                    0x28,
                    &[
                        dimm(16384, 0x22, 6000, 5600),
                        vec![(0x17, b(2)), (0x1A, b(3)), (0x18, b(4)), (0x26, w(1100))],
                    ]
                    .concat(),
                    &["DIMM A1", "Micron", "MTC16C1095S1EC", "00000000"],
                ),
                structure(
                    TYPE_MEMORY_DEVICE,
                    0x28,
                    &dimm(16384, 0x22, 6000, 5600),
                    &["DIMM B1"],
                ),
                // Two slots the board has and nothing is in.
                structure(TYPE_MEMORY_DEVICE, 0x28, &dimm(0, 0x02, 0, 0), &["DIMM A2"]),
                structure(TYPE_MEMORY_DEVICE, 0x28, &dimm(0, 0x02, 0, 0), &["DIMM B2"]),
            ],
        )
    }

    #[test]
    fn the_report_takes_the_inventory_the_table_described() {
        let f = decode_smbios(&whole_machine()).unwrap();
        let mut r = SystemReport::default();
        apply_smbios(&mut r, &f, true);

        assert_eq!(r.cpu.package, Field::fw("LGA1700".to_string()));
        // The registry had no name or vendor here, so type 4's own strings
        // stand in — labelled firmware, not OS.
        assert_eq!(r.cpu.name, Field::fw("Core i7-14700K".to_string()));
        assert_eq!(r.cpu.vendor, Field::fw("GenuineIntel".to_string()));
        assert_eq!(r.clocks.max_mhz, Field::fw(5600.0));
        assert_eq!(r.clocks.base_mhz, Field::fw(3400.0));
        assert_eq!(r.clocks.bus_mhz, Field::fw(100.0));
        assert_eq!(r.topology.physical_cores, Field::fw(16));
        assert_eq!(r.topology.logical_cores, Field::fw(24));

        assert_eq!(
            r.mainboard.manufacturer,
            Field::fw("ASUSTeK COMPUTER INC.".to_string())
        );
        assert_eq!(r.mainboard.model, Field::fw("PRIME B650".to_string()));
        assert_eq!(r.mainboard.revision, Field::fw("Rev 1.xx".to_string()));
        assert_eq!(r.mainboard.bios_version, Field::fw("2.21".to_string()));
        assert_eq!(r.mainboard.bios_date, Field::fw("09/18/2026".to_string()));
        assert_eq!(r.mainboard.serial, Field::fw("M3M0AS1234".to_string()));
        assert!(r.mainboard.uuid.is_known());

        assert_eq!(r.memory.kind, Field::fw("DDR5".to_string()));
        // 5600 MT/s configured on double-pumped memory is a 2800 MHz clock.
        assert_eq!(r.memory.dram_mhz, Field::fw(2800.0));
        // Two slots of four hold memory, and the empty two are not modules.
        assert_eq!(r.memory.modules.len(), 2);
        let first = &r.memory.modules[0];
        assert_eq!(first.slot, "DIMM A1");
        assert_eq!(first.size_bytes, Field::fw(16 * 1024 * 1024 * 1024));
        assert_eq!(first.manufacturer, Field::fw("Micron".to_string()));
        assert_eq!(first.part_number, Field::fw("MTC16C1095S1EC".to_string()));
        assert_eq!(first.voltage, Field::fw(1.1));
        assert_eq!(first.ecc, Field::fw(false));
        // A serial of all zeros is firmware saying nothing, and the tables
        // carry no manufacture date for a memory device at all.
        assert_eq!(first.serial, Field::not_reported());
        assert_eq!(
            first.week_year,
            Field::needs_driver("SPD needs SMBus access via a kernel driver")
        );
        assert!(r
            .notes
            .iter()
            .any(|n| n.contains("2 populated of 4 memory device slots")));
    }

    #[test]
    fn an_aarch64_report_keeps_its_bus_speed_inapplicable() {
        // There is no bus/multiplier decomposition on AArch64, so a firmware
        // External Clock must not turn an inapplicable field into a number.
        let f = decode_smbios(&whole_machine()).unwrap();
        let mut r = SystemReport::default();
        r.clocks.bus_mhz = Field::na();
        apply_smbios(&mut r, &f, false);
        assert_eq!(r.clocks.bus_mhz, Field::na());
    }

    #[test]
    fn a_zero_external_clock_is_unreported_rather_than_unexposed() {
        // The table was read and the field was empty. Saying "no platform API"
        // would be wrong twice over: the interface is right here, and a driver
        // reading an MSR is a different field's answer.
        let raw = raw_table(
            3,
            4,
            &[structure(
                TYPE_PROCESSOR,
                0x30,
                &[(0x04, b(1)), (0x05, b(3)), (0x18, b(0x41))],
                &["AM5"],
            )],
        );
        let f = decode_smbios(&raw).unwrap();
        let mut r = SystemReport::default();
        r.clocks.bus_mhz = Field::no_api();
        apply_smbios(&mut r, &f, true);
        assert_eq!(r.clocks.bus_mhz, Field::not_reported());
    }

    #[test]
    fn what_the_other_interfaces_already_answered_is_not_overwritten() {
        let f = decode_smbios(&whole_machine()).unwrap();
        let mut r = SystemReport::default();
        // What the registry and the processor enumeration produced.
        r.cpu.name = Field::os("13th Gen Intel(R) Core(TM) i7-14700K".into());
        r.mainboard.model = Field::os("PRIME B650-PLUS".into());
        r.clocks.max_mhz = Field::os(5500.0);
        r.clocks.base_mhz = Field::os(3400.0);
        r.topology.physical_cores = Field::os(20);
        r.topology.logical_cores = Field::os(28);
        apply_smbios(&mut r, &f, true);

        assert_eq!(r.cpu.name.source(), Some(Source::OperatingSystem));
        assert_eq!(r.mainboard.model, Field::os("PRIME B650-PLUS".to_string()));
        assert_eq!(r.clocks.max_mhz, Field::os(5500.0));
        assert_eq!(r.topology.physical_cores, Field::os(20));
        assert_eq!(r.topology.logical_cores, Field::os(28));
        // Neither disagreement is swallowed: a reader who compares this report
        // with another tool's is owed both numbers.
        assert!(r
            .notes
            .iter()
            .any(|n| n.contains("PRIME B650-PLUS") && n.contains("PRIME B650")));
        assert!(r
            .notes
            .iter()
            .any(|n| n.contains("20 physical cores") && n.contains("16")));
        assert!(r.notes.iter().any(|n| n.contains("28 threads")));
    }

    #[test]
    fn an_unreadable_table_leaves_a_reason_on_every_field_it_would_have_filled() {
        for why in [
            Missing::NoPlatformApi,
            Missing::NotReported,
            Missing::Error("GetSystemFirmwareTable('RSMB') failed with Win32 error 50".into()),
        ] {
            let mut r = SystemReport::default();
            smbios_unavailable(&mut r, &why);
            for f in [
                &r.cpu.package,
                &r.memory.kind,
                &r.mainboard.serial,
                &r.mainboard.uuid,
            ] {
                assert_eq!(*f, Field::Unknown(why.clone()));
            }
            assert_eq!(r.memory.dram_mhz, Field::Unknown(why.clone()));
            // No placeholder slots: the slot count is one of the unread facts.
            assert!(r.memory.modules.is_empty());
            // And the report says what happened rather than showing blanks.
            assert_eq!(r.notes.len(), 1);
            assert!(r.notes[0].contains(&why.to_string()));
        }
    }

    #[test]
    fn a_table_describing_no_memory_devices_lists_none_and_says_so() {
        let f = decode_smbios(&raw_table(3, 4, &[socket()])).unwrap();
        let mut r = SystemReport::default();
        apply_smbios(&mut r, &f, true);
        assert!(r.memory.modules.is_empty());
        assert_eq!(r.memory.kind, Field::not_reported());
        assert_eq!(r.memory.dram_mhz, Field::not_reported());
        assert!(r.notes.iter().any(|n| n.contains("no memory devices")));
    }

    #[test]
    fn mixed_memory_types_are_reported_as_mixed_rather_than_resolved() {
        let raw = raw_table(
            3,
            4,
            &[
                structure(
                    TYPE_MEMORY_DEVICE,
                    0x28,
                    &dimm(16384, 0x1A, 3200, 3200),
                    &["DIMM A1"],
                ),
                structure(
                    TYPE_MEMORY_DEVICE,
                    0x28,
                    &dimm(16384, 0x22, 5600, 5600),
                    &["DIMM B1"],
                ),
            ],
        );
        let f = decode_smbios(&raw).unwrap();
        let mut r = SystemReport::default();
        apply_smbios(&mut r, &f, true);
        // Taking the first slot's type would describe half the memory.
        assert_eq!(r.memory.kind, Field::fw("DDR4 + DDR5".to_string()));
        // The clock is the fastest configured device's, which is a figure one
        // of them really runs at.
        assert_eq!(r.memory.dram_mhz, Field::fw(2800.0));
    }
}
