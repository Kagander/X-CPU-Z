//! The pure presentation logic: everything the tabs show that is a decision
//! rather than a drawing call.
//!
//! These functions take model types and return strings, so the rules they
//! encode — which cluster a cache row belongs to, when a figure may be called a
//! ceiling, what an absent slot means — are testable without a window, a GPU or
//! the host's real hardware. The drawing lives in [`crate::skin`].

use xcpuz_core::model::{fmt_bytes, fmt_mhz};
use xcpuz_core::{CacheKind, CacheLevel, CoreCluster, Field, Missing, Source, SystemReport};

/// CPU-Z's naming for a cache row: L1 is split by kind, deeper levels are one
/// unified line, and anything unusual keeps its kind visible rather than being
/// silently folded into a level.
pub fn cache_label(c: &CacheLevel) -> String {
    match (c.level, c.kind) {
        (1, CacheKind::Data) => "L1 Data".to_string(),
        (1, CacheKind::Instruction) => "L1 Inst.".to_string(),
        (n, CacheKind::Unified) => format!("Level {n}"),
        (n, k) => format!("L{n} {}", k.label()),
    }
}

/// The full geometry of one cache as one line, for a tooltip. Everything the
/// backend did not report is left out instead of being shown as a zero.
pub fn cache_detail(c: &CacheLevel) -> String {
    let mut s = if c.instances > 1 {
        format!("{} x {}", c.instances, fmt_bytes(c.size_bytes))
    } else {
        fmt_bytes(c.size_bytes)
    };
    if let Some(w) = c.ways {
        s.push_str(&format!(", {w}-way"));
    }
    if let Some(l) = c.line_bytes {
        s.push_str(&format!(", {l}-byte lines"));
    }
    if let Some(sets) = c.sets {
        s.push_str(&format!(", {sets} sets"));
    }
    if let Some(n) = c.shared_by {
        s.push_str(&format!(
            ", shared by {n} logical processor{}",
            if n == 1 { "" } else { "s" }
        ));
    }
    s
}

/// One cache split into the narrow columns the Caches tab lines up, so that no
/// row has to carry a sentence. A column the backend did not fill is `None`
/// rather than a zero or a guess.
pub struct CacheCells {
    pub size: String,
    pub ways: Option<String>,
    pub line: Option<String>,
    pub shared: Option<String>,
}

pub fn cache_cells(c: &CacheLevel) -> CacheCells {
    CacheCells {
        size: cache_size(c),
        ways: c.ways.map(|w| format!("{w}-way")),
        line: c.line_bytes.map(|l| format!("{l} B")),
        shared: c.shared_by.map(|n| n.to_string()),
    }
}

/// A cache's size the way CPU-Z writes it: the instance count, then one
/// instance's size. "16 MB" and "4 x 16 MB" are different machines.
fn cache_size(c: &CacheLevel) -> String {
    if c.instances > 1 {
        format!("{} x {}", c.instances, fmt_bytes(c.size_bytes))
    } else {
        fmt_bytes(c.size_bytes)
    }
}

/// One line per core cluster. A single "10 cores" on a hybrid part is wrong in
/// the way that matters: it implies ten interchangeable cores.
///
/// Frequency is deliberately absent. [`CoreCluster::max_mhz`] carries no
/// [`Source`], and the UI has a place for cluster frequencies that does —
/// `Clocks::per_cluster_mhz` — so putting a bare number here would show the same
/// figure twice, once with its provenance and once without.
pub fn cluster_summary(c: &CoreCluster) -> String {
    let mut s = match c.physical_cores {
        Some(n) => format!("{n} cores"),
        None => "cores not reported".to_string(),
    };
    if Some(c.logical_cores) != c.physical_cores {
        s.push_str(&format!(" / {} threads", c.logical_cores));
    }
    s
}

/// What a ceiling figure is, where one is shown. The caveat is the point of it.
pub const CEILING_HELP: &str =
    "The frequency ceiling the backend reported for this cluster, not a \
                                current reading. The model records no source for it, so it is only \
                                shown where the cluster's own clock came from somewhere other than \
                                a measurement.";

/// A cluster's rated frequency ceiling, when calling it one is honest.
///
/// [`CoreCluster::max_mhz`] is a bare `Option<f64>` and the backends that fill
/// it do not mean the same thing by it: Linux reads the cpufreq driver's
/// `cpuinfo_max_freq`, a real ceiling, while macOS on Apple Silicon has no
/// frequency interface at all and stores a sample of the same dependent-chain
/// timing loop that produced the current clock. The cluster's entry in
/// [`xcpuz_core::Clocks`] says which kind of figure this backend deals in, so it
/// decides: where the current clock is measured, `max_mhz` is another
/// measurement that the Clocks box already shows with its provenance, and
/// repeating it as a maximum would turn a measurement into a specification —
/// one that the next refresh can legitimately exceed.
pub fn cluster_ceiling(c: &CoreCluster, clocks: &[(String, Field<f64>)]) -> Option<String> {
    let mhz = c.max_mhz?;
    match clocks.iter().find(|(name, _)| *name == c.name)?.1.source() {
        // Measured, or a reading that failed: nothing here establishes that the
        // backend had a rated figure to read.
        Some(Source::Measured) | None => None,
        Some(_) => Some(fmt_mhz(mhz)),
    }
}

// --------------------------------------------------------------- cache views

/// How the Caches tab should present the cache list.
#[derive(Debug, PartialEq)]
pub enum CacheView<'a> {
    /// Homogeneous part: one list, no attribution needed.
    Flat(&'a [CacheLevel]),
    /// Heterogeneous part: the same level differs per cluster, so a flat list
    /// would show two contradictory "Level 2" rows with no way to tell which
    /// cluster either belongs to.
    ByCluster {
        clusters: Vec<(&'a str, &'a [CacheLevel])>,
        /// Entries of `SystemReport::caches` that no cluster claims. Nothing
        /// requires the machine's list to be the union of the clusters' —
        /// macOS happens to build it that way, but a hybrid x86 part's L3 is
        /// shared by the package and belongs to no core type — so these have to
        /// survive the regrouping or the tab whose job is the full cache list
        /// would be the one view that drops a level.
        shared: Vec<&'a CacheLevel>,
    },
}

pub fn cache_view(r: &SystemReport) -> CacheView<'_> {
    if r.topology.clusters.iter().any(|c| !c.caches.is_empty()) {
        let clusters: Vec<(&str, &[CacheLevel])> = r
            .topology
            .clusters
            .iter()
            .map(|c| (c.name.as_str(), c.caches.as_slice()))
            .collect();
        let shared = r
            .caches
            .iter()
            .filter(|c| {
                !clusters
                    .iter()
                    .any(|(_, cs)| cs.iter().any(|o| same_cache(o, c)))
            })
            .collect();
        CacheView::ByCluster { clusters, shared }
    } else {
        CacheView::Flat(&r.caches)
    }
}

/// Whether a cache in the machine's list is the one a cluster already reports.
/// Instance counts are not compared: a cluster counts its own cores by
/// construction, so the same cache legitimately appears with a different
/// `instances` in each list.
fn same_cache(a: &CacheLevel, b: &CacheLevel) -> bool {
    a.level == b.level && a.kind == b.kind && a.size_bytes == b.size_bytes
}

// ------------------------------------------------------------- the CPU tab

/// Separator between several caches that land in the same slot.
const JOIN: &str = " + ";

/// The slots CPU-Z's Cache group has, in its order. L1 is split by kind; deeper
/// levels take whatever kind is there, because a split L2 is a real
/// configuration and matching only `Unified` would report it as absent.
const CACHE_SLOTS: [(u8, Option<CacheKind>); 4] = [
    (1, Some(CacheKind::Data)),
    (1, Some(CacheKind::Instruction)),
    (2, None),
    (3, None),
];

/// One row of the CPU tab's Cache group: CPU-Z's two boxes, the size and the
/// associativity beside it.
#[derive(Debug, PartialEq)]
pub struct CacheSlot {
    pub label: String,
    pub size: Result<String, Missing>,
    pub ways: Option<String>,
    /// The full geometry of every cache behind the size, for the hover. The box
    /// has room for a size and nothing else, and the rest of what the source
    /// reported should not be lost for want of a column.
    pub detail: String,
}

fn slot_label(level: u8, kind: Option<CacheKind>) -> String {
    match (level, kind) {
        (1, Some(CacheKind::Data)) => "L1 Data".to_string(),
        (1, Some(CacheKind::Instruction)) => "L1 Inst.".to_string(),
        (n, _) => format!("Level {n}"),
    }
}

/// The four Cache rows for one set of caches — one cluster's, or the whole
/// package's where every core is alike.
///
/// This takes a list rather than a [`SystemReport`] on purpose. CPU-Z has one
/// set of cache boxes because it assumes every core has the same cache, and on
/// an Apple M-series part they do not; the caller picks a cluster with the
/// Selection combo and passes that cluster's caches, so each box describes
/// something that really exists rather than the first cluster the backend
/// happened to enumerate.
pub fn cache_slots(caches: &[CacheLevel]) -> Vec<CacheSlot> {
    CACHE_SLOTS
        .iter()
        .map(|&(level, kind)| {
            let found: Vec<&CacheLevel> = caches
                .iter()
                .filter(|c| c.level == level && kind.is_none_or(|k| c.kind == k))
                .collect();
            let (size, ways) = if found.is_empty() {
                (Err(absent_reason(level, !caches.is_empty())), None)
            } else {
                let size = found
                    .iter()
                    .map(|c| {
                        if kind.is_none() && c.kind != CacheKind::Unified {
                            // A level that is split by kind must say so, or two
                            // rows would claim to be the same cache.
                            format!("{} {}", c.kind.label(), cache_size(c))
                        } else {
                            cache_size(c)
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(JOIN);
                // The associativity box describes one cache; where a slot holds
                // several it is left empty rather than showing one of them.
                let ways = match found.as_slice() {
                    [one] => one.ways.map(|w| format!("{w}-way")),
                    _ => None,
                };
                (Ok(size), ways)
            };
            CacheSlot {
                label: slot_label(level, kind),
                size,
                ways,
                detail: found
                    .iter()
                    .map(|c| cache_detail(c))
                    .collect::<Vec<_>>()
                    .join(JOIN),
            }
        })
        .collect()
}

/// Why a cache slot has no value.
///
/// "The source listed no cache at this level" and "this part has no cache at
/// this level" are different claims, and only the second is
/// [`Missing::NotApplicable`]. Enumeration that produced nothing at all settles
/// neither, so it is `NotReported` — an aarch64 host with no dedicated backend
/// fills no caches by construction, and an em dash there would assert a core
/// with no L2. L1 stays `NotReported` whatever happened: no part that runs this
/// program lacks an L1, so an absent L1 row is always a gap in the source.
fn absent_reason(level: u8, enumerated: bool) -> Missing {
    if enumerated && level >= 2 {
        Missing::NotApplicable
    } else {
        Missing::NotReported
    }
}

/// The instruction list as one value, in the order the backend reported it.
pub fn instruction_text(list: &[String]) -> String {
    list.join(", ")
}

// ------------------------------------------------------------ the selection

/// What CPU-Z's Selection combo offers.
///
/// CPU-Z uses it to choose which processor it is describing, which on a
/// multi-socket board is the only honest way to show one set of boxes. This
/// part has one socket and two kinds of core, which is the same problem: the
/// combo picks the core cluster, and the Clocks and Cache boxes follow it.
/// With one cluster it behaves as CPU-Z's does with one socket.
pub fn selection_options(r: &SystemReport) -> Vec<String> {
    if r.topology.clusters.len() > 1 {
        r.topology.clusters.iter().map(|c| c.name.clone()).collect()
    } else {
        vec!["Processor #1".to_string()]
    }
}

/// Whether the selected cluster has a cache list of its own.
///
/// When it does not, the boxes fall back to the package list — which on a
/// heterogeneous part is the union of every cluster's caches. The scope note
/// has to know, or it will name one cluster over numbers describing them all.
pub fn selected_caches_are_the_cluster_s(r: &SystemReport, sel: usize) -> bool {
    r.topology.clusters.len() > 1
        && r.topology
            .clusters
            .get(sel)
            .is_some_and(|c| !c.caches.is_empty())
}

/// The caches the Cache boxes should describe for the current selection.
pub fn selected_caches(r: &SystemReport, sel: usize) -> &[CacheLevel] {
    if selected_caches_are_the_cluster_s(r, sel) {
        // Checked above, so the cluster and its non-empty list both exist.
        &r.topology.clusters[sel].caches
    } else {
        &r.caches
    }
}

/// The clock the Core Speed box should show for the current selection.
///
/// A cluster's own entry in `per_cluster_mhz` carries its own provenance, and
/// on this host the efficiency cluster's is an error rather than a number — so
/// selecting it has to produce that error, not the package figure standing in
/// for it.
pub fn selected_clock(r: &SystemReport, sel: usize) -> Field<f64> {
    if r.topology.clusters.len() > 1 {
        if let Some(name) = r.topology.clusters.get(sel).map(|c| &c.name) {
            if let Some((_, f)) = r.clocks.per_cluster_mhz.iter().find(|(n, _)| n == name) {
                return f.clone();
            }
        }
    }
    r.clocks.core_mhz.clone()
}

/// What the Selection combo's hover says: that it picks a core cluster rather
/// than a socket, and what the boxes below it therefore describe.
pub fn selection_note(r: &SystemReport, sel: usize) -> String {
    if r.topology.clusters.len() <= 1 {
        return "This package has one kind of core, so there is one thing to describe.".to_string();
    }
    let mut s = String::from(
        "This package has more than one kind of core. The Clocks and Cache boxes describe the \
         cluster selected here; Cores and Threads are the package's totals.",
    );
    if let Some(c) = r.topology.clusters.get(sel) {
        s.push_str(&format!("\n\n{}: {}", c.name, cluster_summary(c)));
        if let Some(ceiling) = cluster_ceiling(c, &r.clocks.per_cluster_mhz) {
            s.push_str(&format!("\nCeiling: {ceiling} \u{2014} {CEILING_HELP}"));
        }
    }
    s
}

/// The cluster breakdown, for the hover on a package-wide core count.
pub fn cores_note(r: &SystemReport) -> String {
    if r.topology.clusters.is_empty() {
        return String::new();
    }
    let parts: Vec<String> = r
        .topology
        .clusters
        .iter()
        .map(|c| format!("{}: {}", c.name, cluster_summary(c)))
        .collect();
    format!(
        "The package total. Not every core is alike here:\n{}",
        parts.join("\n")
    )
}

/// The clock figures the recovered Clocks group has no box for.
///
/// CPU-Z's template declares four rows — Core Speed, Multiplier, Bus Speed,
/// Rated FSB — and the model carries a base and a maximum as well. Adding rows
/// would stop the group being CPU-Z's; dropping the figures would lose two real
/// readings, so they hang off the box they belong to with their provenance
/// intact.
pub fn clock_note(r: &SystemReport) -> String {
    format!(
        "Base clock: {}\nMax clock: {}",
        r.clocks.base_mhz.map(|m| fmt_mhz(*m)).display_with_source(),
        r.clocks.max_mhz.map(|m| fmt_mhz(*m)).display_with_source(),
    )
}

/// The instruction list for a hover, broken into lines.
///
/// The box on the CPU tab holds two rows and this host reports nineteen
/// extensions, so the box ellipsises and the hover is where the whole list
/// lives. One long line would make a tooltip as wide as the screen.
pub fn instruction_tip(list: &[String]) -> String {
    const PER_LINE: usize = 6;
    let lines: Vec<String> = list
        .chunks(PER_LINE)
        .map(|chunk| chunk.join(", "))
        .collect();
    format!(
        "{} extension{} reported:\n{}",
        list.len(),
        if list.len() == 1 { "" } else { "s" },
        lines.join(",\n")
    )
}

/// Cache geometry carries no [`Source`] in the model, so no box may imply one.
pub const CACHE_SOURCE_NOTE: &str = "Cache geometry is recorded without a source of its own, so \
                                     these boxes carry no provenance: it is whatever the \
                                     platform's cache descriptors reported at detection time.";

/// What the Clocks and Cache boxes are describing, for their hovers.
///
/// On a part with one kind of core this is the whole package and saying so is
/// almost redundant. On a part with several it is the single most important
/// thing about those boxes, because CPU-Z's template has one set of them and
/// the machine has more than one answer.
pub fn cache_scope_note(r: &SystemReport, sel: usize) -> String {
    if !selected_caches_are_the_cluster_s(r, sel) {
        return if r.topology.clusters.len() > 1 {
            // The fallback list is the package's, which on a heterogeneous part
            // covers every cluster. Naming the selected one would be false.
            "No cache sizes were reported for the selected cluster, so these describe the \
             package as a whole and may cover more than one kind of core."
                .to_string()
        } else {
            "Every core in this package is alike, so these describe all of them.".to_string()
        };
    }
    let c = &r.topology.clusters[sel];
    format!(
        "Describes the {} cluster ({}), chosen with the Selection combo below. The other \
         clusters have their own clock and their own cache sizes.",
        c.name,
        cluster_summary(c)
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_cluster_without_its_own_caches_is_not_named_over_the_package_list() {
        use super::*;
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
                caches: Vec::new(),
            },
        ];
        assert!(selected_caches_are_the_cluster_s(&r, 0));
        assert!(cache_scope_note(&r, 0).contains("P cluster"));
        // Cluster 1 has no caches of its own, so the boxes show the package
        // union and the note must not claim they are the E cluster's.
        assert!(!selected_caches_are_the_cluster_s(&r, 1));
        assert_eq!(selected_caches(&r, 1).len(), 2);
        let note = cache_scope_note(&r, 1);
        assert!(
            !note.contains("E cluster"),
            "note named a cluster it does not describe: {note}"
        );
        assert!(note.contains("package"));
    }

    use super::*;
    use xcpuz_core::model::Topology;

    fn cache(level: u8, kind: CacheKind, size: u64) -> CacheLevel {
        CacheLevel {
            level,
            kind,
            size_bytes: size,
            instances: 1,
            ways: None,
            line_bytes: None,
            sets: None,
            shared_by: None,
        }
    }

    fn with_instances(mut c: CacheLevel, n: u32) -> CacheLevel {
        c.instances = n;
        c
    }

    fn cluster(name: &str, cores: u32, caches: Vec<CacheLevel>) -> CoreCluster {
        CoreCluster {
            name: name.into(),
            physical_cores: Some(cores),
            logical_cores: cores,
            max_mhz: None,
            caches,
        }
    }

    /// The live shape of this project's reference hybrid part.
    fn hybrid_report() -> SystemReport {
        let mut r = SystemReport::default();
        let super_caches = vec![
            with_instances(cache(1, CacheKind::Instruction, 192 * 1024), 4),
            with_instances(cache(1, CacheKind::Data, 128 * 1024), 4),
            cache(2, CacheKind::Unified, 16 * 1024 * 1024),
        ];
        let eff_caches = vec![
            with_instances(cache(1, CacheKind::Instruction, 128 * 1024), 6),
            with_instances(cache(1, CacheKind::Data, 64 * 1024), 6),
            cache(2, CacheKind::Unified, 6 * 1024 * 1024),
        ];
        r.caches = super_caches
            .iter()
            .chain(eff_caches.iter())
            .cloned()
            .collect();
        r.topology.clusters = vec![
            cluster("Super", 4, super_caches),
            cluster("Efficiency", 6, eff_caches),
        ];
        r.topology.physical_cores = Field::os(10);
        r.topology.logical_cores = Field::os(10);
        r.clocks.core_mhz = Field::measured(4368.5);
        r.clocks.per_cluster_mhz = vec![
            ("Super".to_string(), Field::measured(4368.5)),
            (
                "Efficiency".to_string(),
                Field::Unknown(Missing::Error("QoS steering did not hold".into())),
            ),
        ];
        r
    }

    #[test]
    fn cache_labels_follow_cpuz() {
        assert_eq!(cache_label(&cache(1, CacheKind::Data, 0)), "L1 Data");
        assert_eq!(
            cache_label(&cache(1, CacheKind::Instruction, 0)),
            "L1 Inst."
        );
        assert_eq!(cache_label(&cache(2, CacheKind::Unified, 0)), "Level 2");
        assert_eq!(cache_label(&cache(3, CacheKind::Unified, 0)), "Level 3");
        // An L2 that is split per kind keeps the kind visible rather than
        // colliding with another L2 row.
        assert_eq!(cache_label(&cache(2, CacheKind::Data, 0)), "L2 D");
        assert_eq!(cache_label(&cache(1, CacheKind::Trace, 0)), "L1 trace");
    }

    #[test]
    fn cache_detail_omits_what_was_not_reported() {
        let mut c = with_instances(cache(1, CacheKind::Data, 128 * 1024), 8);
        assert_eq!(cache_detail(&c), "8 x 128 KB");

        c.ways = Some(8);
        c.line_bytes = Some(64);
        c.sets = Some(256);
        c.shared_by = Some(1);
        assert_eq!(
            cache_detail(&c),
            "8 x 128 KB, 8-way, 64-byte lines, 256 sets, shared by 1 logical processor"
        );

        c.instances = 1;
        c.shared_by = Some(2);
        assert_eq!(
            cache_detail(&c),
            "128 KB, 8-way, 64-byte lines, 256 sets, shared by 2 logical processors"
        );
    }

    #[test]
    fn cache_cells_leave_unreported_columns_empty() {
        let mut c = with_instances(cache(1, CacheKind::Data, 128 * 1024), 4);
        let cells = cache_cells(&c);
        assert_eq!(cells.size, "4 x 128 KB");
        // macOS reports no associativity at all; a "0-way" or a blank that looks
        // like a value would both be inventions.
        assert_eq!(cells.ways, None);
        assert_eq!(cells.line, None);
        assert_eq!(cells.shared, None);

        c.ways = Some(8);
        c.line_bytes = Some(64);
        c.shared_by = Some(2);
        let cells = cache_cells(&c);
        assert_eq!(cells.ways.as_deref(), Some("8-way"));
        assert_eq!(cells.line.as_deref(), Some("64 B"));
        assert_eq!(cells.shared.as_deref(), Some("2"));
    }

    #[test]
    fn cluster_summary_hides_threads_when_there_is_no_smt() {
        let mut c = cluster("Performance", 4, vec![]);
        assert_eq!(cluster_summary(&c), "4 cores");

        c.logical_cores = 8;
        assert_eq!(cluster_summary(&c), "4 cores / 8 threads");
    }

    #[test]
    fn cluster_summary_leaves_frequency_to_the_field_that_has_a_source() {
        let mut c = cluster("Performance", 4, vec![]);
        c.max_mhz = Some(4056.0);
        // The figure has no provenance of its own, so it must not reach a row
        // that cannot show any.
        assert_eq!(cluster_summary(&c), "4 cores");
    }

    #[test]
    fn a_measured_cluster_clock_is_never_shown_as_a_ceiling() {
        let mut c = cluster("Super", 4, vec![]);
        c.max_mhz = Some(4491.0);

        // Apple Silicon: the "maximum" is a sample of the same timing loop as
        // the current clock, which the Clocks group already shows as measured.
        let measured = vec![("Super".to_string(), Field::measured(4491.0))];
        assert_eq!(cluster_ceiling(&c, &measured), None);

        // Linux: the current clock comes from the cpufreq driver, so the
        // backend had a real ceiling to read.
        let from_os = vec![("Super".to_string(), Field::os(2400.0))];
        assert_eq!(
            cluster_ceiling(&c, &from_os),
            Some("4491.0 MHz".to_string())
        );

        // No reading for this cluster, or one that failed: nothing establishes
        // what kind of figure `max_mhz` is.
        let failed = vec![(
            "Super".to_string(),
            Field::<f64>::Unknown(Missing::Error("QoS steering did not hold".into())),
        )];
        assert_eq!(cluster_ceiling(&c, &failed), None);
        assert_eq!(cluster_ceiling(&c, &[]), None);

        c.max_mhz = None;
        assert_eq!(cluster_ceiling(&c, &from_os), None);
    }

    #[test]
    fn caches_stay_flat_without_per_cluster_caches() {
        // Clusters alone are not enough: they must carry their own caches for
        // attribution to add anything.
        let r = SystemReport {
            caches: vec![cache(1, CacheKind::Data, 65536)],
            topology: Topology {
                clusters: vec![cluster("Performance", 4, vec![])],
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(cache_view(&r), CacheView::Flat(&r.caches));
    }

    #[test]
    fn per_cluster_caches_are_grouped_by_cluster() {
        let r = hybrid_report();
        match cache_view(&r) {
            CacheView::ByCluster { clusters, shared } => {
                assert_eq!(clusters.len(), 2);
                assert_eq!(clusters[0].0, "Super");
                assert_eq!(clusters[1].0, "Efficiency");
                assert!(shared.is_empty(), "every cache belongs to a cluster here");
            }
            CacheView::Flat(_) => panic!("a part with per-cluster caches must be grouped"),
        }
    }

    #[test]
    fn a_cache_no_cluster_claims_stays_reachable() {
        // The hybrid x86 shape: L1/L2 are per core type, L3 is the package's and
        // appears in no cluster's list.
        let mut r = SystemReport::default();
        let l3 = cache(3, CacheKind::Unified, 32 * 1024 * 1024);
        r.caches = vec![
            cache(2, CacheKind::Unified, 2 * 1024 * 1024),
            cache(2, CacheKind::Unified, 4 * 1024 * 1024),
            l3.clone(),
        ];
        r.topology.clusters = vec![
            cluster(
                "P-cores",
                8,
                vec![cache(2, CacheKind::Unified, 2 * 1024 * 1024)],
            ),
            cluster(
                "E-cores",
                16,
                vec![cache(2, CacheKind::Unified, 4 * 1024 * 1024)],
            ),
        ];
        match cache_view(&r) {
            CacheView::ByCluster { shared, .. } => assert_eq!(shared, vec![&l3]),
            CacheView::Flat(_) => panic!("per-cluster caches must be grouped"),
        }
    }

    #[test]
    fn the_cache_boxes_describe_the_selected_cluster_only() {
        let r = hybrid_report();
        let slots = cache_slots(selected_caches(&r, 0));
        assert_eq!(slots[0].label, "L1 Data");
        assert_eq!(slots[0].size, Ok("4 x 128 KB".to_string()));
        assert_eq!(slots[1].size, Ok("4 x 192 KB".to_string()));
        assert_eq!(slots[2].size, Ok("16 MB".to_string()));
        // Neither cluster has an L3 and enumeration did run, so there is none.
        assert_eq!(slots[3].size, Err(Missing::NotApplicable));

        let slots = cache_slots(selected_caches(&r, 1));
        assert_eq!(slots[0].size, Ok("6 x 64 KB".to_string()));
        assert_eq!(slots[1].size, Ok("6 x 128 KB".to_string()));
        assert_eq!(slots[2].size, Ok("6 MB".to_string()));
    }

    #[test]
    fn an_unenumerated_level_is_not_reported_rather_than_absent() {
        // An aarch64 host with no dedicated backend: nothing filled `caches`.
        for slot in cache_slots(&[]) {
            assert_eq!(slot.size, Err(Missing::NotReported), "{}", slot.label);
        }

        // Enumeration that did run and found no L3 is a different claim.
        let caches = vec![
            cache(1, CacheKind::Data, 32 * 1024),
            cache(2, CacheKind::Unified, 1024 * 1024),
        ];
        let slots = cache_slots(&caches);
        assert_eq!(slots[3].size, Err(Missing::NotApplicable));
        // An L1 the source did not list is a gap in the source: no part that
        // runs this program has no L1 instruction cache.
        assert_eq!(slots[1].size, Err(Missing::NotReported));
    }

    #[test]
    fn a_split_level_keeps_its_kind_instead_of_reading_as_absent() {
        let caches = vec![
            with_instances(cache(2, CacheKind::Data, 512 * 1024), 2),
            with_instances(cache(2, CacheKind::Instruction, 256 * 1024), 2),
        ];
        let slots = cache_slots(&caches);
        assert_eq!(slots[2].size, Ok("D 2 x 512 KB + I 2 x 256 KB".to_string()));
        // Two caches in one slot, so the associativity box describes neither.
        assert_eq!(slots[2].ways, None);
    }

    #[test]
    fn associativity_sits_in_its_own_box() {
        let mut c = cache(2, CacheKind::Unified, 1024 * 1024);
        c.ways = Some(16);
        let slots = cache_slots(&[c]);
        assert_eq!(slots[2].size, Ok("1 MB".to_string()));
        assert_eq!(slots[2].ways.as_deref(), Some("16-way"));
    }

    #[test]
    fn the_selection_combo_offers_clusters_only_when_there_are_several() {
        let r = hybrid_report();
        assert_eq!(selection_options(&r), vec!["Super", "Efficiency"]);

        let mut one = SystemReport::default();
        assert_eq!(selection_options(&one), vec!["Processor #1"]);
        one.topology.clusters = vec![cluster("Performance", 8, vec![])];
        assert_eq!(selection_options(&one), vec!["Processor #1"]);
    }

    #[test]
    fn selecting_a_cluster_selects_its_clock_with_its_own_provenance() {
        let r = hybrid_report();
        assert_eq!(selected_clock(&r, 0), Field::measured(4368.5));
        // The efficiency cluster's reading failed on this host. Falling back to
        // the package figure would put the performance cores' clock under the
        // efficiency cluster's name.
        let eff = selected_clock(&r, 1);
        assert!(!eff.is_known());
        assert!(eff.display().contains("QoS steering"));
    }

    #[test]
    fn a_homogeneous_part_shows_the_package_clock_and_caches() {
        let mut r = SystemReport {
            caches: vec![cache(2, CacheKind::Unified, 1024 * 1024)],
            ..Default::default()
        };
        r.clocks.core_mhz = Field::hw(3600.0);
        assert_eq!(selected_clock(&r, 0), Field::hw(3600.0));
        assert_eq!(selected_caches(&r, 0), r.caches.as_slice());
        // An out-of-range selection must not panic or silently show cluster 0.
        assert_eq!(selected_clock(&r, 7), Field::hw(3600.0));
        assert_eq!(selected_caches(&r, 7), r.caches.as_slice());
    }

    #[test]
    fn a_cluster_with_no_caches_of_its_own_falls_back_to_the_package_list() {
        let mut r = hybrid_report();
        r.topology.clusters[1].caches.clear();
        assert_eq!(selected_caches(&r, 1), r.caches.as_slice());
    }

    #[test]
    fn the_core_count_hover_names_every_cluster() {
        let note = cores_note(&hybrid_report());
        assert!(note.contains("Super: 4 cores"));
        assert!(note.contains("Efficiency: 6 cores"));
        // A homogeneous part has nothing to break down.
        assert_eq!(cores_note(&SystemReport::default()), "");
    }

    #[test]
    fn the_clock_hover_carries_the_figures_the_template_has_no_box_for() {
        let mut r = hybrid_report();
        r.clocks.max_mhz = Field::measured(4368.5);
        let note = clock_note(&r);
        assert!(note.contains("Max clock: 4368.5 MHz  [measured]"));
        // Absent is absent, with its reason, not an empty line.
        assert!(note.contains("Base clock: \u{2014} (not reported)"));
    }

    #[test]
    fn the_selection_hover_explains_what_the_boxes_below_it_describe() {
        let r = hybrid_report();
        let note = selection_note(&r, 1);
        assert!(note.contains("more than one kind of core"));
        assert!(note.contains("Efficiency: 6 cores"));
        assert!(selection_note(&SystemReport::default(), 0).contains("one kind of core"));
    }

    #[test]
    fn the_cache_hover_keeps_the_geometry_the_box_has_no_room_for() {
        let mut c = cache(2, CacheKind::Unified, 16 * 1024 * 1024);
        c.ways = Some(16);
        c.line_bytes = Some(128);
        let slots = cache_slots(&[c]);
        assert_eq!(slots[2].size, Ok("16 MB".to_string()));
        assert_eq!(slots[2].detail, "16 MB, 16-way, 128-byte lines");
    }

    #[test]
    fn the_scope_note_names_the_cluster_the_boxes_describe() {
        let r = hybrid_report();
        assert!(cache_scope_note(&r, 0).contains("Super cluster (4 cores)"));
        assert!(cache_scope_note(&r, 1).contains("Efficiency cluster (6 cores)"));
        // One kind of core: nothing to attribute.
        assert!(cache_scope_note(&SystemReport::default(), 0).contains("alike"));
    }

    #[test]
    fn the_instruction_hover_breaks_the_list_into_lines() {
        let list: Vec<String> = ["NEON", "FP16", "BF16", "AES", "SHA1", "SHA2", "SHA3"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let tip = instruction_tip(&list);
        assert!(tip.starts_with("7 extensions reported:"));
        assert!(tip.contains("NEON, FP16, BF16, AES, SHA1, SHA2,\nSHA3"));
        assert!(instruction_tip(&["NEON".to_string()]).starts_with("1 extension reported:"));
    }

    #[test]
    fn instruction_text_is_one_line_per_report_order() {
        assert_eq!(instruction_text(&[]), "");
        assert_eq!(
            instruction_text(&["NEON".to_string(), "CRC32".to_string()]),
            "NEON, CRC32"
        );
    }
}
