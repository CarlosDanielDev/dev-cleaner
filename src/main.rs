use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Instant, SystemTime};

#[macro_use]
mod out;

mod history;
mod progress;

use clap::Parser;
use dev_cleaner::bytes::human;
use dev_cleaner::candidates::from_scan;
use dev_cleaner::classify::{Activity, CacheEntry, ProjectIndex, artifact_for, probe_caches};
use dev_cleaner::cli::{Cli, Command, PurgeAction, purge_action};
use dev_cleaner::config::Config;
use dev_cleaner::duplicates;
use dev_cleaner::purge::{
    TrashRemover, execute_and_record, free_bytes, manifest_dir, write_manifest,
};
use dev_cleaner::safety::Guards;
use dev_cleaner::safety::Plan;
use dev_cleaner::scan::{FileMeta, Progress, Usage, Walker};
use dev_cleaner::shared_store::{self, Estimate, Exclusion, Reason};
use dev_cleaner::store::{db_path, record_purge_run, snapshot};

fn main() -> ExitCode {
    match Cli::parse().command {
        Command::Scan { roots } => scan(roots),
        Command::Tui { roots } => tui(roots),
        Command::Duplicates { roots } => duplicates(roots),
        Command::SharedStore { roots } => shared_store(roots),
        Command::Purge { execute, confirm } => match purge_action(execute, confirm) {
            Ok(action) => purge(action),
            Err(refusal) => {
                warnln!("{refusal}");
                ExitCode::FAILURE
            }
        },
    }
}

fn scan(roots: Vec<PathBuf>) -> ExitCode {
    let cfg = match Config::load(&config_path()) {
        Ok(cfg) => cfg,
        Err(err) => {
            warnln!("config is not valid TOML: {err}");
            return ExitCode::FAILURE;
        }
    };

    let roots = resolve_roots(&cfg, roots);

    let started = SystemTime::now();
    let counting = Arc::new(Progress::default());
    let result = progress::show(&counting, roots.len(), || {
        Walker::new(&roots).walk_with(&counting)
    });
    let elapsed = started.elapsed().unwrap_or_default();
    let t0 = std::time::Instant::now(); macro_rules! lap { ($n:expr) => { eprintln!("TIMING {:>14} {:.2}s", $n, t0.elapsed().as_secs_f64()); } }
    lap!("walk-done");
    // The denylist is the outermost boundary: entries inside it never reach any
    // later stage, so they cannot be counted, ranked, or offered.
    let denier = cfg.denier(&roots);
    let (denied, kept): (Vec<_>, Vec<_>) = result
        .files
        .into_iter()
        .partition(|f| denier.is_denied(&f.path));

    lap!("partition");
    let usage = Usage::of(&kept);
    lap!("usage");
    let projects = ProjectIndex::from_files(&kept);
    lap!("index");
    let now = SystemTime::now();
    let guards = Guards::new(roots.clone(), cfg.denylist.clone());
    let caches: Vec<(CacheEntry, Usage)> = probe_caches(&home(), &cfg.caches)
        .into_iter()
        .map(|c| {
            let usage = c.usage();
            (c, usage)
        })
        .collect();

    lap!("caches");
    outln!(
        "{}",
        progress::finished(projects.len(), usage.files, elapsed)
    );
    outln!("  projects       {}", projects.len());
    outln!("  entries        {}", usage.files);
    outln!("  inodes         {}", usage.inodes);
    outln!("  actual/unique  {:.2} GB", gb(usage.bytes_unique));
    if !denied.is_empty() {
        outln!("  denylisted     {} path(s) excluded", denied.len());
    }
    if !result.errors.is_empty() {
        outln!("  unreadable     {} path(s)", result.errors.len());
    }

    report_activity(&projects, &kept, now, &guards);
    lap!("activity");
    report_artifacts(&kept);
    lap!("artifacts");
    report_caches(&caches);
    let snap = snapshot(started, &roots, &kept, &projects, &guards, &caches);
    lap!("snapshot");
    history::remember(&snap);
    lap!("remember");
    ExitCode::SUCCESS
}

/// Which roots a command works on.
///
/// Arguments win; otherwise the configured set, with a configured root that is
/// not on disk reported rather than skipped, so a typo in the config does not
/// look like a clean scan. Shared by `scan` and `tui` because a root set that
/// differs between them would make the two report on different disks.
fn resolve_roots(cfg: &Config, roots: Vec<PathBuf>) -> Vec<PathBuf> {
    if !roots.is_empty() {
        return roots;
    }
    for missing in cfg.missing_roots() {
        warnln!("configured root does not exist: {}", missing.display());
    }
    cfg.roots.clone()
}

fn tui(roots: Vec<PathBuf>) -> ExitCode {
    let cfg = match Config::load(&config_path()) {
        Ok(cfg) => cfg,
        Err(err) => {
            warnln!("config is not valid TOML: {err}");
            return ExitCode::FAILURE;
        }
    };
    let roots = resolve_roots(&cfg, roots);

    // The walk costs what `scan` costs, a few seconds on a corpus of a few
    // hundred projects, so a line counts while it runs and the final one ends
    // with a newline. A walk that outlasts a short wait on a big enough
    // terminal gets the whole logo over that line, in the alternate screen the
    // interface uses next, which covers the line while it is up and uncovers
    // it on the way out, where it belongs. Ctrl-C ends the run either way.
    let started = Instant::now();
    let counting = Arc::new(Progress::default());
    let screens = progress::show_with_logo(&counting, roots.len(), || {
        dev_cleaner::tui::collect_with(&roots, &cfg, &home(), &db_path(), &counting)
    });
    outln!(
        "{}",
        progress::finished(
            screens.projects.rows().len(),
            counting.entries.load(Ordering::Relaxed),
            started.elapsed()
        )
    );

    // Leaving a result scans the same roots again: the purge just made the
    // numbers on every old screen false.
    let again = |progress: &Arc<Progress>| {
        dev_cleaner::tui::collect_with(&roots, &cfg, &home(), &db_path(), progress)
    };
    match dev_cleaner::tui::run(screens, again) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            warnln!("the interface could not start: {err}");
            ExitCode::FAILURE
        }
    }
}

/// Report the same package at the same version installed into several projects.
///
/// Deliberately its own command rather than a section of `scan`. These bytes
/// are already inside the `node_modules` that `scan` counts as reclaimable, so
/// printing them next to that total would read as space that could be added to
/// it. Some of them are estimated, and an estimate must never share a screen
/// with a measured reclaimable total.
fn duplicates(roots: Vec<PathBuf>) -> ExitCode {
    let cfg = match Config::load(&config_path()) {
        Ok(cfg) => cfg,
        Err(err) => {
            warnln!("config is not valid TOML: {err}");
            return ExitCode::FAILURE;
        }
    };
    let roots = resolve_roots(&cfg, roots);

    let files: Vec<FileMeta> = Walker::new(&roots)
        .walk()
        .files
        .into_iter()
        .filter(|f| !cfg.is_denied(&f.path))
        .collect();

    let report = duplicates::report(&files);

    // Named, one per line. A project whose lockfile would not parse is missing
    // from every count below, and silence there reads as "nothing was found".
    for warning in &report.warnings {
        warnln!("lockfile skipped, this project is not in the report: {warning}");
    }

    outln!(
        "{} project(s) with a readable lockfile, {} distinct package version(s)",
        report.projects,
        report.packages
    );

    if report.rows.is_empty() {
        outln!("No package at one version is installed in more than one project.");
        report_omitted(&report);
        return ExitCode::SUCCESS;
    }

    outln!("\nduplicated across projects");
    for d in report.rows.iter().take(25) {
        let label = format!("{}@{}", d.name, d.version);
        if d.estimated {
            outln!(
                "  {:<44} {:>3} copies  ~{:>10}   estimated, {} of {} measured",
                label,
                d.projects,
                human(d.bytes),
                d.measured,
                d.projects
            );
        } else {
            outln!(
                "  {:<44} {:>3} copies   {:>10}",
                label,
                d.projects,
                human(d.bytes)
            );
        }
    }
    if report.rows.len() > 25 {
        outln!("  ... and {} more", report.rows.len() - 25);
    }

    // Two lines, never one. A measured total and an inferred one added together
    // would present the inference as though the disk had confirmed it.
    let measured = report.rows.iter().filter(|d| !d.estimated).count();
    let estimated = report.rows.len() - measured;
    outln!(
        "\n  {:<44} {:>3} rows     {:>10}",
        "measured on disk",
        measured,
        human(report.measured_bytes())
    );
    if estimated > 0 {
        outln!(
            "  {:<44} {:>3} rows    ~{:>10}",
            "estimated, at least one copy never measured",
            estimated,
            human(report.estimated_bytes())
        );
    }

    report_omitted(&report);
    outln!(
        "\nThese bytes are already inside the artifact directories `dev-cleaner scan`\n\
         counts as reclaimable. They are not additional space, and nothing here is\n\
         offered for deletion."
    );
    ExitCode::SUCCESS
}

/// Account for every shared package that produced no row, rather than letting
/// those packages read as weighing nothing.
fn report_omitted(report: &duplicates::Report) {
    if report.shared == 0 {
        return;
    }
    outln!(
        "\n{} package version(s) are named by two or more projects.",
        report.shared
    );
    if report.already_shared() > 0 {
        outln!(
            "  {:>6} were measured and duplicate nothing: every copy is the same inode,\n\
             \x20        already hardlinked into a shared store.",
            report.already_shared()
        );
    }
    if report.unmeasurable() > 0 {
        outln!(
            "  {:>6} had fewer than two copies inside the scanned roots and are omitted\n\
             \x20        rather than estimated. Either the projects never installed, or the\n\
             \x20        toolchain installs into a store outside the project, as cargo,\n\
             \x20        poetry and bundler do, where the copies are already shared.",
            report.unmeasurable()
        );
    }
}

/// Estimate what a shared, content-addressed store would recover.
///
/// Its own command for the same reason `duplicates` is, only more so. Every
/// figure below is predicted rather than measured, and this project has already
/// shipped a prediction in a result's units once: the first end-to-end purge
/// claimed a 97% shortfall and blamed hardlinks for space the Trash was still
/// holding. Printing this beside `scan`'s reclaimable total would invite the
/// same reading, so it is never printed there.
fn shared_store(roots: Vec<PathBuf>) -> ExitCode {
    let cfg = match Config::load(&config_path()) {
        Ok(cfg) => cfg,
        Err(err) => {
            warnln!("config is not valid TOML: {err}");
            return ExitCode::FAILURE;
        }
    };
    let roots = resolve_roots(&cfg, roots);

    let files: Vec<FileMeta> = Walker::new(&roots)
        .walk()
        .files
        .into_iter()
        .filter(|f| !cfg.is_denied(&f.path))
        .collect();

    let est = shared_store::estimate(&files);

    // A project whose lockfile would not parse is missing from the packages
    // below, and silence there reads as "nothing was found". Its exclusion is
    // still sound: exclusion is decided by the file name, not by the parse.
    for warning in &est.duplicates.warnings {
        warnln!("lockfile skipped, its packages are not in the estimate: {warning}");
    }

    if est.projects() == 0 {
        outln!(
            "No scanned project installs by copying packages into itself, so there is\n\
             nothing a shared store could collapse."
        );
        report_exclusions(&est);
        return ExitCode::SUCCESS;
    }

    outln!(
        "-> migrate to pnpm store: est. {} recovered across {} projects",
        human(est.bytes()),
        est.projects()
    );
    // Two lines, never one. Adding an inferred figure to a measured one would
    // present the inference as though the disk had confirmed it.
    if est.inferred_bytes() > 0 {
        outln!(
            "   a further ~{} sits in packages where at least one copy could not be\n\
             \x20  measured, and is left out of the figure above",
            human(est.inferred_bytes())
        );
    }

    outln!(
        "\nThis is an estimate, not a measurement. Method: for each name@version held\n\
         by two or more of those {} projects, the blocks its copies occupy on disk\n\
         with each inode counted once, less the largest single copy, which the store\n\
         keeps. Copies that already share an inode are one set of blocks and count\n\
         for nothing. Sizes come from the disk; what a migration then does with them\n\
         has not been observed.",
        est.projects()
    );

    // The rows the figure is made of, so it can be checked rather than taken.
    // An estimate nobody can audit is just a number in a font.
    if !est.duplicates.rows.is_empty() {
        outln!("\nwhere the estimate comes from");
        for d in est.duplicates.rows.iter().take(10) {
            let label = format!("{}@{}", d.name, d.version);
            outln!(
                "  {:<44} {:>3} copies  ~{:>10}{}",
                label,
                d.projects,
                human(d.bytes),
                if d.estimated {
                    "   partly inferred"
                } else {
                    ""
                }
            );
        }
        if est.duplicates.rows.len() > 10 {
            outln!("  ... and {} more", est.duplicates.rows.len() - 10);
        }
        outln!(
            "  These do not add up to the figure above, and should not. npm hardlinks a\n\
             \x20 platform binary into the wrapper package that selects it, so esbuild and\n\
             \x20 @esbuild/darwin-arm64 are two rows over one inode. Each row is right on\n\
             \x20 its own; the figure above counts every inode once."
        );
    }

    outln!(
        "\nTo migrate a project, run this in it yourself. dev-cleaner never runs it:\n    {}",
        shared_store::MIGRATION_COMMAND
    );

    report_exclusions(&est);
    ExitCode::SUCCESS
}

/// Name every project that has a lockfile and took no part in the estimate.
///
/// Counted and named rather than dropped: a project missing from a total reads
/// as a project that contributes nothing, and "already in a store" and "we
/// could not tell" are not the same answer.
fn report_exclusions(est: &Estimate) {
    if est.excluded.is_empty() {
        return;
    }
    outln!("\nexcluded from the estimate");

    let mut stored: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut unmigratable: BTreeMap<String, usize> = BTreeMap::new();
    let mut migrating: Vec<&Exclusion> = Vec::new();

    for x in &est.excluded {
        match x.reason {
            Reason::AlreadyStored(store) => *stored.entry(store).or_default() += 1,
            Reason::Migrating => migrating.push(x),
            Reason::OutOfScope => *unmigratable.entry(x.lockfiles.join(", ")).or_default() += 1,
        }
    }

    for (store, count) in &stored {
        outln!(
            "  {count:>4}  already install through the {store} store. The migration this\n\
             \x20       estimate is describing has already happened there."
        );
    }
    for (lockfiles, count) in &unmigratable {
        outln!("  {count:>4}  have no migration to offer: {lockfiles}");
    }
    if !unmigratable.is_empty() {
        outln!(
            "        Cargo hardlinks into ~/.cargo by default; bundler and poetry install\n\
             \x20       outside the project to begin with. None of them copies packages into\n\
             \x20       the project, so a store has nothing left to collapse."
        );
    }
    if !migrating.is_empty() {
        outln!(
            "  {:>4}  hold a store's lockfile and a copying package manager's side by\n\
             \x20       side. Which one describes what is installed cannot be read off\n\
             \x20       the disk, so these are excluded rather than arbitrated:",
            migrating.len()
        );
        for x in &migrating {
            outln!(
                "          {}   {}",
                x.project.display(),
                x.lockfiles.join(" + ")
            );
        }
    }
}

/// Newest source file per project, used as activity evidence alongside git.
fn newest_source(files: &[FileMeta], index: &ProjectIndex) -> BTreeMap<PathBuf, SystemTime> {
    let mut newest: BTreeMap<PathBuf, SystemTime> = BTreeMap::new();
    for f in files {
        // Build output is regenerated constantly and says nothing about whether
        // a human has touched the project.
        if is_inside_artifact(&f.path) {
            continue;
        }
        if let Some(p) = index.owner_of(&f.path) {
            newest
                .entry(p.root.clone())
                .and_modify(|t| {
                    if f.mtime > *t {
                        *t = f.mtime
                    }
                })
                .or_insert(f.mtime);
        }
    }
    newest
}

fn report_activity(index: &ProjectIndex, files: &[FileMeta], now: SystemTime, guards: &Guards) {
    let newest = newest_source(files, index);
    let (mut active, mut dormant, mut dead) = (0, 0, 0);
    let mut dead_roots = Vec::new();

    for p in index.projects() {
        match Activity::of(&p.root, newest.get(&p.root).copied(), now) {
            Activity::Active => active += 1,
            Activity::Dormant => dormant += 1,
            Activity::Dead => {
                dead += 1;
                dead_roots.push(&p.root);
            }
        }
    }

    outln!("\nactivity");
    outln!("  active         {active}");
    outln!("  dormant        {dormant}");
    outln!("  dead           {dead}  (idle >180d, every commit on a remote)");

    // Being idle is not sufficient. Run the hard guards over the dead set so
    // the report shows what would actually survive to a plan, and why the rest
    // would not.
    let mut clear = 0;
    let mut blocked: BTreeMap<&str, usize> = BTreeMap::new();
    for root in &dead_roots {
        match guards.check(root) {
            Ok(()) => clear += 1,
            Err(reason) => *blocked.entry(reason.explain()).or_default() += 1,
        }
    }
    outln!("      {clear} of {dead} clear every guard");
    for (why, n) in &blocked {
        outln!("      {n} blocked: {why}");
    }
}

fn report_artifacts(files: &[FileMeta]) {
    let mut by_kind: BTreeMap<&str, Vec<&FileMeta>> = BTreeMap::new();
    for f in files {
        if let Some(kind) = outermost_artifact(&f.path) {
            by_kind.entry(kind).or_default().push(f);
        }
    }
    if by_kind.is_empty() {
        return;
    }

    // Measured per kind rather than summed per file. Deleting every
    // `node_modules` frees the union of their inodes, and pnpm hardlinks one
    // blob into many of them; adding the paths up would offer those blocks
    // once per project.
    let mut rows: Vec<(&str, Usage)> = by_kind
        .into_iter()
        .map(|(kind, group)| (kind, Usage::of(group)))
        .collect();
    rows.sort_by_key(|(_, usage)| std::cmp::Reverse(usage.bytes_unique));

    outln!("\nbuild artifacts");
    for (kind, usage) in rows.iter().take(8) {
        let regen = artifact_for(kind).map(|k| k.regen).unwrap_or("");
        outln!(
            "  {:<14} {:>7.2} GB  {:>7} files   {}",
            kind,
            gb(usage.bytes_unique),
            usage.files,
            regen
        );
    }
    // Not the sum of the rows: an inode reachable from two kinds would be
    // counted in each of them.
    let total = Usage::of(
        files
            .iter()
            .filter(|f| outermost_artifact(&f.path).is_some()),
    );
    outln!(
        "  {:<14} {:>7.2} GB  reclaimable",
        "total",
        gb(total.bytes_unique)
    );
}

fn report_caches(found: &[(CacheEntry, Usage)]) {
    if found.is_empty() {
        return;
    }
    outln!("\nglobal caches");
    let mut total = 0;
    for (entry, usage) in found {
        let bytes = usage.bytes_unique;
        total += bytes;
        outln!(
            "  {:<22} {:>7.2} GB   {}",
            entry.kind.name,
            gb(bytes),
            entry.kind.cleanup.unwrap_or(entry.kind.regen)
        );
    }
    outln!("  {:<22} {:>7.2} GB   reclaimable", "total", gb(total));
}

fn is_inside_artifact(path: &Path) -> bool {
    outermost_artifact(path).is_some()
}

/// The shallowest artifact directory on this path, so nested build output is
/// attributed to the directory that would actually be deleted.
fn outermost_artifact(path: &Path) -> Option<&'static str> {
    path.components()
        .filter_map(|c| c.as_os_str().to_str())
        .find_map(|c| artifact_for(c).map(|k| k.dir_name))
}

fn home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/".into()))
}

fn config_path() -> PathBuf {
    home().join(".config/dev-cleaner/config.toml")
}

fn gb(bytes: u64) -> f64 {
    bytes as f64 / 1024.0 / 1024.0 / 1024.0
}

fn purge(action: PurgeAction) -> ExitCode {
    let cfg = match Config::load(&config_path()) {
        Ok(cfg) => cfg,
        Err(err) => {
            warnln!("config is not valid TOML: {err}");
            return ExitCode::FAILURE;
        }
    };
    let roots = cfg.roots.clone();
    let files: Vec<FileMeta> = Walker::new(&roots)
        .walk()
        .files
        .into_iter()
        .filter(|f| !cfg.is_denied(&f.path))
        .collect();

    let guards = Guards::new(roots.clone(), cfg.denylist.clone());
    let built = from_scan(&files, &guards);

    let mut draft = Plan::draft();
    for candidate in built.candidates {
        // add() refuses anything not provably recoverable. Nothing reaches a
        // plan on the strength of having been listed.
        if let Err(rejected) = draft.add(candidate) {
            warnln!("skipped {rejected}");
        }
    }
    let reviewed = draft.review();

    if reviewed.items().is_empty() {
        outln!("Nothing to reclaim.");
        if !built.rejected.is_empty() {
            outln!("\n{} candidate(s) were blocked:", built.rejected.len());
            for r in built.rejected.iter().take(10) {
                outln!("  {r}");
            }
        }
        return ExitCode::SUCCESS;
    }

    outln!(
        "Plan: {} item(s), {:.2} GB",
        reviewed.items().len(),
        gb(reviewed.total_bytes())
    );
    let mut items: Vec<_> = reviewed.items().iter().collect();
    items.sort_by_key(|c| std::cmp::Reverse(c.bytes));
    for c in items.iter().take(15) {
        outln!("  {:>8.2} GB  {}", gb(c.bytes), c.path.display());
    }
    if items.len() > 15 {
        outln!("  ... and {} more", items.len() - 15);
    }
    if !built.rejected.is_empty() {
        outln!("\nBlocked, not in the plan ({}):", built.rejected.len());
        for r in built.rejected.iter().take(10) {
            outln!("  {r}");
        }
    }

    let phrase = reviewed.confirmation_phrase();
    let PurgeAction::Execute { phrase: typed } = action else {
        outln!("\nThis was a dry run. Nothing has been touched.");
        outln!("To carry it out:\n  dev-cleaner purge --execute --confirm \"{phrase}\"");
        return ExitCode::SUCCESS;
    };

    let confirmed = match reviewed.confirm(&typed) {
        Ok(plan) => plan,
        Err(_) => {
            warnln!("\nThat phrase does not match this plan, so nothing was touched.");
            warnln!("Expected: {phrase}");
            warnln!(
                "The phrase describes the exact plan above; if the disk changed since \
                       your last dry run, run one again."
            );
            return ExitCode::FAILURE;
        }
    };

    let measure_at = roots.first().cloned().unwrap_or_else(|| PathBuf::from("/"));
    let before = free_bytes(&measure_at);

    // Each item is announced as it moves, and the record is rewritten after
    // every one, so a run cut short still has one on disk. The write below is
    // the same file again, with the free-space measurement added.
    let dir = manifest_dir();
    outln!();
    let mut manifest =
        execute_and_record(confirmed, &TrashRemover, &dir, &mut |line| outln!("{line}"));

    if let (Some(before), Some(after)) = (before, free_bytes(&measure_at)) {
        manifest.record_actual(after.saturating_sub(before));
    }

    let record = match write_manifest(&manifest, &dir) {
        Ok(path) => {
            outln!("\nRecord written to {}", path.display());
            Some(path)
        }
        Err(err) => {
            warnln!("\ncould not write the record: {err}");
            None
        }
    };
    // The interface writes the same row, so both read the same history.
    if let Err(err) = record_purge_run(&db_path(), &manifest, record.as_deref()) {
        warnln!("could not add this run to the history: {err}");
    }

    outln!("  moved to Trash {:.2} GB", gb(manifest.bytes_moved()));
    if manifest.freed_immediately {
        match manifest.bytes_actual {
            Some(actual) => outln!("  freed on disk  {:.2} GB", gb(actual)),
            None => outln!("  freed on disk  not measured"),
        }
        if let Some(gap) = manifest.shortfall() {
            outln!(
                "  note: the disk returned {:.0}% less than was moved, which usually means \
                 hardlinked content still referenced elsewhere",
                gap * 100.0
            );
        }
    } else {
        // Free space is deliberately not reported as reclaimed here. The Trash
        // is on the same disk, so it has not changed, and presenting it as a
        // result would be the tool taking credit for space the user does not
        // yet have.
        outln!(
            "  waiting in Trash {:.2} GB",
            gb(manifest.pending_in_trash())
        );
    }
    outln!("\nEverything went to the Trash and can be put back from Finder.");
    outln!("Free space has not changed yet; empty the Trash to reclaim it.");

    if manifest.is_complete() {
        ExitCode::SUCCESS
    } else {
        warnln!(
            "\n{} item(s) could not be moved; see the record.",
            manifest.failed().count()
        );
        ExitCode::FAILURE
    }
}
