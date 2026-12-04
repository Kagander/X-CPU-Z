//! Benchmark results that outlive the session.
//!
//! The Bench tab compares against runs that were actually made, never against a
//! figure from a database this project does not have. Keeping those runs between
//! launches is what makes the comparison worth anything on the second day, and
//! it brings one obligation with it: a score describes the machine and the build
//! that measured it, so every record carries both and the tab never presents a
//! stored run as this machine's without saying whose it is.
//!
//! The format is deliberately dull — one record per line, tab-separated,
//! version-tagged — so a file half-written by a killed process, or edited by
//! hand, costs the records that are damaged and nothing else. Nothing here
//! returns an error a caller has to handle: a store that cannot be read is a
//! store with no records in it, and the session's own runs are unaffected.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use xcpuz_core::bench::{BenchResult, Version};
use xcpuz_core::SystemReport;

/// The build that wrote a record. Scores are one build's own scale, so this is
/// part of the record rather than something the reader is expected to assume.
pub const CRATE_VERSION: &str = env!("CARGO_PKG_VERSION");

/// How many records the file keeps. Old runs are the first to go, because the
/// comparison people want is against something recent.
pub const MAX_RECORDS: usize = 64;

/// The record tag. A line that does not start with it is a line this build does
/// not understand, and understanding exactly one format is what makes a future
/// one safe to add.
/// The record tag. Bumped with the format: a `v1` line has no workload field,
/// and a score whose workload is unknown cannot be compared with one whose is,
/// so those records are not read rather than being read optimistically.
const TAG: &str = "v2";

/// Directory and file name under the platform's configuration directory.
const STORE_DIR: &str = "xcpuz";
const STORE_FILE: &str = "bench-history.txt";

/// Caps on what a record may contain, so a corrupt file cannot produce a label
/// a mile wide or a thread count that divides into nonsense.
const MAX_LINE: usize = 512;
const MAX_NAME: usize = 128;
const MAX_VERSION: usize = 32;
/// Generous rather than tight: it exists to reject corruption, not to predict
/// how wide machines get.
const MAX_THREADS: usize = 65_536;

// ------------------------------------------------------------------ machine

/// Which machine a score was measured on, as far as detection identified it.
#[derive(Clone, Debug, Default)]
pub struct Machine {
    /// The CPU name the report carries, or `None` when nothing named it.
    pub cpu: Option<String>,
    /// Logical processors the report counted. Two parts can share a brand
    /// string and differ in core count — every Apple M-series tier does — so
    /// the name alone does not identify the machine.
    pub threads: Option<u32>,
}

impl Machine {
    /// The machine a detection pass describes.
    pub fn from_report(r: &SystemReport) -> Self {
        Self {
            cpu: r.cpu.name.value().cloned(),
            threads: r.topology.logical_cores.value().copied(),
        }
    }

    /// Whether these two name the same machine.
    ///
    /// Both halves have to be present and equal. Two machines that were never
    /// identified are not thereby the same machine, which is why this is not
    /// `PartialEq`: a derived one would make `None == None` claim exactly that.
    pub fn is_same(&self, other: &Machine) -> bool {
        match (self.cpu.as_deref(), other.cpu.as_deref()) {
            (Some(a), Some(b)) => a == b && self.threads.is_some() && self.threads == other.threads,
            _ => false,
        }
    }

    /// How the machine is named in a label.
    pub fn describe(&self) -> String {
        match self.cpu.as_deref() {
            Some(cpu) => cpu.to_string(),
            None => "unidentified machine".to_string(),
        }
    }
}

// ---------------------------------------------------------------- a record

/// One completed run, as the store keeps it.
#[derive(Clone, Debug)]
pub struct SavedRun {
    /// The crate version that measured it.
    pub version: String,
    /// The workload it was measured with. A score is only meaningful beside
    /// another score of the same workload, and the crate version does not
    /// stand in for this: the kernel can change without the version moving.
    pub kernel: String,
    pub machine: Machine,
    pub result: BenchResult,
}

impl SavedRun {
    /// A run measured here, now, with the given benchmark version.
    ///
    /// The build version is this build's and is not a parameter: a record is
    /// only ever written by the build that produced the scores in it. The
    /// benchmark version is, because that one is the user's choice.
    pub fn measured_here(machine: Machine, result: BenchResult, kernel: Version) -> Self {
        Self {
            version: CRATE_VERSION.to_string(),
            kernel: kernel.kernel_id().to_string(),
            machine,
            result,
        }
    }

    /// Whether this build measured it with the benchmark now selected, which is
    /// what decides whether its score is on the same scale as one measured now.
    pub fn is_this_build(&self, kernel: Version) -> bool {
        self.version == CRATE_VERSION && self.is_this_kernel(kernel)
    }

    /// Whether it was measured with the workload now selected.
    ///
    /// A version 17 score against a version 19 one is two different workloads,
    /// so this is what stops the tab drawing a percentage between them.
    pub fn is_this_kernel(&self, kernel: Version) -> bool {
        self.kernel == kernel.kernel_id()
    }

    /// The benchmark version it was measured with, when this build knows it.
    pub fn kernel_version(&self) -> Option<Version> {
        Version::from_kernel_id(&self.kernel)
    }

    /// Whether it was measured on the given machine.
    pub fn is_machine(&self, m: &Machine) -> bool {
        self.machine.is_same(m)
    }

    /// Whether it can stand in for a run made here without qualification.
    pub fn is_comparable(&self, m: &Machine, kernel: Version) -> bool {
        self.is_this_build(kernel) && self.is_machine(m)
    }

    /// The record's line in the file.
    fn encode(&self) -> String {
        format!(
            "{TAG}\t{}\t{}\t{}\t{}\t{}\t{:.4}\t{:.4}\n",
            scrub(&self.version),
            scrub(&self.kernel),
            self.machine.cpu.as_deref().map(scrub).unwrap_or_default(),
            self.machine
                .threads
                .map(|t| t.to_string())
                .unwrap_or_default(),
            self.result.threads,
            self.result.single,
            self.result.multi,
        )
    }
}

/// One line back, or `None` when it is not a record this build can read.
///
/// Every field is checked rather than trusted. The alternative is a store that
/// can put a score of `inf` or a thread count of two billion on screen, and a
/// figure like that is worse than the record being dropped.
fn decode(line: &str) -> Option<SavedRun> {
    // Only the line ending, so that a trailing empty field stays a field: a
    // record with one too many of them was written by something else, and
    // `trim_end` would hide that by eating the separator.
    let line = line.trim_end_matches(['\r', '\n']);
    if line.is_empty() || line.len() > MAX_LINE {
        return None;
    }
    let mut f = line.split('\t');
    if f.next()? != TAG {
        return None;
    }
    let version = field(f.next()?, MAX_VERSION)?;
    if version.is_empty() {
        return None;
    }
    let kernel = field(f.next()?, MAX_VERSION)?;
    if kernel.is_empty() {
        return None;
    }
    // An empty name is a record whose machine was never identified, which is a
    // true thing to have recorded and not a damaged field.
    let cpu = field(f.next()?, MAX_NAME)?;
    let machine_threads = match f.next()? {
        "" => None,
        t => Some(count(t)? as u32),
    };
    let threads = count(f.next()?)?;
    let single = score(f.next()?)?;
    let multi = score(f.next()?)?;
    // A trailing field means the line was written by something else.
    if f.next().is_some() {
        return None;
    }
    Some(SavedRun {
        version,
        kernel,
        machine: Machine {
            cpu: (!cpu.is_empty()).then_some(cpu),
            threads: machine_threads,
        },
        // Recomputed rather than stored: one derived figure in the file is one
        // more thing that can disagree with the scores it was derived from.
        result: BenchResult {
            single,
            multi,
            threads,
            ratio: if single > 0.0 { multi / single } else { 0.0 },
        },
    })
}

/// A text field: within its length, and free of the control characters that
/// would let a record break the layout of whatever shows it.
fn field(s: &str, max: usize) -> Option<String> {
    if s.chars().count() > max || s.chars().any(|c| c.is_control()) {
        return None;
    }
    Some(s.to_string())
}

fn count(s: &str) -> Option<usize> {
    s.parse::<usize>()
        .ok()
        .filter(|n| (1..=MAX_THREADS).contains(n))
}

fn score(s: &str) -> Option<f64> {
    s.parse::<f64>().ok().filter(|v| v.is_finite() && *v >= 0.0)
}

/// A value on its way into a tab-separated line, with the separators taken out.
fn scrub(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() || c == '\t' { ' ' } else { c })
        .take(MAX_NAME)
        .collect::<String>()
        .trim()
        .to_string()
}

// ------------------------------------------------------------------- store

/// The runs kept between launches.
pub struct History {
    /// Where records go, or `None` when there is nowhere to put them — then the
    /// session still works and nothing is written.
    path: Option<PathBuf>,
    runs: Vec<SavedRun>,
    /// How many of `runs` were in the file when it was opened.
    loaded: usize,
    /// Why the store could not be read or written, for the tab to say.
    /// Why earlier runs could not be read, set once when the store is opened.
    /// Independent of a write failure: a file can be unreadable and still
    /// appendable, and clearing this on a successful write would retract a
    /// true statement about runs that are still missing.
    read_problem: Option<String>,
    /// Why the most recent run could not be kept.
    write_problem: Option<String>,
}

impl History {
    /// The store in the platform's configuration directory.
    pub fn open() -> Self {
        match store_path(HOST, |k| std::env::var(k).ok()) {
            Some(path) => Self::at(path),
            None => Self {
                path: None,
                runs: Vec::new(),
                loaded: 0,
                read_problem: Some(
                    "No configuration directory could be located, so this session's runs are \
                     kept until it ends and no further."
                        .to_string(),
                ),
                write_problem: None,
            },
        }
    }

    /// The store in a named file.
    pub fn at(path: PathBuf) -> Self {
        let (runs, read_problem) = match fs::read(&path) {
            // Lossy rather than strict: a file with one bad byte in it should
            // cost the line that byte is on, not every record in the file.
            Ok(bytes) => (parse(&String::from_utf8_lossy(&bytes)), None),
            // No file yet is the first launch, not a fault.
            Err(e) if e.kind() == io::ErrorKind::NotFound => (Vec::new(), None),
            Err(e) => (
                Vec::new(),
                Some(format!(
                    "Earlier runs could not be read from {}: {e}",
                    path.display()
                )),
            ),
        };
        Self {
            path: Some(path),
            loaded: runs.len(),
            runs,
            read_problem,
            write_problem: None,
        }
    }

    /// A store with nowhere to read or write.
    ///
    /// What a default [`crate::bench::Bench`] gets, so laying the tab out in a
    /// test never reaches the filesystem and never touches the real store.
    pub fn detached() -> Self {
        Self {
            path: None,
            runs: Vec::new(),
            loaded: 0,
            read_problem: None,
            write_problem: None,
        }
    }

    /// A store holding records that never came from a file.
    ///
    /// For tests: the records the tab shows come from the real store, and no
    /// test may read or write that one.
    #[cfg(test)]
    pub fn with_stored(runs: Vec<SavedRun>) -> Self {
        Self {
            path: None,
            loaded: runs.len(),
            runs,
            read_problem: None,
            write_problem: None,
        }
    }

    /// The records that were in the file when it was opened.
    ///
    /// Not the runs made since: those are in the session's own list, and
    /// offering one run in both halves of the drop-down would make it look like
    /// two independent results.
    pub fn stored(&self) -> &[SavedRun] {
        &self.runs[..self.loaded]
    }

    /// What to tell the reader, if anything. A failed write is the more
    /// urgent of the two, because it is about the run they just made.
    pub fn problem(&self) -> Option<&str> {
        self.write_problem
            .as_deref()
            .or(self.read_problem.as_deref())
    }

    /// Keep a completed run, for this session and the next.
    ///
    /// Returns how many records [`History::stored`] lost to the cap, because a
    /// caller holding a position in that list has to be told that the positions
    /// moved rather than left pointing at a different run.
    pub fn push(&mut self, run: SavedRun) -> usize {
        let line = run.encode();
        self.runs.push(run);
        // The cap is what keeps the file bounded. Dropping the oldest records
        // means rewriting the whole of it, which is why the ordinary path is a
        // plain append.
        let mut lost = 0;
        let trimmed = self.runs.len() > MAX_RECORDS;
        if trimmed {
            let drop = self.runs.len() - MAX_RECORDS;
            self.runs.drain(..drop);
            // Stored records are the oldest, so they are what the front of the
            // list was made of.
            lost = drop.min(self.loaded);
            self.loaded -= lost;
        }
        let Some(path) = self.path.clone() else {
            return lost;
        };
        let written = if trimmed {
            self.rewrite(&path)
        } else {
            append(&path, &line)
        };
        self.write_problem = written
            .err()
            .map(|e| format!("This run could not be kept in {}: {e}", path.display()));
        lost
    }

    /// Write the whole file out.
    ///
    /// A process killed part-way through leaves a truncated last line, which
    /// [`decode`] drops, so the worst case costs the newest record rather than
    /// the file.
    fn rewrite(&self, path: &Path) -> io::Result<()> {
        let mut text = String::new();
        for r in &self.runs {
            text.push_str(&r.encode());
        }
        create_parent(path)?;
        fs::write(path, text)
    }
}

/// Every record a text can be read as, oldest first, capped.
fn parse(text: &str) -> Vec<SavedRun> {
    let mut runs: Vec<SavedRun> = text.lines().filter_map(decode).collect();
    if runs.len() > MAX_RECORDS {
        runs.drain(..runs.len() - MAX_RECORDS);
    }
    runs
}

fn append(path: &Path, line: &str) -> io::Result<()> {
    create_parent(path)?;
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    f.write_all(line.as_bytes())
}

fn create_parent(path: &Path) -> io::Result<()> {
    match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => fs::create_dir_all(dir),
        _ => Ok(()),
    }
}

// -------------------------------------------------------------------- path

/// Which platform's convention for a configuration directory to follow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Convention {
    /// `$XDG_CONFIG_HOME`, else `~/.config`: Linux and the other unixes.
    Xdg,
    /// `~/Library/Application Support`.
    Macos,
    /// `%APPDATA%`.
    Windows,
}

/// The convention this build follows.
const HOST: Convention = if cfg!(windows) {
    Convention::Windows
} else if cfg!(target_os = "macos") {
    Convention::Macos
} else {
    Convention::Xdg
};

/// Where the store goes, under a convention and an environment.
///
/// The environment is a parameter rather than read in here so that all three
/// conventions are exercised wherever the tests run. The alternative is two
/// arms that compile on this host and execute nowhere, which is the kind of
/// coverage that only looks like coverage.
fn store_path(c: Convention, env: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let var = |k: &str| env(k).filter(|s| !s.is_empty());
    let dir = match c {
        // The XDG spec says a relative value is to be ignored, and a store
        // written relative to whatever directory the process happened to start
        // in would be a different store every launch.
        Convention::Xdg => match var("XDG_CONFIG_HOME").filter(|s| Path::new(s).is_absolute()) {
            Some(x) => PathBuf::from(x),
            None => PathBuf::from(var("HOME")?).join(".config"),
        },
        Convention::Macos => PathBuf::from(var("HOME")?)
            .join("Library")
            .join("Application Support"),
        Convention::Windows => PathBuf::from(var("APPDATA")?),
    };
    Some(dir.join(STORE_DIR).join(STORE_FILE))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn machine(cpu: &str, threads: u32) -> Machine {
        Machine {
            cpu: Some(cpu.to_string()),
            threads: Some(threads),
        }
    }

    fn result(single: f64, multi: f64, threads: usize) -> BenchResult {
        BenchResult {
            single,
            multi,
            threads,
            ratio: if single > 0.0 { multi / single } else { 0.0 },
        }
    }

    /// A file in the system temp directory, never in the real config directory:
    /// a test that writes where the program writes would eat the user's runs.
    fn temp_store() -> PathBuf {
        static N: AtomicU32 = AtomicU32::new(0);
        let name = format!(
            "xcpuz-history-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        );
        std::env::temp_dir().join(name).join("bench-history.txt")
    }

    #[test]
    fn a_record_survives_the_round_trip() {
        let run = SavedRun::measured_here(
            machine("Apple M5", 10),
            result(812.25, 4121.5, 10),
            Version::V19,
        );
        let back = decode(&run.encode()).expect("a line this build wrote");
        assert_eq!(back.version, CRATE_VERSION);
        assert_eq!(back.machine.cpu.as_deref(), Some("Apple M5"));
        assert_eq!(back.machine.threads, Some(10));
        assert_eq!(back.result.threads, 10);
        assert!((back.result.single - 812.25).abs() < 0.001);
        assert!((back.result.multi - 4121.5).abs() < 0.001);
        // The ratio is derived on the way back in, from the scores that were
        // written, so it cannot disagree with them.
        assert!((back.result.ratio - 4121.5 / 812.25).abs() < 0.001);
    }

    #[test]
    fn a_name_with_a_separator_in_it_cannot_split_the_record() {
        let m = Machine {
            cpu: Some("Weird\tCPU\nName".to_string()),
            threads: Some(4),
        };
        let line = SavedRun::measured_here(m, result(10.0, 20.0, 4), Version::V19).encode();
        // Seven separators for eight fields: tag, version, kernel, cpu,
        // machine threads, run threads, single, multi.
        assert_eq!(line.matches('\t').count(), 7, "{line:?}");
        let back = decode(&line).expect("still one record");
        assert_eq!(back.machine.cpu.as_deref(), Some("Weird CPU Name"));
        assert_eq!(back.result.threads, 4);
    }

    #[test]
    fn a_stored_run_remembers_which_benchmark_measured_it() {
        // CPU-Z's two benchmark versions are different workloads. A record has
        // to say which one produced it, or the tab will draw a percentage
        // between two numbers that measure different things.
        let m = machine("Apple M5", 10);
        let v19 = SavedRun::measured_here(m.clone(), result(812.0, 4120.0, 10), Version::V19);
        let v17 = SavedRun::measured_here(m.clone(), result(812.0, 4120.0, 10), Version::V17);

        assert_eq!(v19.kernel_version(), Some(Version::V19));
        assert_eq!(v17.kernel_version(), Some(Version::V17));

        // Identical numbers, and still not each other's reference.
        assert_eq!(v19.result, v17.result);
        assert!(v19.is_comparable(&m, Version::V19));
        assert!(!v19.is_comparable(&m, Version::V17));
        assert!(!v17.is_comparable(&m, Version::V19));

        // Runs kept before there was anything to choose were version 19, and
        // the id they were written with still reads as version 19.
        let legacy = SavedRun {
            kernel: "cpuz-noise-scalar-1".to_string(),
            ..v19.clone()
        };
        assert_eq!(legacy.kernel_version(), Some(Version::V19));
        assert!(legacy.is_this_kernel(Version::V19));

        // A workload this build does not know is not guessed at.
        let alien = SavedRun {
            kernel: "something-else".to_string(),
            ..v19
        };
        assert_eq!(alien.kernel_version(), None);
        assert!(!alien.is_this_kernel(Version::V19));
        assert!(!alien.is_this_kernel(Version::V17));
    }

    #[test]
    fn a_run_from_another_workload_is_not_comparable() {
        // Changing the kernel changes what a score means, and the crate
        // version does not move when it does. A record naming a different
        // workload must not be offered as a like-for-like reference.
        let m = machine("Apple M5", 10);
        let mut r = SavedRun::measured_here(m.clone(), result(800.0, 4000.0, 10), Version::V19);
        assert!(r.is_this_kernel(Version::V19));
        assert!(r.is_comparable(&m, Version::V19));
        r.kernel = "something-else".to_string();
        assert!(!r.is_this_kernel(Version::V19));
        assert!(
            !r.is_this_build(Version::V19),
            "a foreign workload is not this build's scale"
        );
        assert!(!r.is_comparable(&m, Version::V19));
    }

    #[test]
    fn a_v1_record_without_a_workload_is_not_read() {
        // v1 lines carry no workload, so their scale is unknowable. Reading
        // them optimistically would compare two different benchmarks.
        let old = "v1\t0.1.0\tApple M5\t10\t10\t800.0000\t4000.0000";
        assert!(decode(old).is_none());
    }

    #[test]
    fn malformed_lines_are_dropped_and_their_neighbours_kept() {
        let good = SavedRun::measured_here(
            machine("Apple M5", 10),
            result(800.0, 4000.0, 10),
            Version::V19,
        );
        let other = SavedRun::measured_here(
            machine("Apple M5", 10),
            result(810.0, 4100.0, 10),
            Version::V19,
        );
        let bad = [
            "",
            "   ",
            "# a comment nobody writes but the parser survives",
            "v2\t9.9.9\tFuture CPU\t8\t8\t1.0\t2.0", // a format this build does not know
            "v1",                                    // truncated after the tag
            "v1\t0.1.0\tApple M5\t10\t10\t800.0",    // a field short
            "v1\t0.1.0\tApple M5\t10\t10\t800.0\t4000.0\textra",
            "v1\t\tApple M5\t10\t10\t800.0\t4000.0", // no version
            "v1\t0.1.0\tApple M5\t10\t0\t800.0\t4000.0", // zero threads
            "v1\t0.1.0\tApple M5\t10\tlots\t800.0\t4000.0",
            "v1\t0.1.0\tApple M5\t10\t10\tinf\t4000.0",
            "v1\t0.1.0\tApple M5\t10\t10\tNaN\t4000.0",
            "v1\t0.1.0\tApple M5\t10\t10\t-800.0\t4000.0",
            "v1\t0.1.0\tApple M5\t10\t10\t800.0\t4000.0\t", // an eighth, empty field
            &format!("v1\t0.1.0\t{}\t10\t10\t1.0\t2.0", "A".repeat(MAX_NAME + 1)),
            &format!("v1\t0.1.0\tx\t10\t10\t1.0\t{}", "9".repeat(MAX_LINE)),
            "\u{fffd}\u{fffd}\u{fffd}", // what a binary file decodes to
        ]
        .join("\n");

        let text = format!("{}{bad}\n{}", good.encode(), other.encode());
        let runs = parse(&text);
        assert_eq!(
            runs.len(),
            2,
            "{:?}",
            runs.iter().map(|r| r.result).collect::<Vec<_>>()
        );
        assert!((runs[0].result.single - 800.0).abs() < 0.001);
        assert!((runs[1].result.single - 810.0).abs() < 0.001);
    }

    #[test]
    fn a_record_whose_machine_was_never_identified_is_kept_as_unidentified() {
        let run =
            SavedRun::measured_here(Machine::default(), result(100.0, 200.0, 2), Version::V19);
        let back = decode(&run.encode()).expect("a run with no machine is still a run");
        assert!(back.machine.cpu.is_none());
        assert!(back.machine.threads.is_none());
        assert_eq!(back.machine.describe(), "unidentified machine");
        // And it is nobody's machine, including another unidentified one.
        assert!(!back.is_machine(&Machine::default()));
        assert!(!back.is_machine(&machine("Apple M5", 10)));
    }

    #[test]
    fn a_machine_is_only_the_same_one_when_both_halves_match() {
        let m = machine("Apple M5", 10);
        assert!(m.is_same(&machine("Apple M5", 10)));
        // The same brand string on a different tier of the same part.
        assert!(!m.is_same(&machine("Apple M5", 14)));
        assert!(!m.is_same(&machine("Apple M4", 10)));
        // Half-identified is not identified.
        assert!(!m.is_same(&Machine {
            cpu: Some("Apple M5".into()),
            threads: None
        }));
        assert!(!Machine::default().is_same(&Machine::default()));
    }

    #[test]
    fn a_run_is_comparable_only_to_its_own_build_on_its_own_machine() {
        let here = machine("Apple M5", 10);
        let mine = SavedRun::measured_here(here.clone(), result(800.0, 4000.0, 10), Version::V19);
        assert!(mine.is_comparable(&here, Version::V19));

        let older = SavedRun {
            version: "0.0.9".to_string(),
            ..mine.clone()
        };
        assert!(!older.is_this_build(Version::V19));
        assert!(older.is_machine(&here));
        assert!(
            !older.is_comparable(&here, Version::V19),
            "a different build, a different scale"
        );

        let elsewhere = SavedRun::measured_here(
            machine("Apple M4", 10),
            result(700.0, 3000.0, 10),
            Version::V19,
        );
        assert!(elsewhere.is_this_build(Version::V19));
        assert!(!elsewhere.is_comparable(&here, Version::V19));
    }

    #[test]
    fn the_file_is_capped_and_the_oldest_records_go_first() {
        let path = temp_store();
        let mut h = History::at(path.clone());
        let m = machine("Apple M5", 10);
        for i in 0..MAX_RECORDS + 10 {
            h.push(SavedRun::measured_here(
                m.clone(),
                result(100.0 + i as f64, 1000.0, 10),
                Version::V19,
            ));
        }
        assert_eq!(h.problem(), None, "writing a capped file should not fail");
        assert_eq!(h.runs.len(), MAX_RECORDS);

        // And the file agrees, so the next launch sees the same thing.
        let reopened = History::at(path.clone());
        assert_eq!(reopened.stored().len(), MAX_RECORDS);
        let first = reopened.stored().first().expect("records").result.single;
        let last = reopened.stored().last().expect("records").result.single;
        assert!((first - 110.0).abs() < 0.001, "oldest kept is {first}");
        assert!((last - (100.0 + (MAX_RECORDS + 9) as f64)).abs() < 0.001);

        let _ = fs::remove_dir_all(path.parent().expect("a directory of its own"));
    }

    #[test]
    fn a_successful_write_does_not_retract_the_unreadable_earlier_runs() {
        // The two failures are independent: a file can be unreadable to this
        // process and still appendable. Clearing the read message on a
        // successful write would tell the reader their earlier runs are fine
        // while `stored()` is still empty.
        let dir = std::env::temp_dir().join(format!("xcpuz-hist-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("unreadable");
        // A directory where a file is expected: readable as an entry, not as
        // a file, so the read fails while the path is still usable.
        let _ = fs::create_dir_all(&path);
        let mut h = History::at(path.clone());
        assert!(
            h.problem().is_some_and(|p| p.contains("could not be read")),
            "a failed read should be reported: {:?}",
            h.problem()
        );
        assert!(h.stored().is_empty());

        // Now let a write succeed by pointing the same store at a real file.
        let good = dir.join("writable");
        let _ = fs::remove_file(&good);
        let mut h2 = History::at(good.clone());
        h2.read_problem = h.read_problem.take();
        h2.push(SavedRun::measured_here(
            machine("Apple M5", 10),
            result(900.0, 5000.0, 10),
            Version::V19,
        ));
        assert_eq!(h2.problem(), h2.read_problem.as_deref());
        assert!(
            h2.problem()
                .is_some_and(|p| p.contains("could not be read")),
            "the read failure was retracted by a successful write: {:?}",
            h2.problem()
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn trimming_the_file_says_how_many_stored_runs_it_displaced() {
        let path = temp_store();
        let m = machine("Apple M5", 10);
        let mut seed = History::at(path.clone());
        for i in 0..MAX_RECORDS {
            seed.push(SavedRun::measured_here(
                m.clone(),
                result(100.0 + i as f64, 1000.0, 10),
                Version::V19,
            ));
        }

        // Reopened, the file is at the cap and every record counts as stored,
        // so the next run has to push one of them out.
        let mut h = History::at(path.clone());
        assert_eq!(h.stored().len(), MAX_RECORDS);
        let lost = h.push(SavedRun::measured_here(
            m.clone(),
            result(900.0, 5000.0, 10),
            Version::V19,
        ));
        assert_eq!(lost, 1, "one stored run was displaced");
        assert_eq!(h.stored().len(), MAX_RECORDS - 1);
        // And the one that went is the oldest.
        let first = h.stored().first().expect("records").result.single;
        assert!((first - 101.0).abs() < 0.001, "oldest kept is {first}");

        let _ = fs::remove_dir_all(path.parent().expect("a directory of its own"));
    }

    #[test]
    fn runs_made_this_session_are_not_also_offered_as_stored_ones() {
        let path = temp_store();
        let m = machine("Apple M5", 10);
        let mut first = History::at(path.clone());
        assert!(first.stored().is_empty(), "nothing has been kept yet");
        first.push(SavedRun::measured_here(
            m.clone(),
            result(800.0, 4000.0, 10),
            Version::V19,
        ));
        // Written, but this session already shows it as its own run.
        assert!(first.stored().is_empty());

        let next = History::at(path.clone());
        assert_eq!(next.stored().len(), 1);
        assert!(next.stored()[0].is_comparable(&m, Version::V19));

        let _ = fs::remove_dir_all(path.parent().expect("a directory of its own"));
    }

    #[test]
    fn a_missing_file_is_not_a_problem_and_an_unreadable_one_does_not_lose_the_session() {
        let path = temp_store();
        let fresh = History::at(path.clone());
        assert!(fresh.stored().is_empty());
        assert_eq!(
            fresh.problem(),
            None,
            "a first launch has nothing to report"
        );

        // A directory where the file should be: readable_to_string fails, and
        // what must not happen is a panic or a refusal to run the benchmark.
        let dir = path.parent().expect("a directory of its own").to_path_buf();
        fs::create_dir_all(dir.join(STORE_FILE)).expect("a directory in the way");
        let mut blocked = History::at(path.clone());
        assert!(blocked.stored().is_empty());
        assert!(
            blocked.problem().is_some(),
            "an unreadable store should say so"
        );
        // A write fails for the same reason, and says that instead.
        blocked.push(SavedRun::measured_here(
            machine("Apple M5", 10),
            result(800.0, 4000.0, 10),
            Version::V19,
        ));
        assert!(blocked
            .problem()
            .expect("still a problem")
            .contains("could not be kept"));
        // The run is in memory regardless, so the session's comparison works.
        assert_eq!(blocked.runs.len(), 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_store_with_nowhere_to_write_keeps_the_session_going() {
        let mut h = History::detached();
        h.push(SavedRun::measured_here(
            machine("Apple M5", 10),
            result(800.0, 4000.0, 10),
            Version::V19,
        ));
        assert_eq!(h.runs.len(), 1);
        assert!(h.stored().is_empty());
        assert_eq!(h.problem(), None);
    }

    #[test]
    fn each_platform_puts_the_store_where_that_platform_keeps_configuration() {
        let env = |vars: Vec<(&'static str, &'static str)>| {
            move |k: &str| {
                vars.iter()
                    .find(|(name, _)| *name == k)
                    .map(|(_, v)| v.to_string())
            }
        };
        let tail = Path::new(STORE_DIR).join(STORE_FILE);

        let mac = store_path(Convention::Macos, env(vec![("HOME", "/Users/u")])).expect("a path");
        assert_eq!(
            mac,
            Path::new("/Users/u/Library/Application Support").join(&tail)
        );

        let win = store_path(
            Convention::Windows,
            env(vec![("APPDATA", r"C:\Users\u\AppData\Roaming")]),
        )
        .expect("a path");
        assert_eq!(win, Path::new(r"C:\Users\u\AppData\Roaming").join(&tail));

        // Nothing in the environment to go on: no store, rather than a path
        // relative to wherever the process started.
        let nothing = env(vec![]);
        assert!(store_path(Convention::Xdg, &nothing).is_none());
        assert!(store_path(Convention::Macos, &nothing).is_none());
        assert!(store_path(Convention::Windows, &nothing).is_none());
        // An empty variable is as good as an unset one.
        assert!(store_path(Convention::Macos, env(vec![("HOME", "")])).is_none());
    }

    // The XDG rules turn on whether a path is absolute, and that is decided by
    // the host's path semantics rather than by the string: "/cfg" is absolute
    // to Unix and relative to Windows, which has no drive letter to anchor it.
    // Convention::Xdg is only ever selected on a Unix target, so these are
    // checked where their notion of absolute is the one that applies.
    #[cfg(not(windows))]
    #[test]
    fn the_xdg_store_follows_the_spec() {
        let env = |vars: Vec<(&'static str, &'static str)>| {
            move |k: &str| {
                vars.iter()
                    .find(|(name, _)| *name == k)
                    .map(|(_, v)| v.to_string())
            }
        };
        let tail = Path::new(STORE_DIR).join(STORE_FILE);

        let xdg = store_path(
            Convention::Xdg,
            env(vec![("XDG_CONFIG_HOME", "/cfg"), ("HOME", "/home/u")]),
        )
        .expect("a path");
        assert_eq!(xdg, Path::new("/cfg").join(&tail));

        // No XDG_CONFIG_HOME: the spec's default under HOME.
        let fallback = store_path(Convention::Xdg, env(vec![("HOME", "/home/u")])).expect("a path");
        assert_eq!(fallback, Path::new("/home/u/.config").join(&tail));

        // A relative XDG_CONFIG_HOME is to be ignored, or the store moves with
        // the working directory.
        let relative = store_path(
            Convention::Xdg,
            env(vec![("XDG_CONFIG_HOME", "cfg"), ("HOME", "/home/u")]),
        )
        .expect("a path");
        assert_eq!(relative, Path::new("/home/u/.config").join(&tail));
    }
}
