//! Windows backend.
//!
//! Windows splits the facts CPU-Z shows across five interfaces, and this
//! backend uses each for what only it can answer:
//!
//! * `GetLogicalProcessorInformationEx` for topology and the cache hierarchy.
//!   It reports one record per physical core — with its affinity mask and, on
//!   hybrid parts, an `EfficiencyClass` — and one record per cache instance,
//!   with level, type, associativity, line size and the set of logical
//!   processors that share it. That is strictly more than CPUID leaf 4 gives,
//!   because it is the enumeration the scheduler itself uses, so it is the
//!   source of record here even on x86.
//! * `CallNtPowerInformation(ProcessorInformation)` for live clocks. It needs
//!   no privilege and is the only generally available current-frequency
//!   interface on Windows.
//! * The registry, for firmware strings. Without WMI, the
//!   `HARDWARE\DESCRIPTION\System` tree is the accessible mirror of the SMBIOS
//!   fields CPU-Z's Mainboard tab shows, and the display-adapter class key is
//!   the accessible mirror of what the graphics driver published.
//! * `GetSystemFirmwareTable('RSMB')` for the SMBIOS structure table itself,
//!   which needs neither privilege nor a driver. It is the only interface here
//!   that names the socket, the memory type and the per-slot module
//!   inventory, and it carries the board and BIOS strings the registry mirror
//!   holds as well, which makes the two a cross-check on each other.
//! * CPUID, via [`crate::x86`], for architectural identity on x86. On
//!   aarch64 Windows there is no CPUID and EL0 cannot read MIDR_EL1, so
//!   identity comes from the registry and the x86-shaped fields are marked
//!   inapplicable rather than filled with the MIDR fields under x86 names.
//!
//! What no amount of user-mode code reaches on x86 Windows: MSRs (core
//! voltage, rated FSB), PCI configuration space (chipset, southbridge), port
//! I/O (LPCIO) and the SMBus (SPD DRAM timings). Those need a signed kernel
//! driver and are reported as needing one. On Windows on ARM most of them do
//! not exist at all — no MSRs, no x86 port I/O space, no LPC Super-I/O — so
//! there they are marked inapplicable instead: telling a reader to load a
//! driver would send them after hardware the machine does not have.
//!
//! The decoding and the aggregation live in [`crate::parse::windows`], which
//! compiles on every target. That is deliberate: a parser behind this file's
//! platform `cfg` could only ever be compiled for Windows, and tests for a
//! cross target are built but never run, so the record walk and the
//! arithmetic over it would be pinned by nothing. Keeping them there means
//! `cargo test` on any host exercises them.

use crate::model::*;
use crate::parse::windows as p;
use crate::{clockmeas, x86, Backend};

use std::mem::{offset_of, size_of};
use std::ptr;

use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_INVALID_FUNCTION,
    ERROR_NOT_FOUND, ERROR_NOT_SUPPORTED, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS, HANDLE,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
};
use windows_sys::Win32::System::Power::{
    CallNtPowerInformation, ProcessorInformation, PROCESSOR_POWER_INFORMATION,
};
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegEnumKeyExW, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_LOCAL_MACHINE,
    KEY_READ, REG_BINARY, REG_DWORD, REG_EXPAND_SZ, REG_QWORD, REG_SZ,
};
use windows_sys::Win32::System::SystemInformation::{
    CacheData, CacheInstruction, CacheTrace, CacheUnified, ComputerNameDnsHostname,
    GetComputerNameExW, GetLogicalProcessorInformationEx, GetPhysicallyInstalledSystemMemory,
    GetSystemFirmwareTable, GlobalMemoryStatusEx, RelationCache, RelationProcessorCore,
    CACHE_RELATIONSHIP, GROUP_AFFINITY, MEMORYSTATUSEX, PROCESSOR_RELATIONSHIP, RSMB,
    SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX,
};
use windows_sys::Win32::System::Threading::{
    GetActiveProcessorCount, GetActiveProcessorGroupCount, GetCurrentProcess,
    IsProcessorFeaturePresent, OpenProcessToken, PF_ARM_NEON_INSTRUCTIONS_AVAILABLE,
    PF_ARM_V81_ATOMIC_INSTRUCTIONS_AVAILABLE, PF_ARM_V82_DP_INSTRUCTIONS_AVAILABLE,
    PF_ARM_V83_JSCVT_INSTRUCTIONS_AVAILABLE, PF_ARM_V8_CRC32_INSTRUCTIONS_AVAILABLE,
    PF_ARM_V8_CRYPTO_INSTRUCTIONS_AVAILABLE, PF_ARM_V8_INSTRUCTIONS_AVAILABLE,
    PROCESSOR_FEATURE_ID,
};

/// `GetActiveProcessorCount` over every processor group, not just the caller's.
const ALL_PROCESSOR_GROUPS: u16 = 0xFFFF;

const CPU0_KEY: &str = r"HARDWARE\DESCRIPTION\System\CentralProcessor\0";
const BIOS_KEY: &str = r"HARDWARE\DESCRIPTION\System\BIOS";
const CURRENT_VERSION_KEY: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";
/// The setup class GUID for display adapters; each numbered subkey is one
/// adapter as its driver described itself at install time.
const DISPLAY_CLASS_KEY: &str =
    r"SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}";

const MSR_DRIVER: &str = "MSR access needs a signed kernel driver";
const PCI_DRIVER: &str = "PCI configuration space needs a signed kernel driver";
const PORT_DRIVER: &str = "port I/O needs a signed kernel driver";
const SPD_DRIVER: &str = "SPD needs SMBus access via a kernel driver";

// The record layout and the Win32 constants that `crate::parse::windows`
// works from, checked here against the definitions themselves. The pure walk
// cannot see `windows-sys`, so this is what keeps the two in step: a target
// that lays these out differently — 32-bit Windows, where KAFFINITY is four
// bytes wide and every group-mask offset shifts — fails to build rather than
// walking the records with the wrong offsets and under-reporting the machine.
const _: () = {
    assert!(offset_of!(SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX, Anonymous) == p::RECORD_HEADER);
    assert!(offset_of!(SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX, Size) == p::RECORD_SIZE_FIELD);
    assert!(size_of::<GROUP_AFFINITY>() == p::GROUP_AFFINITY_SIZE);
    assert!(size_of::<PROCESSOR_RELATIONSHIP>() == p::PROCESSOR_RELATIONSHIP_SIZE);
    assert!(offset_of!(PROCESSOR_RELATIONSHIP, GroupMask) == p::PROCESSOR_RELATIONSHIP_GROUP_MASK);
    assert!(size_of::<CACHE_RELATIONSHIP>() == p::CACHE_RELATIONSHIP_SIZE);
    assert!(offset_of!(CACHE_RELATIONSHIP, Anonymous) == p::CACHE_RELATIONSHIP_GROUP_MASK);
    assert!(RelationProcessorCore == p::RELATION_PROCESSOR_CORE);
    assert!(RelationCache == p::RELATION_CACHE);
    assert!(CacheUnified == p::CACHE_UNIFIED);
    assert!(CacheInstruction == p::CACHE_INSTRUCTION);
    assert!(CacheData == p::CACHE_DATA);
    assert!(CacheTrace == p::CACHE_TRACE);
    assert!(REG_SZ == p::REG_SZ);
    assert!(REG_EXPAND_SZ == p::REG_EXPAND_SZ);
    assert!(REG_BINARY == p::REG_BINARY);
    assert!(REG_DWORD == p::REG_DWORD);
    assert!(REG_QWORD == p::REG_QWORD);
    assert!(ERROR_FILE_NOT_FOUND == p::ERROR_FILE_NOT_FOUND);
    assert!(ERROR_PATH_NOT_FOUND == p::ERROR_PATH_NOT_FOUND);
    assert!(ERROR_ACCESS_DENIED == p::ERROR_ACCESS_DENIED);
};

// ----------------------------------------------------------------- registry
//
// A thin safe wrapper. Every read maps a failure to a *reason* through
// `p::reg_missing`: a key or value that is simply absent is `NotReported`, and
// a denial is `NeedsPrivilege`, because the two mean very different things to
// someone reading the report.

struct RegKey(HKEY);

impl RegKey {
    fn open(root: HKEY, path: &str) -> Result<RegKey, Missing> {
        let name = p::wide(path);
        let mut h: HKEY = ptr::null_mut();
        // SAFETY: `name` is a NUL-terminated UTF-16 string that outlives the
        // call, and `h` is a live out-parameter. On success the handle is owned
        // here and closed in `Drop`; on failure it is left untouched.
        let rc = unsafe { RegOpenKeyExW(root, name.as_ptr(), 0, KEY_READ, &mut h) };
        if rc != ERROR_SUCCESS {
            return Err(p::reg_missing(rc));
        }
        Ok(RegKey(h))
    }

    fn open_hklm(path: &str) -> Result<RegKey, Missing> {
        RegKey::open(HKEY_LOCAL_MACHINE, path)
    }

    fn open_sub(&self, name: &str) -> Result<RegKey, Missing> {
        RegKey::open(self.0, name)
    }

    /// The raw value and its type, so the caller can decode REG_BINARY and
    /// REG_SZ forms of the same logical field without a second query.
    fn raw(&self, name: &str) -> Result<(u32, Vec<u8>), Missing> {
        let n = p::wide(name);
        let mut ty: u32 = 0;
        let mut len: u32 = 0;
        // SAFETY: a null data pointer with a live length asks only for the
        // size, which is the documented probe for RegQueryValueExW.
        let rc = unsafe {
            RegQueryValueExW(
                self.0,
                n.as_ptr(),
                ptr::null(),
                &mut ty,
                ptr::null_mut(),
                &mut len,
            )
        };
        if rc != ERROR_SUCCESS {
            return Err(p::reg_missing(rc));
        }
        let mut buf = vec![0u8; len as usize];
        if len == 0 {
            return Ok((ty, buf));
        }
        // SAFETY: `buf` has exactly `len` bytes, the size just reported for
        // this value, and `len` is updated in place with what was written.
        let rc = unsafe {
            RegQueryValueExW(
                self.0,
                n.as_ptr(),
                ptr::null(),
                &mut ty,
                buf.as_mut_ptr(),
                &mut len,
            )
        };
        if rc != ERROR_SUCCESS {
            return Err(p::reg_missing(rc));
        }
        buf.truncate(len as usize);
        Ok((ty, buf))
    }

    fn string(&self, name: &str) -> Result<String, Missing> {
        let (ty, bytes) = self.raw(name)?;
        if ty != REG_SZ && ty != REG_EXPAND_SZ {
            return Err(Missing::Error(format!(
                "{name} is registry type {ty}, not a string"
            )));
        }
        p::decode_sz(&bytes).ok_or(Missing::NotReported)
    }

    fn dword(&self, name: &str) -> Result<u32, Missing> {
        let (ty, bytes) = self.raw(name)?;
        if ty != REG_DWORD {
            return Err(Missing::Error(format!(
                "{name} is registry type {ty}, not a DWORD"
            )));
        }
        p::decode_dword(&bytes).ok_or(Missing::NotReported)
    }

    /// A value a driver may have stored as a DWORD, a QWORD, a byte blob or
    /// even a decimal string; the adapter keys do all four.
    fn number(&self, name: &str) -> Result<u64, Missing> {
        let (ty, bytes) = self.raw(name)?;
        p::decode_number(ty, &bytes).ok_or(Missing::NotReported)
    }

    fn subkeys(&self) -> Vec<String> {
        let mut out = Vec::new();
        for i in 0u32.. {
            // 256 UTF-16 units is the documented maximum key-name length.
            let mut name = [0u16; 256];
            let mut len = name.len() as u32;
            // SAFETY: `name` has `len` units of room and `len` is passed by
            // pointer so the API can report what it wrote; the optional class
            // and timestamp out-parameters are legitimately null.
            let rc = unsafe {
                RegEnumKeyExW(
                    self.0,
                    i,
                    name.as_mut_ptr(),
                    &mut len,
                    ptr::null(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                )
            };
            if rc != ERROR_SUCCESS {
                break;
            }
            out.push(String::from_utf16_lossy(&name[..len as usize]));
        }
        out
    }
}

impl Drop for RegKey {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the handle came from RegOpenKeyExW and is closed once.
            unsafe { RegCloseKey(self.0) };
        }
    }
}

fn field_of<T>(r: Result<T, Missing>, src: Source) -> Field<T> {
    match r {
        Ok(v) => Field::Known(v, src),
        Err(m) => Field::Unknown(m),
    }
}

// ------------------------------------------------- Win32 topology enumeration

/// Read one relationship class out of `GetLogicalProcessorInformationEx` as
/// raw bytes, for [`crate::parse::windows`] to walk.
///
/// The records are variable-length — a core or cache that spans more than one
/// processor group carries a longer trailing `GROUP_AFFINITY` array — so only
/// the buffer management belongs here; the walk is pure and tested.
fn logical_processor_info(relationship: i32) -> Result<Vec<u8>, Missing> {
    let mut len: u32 = 0;
    // SAFETY: a null buffer with a live length is the documented size probe;
    // the call reports the required byte count and fails with
    // ERROR_INSUFFICIENT_BUFFER, which is why the return value is ignored in
    // favour of the length it wrote.
    unsafe { GetLogicalProcessorInformationEx(relationship, ptr::null_mut(), &mut len) };
    if len == 0 {
        return Err(Missing::Error(
            "GetLogicalProcessorInformationEx reported no data".to_string(),
        ));
    }
    // u64 elements so the buffer is 8-aligned, as the call requires.
    let mut words: Vec<u64> = vec![0; (len as usize).div_ceil(size_of::<u64>())];
    // SAFETY: the buffer holds at least `len` bytes at 8-byte alignment, and
    // `len` is passed by pointer so the API can report what it filled.
    let ok = unsafe {
        GetLogicalProcessorInformationEx(
            relationship,
            words.as_mut_ptr() as *mut SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX,
            &mut len,
        )
    };
    if ok == 0 {
        return Err(Missing::Error(
            "GetLogicalProcessorInformationEx failed".to_string(),
        ));
    }
    let bytes = words.len() * size_of::<u64>();
    let used = (len as usize).min(bytes);
    // SAFETY: `words` owns `bytes` initialised bytes and `used <= bytes`.
    let out = unsafe { std::slice::from_raw_parts(words.as_ptr() as *const u8, used) }.to_vec();
    Ok(out)
}

fn enumerate_cores() -> Result<Vec<p::CoreRecord>, Missing> {
    p::parse_core_records(&logical_processor_info(RelationProcessorCore)?)
}

fn enumerate_caches() -> Result<Vec<p::CacheRecord>, Missing> {
    p::parse_cache_records(&logical_processor_info(RelationCache)?)
}

/// The first flat logical-processor number of each processor group.
///
/// Windows sizes groups to keep NUMA nodes whole rather than packing them to
/// 64 processors, so the base of a group has to be asked for rather than
/// multiplied out.
fn processor_group_bases() -> Vec<u32> {
    // SAFETY: the call takes no arguments and has no preconditions.
    let groups = unsafe { GetActiveProcessorGroupCount() };
    let mut counts = Vec::with_capacity(usize::from(groups));
    for g in 0..groups {
        // SAFETY: a group number is passed by value; an out-of-range one
        // would return 0, which `group_bases` handles as an empty group.
        counts.push(unsafe { GetActiveProcessorCount(g) });
    }
    let bases = p::group_bases(&counts);
    if bases.is_empty() {
        // Nothing to go on, but group 0 starts at 0 on every machine there is.
        vec![0]
    } else {
        bases
    }
}

// ----------------------------------------------------------------- clocks

/// `PROCESSOR_POWER_INFORMATION` for every logical processor, as far as
/// Windows will report it.
///
/// `ProcessorInformation` only ever describes the calling thread's processor
/// group, so on a machine with more than one group the entries beyond it stay
/// zero. The buffer is sized for the whole machine and zero-initialised, and
/// an entry with `MaxMhz == 0` is treated as not reported rather than as a
/// processor running at no frequency.
fn processor_power_info() -> Result<Vec<p::PowerEntry>, Missing> {
    // SAFETY: no preconditions; returns the count across all groups.
    let count = unsafe { GetActiveProcessorCount(ALL_PROCESSOR_GROUPS) } as usize;
    if count == 0 {
        return Err(Missing::Error(
            "GetActiveProcessorCount reported no processors".to_string(),
        ));
    }
    let mut buf: Vec<PROCESSOR_POWER_INFORMATION> = vec![
        PROCESSOR_POWER_INFORMATION {
            Number: 0,
            MaxMhz: 0,
            CurrentMhz: 0,
            MhzLimit: 0,
            MaxIdleState: 0,
            CurrentIdleState: 0,
        };
        count
    ];
    let bytes = count * size_of::<PROCESSOR_POWER_INFORMATION>();
    // SAFETY: ProcessorInformation takes no input, and the output buffer is a
    // properly aligned array of exactly `bytes` initialised bytes.
    let status = unsafe {
        CallNtPowerInformation(
            ProcessorInformation,
            ptr::null(),
            0,
            buf.as_mut_ptr() as *mut core::ffi::c_void,
            bytes as u32,
        )
    };
    if status < 0 {
        return Err(Missing::Error(format!(
            "CallNtPowerInformation(ProcessorInformation) returned 0x{:08X}",
            status as u32
        )));
    }
    // The array is one entry per logical processor in order, so the index is
    // the processor number. `Number` is not used: it is informational, and a
    // build that leaves it zero would make every entry look like processor 0.
    let mut out: Vec<p::PowerEntry> = buf
        .iter()
        .enumerate()
        .map(|(i, e)| p::PowerEntry {
            number: i as u32,
            max_mhz: e.MaxMhz,
            current_mhz: e.CurrentMhz,
            mhz_limit: e.MhzLimit,
        })
        .collect();
    out.retain(|e| e.max_mhz != 0);
    if out.is_empty() {
        return Err(Missing::NotReported);
    }
    Ok(out)
}

// ------------------------------------------------------------------- host

fn hostname() -> Result<String, Missing> {
    let mut len: u32 = 0;
    // SAFETY: a null buffer with a live length is the documented size probe;
    // it fails with ERROR_MORE_DATA and writes the required length.
    unsafe { GetComputerNameExW(ComputerNameDnsHostname, ptr::null_mut(), &mut len) };
    if len == 0 {
        return Err(Missing::NotReported);
    }
    let mut buf = vec![0u16; len as usize];
    // SAFETY: `buf` holds `len` UTF-16 units, the size just reported.
    let ok = unsafe { GetComputerNameExW(ComputerNameDnsHostname, buf.as_mut_ptr(), &mut len) };
    if ok == 0 {
        return Err(Missing::Error("GetComputerNameEx failed".to_string()));
    }
    buf.truncate(len as usize);
    let s = String::from_utf16_lossy(&buf);
    if s.is_empty() {
        Err(Missing::NotReported)
    } else {
        Ok(s)
    }
}

/// Whether the process token is elevated. This is the one thing that decides
/// whether an MSR-class driver could be loaded at all, so it is worth
/// reporting next to the fields that say they need one.
fn is_elevated() -> Result<bool, Missing> {
    let mut token: HANDLE = ptr::null_mut();
    // SAFETY: the pseudo-handle from GetCurrentProcess needs no release, and
    // `token` is a live out-parameter.
    let ok = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
    if ok == 0 {
        return Err(Missing::Error("OpenProcessToken failed".to_string()));
    }
    let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
    let mut returned: u32 = 0;
    // SAFETY: the buffer is exactly one TOKEN_ELEVATION, which is what
    // TokenElevation returns, and its size is passed alongside.
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            &mut elevation as *mut TOKEN_ELEVATION as *mut core::ffi::c_void,
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut returned,
        )
    };
    // SAFETY: the token handle came from OpenProcessToken and is closed once.
    unsafe { CloseHandle(token) };
    if ok == 0 {
        return Err(Missing::Error("GetTokenInformation failed".to_string()));
    }
    Ok(elevation.TokenIsElevated != 0)
}

/// The installed memory size, from the SMBIOS memory devices.
///
/// `GlobalMemoryStatusEx` reports what the OS can hand out, which is short of
/// the installed total by whatever the firmware and the devices reserved — on
/// a part with a graphics carve-out, by a lot. Size is the first cell a reader
/// compares against the sticker, so the installed figure is the one to prefer.
/// It needs no privilege.
fn installed_memory() -> Result<u64, Missing> {
    let mut kb: u64 = 0;
    // SAFETY: `kb` is a live out-parameter; the call writes it only on success.
    let ok = unsafe { GetPhysicallyInstalledSystemMemory(&mut kb) };
    if ok == 0 {
        return Err(Missing::Error(
            "GetPhysicallyInstalledSystemMemory failed".to_string(),
        ));
    }
    if kb == 0 {
        return Err(Missing::NotReported);
    }
    Ok(kb * 1024)
}

/// The memory the OS can allocate, which is the fallback for the above.
fn available_total_memory() -> Result<u64, Missing> {
    let mut status = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        dwMemoryLoad: 0,
        ullTotalPhys: 0,
        ullAvailPhys: 0,
        ullTotalPageFile: 0,
        ullAvailPageFile: 0,
        ullTotalVirtual: 0,
        ullAvailVirtual: 0,
        ullAvailExtendedVirtual: 0,
    };
    // SAFETY: `dwLength` is set to the size of the struct being passed, which
    // is the call's only precondition.
    let ok = unsafe { GlobalMemoryStatusEx(&mut status) };
    if ok == 0 {
        return Err(Missing::Error("GlobalMemoryStatusEx failed".to_string()));
    }
    Ok(status.ullTotalPhys)
}

// --------------------------------------------------------- firmware tables

/// The raw SMBIOS structure table, as `GetSystemFirmwareTable('RSMB')` hands
/// it over: no privilege, no driver, no WMI. The kernel copied these structures
/// at boot and gives them to any process that asks.
///
/// The call reports the size it needs when the buffer is too small, so it is
/// asked twice. A table that grew between the two calls is retried rather than
/// parsed: when the return value exceeds the buffer the buffer's contents are
/// undefined, and decoding them would be decoding uninitialised memory.
fn smbios_table() -> Result<Vec<u8>, Missing> {
    // SAFETY: a null buffer with a zero size is the documented size probe. The
    // call writes nothing and returns the byte count it would need.
    let mut want = unsafe { GetSystemFirmwareTable(RSMB, 0, ptr::null_mut(), 0) };
    if want == 0 {
        return Err(firmware_table_missing());
    }
    // Three attempts: the table is fixed for the life of the boot on real
    // hardware, so a size that keeps changing is a platform to report rather
    // than one to spin on.
    for _ in 0..3 {
        let mut buf = vec![0u8; want as usize];
        // SAFETY: `buf` holds exactly `want` initialised bytes and `want` is
        // passed as its size, so the call cannot write past it. The return
        // value is the number of bytes written, or the size needed when that
        // is larger than the buffer.
        let got = unsafe { GetSystemFirmwareTable(RSMB, 0, buf.as_mut_ptr(), want) };
        if got == 0 {
            return Err(firmware_table_missing());
        }
        if got <= want {
            buf.truncate(got as usize);
            return Ok(buf);
        }
        want = got;
    }
    Err(Missing::Error(
        "the SMBIOS table grew between every probe and read of it".to_string(),
    ))
}

/// Why `GetSystemFirmwareTable` returned nothing.
///
/// A machine with no SMBIOS provider at all — some ARM64 firmware, some
/// hypervisors — is a different statement from a call that failed, and neither
/// is a privilege problem: this interface is open to every process.
fn firmware_table_missing() -> Missing {
    // SAFETY: no preconditions; reads the calling thread's last-error value.
    match unsafe { GetLastError() } {
        ERROR_SUCCESS => Missing::NotReported,
        ERROR_INVALID_FUNCTION | ERROR_NOT_SUPPORTED | ERROR_NOT_FOUND => Missing::NoPlatformApi,
        other => Missing::Error(format!(
            "GetSystemFirmwareTable('RSMB') failed with Win32 error {other}"
        )),
    }
}

fn feature_present(id: PROCESSOR_FEATURE_ID) -> bool {
    // SAFETY: the call takes a feature id by value and has no preconditions.
    unsafe { IsProcessorFeaturePresent(id) != 0 }
}

/// AArch64 ISA extensions, as far as Windows reports them. `IsProcessorFeaturePresent`
/// is the only user-mode feature interface here — there is no HWCAP and the
/// ID_AA64*_EL1 registers are not readable from EL0 — so the list is shorter
/// than the one Linux produces, and claiming more would be invention.
fn arm_features_from_windows() -> Vec<String> {
    let mut v = Vec::new();
    let mut push = |cond: bool, name: &str| {
        if cond {
            v.push(name.to_string());
        }
    };
    push(feature_present(PF_ARM_V8_INSTRUCTIONS_AVAILABLE), "ARMv8");
    push(feature_present(PF_ARM_NEON_INSTRUCTIONS_AVAILABLE), "NEON");
    // Windows reports the v8 crypto extensions as one bit, which covers AES,
    // SHA1 and SHA2 together; splitting it would assert three facts from one.
    push(
        feature_present(PF_ARM_V8_CRYPTO_INSTRUCTIONS_AVAILABLE),
        "AES/SHA1/SHA2",
    );
    push(
        feature_present(PF_ARM_V8_CRC32_INSTRUCTIONS_AVAILABLE),
        "CRC32",
    );
    push(
        feature_present(PF_ARM_V81_ATOMIC_INSTRUCTIONS_AVAILABLE),
        "LSE",
    );
    push(
        feature_present(PF_ARM_V82_DP_INSTRUCTIONS_AVAILABLE),
        "DotProd",
    );
    push(
        feature_present(PF_ARM_V83_JSCVT_INSTRUCTIONS_AVAILABLE),
        "JSCVT",
    );
    v
}

// ---------------------------------------------------------------- graphics

fn collect_gpus(notes: &mut Vec<String>) -> Vec<Gpu> {
    let class = match RegKey::open_hklm(DISPLAY_CLASS_KEY) {
        Ok(k) => k,
        Err(m) => {
            notes.push(format!("Display adapter class key is unreadable: {m}."));
            return Vec::new();
        }
    };
    let mut out = Vec::new();
    for name in class.subkeys() {
        if !p::is_adapter_subkey(&name) {
            continue;
        }
        let Ok(key) = class.open_sub(&name) else {
            continue;
        };
        // DriverDesc is what distinguishes an installed adapter from a
        // leftover or placeholder instance key.
        let Ok(desc) = key.string("DriverDesc") else {
            continue;
        };
        let mut gpu = Gpu::default();
        gpu.name = Field::os(desc);
        gpu.vendor = field_of(key.string("ProviderName"), Source::OperatingSystem);
        gpu.codename = field_of(
            key.string("HardwareInformation.ChipType"),
            Source::OperatingSystem,
        );
        gpu.board_manufacturer = field_of(
            key.string("HardwareInformation.AdapterString"),
            Source::OperatingSystem,
        );
        gpu.revision = match key.string("MatchingDeviceId") {
            Ok(id) => match p::parse_pci_revision(&id) {
                Some(rev) => Field::os(rev),
                None => Field::not_reported(),
            },
            Err(m) => Field::Unknown(m),
        };
        // Drivers write the VRAM size under one of two names depending on
        // their vintage, and some write both with one of them zeroed, so both
        // are read and the precedence is applied over the pair.
        gpu.memory_bytes = p::vram_bytes(
            key.number("HardwareInformation.qwMemorySize"),
            key.number("HardwareInformation.MemorySize"),
        );
        gpu.memory_kind = field_of(
            key.string("HardwareInformation.MemoryType"),
            Source::OperatingSystem,
        );
        // Clocks, bus width, shader counts and TDP are not in the class key
        // and have no plain Win32 interface: they come from DXGI/D3DKMT or the
        // vendor's own library (NVAPI, ADL), neither of which is reachable
        // with the Win32 surface this crate links against.
        for f in [
            &mut gpu.core_mhz,
            &mut gpu.shader_mhz,
            &mut gpu.memory_mhz,
            &mut gpu.tdp_watts,
        ] {
            *f = Field::no_api();
        }
        gpu.bus_width_bits = Field::no_api();
        gpu.cores = Field::no_api();
        gpu.rops_tmus = Field::no_api();
        gpu.technology = Field::not_reported();
        out.push(gpu);
    }
    if out.is_empty() {
        notes.push("No display adapter published a DriverDesc under its class key.".to_string());
    } else {
        notes.push(
            "Graphics data comes from the display-adapter class key: name, vendor and VRAM only. \
             Clocks and bus width would need DXGI/D3DKMT or a vendor library."
                .to_string(),
        );
    }
    out
}

// ----------------------------------------------------------------- backend

/// Topology as enumerated once at construction.
struct Topo {
    cores: Vec<p::CoreRecord>,
    caches: Vec<p::CacheRecord>,
    /// Why the cache enumeration failed, if it did: the cores can enumerate
    /// without it, and a blank Caches tab still owes the reader a reason.
    cache_error: Option<Missing>,
    clusters: Vec<p::ClusterInfo>,
    /// True when the machine has more than one processor group, which bounds
    /// what the power-information call can say.
    multi_group: bool,
}

pub struct WindowsBackend {
    /// Enumerated in `new` rather than per `collect`, because
    /// `refresh_clocks` needs the cluster-to-processor mapping on every tick
    /// and the processor-group layout is fixed for the life of the boot
    /// (outside CPU hot-add, which needs a fresh backend to pick up).
    topo: Option<Topo>,
    /// Why the enumeration failed, if it did.
    topo_error: Option<Missing>,
    /// The raw SMBIOS table, read once. The structures describe the machine as
    /// the firmware handed it over at boot and do not change under a running
    /// kernel — memory hot-plug on a hypervisor needs a fresh backend to pick
    /// up, as CPU hot-add already does. Kept as bytes because the decoded
    /// structures borrow from them.
    smbios: Result<Vec<u8>, Missing>,
}

impl WindowsBackend {
    pub fn new() -> Self {
        match (enumerate_cores(), enumerate_caches()) {
            (Ok(cores), caches) => {
                let cache_error = caches.as_ref().err().cloned();
                let caches = caches.unwrap_or_default();
                let bases = processor_group_bases();
                let clusters = p::build_clusters(&cores, &caches, &bases);
                let multi_group = p::spans_multiple_groups(&cores);
                WindowsBackend {
                    topo: Some(Topo {
                        cores,
                        caches,
                        cache_error,
                        clusters,
                        multi_group,
                    }),
                    topo_error: None,
                    smbios: smbios_table(),
                }
            }
            (Err(m), _) => WindowsBackend {
                topo: None,
                topo_error: Some(m),
                smbios: smbios_table(),
            },
        }
    }
}

impl Default for WindowsBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl Backend for WindowsBackend {
    fn name(&self) -> &'static str {
        "Windows (CPUID + processor information + registry)"
    }

    fn collect(&self) -> SystemReport {
        let mut r = SystemReport::default();
        let on_x86 = x86::available();

        // ---- architectural identity
        x86::fill(&mut r);
        let cpu0 = RegKey::open_hklm(CPU0_KEY);
        let identifier = cpu0
            .as_ref()
            .ok()
            .and_then(|k| k.string("Identifier").ok())
            .map(|s| (p::parse_identifier(&s), s));

        if !on_x86 {
            // No CPUID, and EL0 cannot read MIDR_EL1 on Windows either, so
            // there is no hardware identity to decode: the registry is all
            // there is, and the x86-shaped fields do not apply.
            for f in [
                &mut r.cpu.family,
                &mut r.cpu.model,
                &mut r.cpu.stepping,
                &mut r.cpu.ext_family,
                &mut r.cpu.ext_model,
            ] {
                *f = Field::na();
            }
            r.clocks.bus_mhz = Field::na();
            r.clocks.multiplier = Field::na();
            r.clocks.rated_fsb_mhz = Field::na();
            r.cpu.vendor = match cpu0.as_ref() {
                Ok(k) => field_of(k.string("VendorIdentifier"), Source::OperatingSystem),
                Err(m) => Field::Unknown(m.clone()),
            };
            r.cpu.revision = match &identifier {
                Some((id, _)) => match id.revision {
                    Some(rev) => Field::os(format!("revision {rev}")),
                    None => Field::not_reported(),
                },
                None => Field::not_reported(),
            };
            // The table is keyed on MIDR implementer/part, and neither is
            // readable here, so a codename would have to be guessed from the
            // marketing name.
            r.cpu.codename = Field::no_api();
            r.cpu.instructions = arm_features_from_windows();
            r.note(
                "CPUID does not exist on this architecture and MIDR_EL1 is not readable from \
                 user mode on Windows, so CPU identity comes from the registry."
                    .to_string(),
            );
            if let Some((_, raw)) = &identifier {
                r.note(format!("Registry processor identifier: {raw}."));
            }
        }

        // The brand string is the better name on x86; the registry copy is the
        // only one off it, and is a useful cross-check either way.
        if let Ok(name) = cpu0
            .as_ref()
            .map_err(|m| m.clone())
            .and_then(|k| k.string("ProcessorNameString"))
        {
            if !r.cpu.name.is_known() {
                r.cpu.name = Field::os(name);
            }
        } else if !r.cpu.name.is_known() {
            r.cpu.name = Field::not_reported();
        }

        // The socket designation comes from SMBIOS type 4, below. Process
        // node and TDP are in no Windows interface at all, which is a
        // different statement from unread: no privilege, driver or firmware
        // table would produce them.
        r.cpu.technology = Field::no_api();
        r.cpu.tdp_watts = Field::no_api();

        // ---- topology and caches
        match &self.topo {
            Some(t) => {
                let logical: u32 = t
                    .cores
                    .iter()
                    .map(|c| p::affinity_threads(&c.affinity))
                    .sum();
                // `enumerate_cores` refuses an empty record list, so this guard
                // is belt and braces — but a `0` published from an empty
                // enumeration would overwrite CPUID's correct count with a
                // confident wrong number, which is the worst thing this file
                // could do, so it is worth the line.
                if !t.cores.is_empty() {
                    r.topology.physical_cores = Field::os(t.cores.len() as u32);
                }
                if logical > 0 {
                    r.topology.logical_cores = Field::os(logical);
                }
                let folded = p::fold_caches(&t.caches);
                if !folded.is_empty() {
                    // Prefer this over CPUID's leaf 4 view: it is the
                    // scheduler's own enumeration, so the instance counts and
                    // sharing sets are the real ones.
                    r.caches = folded;
                } else if r.caches.is_empty() {
                    match &t.cache_error {
                        Some(why) => r.note(format!("No cache data: {why}.")),
                        None => r.note(
                            "RelationCache returned no records; no cache data is available."
                                .to_string(),
                        ),
                    }
                }
                let unknown = p::unknown_cache_kinds(&t.caches);
                if !unknown.is_empty() {
                    let list: Vec<String> = unknown.iter().map(|k| k.to_string()).collect();
                    r.note(format!(
                        "Cache records reporting a PROCESSOR_CACHE_TYPE this build does not know \
                         ({}) are left out, rather than shown with a kind they may not have.",
                        list.join(", ")
                    ));
                }
                r.topology.clusters = t.clusters.iter().map(|c| c.cluster.clone()).collect();
                if !t.clusters.is_empty() {
                    r.note(format!(
                        "Hybrid topology: {} core classes, grouped by the EfficiencyClass byte of \
                         RelationProcessorCore.",
                        t.clusters.len()
                    ));
                }
                if t.multi_group {
                    r.note(
                        "The machine has more than one processor group. The record list was \
                         walked by each record's Size field, so the enumeration is complete, but \
                         ProcessorInformation only describes the calling thread's group and its \
                         entries cannot be attributed to a processor outside it, so the \
                         per-cluster clocks are withheld rather than guessed and the whole-machine \
                         clock covers that group only."
                            .to_string(),
                    );
                }
                if t.cores.iter().any(|c| c.smt) {
                    r.note("At least one core reports SMT (LTP_PC_SMT).".to_string());
                }
            }
            None => {
                let why = self.topo_error.clone().unwrap_or(Missing::NotReported);
                if !r.topology.physical_cores.is_known() {
                    r.topology.physical_cores = Field::Unknown(why.clone());
                }
                if !r.topology.logical_cores.is_known() {
                    r.topology.logical_cores = Field::Unknown(why.clone());
                }
                r.note(format!("Processor information enumeration failed: {why}."));
            }
        }

        // ---- clocks
        let power = processor_power_info();
        let nominal_mhz = cpu0
            .as_ref()
            .ok()
            .and_then(|k| k.dword("~MHz").ok())
            .filter(|&v| v > 0);
        // A figure can only be attributed to a cluster when every processor in
        // it is nameable in the numbering ProcessorInformation uses, and that
        // numbering covers the calling thread's group alone.
        let attribute_per_cluster = !self.topo.as_ref().is_some_and(|t| t.multi_group);
        match &power {
            Ok(info) => {
                match p::peak_current_mhz(info) {
                    Some(mhz) => r.clocks.core_mhz = Field::os(mhz),
                    None => r.clocks.core_mhz = Field::not_reported(),
                }
                if let Some(max) = p::max_mhz(info) {
                    if !r.clocks.max_mhz.is_known() {
                        // Windows reports the nominal maximum here, which on a
                        // turbo-capable part is below the turbo ceiling. Said
                        // plainly rather than presented as the part's peak.
                        r.clocks.max_mhz = Field::os(max);
                        r.note(
                            "Max frequency is ProcessorInformation's MaxMhz, which is the nominal \
                             maximum and not the turbo ceiling."
                                .to_string(),
                        );
                    }
                }
                // MhzLimit and MaxMhz are per-processor, so a cap is only a
                // cap against the same processor's own maximum. A hybrid part
                // whose efficiency cores are rated lower than its performance
                // cores is not a throttled one.
                if let Some(cap) = p::throttle(info) {
                    r.note(format!(
                        "A power or thermal policy caps logical processor {} at {} MHz of its own \
                         {} MHz maximum.",
                        cap.processor, cap.limit_mhz, cap.max_mhz
                    ));
                }
                for cluster in self.topo.iter().flat_map(|t| t.clusters.iter()) {
                    let mhz = if attribute_per_cluster {
                        p::peak_current_mhz_of(info, &cluster.processors)
                    } else {
                        None
                    };
                    r.clocks.per_cluster_mhz.push((
                        cluster.cluster.name.clone(),
                        match mhz {
                            Some(v) => Field::os(v),
                            None => Field::not_reported(),
                        },
                    ));
                    if !attribute_per_cluster {
                        continue;
                    }
                    // The cluster's nominal maximum is in the same array,
                    // restricted to the cluster's own processors.
                    if let Some(slot) = r
                        .topology
                        .clusters
                        .iter_mut()
                        .find(|c| c.name == cluster.cluster.name)
                    {
                        slot.max_mhz = p::max_mhz_of(info, &cluster.processors);
                    }
                }
            }
            Err(why) => {
                // No power information: measure instead, and label it as
                // measured so it is not mistaken for an OS reading.
                match clockmeas::measure_core_mhz() {
                    Some(mhz) => {
                        r.clocks.core_mhz = Field::measured(mhz);
                        r.note(format!(
                            "ProcessorInformation was unavailable ({why}), so the core clock was \
                             measured with a dependent-instruction chain."
                        ));
                    }
                    None => r.clocks.core_mhz = Field::Unknown(why.clone()),
                }
                for cluster in self.topo.iter().flat_map(|t| t.clusters.iter()) {
                    r.clocks
                        .per_cluster_mhz
                        .push((cluster.cluster.name.clone(), Field::Unknown(why.clone())));
                }
            }
        }
        if !r.clocks.base_mhz.is_known() {
            // `~MHz` is the nominal clock the firmware reported at boot.
            r.clocks.base_mhz = match nominal_mhz {
                Some(v) => Field::os(f64::from(v)),
                None => Field::not_reported(),
            };
        }
        if on_x86 {
            if !r.clocks.bus_mhz.is_known() {
                r.clocks.bus_mhz = Field::no_api();
            }
            if !r.clocks.multiplier.is_known() {
                r.clocks.multiplier = Field::needs_driver(MSR_DRIVER);
            }
            r.clocks.rated_fsb_mhz = Field::needs_driver(MSR_DRIVER);
            r.clocks.core_voltage = Field::needs_driver(MSR_DRIVER);
        } else {
            // AArch64 has no MSRs to read a core voltage out of, and Windows
            // publishes no voltage interface, so no driver would help.
            r.clocks.core_voltage = Field::no_api();
        }

        // ---- mainboard and firmware
        match RegKey::open_hklm(BIOS_KEY) {
            Ok(bios) => {
                r.mainboard.manufacturer =
                    field_of(bios.string("BaseBoardManufacturer"), Source::Firmware);
                r.mainboard.model = field_of(bios.string("BaseBoardProduct"), Source::Firmware);
                r.mainboard.revision = field_of(bios.string("BaseBoardVersion"), Source::Firmware);
                r.mainboard.bios_vendor = field_of(bios.string("BIOSVendor"), Source::Firmware);
                r.mainboard.bios_version = field_of(bios.string("BIOSVersion"), Source::Firmware);
                r.mainboard.bios_date = field_of(bios.string("BIOSReleaseDate"), Source::Firmware);
                if let (Ok(vendor), Ok(product)) = (
                    bios.string("SystemManufacturer"),
                    bios.string("SystemProductName"),
                ) {
                    r.note(format!("System: {vendor} {product}."));
                }
            }
            Err(m) => {
                for f in [
                    &mut r.mainboard.manufacturer,
                    &mut r.mainboard.model,
                    &mut r.mainboard.revision,
                    &mut r.mainboard.bios_vendor,
                    &mut r.mainboard.bios_version,
                    &mut r.mainboard.bios_date,
                ] {
                    *f = Field::Unknown(m.clone());
                }
            }
        }
        // Reading the chipset means talking to PCI configuration space, which
        // user mode cannot do on Windows at any integrity level.
        r.mainboard.chipset = Field::needs_driver(PCI_DRIVER);
        if on_x86 {
            r.mainboard.southbridge = Field::needs_driver(PCI_DRIVER);
            r.mainboard.lpcio = Field::needs_driver(PORT_DRIVER);
        } else {
            // A southbridge and an LPC Super-I/O are parts of the x86 PC
            // platform. An ARM SoC has neither, and there is no x86 port I/O
            // space here for a driver to reach, so no driver would help.
            r.mainboard.southbridge = Field::na();
            r.mainboard.lpcio = Field::na();
        }
        // Whether the key or the value failed, `reg_missing` already named the
        // reason, and that reason is what the field carries.
        r.mainboard.cpu_microcode = if on_x86 {
            p::microcode_revision_field(
                cpu0.as_ref()
                    .map_err(|m| m.clone())
                    .and_then(|k| k.raw("Update Revision").map(|(_, bytes)| bytes)),
            )
        } else {
            // An ARM core has no field-updatable microcode revision in the
            // x86 sense, and the registry mirror carries no such value.
            Field::na()
        };
        // The model documents CpuIdent::revision as the microcode revision on
        // x86: it is the same reading from the same place, so it carries the
        // same reason when there is none. The Linux backend does likewise.
        if on_x86 && !r.cpu.revision.is_known() {
            r.cpu.revision = r.mainboard.cpu_microcode.clone();
        }

        // ---- SMBIOS
        //
        // The firmware tables: where the socket designation, the memory type
        // and the whole per-slot module inventory live, and which also carry
        // the board and BIOS strings the registry mirrors. Read after the
        // other three interfaces so that it can cross-check what they said
        // rather than be overwritten by them.
        match self
            .smbios
            .as_ref()
            .map_err(|m| m.clone())
            .and_then(|raw| p::decode_smbios(raw))
        {
            Ok(facts) => p::apply_smbios(&mut r, &facts, on_x86),
            Err(why) => p::smbios_unavailable(&mut r, &why),
        }

        // ---- memory
        //
        // The size, from the best of three sources, which are three different
        // claims: the installed total the firmware summed, the modules it
        // enumerated, and what the OS can hand out — short of installed by
        // whatever the firmware and the devices reserved.
        let module_sum: Option<u64> = r
            .memory
            .modules
            .iter()
            // A device whose size the firmware did not report makes the sum
            // short, and a short sum shown as the total reads as a missing
            // stick, so one unknown size costs the whole sum.
            .map(|m| m.size_bytes.value().copied())
            .sum();
        r.memory.total_bytes = match (installed_memory(), module_sum.filter(|&s| s > 0)) {
            (Ok(installed), sum) => {
                if let Some(sum) = sum.filter(|&s| s != installed) {
                    r.note(format!(
                        "GetPhysicallyInstalledSystemMemory reports {} and the SMBIOS module \
                         sizes add up to {}; the installed figure is the one shown.",
                        fmt_bytes(installed),
                        fmt_bytes(sum)
                    ));
                }
                Field::fw(installed)
            }
            (Err(why), Some(sum)) => {
                r.note(format!(
                    "The installed memory size was unavailable ({why}), so Size is the sum of \
                     the SMBIOS type 17 module sizes."
                ));
                Field::fw(sum)
            }
            (Err(why), None) => {
                r.note(format!(
                    "The installed memory size was unavailable ({why}), so Size is \
                     GlobalMemoryStatusEx's ullTotalPhys instead: the memory the OS can hand \
                     out, which is short of the installed total by whatever the firmware and \
                     the devices reserved."
                ));
                field_of(available_total_memory(), Source::OperatingSystem)
            }
        };
        // Only the timings are SPD facts, and the SMBIOS tables do not relay
        // them: type 17 describes the module, the EEPROM on it describes the
        // timings. Saying so for each field is the point — a blank with no
        // reason reads as "this machine has no memory timings", and a reason
        // that names the wrong source sends the reader after a driver they do
        // not need.
        for f in [
            &mut r.memory.cas_latency,
            &mut r.memory.trcd,
            &mut r.memory.trp,
            &mut r.memory.tras,
            &mut r.memory.trc,
        ] {
            *f = Field::needs_driver(SPD_DRIVER);
        }
        r.memory.command_rate = Field::needs_driver(SPD_DRIVER);
        // Neither of these was ever an SPD field: the channel count belongs to
        // the memory controller, and a bandwidth figure is derived.
        r.memory.channels = Field::not_reported();
        r.memory.bandwidth_mb_s = Field::not_reported();
        // ---- graphics
        r.gpus = collect_gpus(&mut r.notes);

        // ---- host
        r.host.arch = Field::os(std::env::consts::ARCH.to_string());
        r.host.hostname = field_of(hostname(), Source::OperatingSystem);
        r.host.elevated = field_of(is_elevated(), Source::OperatingSystem);
        match RegKey::open_hklm(CURRENT_VERSION_KEY) {
            Ok(cv) => {
                r.host.os_name = field_of(cv.string("ProductName"), Source::OperatingSystem);
                let build = cv.string("CurrentBuildNumber").ok();
                let ubr = cv.dword("UBR").ok();
                let display = cv.string("DisplayVersion").ok();
                let version = match (&display, &build) {
                    (Some(d), Some(b)) => Some(match ubr {
                        Some(u) => format!("{d} (build {b}.{u})"),
                        None => format!("{d} (build {b})"),
                    }),
                    (None, Some(b)) => Some(match ubr {
                        Some(u) => format!("build {b}.{u}"),
                        None => format!("build {b}"),
                    }),
                    (Some(d), None) => Some(d.clone()),
                    (None, None) => None,
                };
                r.host.os_version = match version {
                    Some(v) => Field::os(v),
                    None => Field::not_reported(),
                };
                let major = cv.dword("CurrentMajorVersionNumber").ok();
                let minor = cv.dword("CurrentMinorVersionNumber").ok();
                r.host.kernel = match (major, minor, &build) {
                    (Some(ma), Some(mi), Some(b)) => {
                        Field::os(format!("Windows NT {ma}.{mi} build {b}"))
                    }
                    _ => Field::not_reported(),
                };
                // GetVersionEx is deliberately not used: without an explicit
                // compatibility manifest it reports 6.2 on every modern
                // Windows, which is a confidently wrong answer.
                let build_num: Option<u32> = build.as_deref().and_then(|b| b.parse().ok());
                if let (Some(b), Some(name)) = (build_num, r.host.os_name.value()) {
                    if b >= 22000 && name.contains("Windows 10") {
                        r.note(format!(
                            "ProductName still reads \"{name}\" on build {b}; Windows 11 never \
                             updated that value, so the name is reported as stored rather than \
                             rewritten."
                        ));
                    }
                }
            }
            Err(m) => {
                r.host.os_name = Field::Unknown(m.clone());
                r.host.os_version = Field::Unknown(m.clone());
                r.host.kernel = Field::Unknown(m);
            }
        }

        r
    }

    fn refresh_clocks(&self, report: &mut SystemReport) {
        let Ok(info) = processor_power_info() else {
            // The reason was already recorded by `collect`; a refresh tick
            // must not append another note on every pass.
            return;
        };
        if let Some(mhz) = p::peak_current_mhz(&info) {
            report.clocks.core_mhz = Field::os(mhz);
        }
        // As in `collect`: outside a single-group machine an entry cannot be
        // attributed to one cluster, and the reason `collect` recorded stands.
        if self.topo.as_ref().is_some_and(|t| t.multi_group) {
            return;
        }
        for cluster in self.topo.iter().flat_map(|t| t.clusters.iter()) {
            let Some(mhz) = p::peak_current_mhz_of(&info, &cluster.processors) else {
                continue;
            };
            if let Some(slot) = report
                .clocks
                .per_cluster_mhz
                .iter_mut()
                .find(|(name, _)| *name == cluster.cluster.name)
            {
                slot.1 = Field::os(mhz);
            }
        }
    }
}

// The parsing and the arithmetic are tested in `crate::parse::windows`, which
// compiles everywhere. What is left here needs the machine, so it only runs on
// Windows — which is the reason for the split: a test that can never execute
// is not assurance.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_processor_enumeration_finds_at_least_one_core() {
        let cores = enumerate_cores().expect("RelationProcessorCore must enumerate");
        assert!(!cores.is_empty());
        let logical: u32 = cores.iter().map(|c| p::affinity_threads(&c.affinity)).sum();
        // SAFETY: no preconditions.
        let active = unsafe { GetActiveProcessorCount(ALL_PROCESSOR_GROUPS) };
        assert_eq!(logical, active, "the record walk truncated the enumeration");
    }

    #[test]
    fn the_group_bases_account_for_every_active_processor() {
        let bases = processor_group_bases();
        // SAFETY: neither call takes a pointer, and neither has a
        // precondition beyond the group number being passed by value.
        let groups = unsafe { GetActiveProcessorGroupCount() };
        let active = unsafe { GetActiveProcessorCount(ALL_PROCESSOR_GROUPS) };
        assert_eq!(bases.len(), usize::from(groups).max(1));
        assert_eq!(bases[0], 0);
        // Every base is inside the machine, and they ascend: a base at or past
        // the processor count would name processors that do not exist.
        assert!(bases.windows(2).all(|w| w[0] < w[1]));
        assert!(bases.iter().all(|&b| b < active));
    }

    #[test]
    fn the_power_array_numbers_each_processor_once() {
        let info = processor_power_info().expect("ProcessorInformation must report");
        // SAFETY: no preconditions.
        let active = unsafe { GetActiveProcessorCount(ALL_PROCESSOR_GROUPS) };
        let mut numbers: Vec<u32> = info.iter().map(|e| e.number).collect();
        numbers.sort_unstable();
        let unique = {
            let mut n = numbers.clone();
            n.dedup();
            n
        };
        assert_eq!(numbers, unique, "two entries claim the same processor");
        assert!(numbers.iter().all(|&i| i < active));
    }

    #[test]
    fn collect_fills_the_core_facts() {
        let r = WindowsBackend::new().collect();
        assert!(r.topology.logical_cores.is_known());
        assert!(r.topology.physical_cores.is_known());
        assert!(r.memory.total_bytes.is_known());
        assert!(r.host.os_name.is_known());
        assert!(r.host.elevated.is_known());
        assert!(!r.caches.is_empty());
    }

    #[test]
    fn unavailable_fields_all_say_why() {
        let r = WindowsBackend::new().collect();
        // Never a silent blank: a driver where a driver is the answer, and
        // "not applicable" where the hardware has no such thing to gate.
        if x86::available() {
            assert_eq!(
                r.clocks.core_voltage,
                Field::needs_driver(MSR_DRIVER),
                "core voltage must name the driver it needs"
            );
            // The microcode revision is one reading, shown in two tabs.
            assert_eq!(r.cpu.revision, r.mainboard.cpu_microcode);
        } else {
            // No MSRs, no x86 port I/O and no Super-I/O on this architecture,
            // so none of these would appear if a driver were loaded.
            assert_eq!(r.clocks.core_voltage, Field::no_api());
            assert_eq!(r.mainboard.southbridge, Field::na());
            assert_eq!(r.mainboard.lpcio, Field::na());
            assert_eq!(r.mainboard.cpu_microcode, Field::na());
        }
        assert!(matches!(
            r.mainboard.chipset,
            Field::Unknown(Missing::NeedsDriver(_))
        ));
        assert!(matches!(
            r.memory.cas_latency,
            Field::Unknown(Missing::NeedsDriver(_))
        ));
        // The SPD driver must not be blamed for facts it was never the source
        // of: a channel count is the controller's and bandwidth is derived.
        assert_eq!(r.memory.channels, Field::not_reported());
        assert_eq!(r.memory.bandwidth_mb_s, Field::not_reported());
        // The module list is the SMBIOS inventory, so a slot appears only when
        // its own record decoded and an empty slot not at all.
        for m in &r.memory.modules {
            assert_ne!(
                m.size_bytes.value(),
                Some(&0),
                "{} is listed with no size",
                m.slot
            );
            // The tables carry no manufacture date for a memory device at all:
            // the week and year live in the SPD EEPROM, which DMI does not
            // relay, so no driver would reveal them either.
            assert_eq!(
                m.week_year,
                Field::needs_driver("SPD needs SMBus access via a kernel driver")
            );
        }
    }

    #[test]
    fn the_firmware_table_decodes_on_this_machine() {
        let raw = smbios_table().expect("GetSystemFirmwareTable('RSMB') must return the table");
        assert!(raw.len() > p::RAW_SMBIOS_HEADER);
        let f = p::decode_smbios(&raw).expect("the firmware table must decode");
        assert!(f.structures > 0);
        // Not a cosmetic check: a walk that mishandles a string set stops
        // early and silently, and this is what that looks like from outside.
        assert!(!f.truncated, "the structure table was walked only part way");
        // Every machine Windows runs on describes its processor and its memory
        // devices, so reaching neither means the walk lost the table.
        assert!(!f.processors.is_empty(), "no populated processor socket");
        assert!(f.memory.slots > 0, "no memory device structures");
        assert!(f.memory.modules.len() <= f.memory.slots);
        for m in &f.memory.modules {
            assert!(!m.slot.is_empty());
            assert_ne!(m.size_bytes.value(), Some(&0));
        }
    }

    #[test]
    fn the_firmware_fields_carry_firmware_provenance() {
        let r = WindowsBackend::new().collect();
        // Whatever the firmware said, a value out of the tables must not be
        // presented as an OS or hardware reading.
        for f in [&r.cpu.package, &r.memory.kind, &r.mainboard.uuid] {
            if let Some(src) = f.source() {
                assert_eq!(
                    src,
                    Source::Firmware,
                    "{} is not labelled firmware",
                    f.display()
                );
            }
        }
        if r.memory.dram_mhz.is_known() {
            assert_eq!(r.memory.dram_mhz.source(), Some(Source::Firmware));
            // A configured clock below 50 MHz or above 20 GHz would mean the
            // transfer rate was divided by the wrong number.
            let mhz = *r.memory.dram_mhz.value().unwrap();
            assert!(
                (50.0..20_000.0).contains(&mhz),
                "{mhz} MHz is not a DRAM clock"
            );
        }
        // A listed module always has a size or a reason, never a zero, and
        // its size came from the table.
        for m in &r.memory.modules {
            assert_ne!(m.size_bytes.value(), Some(&0));
            if m.size_bytes.is_known() {
                assert_eq!(m.size_bytes.source(), Some(Source::Firmware));
            }
        }
    }

    #[test]
    fn no_cluster_claims_a_clock_it_cannot_attribute() {
        let b = WindowsBackend::new();
        let r = b.collect();
        let multi = b.topo.as_ref().is_some_and(|t| t.multi_group);
        for (name, mhz) in &r.clocks.per_cluster_mhz {
            if multi {
                assert!(
                    !mhz.is_known(),
                    "{name} published a clock that ProcessorInformation cannot attribute"
                );
            }
        }
        if !multi {
            // A cluster's nominal maximum is in the same array as its current
            // clock, so where one is known the other should be too.
            for c in &r.topology.clusters {
                assert!(c.max_mhz.is_some(), "{} has no nominal maximum", c.name);
            }
        }
    }

    #[test]
    fn a_refresh_does_not_undo_a_known_clock() {
        let b = WindowsBackend::new();
        let mut r = b.collect();
        let before = r.clocks.core_mhz.is_known();
        b.refresh_clocks(&mut r);
        assert!(r.clocks.core_mhz.is_known() || !before);
    }

    #[test]
    fn cluster_sums_match_the_whole_machine() {
        let b = WindowsBackend::new();
        let r = b.collect();
        if !r.topology.clusters.is_empty() {
            let phys: u32 = r
                .topology
                .clusters
                .iter()
                .filter_map(|c| c.physical_cores)
                .sum();
            let log: u32 = r.topology.clusters.iter().map(|c| c.logical_cores).sum();
            assert_eq!(Some(&phys), r.topology.physical_cores.value());
            assert_eq!(Some(&log), r.topology.logical_cores.value());
        }
    }
}
