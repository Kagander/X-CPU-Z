# X-CPU-Z

[![CI](https://github.com/Kagander/X-CPU-Z/actions/workflows/ci.yml/badge.svg)](https://github.com/Kagander/X-CPU-Z/actions/workflows/ci.yml)

A cross-platform CPU-Z: native CPU, cache, mainboard, memory and GPU detection
for macOS, Linux and Windows, on x86-64 and arm64, with a native GUI laid out
from CPU-Z's own dialog templates.

![The CPU tab](docs/cpu-tab.png)

## Download

Built archives are attached to each
[release](https://github.com/Kagander/X-CPU-Z/releases): one universal macOS
bundle, and Windows for x64 and arm64.

The macOS bundle is ad-hoc signed rather than signed with a Developer ID, so
Gatekeeper quarantines it and says it is damaged. It is not damaged; that is
what macOS says about any unsigned download. Clear the quarantine flag once,
after moving it where you want it:

```
xattr -dr com.apple.quarantine /Applications/X-CPU-Z.app
```

Building from source avoids this entirely, because the bundle is then never
marked as having come from the internet.

## Build from source

Needs a recent stable Rust toolchain. On Linux the GUI also needs the X11 or
Wayland development packages and `libxkbcommon` (on Debian and Ubuntu:
`libxkbcommon-dev libwayland-dev libx11-dev libxcursor-dev libxi-dev`).

```
cargo run --release -p xcpuz-gui
```

For the report as text, without a window:

```
cargo run --release -p xcpuz-core --example dump
```

On macOS, `dist/bundle-macos.sh` wraps the binary in `dist/X-CPU-Z.app` so it
gets a Dock name, an icon and a bundle identifier.

## Values and provenance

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

A value you *can* read carries where it came from: `hardware`, `OS`,
`firmware`, `measured` or `table`. `4522.8 MHz (measured)` and
`4522.8 MHz (hardware)` are different claims.

The failure modes this rules out are the ordinary ones. A multiplier of `0` on
an ARM chip, a cache size off by 1024, a DRAM frequency invented because the
SPD bus was unreachable: each is a blank filled with something plausible.

## Platform coverage

Hardware access is not uniform across these platforms.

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

## Measured clocks on Apple Silicon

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
performance core. The efficiency sample is therefore rejected when it comes back
indistinguishable from the performance one, and the field reports that the
steering did not hold.

## The benchmark

The Bench tab keeps CPU-Z's shape: a single-thread score, a multi-thread
score, the ratio between them, and a separate stress mode. The ratio says what
the extra cores are worth on this machine. On this M5 it lands at 5.9x over 10
cores, or 59% of linear, for a 4+6 performance and efficiency split. Four runs
from an idle machine gave 5.89x to 5.93x; run back to back without an idle gap
the ratio climbs past 6.2x, not because the extra cores do more but because the
single-thread phase is then measured on a part that is already hot.

Each scored phase runs for ten seconds, which is CPU-Z's own figure rather
than a preference: its bench driver passes the literal `0x2710` as the
duration to both phases, and the run methods read it as milliseconds. It is
also the steadier measurement here. Interleaved three- and ten-second
single-thread phases on this M5, four of each, measured a standard deviation
of 1.11% at three seconds against 0.49% at ten, and a spread of 2.80% against
1.06%. The ten-second mean came out 0.7% higher, not lower, which is inside
the three-second runs' own scatter: the shorter phase is unsteady rather than
inflated by a boost clock the longer one loses.

The stress mode is the multi-thread phase with no end: the same tiles on the
same threads, run until it is cancelled, reporting the multi-thread score
throughout. CPU-Z does the same, from the same work-over-time figure. The
number is on the same scale as a benchmark result but is not one — it is an
average over a machine held at load rather than a measurement taken for a
fixed span from rest, so a part that throttles shows a figure that climbs and
then sags.

CPU-Z's Bench tab has a version selector, and it picks a *workload* rather
than an instruction set: version 17 and version 19 are different
implementations, reached through different classes in the binary, and their
scores are not comparable. Both are ported here and the selector offers
both, so a run is always labelled with the benchmark that produced it and a
run kept under one version is never compared against another. CPU-Z builds
for ARM64 have been seen offering version 17 only, so that is the one to
pick when comparing against those.

The two differ in more than parameters. Version 17 evaluates each field
twice, once per accumulator, where version 19 shares a single sample between
them — 34 base-simplex evaluations per pixel against 17 — and its 7-octave
field takes its signed term at one frequency and its absolute term at
another. Version 17's score formula has no divide by ten where version 19's
does, so the same throughput displays ten times larger under version 17. On
an Apple M5 this port measures 694 single-thread under version 19 and 2378
under version 17; neither number says anything about the other.

Both kernels were checked against the original rather than transcribed from
it. The recompiled CPU-Z in a sibling project can execute the real functions,
so the port is compared with them bit-for-bit: version 17's simplex over
20000 coordinates and both its fields over 4000, with no mismatches.

What a port still cannot reproduce is CPU-Z's compiled speed. Its ARM64 build
keeps the gradient hash as an out-of-line call, about 456 instructions per
evaluation against this port's 233 with the hash inlined, so the same
algorithm producing the same values runs at a different rate. Measured
against a CPU-Z ARM64 run on a Snapdragon X, this port is expected to read
roughly 1.7x high under version 17. The workload, the scoring and the phase
length are the same; the compilation is not, and that part is not a defect to
be fixed but a fact to be stated.

The kernel is a port of CPU-Z's own benchmark workload: a 1024x1024 simplex
noise field, rendered a tile-row at a time. It was recovered from the shipped
binary and checked against it rather than reimplemented from a description.
`examples/validate_noise.rs` is that check: the simplex stage must be
bit-identical to CPU-Z's output, and the two composite fields are allowed the
reassociation error of summing ten and seven octaves, since CPU-Z's build
vectorises those sums. Against the captures used during the port, simplex was
bit-identical everywhere and the fields differed by at most 4 ULP. Running it
needs those captures, which are not in this repository: producing them needs
CPU-Z's binary. Scoring uses CPU-Z's formula, pixels per millisecond over ten,
and the bars use the same fixed full scale.

The scores compare on the same basis
Cinebench and Geekbench results compare: the same algorithm, compiled natively
for each platform. They are not the same measurement CPU-Z makes, because
CPU-Z's number is the throughput of its compiled x86-64 binary, and an arm64
machine cannot run that binary. The difference between the two is code
generation, which is real and unquantified here. Compare against CPU-Z's
non-AVX benchmark only: this is a port of the scalar implementation, and
CPU-Z also ships AVX2 and AVX-512 versions that score differently.

Worker placement is per platform, and the two mechanisms do not overlap. On
Linux and Windows each worker is pinned to one logical processor, through
`sched_setaffinity` and `SetThreadAffinityMask`. On macOS there is no affinity
API on Apple Silicon at all, since `thread_policy_set` returns
`KERN_NOT_SUPPORTED`, so workers instead run at `USER_INTERACTIVE` QoS, which
raises priority but leaves the scheduler free to migrate them. The
single-thread phase there shows one thread moving across performance cores
rather than one core pegged. Only the per-core display differs; the
measurement does not.

There is no reference database. Comparison is against runs you have actually
performed, kept across sessions and tagged with the kernel that produced them,
so a run made by a different kernel is refused rather than silently
compared.

```
cargo run --release -p xcpuz-core --example bench
```

## Identification data

Codenames come from this crate's own table in `uarch.rs`, keyed on identifiers
the hardware reports: Intel and AMD display family/model from CPUID, and Arm
implementer/part numbers from MIDR_EL1. It is written from published
architectural documentation and is not extracted from any other tool's
database.

It is incomplete by design. An unknown part yields nothing, which renders as
"not reported"; guessing the neighbouring codename would produce a confident
wrong answer.

Apple parts are absent from the table on purpose: Apple does not document its
part numbers, and `machdep.cpu.brand_string` already names the chip exactly.

## GUI layout

The window is placed from CPU-Z's own resources rather than approximated. The
dialog templates were recovered from `cpuz_x64.exe` and the colours from its
`cpuz.ini`, and the GUI draws from those numbers directly:

| | |
|---|---|
| value text | `#0000A0` navy, from `TextFontColor` |
| label text | `#323232`, from `LabelFontColor` |
| value boxes | `SS_SUNKEN | SS_CENTER` — a 1px recessed border, text centred |
| units | dialog units for MS Shell Dlg 8pt, `x * 1.5`, `y * 1.625` |
| page | 261 x 199 DLU, CPU-Z's page size |

Seven tabs are placed control-for-control from their templates: CPU (dialog
129), Mainboard (131), Memory (132), SPD (133), Graphics (203), Bench (280) and
About (134). Labels use CPU-Z's own wording, which is why none of them
overflow.

The **Caches** tab is the one exception. CPU-Z has no Caches dialog resource —
both the 32- and 64-bit builds ship the same sixteen templates and none of them
is that tab, so CPU-Z builds it at run time. There is nothing to be faithful
to, and that tab keeps a layout of its own rather than invented coordinates.

Three departures, each because the hardware did not fit the template:

* **The Selection combo picks a core cluster.** CPU-Z has one set of cache
  boxes because it assumes every core is alike. An Apple M5 has 4 performance
  cores with 192 KB L1I and 6 efficiency cores with 128 KB, so one set of boxes
  cannot describe it. The combo is the control CPU-Z uses to disambiguate, and
  it does that job here.
* **Provenance moved to tooltips.** The sunken boxes are too small for a source
  label, so every value carries its source on hover, with a legend on the
  About tab.
* **The logo slot draws a processor**, not a manufacturer's mark. Redrawing a
  vendor's logo is a trademark question this project has no need to answer.

## Source layout

```
crates/xcpuz-core/
  model.rs              Field<T>, Source, Missing, and the report structs
  bench.rs              the benchmark and stress engine
  x86.rs                CPUID: vendor, brand, signature, caches, topology
  arm.rs                MIDR_EL1 decoding and AArch64 feature naming
  uarch.rs              family/model and implementer/part -> codename
  clockmeas.rs          measured core frequency
  noise.rs              the ported CPU-Z benchmark kernel
  parse/linux.rs        /proc, /sys and DMI text parsing, host-independent
  parse/windows.rs      SMBIOS and registry decoding, host-independent
  backend/macos.rs      sysctl + IOKit
  backend/linux.rs      /proc, /sys, DMI, cpufreq, DRM
  backend/windows.rs    CPUID + registry + Win32 topology
  backend/generic.rs    CPUID-only fallback for any other OS
crates/xcpuz-gui/
  skin.rs               CPU-Z's colours, dialog-unit placement, Win32 drawing
  app.rs                the tabs, placed from the recovered templates
  bench.rs              the Bench tab
  history.rs            stored runs, for comparison across sessions
  widgets.rs            pure presentation logic, unit-tested
```

`x86.rs` and `arm.rs` compile on every target and degrade to returning nothing
off their architecture, so backends need no `cfg` of their own.

## Building the macOS bundle

A bare Mach-O draws a window but stays a faceless process, which is what the
bundle script is for. The crate, the binary and the bundle identifier stay
`xcpuz`; only the displayed name is X-CPU-Z.

The `dump` example prints the same text the GUI's "Copy report" button
produces. Cross-checking the other backends without a cross-linker:

```
cargo check -p xcpuz-core --target x86_64-unknown-linux-gnu
cargo check -p xcpuz-core --target aarch64-pc-windows-msvc
```

## Testing

261 tests run on any host: 167 in the core and 93 in the GUI, plus a doc
test. A few more than that are host-dependent and are compiled off Windows:
the Linux filesystem fixtures, whose sysfs names contain colons that Windows
cannot put in a filename, and the XDG path rules, which turn on a notion of
"absolute" that Windows does not share.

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

What remains host-only is the code that calls the platform. Checking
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

- On a hybrid part the flat package-wide cache list describes the reference
  CPU's geometry only. The per-cluster breakdown carries all of it, and the GUI
  uses that, but a consumer reading `report.caches` directly should know.
- If the GUI's clock worker hangs rather than exits, the last reading stays on
  screen instead of going stale.
- Linux `sched_setaffinity` uses a fixed 1024-bit CPU set, so hybrid grouping is
  withheld on kernels with `CONFIG_NR_CPUS` above that. `CPU_ALLOC` would lift
  it.

## Licence

MIT. See [LICENSE](LICENSE).

## Relationship to CPU-Z

This is an independent project. It is not affiliated with, endorsed by, or
derived from any source release by CPUID SARL, who publish CPU-Z; "CPU-Z" is
their trademark and is used here only to say what this program is modelled on.

Two parts were recovered from the shipped `cpuz_x64.exe` by inspection: the
dialog templates the GUI is placed from, and the benchmark kernel. No CPU-Z
code, binary, resource file or data table is contained in or redistributed by
this repository, and the identification tables are written from published
architectural documentation rather than taken from CPU-Z.
