# X-CPU-Z

A cross-platform CPU-Z: native CPU, cache, mainboard, memory and GPU detection
for macOS, Linux and Windows, on x86-64 and arm64, with a native GUI laid out
from CPU-Z's own dialog templates.

![The CPU tab](docs/cpu-tab.png)

## The one design rule

Every value is a `Field<T>`: either `Known(value, Source)` or
`Unknown(Missing)`. There is no third state, no zero standing in for "did not
read", and no plausible default.

That means a field you cannot read tells you **why**:

| rendered | meaning |
|---|---|
| `—` | the concept does not exist on this hardware |
| `— (no platform API)` | the OS exposes no interface for it |
| `— (needs privilege (raw DMI tables))` | real, but needs root |
| `— (needs driver (SPD needs SMBus access))` | real, but needs a kernel driver |
| `— (not reported)` | the source was readable but lacked the field |

And a value you *can* read tells you where it came from — `hardware`, `OS`,
`firmware`, `measured` or `table`. That distinction is the whole point. "4522.8
MHz (measured)" and "4522.8 MHz (hardware)" are different claims, and a tool
that blurs them is lying by omission.

This matters more than it sounds. A multiplier of `0` on an ARM chip, a cache
size silently off by 1024, a DRAM frequency invented because the SPD bus was
unreachable — those are the failure modes that make a system tool untrustworthy,
and they all come from filling a blank with something that looks reasonable.

## What each platform can actually reach

Hardware access is not uniform, and the tool says so rather than pretending.

| | macOS arm64 | macOS x86 | Linux | Windows |
|---|---|---|---|---|
| CPU identity | sysctl | CPUID | CPUID / MIDR_EL1 | CPUID / registry |
| topology, hybrid clusters | `hw.perflevelN.*` | sysctl + CPUID | sysfs topology | `GetLogicalProcessorInformationEx` |
| caches | `hw.perflevelN.*` | CPUID leaf 4 | sysfs `cache/index*` | `RelationCache` |
| current clock | measured | sysctl | cpufreq | `CallNtPowerInformation` |
| core voltage | none | needs kext | needs `CAP_SYS_RAWIO` | needs signed driver |
| DMI / mainboard | IOKit device tree | IOKit | `/sys/class/dmi/id` | registry |
| SPD per module | no SMBus at all | needs kext | root-only raw DMI | needs driver |
| GPU | IOKit | IOKit | sysfs DRM + PCI IDs | registry class key |

Two consequences worth stating plainly. On Apple Silicon the SPD tab is empty
**permanently**, because memory is on-package: there is no EEPROM and no SMBus,
so this is a fact about the machine rather than a missing feature. And core
voltage is unavailable to an unprivileged process on every platform here, which
is why it shows a reason instead of a number.

## Measuring what cannot be read

macOS on Apple Silicon publishes no CPU frequency interface. `hw.cpufrequency`
is gone, and the `voltage-states` DVFS tables in the IO registry store the CPU
entries as an undocumented period value that falls as voltage rises — deriving
MHz from them would mean inventing a scale factor, so the code refuses to and
says why. (The *GPU* table in the same tree is plainly frequency-encoded, and
that one is read.)

So the clock is measured instead, with a dependent chain of single-cycle integer
instructions: each instruction consumes the previous one's result, so the chain
cannot be executed in parallel and retires at one per cycle. Cycles over elapsed
time is the clock. The result is tagged `measured`, never `hardware`.

The per-cluster figures use thread QoS to steer placement, since macOS offers no
affinity on Apple Silicon: `USER_INTERACTIVE` lands on performance cores and
`BACKGROUND` on efficiency cores. But QoS is a hint, not a pin — under sustained
load on an idle machine the scheduler migrates the background thread onto a
performance core. So the efficiency sample is rejected when it comes back
indistinguishable from the performance one, and the field reports that the
steering did not hold. A P-core clock labelled "Efficiency" would just be wrong.

## The benchmark

The Bench tab has CPU-Z's shape — a single-thread score, a multi-thread score,
the ratio between them, and a separate stress mode — because that decomposition
is genuinely useful: the ratio tells you what the extra cores are actually
worth on this machine, which one number never does. On this M5 it comes out at
**6.0x across 10 cores, 60% of linear**, which is what a 4+6 performance and
efficiency split should look like.

The kernel is a port of CPU-Z's own benchmark workload: a 1024x1024 simplex
noise field, rendered a tile-row at a time. It was recovered from the shipped
binary and checked against it rather than reimplemented from a description —
the simplex stage reproduces CPU-Z's output bit for bit, and the composite
fields agree to within one ULP. Scoring uses CPU-Z's formula, pixels per
millisecond over ten, and the bars are drawn against the same fixed full scale
its own bars use, so a score here means what a score there means.

**What that does and does not buy you.** The scores compare on the same basis
Cinebench and Geekbench results compare: the same algorithm, compiled natively
for each platform. They are not the same measurement CPU-Z makes, because
CPU-Z's number is the throughput of its compiled x86-64 binary, and an arm64
machine cannot run that binary. The difference between the two is code
generation, which is real and unquantified here. Compare against CPU-Z's
non-AVX benchmark only: this is a port of the scalar implementation, and
CPU-Z also ships AVX2 and AVX-512 versions that score differently.

Workers run at raised priority, and are pinned one per core where the platform
allows it — `sched_setaffinity` on Linux, `SetThreadAffinityMask` on Windows.
Apple Silicon has no thread affinity API at all; `thread_policy_set` refuses
with `KERN_NOT_SUPPORTED`, so there the single-thread phase shows as one
thread migrating across performance cores rather than one core pegged. The
measurement is unaffected; only the per-core display differs.

There is no reference database. Comparison is against runs you have actually
performed, kept across sessions and tagged with the kernel that produced them,
so a run made by a different kernel is refused rather than silently compared.
Inventing reference scores for hardware nobody measured would be fabricating
data.

```
cargo run --release -p xcpuz-core --example bench
```

## Identification data

Codenames come from this crate's own table in `uarch.rs`, keyed on identifiers
the hardware reports: Intel and AMD display family/model from CPUID, and Arm
implementer/part numbers from MIDR_EL1. It is written from published
architectural documentation and is deliberately not extracted from any other
tool's database.

It is also deliberately incomplete. An unknown part yields nothing, which
renders as "not reported" — the honest outcome for a model this table has not
been taught. Guessing the neighbouring codename would produce a confident wrong
answer, which is the thing worth avoiding.

Apple parts are absent from the table on purpose: Apple does not document its
part numbers, and `machdep.cpu.brand_string` already names the chip exactly.

## The GUI is CPU-Z's, measured

The window is not an impression of CPU-Z — it is placed from CPU-Z's own
resources. The dialog templates were recovered from `cpuz_x64.exe` and the
colours from its `cpuz.ini`, and the GUI draws from those numbers directly:

| | |
|---|---|
| value text | `#0000A0` navy, from `TextFontColor` |
| label text | `#323232`, from `LabelFontColor` |
| value boxes | `SS_SUNKEN | SS_CENTER` — a 1px recessed border, text centred |
| units | dialog units for MS Shell Dlg 8pt, `x * 1.5`, `y * 1.625` |
| page | 261 x 199 DLU, the size CPU-Z has always been |

Seven tabs are placed control-for-control from their templates: CPU (dialog
129), Mainboard (131), Memory (132), SPD (133), Graphics (203), Bench (280) and
About (134). Labels use CPU-Z's own wording, which is both faithful and the
reason none of them overflow.

The **Caches** tab is the one exception. CPU-Z has no Caches dialog resource —
both the 32- and 64-bit builds ship the same sixteen templates and none of them
is that tab, so CPU-Z builds it at run time. There is nothing to be faithful
to, and that tab keeps a layout of its own rather than invented coordinates.

Three deliberate departures, all because the truth did not fit the template:

* **The Selection combo picks a core cluster.** CPU-Z has one set of cache
  boxes because it assumes every core is alike. An Apple M5 has 4 performance
  cores with 192 KB L1I and 6 efficiency cores with 128 KB, so one set of boxes
  cannot describe it. The combo is the control CPU-Z uses to disambiguate, and
  it does that job here.
* **Provenance moved to tooltips.** The sunken boxes are too small for a source
  label, so every value carries its source on hover, with a legend on the
  About tab.
* **The logo slot draws a processor**, not a manufacturer's mark. A vendor's
  logo is theirs to place; a chip says what the box is for.

## Layout

```
crates/xcpuz-core/
  model.rs              Field<T>, Source, Missing, and the report structs
  bench.rs              the benchmark and stress engine
  x86.rs                CPUID: vendor, brand, signature, caches, topology
  arm.rs                MIDR_EL1 decoding and AArch64 feature naming
  uarch.rs              family/model and implementer/part -> codename
  clockmeas.rs          measured core frequency
  backend/macos.rs      sysctl + IOKit
  backend/linux.rs      /proc, /sys, DMI, cpufreq, DRM
  backend/windows.rs    CPUID + registry + Win32 topology
  backend/generic.rs    CPUID-only fallback for any other OS
crates/xcpuz-gui/
  skin.rs               CPU-Z's colours, dialog-unit placement, Win32 drawing
  app.rs                the tabs, placed from the recovered templates
  bench.rs              the Bench tab
  widgets.rs            pure presentation logic, unit-tested
```

`x86.rs` and `arm.rs` compile on every target and degrade to returning nothing
off their architecture, so backends need no `cfg` of their own.

## Build

```
cargo test
cargo run --release -p xcpuz-gui
```

On macOS, `dist/bundle-macos.sh` wraps the binary in `dist/X-CPU-Z.app` so it
gets a Dock name, an icon and a bundle identifier; a bare Mach-O draws a window
but stays a faceless process. The crate, the binary and the bundle identifier
stay `xcpuz`: those are identifiers, and only the name a person reads changed.

A text report, which is also what the GUI's "Copy report" button produces:

```
cargo run --release -p xcpuz-core --example dump
```

Cross-checking the other backends without a cross-linker:

```
cargo check -p xcpuz-core --target x86_64-unknown-linux-gnu
cargo check -p xcpuz-core --target aarch64-pc-windows-msvc
```

## Testing

260 tests run on any host: 167 in the core and 92 in the GUI, plus a doc test.

The platform parsers live in `parse/`, outside `backend/`, and are compiled
unconditionally. A parser inside `#[cfg(target_os = ...)]` can only be built for
that target, and tests for a cross target can be built but never run — so its
tests would execute nowhere while still looking like coverage.

The Linux backend goes further than parsing. It reads through a `Root` that
defaults to `/` and can be pointed at a fixture tree, so the real backend logic
— which file answers which field, and what each kind of failure means — runs on
a Mac against sysfs trees built in a temp directory: a hybrid Intel desktop with
SMT, an ARM board with no DMI at all, a VM without cpufreq, a machine with half
its CPUs offline. That is how the reason mapping is checked: an absent file,
an EACCES, and a file that exists but omits the key must produce three
different answers.

The root is a test seam and not a feature. A report collected under any root
but `/` carries a note saying so, the per-CPU probes are dropped under a
stand-in root rather than answering about the host, and `/dev/cpu/*/msr` stays
outside it — a fixture must not be able to supply a voltage.

Windows SMBIOS decoding is pure and therefore tested here too, against
hand-built byte fixtures including a structure with no strings and a truncated
table that must not read past its end.

What remains host-only is the code that genuinely calls the platform. Checking
every configuration:

```
cargo test
for t in x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu \
         x86_64-pc-windows-msvc aarch64-pc-windows-msvc \
         x86_64-apple-darwin x86_64-unknown-freebsd; do
  cargo check -p xcpuz-core --all-targets --target "$t"
done
cargo check -p xcpuz-core --all-targets --features msr --target x86_64-unknown-linux-gnu
```

## Status

Run and verified on macOS/arm64 (Apple M5). The Intel-Mac path compiles and
shares the CPUID tests but has not run on real hardware.

The Linux and Windows backends compile clean for both of their architectures
with `--all-targets`, and their parsers are tested — but they have never
executed against a real `/sys`, registry or Win32 call. Treat them as reviewed
and type-checked, not field-tested.

Known gaps, in rough order of how much they cost:

- Windows does not read SMBIOS yet, so socket designation, memory type, DRAM
  frequency and the per-module list are `not_reported`.
  `GetSystemFirmwareTable('RSMB')` is the unprivileged source; the table parser
  belongs in `parse/windows.rs`, where it would be testable.
- On a hybrid part the flat package-wide cache list describes the reference
  CPU's geometry only. The per-cluster breakdown carries all of it, and the GUI
  uses that, but a consumer reading `report.caches` directly should know.
- The Linux `Missing`-reason choices for filesystem reads are not pinned by
  tests, because there is no fixture layer. Taking a path prefix a test could
  point at a temp directory would fix it.
- If the GUI's clock worker hangs rather than exits, the last reading stays on
  screen instead of going stale.
- Linux `sched_setaffinity` uses a fixed 1024-bit CPU set, so hybrid grouping is
  withheld on kernels with `CONFIG_NR_CPUS` above that. `CPU_ALLOC` would lift
  it.
