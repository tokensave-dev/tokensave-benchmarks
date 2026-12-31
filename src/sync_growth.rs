//! How an index grows while a project is edited and synced, compared with a
//! fresh index of the same files. It starts no agent.
//!
//! The `edits` workload undoes every edit, so the project at each checkpoint
//! is the one that was first indexed and all growth is overhead. The `history`
//! workload replays the commits of the source repository.

mod database;
mod edit;

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use std::time::Instant;

use clap::Args;
use clap::ValueEnum;
use serde::Serialize;
use serde_json::json;
use serde_json::Value;

use crate::isolation::IsolatedEnv;
use crate::manifest::file_sha256;
use crate::manifest::HardwareInfo;
use crate::plugin_hooks::checked;
use crate::plugin_hooks::isolated;
use crate::process;
use crate::stats;
use crate::stdio_mcp::response_error;
use crate::stdio_mcp::StdioMcp;

use database::Footprint;
use database::GraphDifference;
use database::ObjectSize;
use edit::EditKind;

/// The only branch of the clones, so that every sync uses the same database.
const BRANCH: &str = "sync-growth";
const SYMBOLS: usize = 20;
/// Timed searches of each name, after one warm-up round.
const SEARCH_ROUNDS: usize = 5;
/// Files that the sync probe edits, the same at every checkpoint.
const PROBE_FILES: usize = 5;
/// Tables and indexes listed in the printed breakdown.
const LARGEST: usize = 10;
const SERVER_START_DEADLINE: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, Copy, ValueEnum, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Workload {
    /// Edits files and undoes each edit.
    Edits,
    /// Replays the last commits of the source repository.
    History,
}

#[derive(Debug, Args)]
pub struct SyncGrowthArgs {
    /// TokenSave binary to measure.
    #[arg(long = "external-bin")]
    external_bin: PathBuf,
    /// Git checkout to index. It is cloned and never changed.
    #[arg(long)]
    source: PathBuf,
    #[arg(long, value_enum, default_value = "edits")]
    workload: Workload,
    /// Number of edits with their undo, or of commits to replay.
    #[arg(long, default_value_t = 1000)]
    steps: usize,
    #[arg(long, default_value_t = 10)]
    checkpoints: usize,
    /// Extension of the files to edit, without the dot.
    #[arg(long = "extension")]
    extensions: Vec<String>,
    /// Chooses the edited files and the searched names.
    #[arg(long, default_value_t = 42)]
    seed: u64,
    /// File to write the full report to, after every checkpoint.
    #[arg(long)]
    json: Option<PathBuf>,
}

#[derive(Debug, Serialize)]
struct Checkpoint {
    step: usize,
    /// Syncs since the start, including those of the probes.
    syncs: usize,
    /// Syncs since the start that reported no changed file.
    unchanged_syncs: usize,
    /// Median time of the step syncs since the previous checkpoint. Each
    /// interval changes other files, so these do not show a trend.
    step_sync_ms: Option<f64>,
    /// Median time of syncs after the same edits at every checkpoint.
    probe_sync_ms: Option<f64>,
    synced: Footprint,
    fresh: Footprint,
    /// Database sizes after `VACUUM`.
    synced_vacuum_bytes: u64,
    fresh_vacuum_bytes: u64,
    difference: GraphDifference,
    /// Median time of a search on each index.
    search_ms_synced: Option<f64>,
    search_ms_fresh: Option<f64>,
}

/// What shrinks the index after the last step, and the same for a fresh index.
#[derive(Debug, Serialize)]
struct Reclaim {
    merge_and_vacuum_bytes: u64,
    fresh_merge_and_vacuum_bytes: u64,
    forced_sync: Footprint,
}

#[derive(Debug, Serialize)]
struct Report {
    schema: u32,
    /// What the measured binary says about its build.
    binary: Value,
    binary_sha256: Option<String>,
    hardware: HardwareInfo,
    source_commit: String,
    workload: Workload,
    steps: usize,
    seed: u64,
    extensions: Vec<String>,
    checkpoints: Vec<Checkpoint>,
    reclaim: Option<Reclaim>,
}

/// The steps after which to measure, ending with the last one.
fn checkpoints(steps: usize, count: usize) -> Vec<usize> {
    let count = count.clamp(1, steps.max(1));
    (1..=count).map(|index| steps * index / count).collect()
}

/// Files that a sync summary reports as added, modified or removed. The
/// released CLI and the benchmark runner word the summary differently.
fn sync_changes(output: &str) -> Option<u64> {
    if let Some((_, rest)) = output.split_once("Synced (+") {
        let (counts, _) = rest.split_once(')')?;
        return counts
            .split(' ')
            .map(|count| {
                count
                    .trim_start_matches(['+', '~', '-'])
                    .parse::<u64>()
                    .ok()
            })
            .sum();
    }
    let (_, rest) = output.split_once("sync done \u{2014} ")?;
    let mut parts = rest.split(", ");
    let mut total = 0;
    for label in ["added", "modified", "removed"] {
        let (count, found) = parts.next()?.split_once(' ')?;
        if !found.starts_with(label) {
            return None;
        }
        total += count.parse::<u64>().ok()?;
    }
    Some(total)
}

/// A sync that wrote to a branch database would leave the measured one as it was.
fn no_branch_databases(project: &Path) -> Result<(), String> {
    let branches = project.join(".tokensave/branches");
    let Ok(entries) = std::fs::read_dir(&branches) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        if entry.path().extension().is_some_and(|kind| kind == "db") {
            return Err(format!(
                "a sync wrote to the branch database {}",
                entry.path().display()
            ));
        }
    }
    Ok(())
}

/// How much one table or index is larger than in a fresh index.
#[derive(Debug)]
struct Growth {
    name: String,
    fresh_bytes: u64,
    synced_bytes: u64,
    synced_unused: u64,
}

/// The `count` tables and indexes that grew most, largest growth first.
fn largest_growth(
    synced: &BTreeMap<String, ObjectSize>,
    fresh: &BTreeMap<String, ObjectSize>,
    count: usize,
) -> Vec<Growth> {
    let mut growth: Vec<Growth> = synced
        .iter()
        .map(|(name, size)| Growth {
            name: name.clone(),
            fresh_bytes: fresh.get(name).map_or(0, |fresh| fresh.bytes),
            synced_bytes: size.bytes,
            synced_unused: size.unused,
        })
        .filter(|growth| growth.synced_bytes > growth.fresh_bytes)
        .collect();
    growth.sort_by_key(|growth| std::cmp::Reverse(growth.synced_bytes - growth.fresh_bytes));
    growth.truncate(count);
    growth
}

struct Runner {
    iso: IsolatedEnv,
    binary: PathBuf,
}

impl Runner {
    async fn git(&self, directory: &Path, args: &[&str]) -> Result<String, String> {
        checked(&self.iso, directory, Path::new("git"), args)
            .await
            .map_err(|e| e.to_string())
    }

    /// Runs the measured binary and returns the time and everything it printed.
    async fn tokensave(
        &self,
        directory: &Path,
        args: &[&str],
    ) -> Result<(Duration, String), String> {
        let mut command = isolated(&self.iso, directory, &self.binary);
        command.args(args);
        let started = Instant::now();
        let output = process::output(command, process::STEP_DEADLINE).await?;
        let elapsed = started.elapsed();
        let mut printed = String::from_utf8_lossy(&output.stdout).into_owned();
        printed.push_str(&String::from_utf8_lossy(&output.stderr));
        if !output.status.success() {
            return Err(format!("{}: {}", args.join(" "), printed.trim()));
        }
        Ok((elapsed, printed))
    }

    /// Syncs and returns the time and the number of files it reports changed.
    async fn sync(&self, project: &Path) -> Result<(Duration, u64), String> {
        let (elapsed, printed) = self.tokensave(project, &["sync"]).await?;
        let changed = sync_changes(&printed)
            .ok_or_else(|| format!("unknown sync summary: {}", printed.trim()))?;
        Ok((elapsed, changed))
    }

    /// Applies an edit, syncs, undoes it and syncs. Both syncs must see it.
    async fn edit_and_undo(
        &self,
        project: &Path,
        file: &Path,
        kind: EditKind,
    ) -> Result<[Duration; 2], String> {
        let failed = |e: std::io::Error| format!("{kind:?} {}: {e}", file.display());
        let edit = kind.apply(file).map_err(failed)?;
        let applied = self.sync(project).await?;
        edit.undo().map_err(failed)?;
        let undone = self.sync(project).await?;
        if applied.1 == 0 || undone.1 == 0 {
            return Err(format!("a sync did not see {kind:?} of {}", file.display()));
        }
        Ok([applied.0, undone.0])
    }

    async fn clone(&self, source: &Path, name: &str, commit: &str) -> Result<PathBuf, String> {
        let directory = self.iso.root().join(name);
        let from = source.to_string_lossy();
        let to = directory.to_string_lossy();
        self.git(
            self.iso.root(),
            &["clone", "--quiet", "--no-hardlinks", &from, &to],
        )
        .await?;
        self.git(&directory, &["checkout", "--quiet", "-B", BRANCH, commit])
            .await?;
        // TokenSave keeps the database of the default branch, which it reads
        // from the remote. Without the remote and the other branches, that is
        // the branch in use.
        self.git(&directory, &["remote", "remove", "origin"])
            .await?;
        let branches = self
            .git(
                &directory,
                &["for-each-ref", "--format=%(refname:short)", "refs/heads"],
            )
            .await?;
        for other in branches.lines().filter(|branch| *branch != BRANCH) {
            self.git(&directory, &["branch", "--quiet", "-D", other])
                .await?;
        }
        Ok(directory)
    }

    /// Clones `commit` and builds its index from nothing.
    async fn index(&self, source: &Path, name: &str, commit: &str) -> Result<PathBuf, String> {
        let directory = self.clone(source, name, commit).await?;
        self.tokensave(&directory, &["init", "--no-git-hook"])
            .await?;
        Ok(directory)
    }

    /// The build information of the binary, or its version.
    async fn describe_binary(&self) -> Value {
        let root = self.iso.root();
        if let Ok((_, printed)) = self.tokensave(root, &["info"]).await {
            if let Ok(info) = serde_json::from_str::<Value>(&printed) {
                return info;
            }
        }
        match self.tokensave(root, &["--version"]).await {
            Ok((_, printed)) => Value::from(printed.trim()),
            Err(_) => Value::Null,
        }
    }

    /// Median time of a search for each of `names`, on a running server.
    async fn search_ms(&self, project: &Path, names: &[String]) -> Result<Option<f64>, String> {
        let mut command = isolated(&self.iso, project, &self.binary);
        command.stderr(Stdio::null());
        let mut server = StdioMcp::spawn(command, project, false)?;
        server
            .initialize(
                "2025-03-26",
                "tokensave-bench",
                env!("CARGO_PKG_VERSION"),
                SERVER_START_DEADLINE,
            )
            .await?;
        let mut samples = Vec::with_capacity(names.len() * SEARCH_ROUNDS);
        for round in 0..=SEARCH_ROUNDS {
            for name in names {
                let started = Instant::now();
                let response = server
                    .call("tokensave_search", &json!({"query": name, "limit": 10}))
                    .await?;
                let elapsed = started.elapsed();
                if let Some(error) = response_error(&response) {
                    return Err(format!("search for {name}: {error}"));
                }
                // The first round only warms the server and the file cache.
                if round > 0 {
                    samples.push(elapsed.as_secs_f64() * 1000.0);
                }
            }
        }
        server.close().await;
        Ok(stats::median(&samples))
    }
}

fn database_of(project: &Path) -> PathBuf {
    project.join(".tokensave/tokensave.db")
}

fn median_ms(times: &[Duration]) -> Option<f64> {
    let milliseconds: Vec<f64> = times.iter().map(|t| t.as_secs_f64() * 1000.0).collect();
    stats::median(&milliseconds)
}

/// The indexed files to edit, in an order chosen by the seed. A sync cannot
/// see a change to a file that the index skips, such as one over its size limit.
fn edited_files(
    project: &Path,
    indexed: &[String],
    extensions: &[String],
    seed: u64,
) -> Result<Vec<PathBuf>, String> {
    let mut files: Vec<PathBuf> = indexed
        .iter()
        .map(|name| project.join(name))
        .filter(|path| {
            let extension = path.extension().and_then(|extension| extension.to_str());
            let wanted = extension.is_some_and(|found| extensions.iter().any(|e| e == found));
            wanted && path.symlink_metadata().is_ok_and(|file| file.is_file())
        })
        .collect();
    if files.is_empty() {
        return Err(format!("no indexed file has one of {extensions:?}"));
    }
    stats::shuffle(&mut files, seed);
    Ok(files)
}

/// The last `count` commits and the one before them, oldest first.
async fn last_commits(runner: &Runner, source: &Path, count: usize) -> Result<Vec<String>, String> {
    let limit = format!("--max-count={}", count + 1);
    let listed = runner
        .git(source, &["rev-list", "--first-parent", &limit, "HEAD"])
        .await?;
    let mut commits: Vec<String> = listed.lines().map(str::to_owned).collect();
    if commits.len() <= count {
        return Err(format!(
            "the source has {} commits, {count} steps need {}",
            commits.len(),
            count + 1
        ));
    }
    commits.reverse();
    Ok(commits)
}

fn write_report(report: &Report, path: Option<&Path>) -> Result<(), String> {
    let Some(path) = path else {
        return Ok(());
    };
    let text = serde_json::to_string_pretty(report).map_err(|e| e.to_string())?;
    std::fs::write(path, text + "\n").map_err(|e| format!("{}: {e}", path.display()))
}

async fn measure(args: &SyncGrowthArgs) -> Result<Report, String> {
    let binary = args
        .external_bin
        .canonicalize()
        .map_err(|e| format!("{}: {e}", args.external_bin.display()))?;
    let source = args
        .source
        .canonicalize()
        .map_err(|e| format!("{}: {e}", args.source.display()))?;
    let iso = IsolatedEnv::new("balanced").map_err(|e| e.to_string())?;
    let runner = Runner { iso, binary };

    let commits = match args.workload {
        Workload::Edits => vec![runner
            .git(&source, &["rev-parse", "HEAD"])
            .await?
            .trim()
            .to_owned()],
        Workload::History => last_commits(&runner, &source, args.steps).await?,
    };
    let project = runner.index(&source, "project", &commits[0]).await?;
    // With the edits undone, one fresh index serves every checkpoint.
    let mut fresh = runner.index(&source, "fresh", &commits[0]).await?;
    let names = database::symbol_names(&database_of(&fresh), SYMBOLS, args.seed).await?;
    let files = match args.workload {
        Workload::Edits => {
            let indexed = database::indexed_files(&database_of(&fresh)).await?;
            edited_files(&project, &indexed, &args.extensions, args.seed)?
        }
        Workload::History => Vec::new(),
    };

    let mut report = Report {
        schema: 1,
        binary: runner.describe_binary().await,
        binary_sha256: file_sha256(&runner.binary),
        hardware: HardwareInfo::collect(),
        source_commit: commits[commits.len() - 1].clone(),
        workload: args.workload,
        steps: args.steps,
        seed: args.seed,
        extensions: args.extensions.clone(),
        checkpoints: Vec::new(),
        reclaim: None,
    };

    let mut planned = vec![0];
    planned.extend(checkpoints(args.steps, args.checkpoints));
    let mut step_times = Vec::new();
    let (mut syncs, mut unchanged_syncs, mut step) = (0, 0, 0);
    for (round, target) in planned.into_iter().enumerate() {
        while step < target {
            match args.workload {
                Workload::Edits => {
                    let file = &files[step % files.len()];
                    let kind = EditKind::ALL[step % EditKind::ALL.len()];
                    step_times.extend(runner.edit_and_undo(&project, file, kind).await?);
                    syncs += 2;
                }
                Workload::History => {
                    let commit = &commits[step + 1];
                    runner
                        .git(&project, &["reset", "--quiet", "--hard", commit])
                        .await?;
                    let (elapsed, changed) = runner.sync(&project).await?;
                    step_times.push(elapsed);
                    syncs += 1;
                    unchanged_syncs += usize::from(changed == 0);
                }
            }
            step += 1;
        }
        no_branch_databases(&project)?;

        match args.workload {
            Workload::Edits => {
                let changed = runner
                    .git(
                        &project,
                        &["status", "--porcelain", "--", ".", ":!.tokensave"],
                    )
                    .await?;
                if !changed.trim().is_empty() {
                    return Err(format!("the edits were not undone:\n{changed}"));
                }
            }
            Workload::History if step > 0 => {
                let name = format!("fresh-{step}");
                fresh = runner.index(&source, &name, &commits[step]).await?;
            }
            Workload::History => {}
        }

        let synced_database = database_of(&project);
        let fresh_database = database_of(&fresh);
        let synced = database::footprint(&synced_database).await?;
        let rebuilt = database::footprint(&fresh_database).await?;
        let synced_vacuum_bytes = database::compacted_bytes(&synced_database, false).await?;
        let fresh_vacuum_bytes = database::compacted_bytes(&fresh_database, false).await?;
        let difference = database::graph_difference(&synced_database, &fresh_database).await?;

        // Alternate which index is searched first.
        let order = if round % 2 == 0 {
            [&project, &fresh]
        } else {
            [&fresh, &project]
        };
        let first = runner.search_ms(order[0], &names).await?;
        let second = runner.search_ms(order[1], &names).await?;
        let (search_ms_synced, search_ms_fresh) = if round % 2 == 0 {
            (first, second)
        } else {
            (second, first)
        };

        let mut probe_times = Vec::new();
        for file in files.iter().take(PROBE_FILES) {
            probe_times.extend(
                runner
                    .edit_and_undo(&project, file, EditKind::Prepend)
                    .await?,
            );
            syncs += 2;
        }

        eprintln!(
            "step {step}: {} bytes synced, {} bytes fresh",
            pages(&synced),
            pages(&rebuilt)
        );
        report.checkpoints.push(Checkpoint {
            step,
            syncs: syncs - probe_times.len(),
            unchanged_syncs,
            step_sync_ms: median_ms(&step_times),
            probe_sync_ms: median_ms(&probe_times),
            synced,
            fresh: rebuilt,
            synced_vacuum_bytes,
            fresh_vacuum_bytes,
            difference,
            search_ms_synced,
            search_ms_fresh,
        });
        step_times.clear();
        write_report(&report, args.json.as_deref())?;
    }

    let synced_database = database_of(&project);
    let merge_and_vacuum_bytes = database::compacted_bytes(&synced_database, true).await?;
    let fresh_merge_and_vacuum_bytes =
        database::compacted_bytes(&database_of(&fresh), true).await?;
    runner.tokensave(&project, &["sync", "--force"]).await?;
    no_branch_databases(&project)?;
    report.reclaim = Some(Reclaim {
        merge_and_vacuum_bytes,
        fresh_merge_and_vacuum_bytes,
        forced_sync: database::footprint(&synced_database).await?,
    });
    write_report(&report, args.json.as_deref())?;
    Ok(report)
}

fn pages(footprint: &Footprint) -> u64 {
    footprint.page_count * footprint.page_size
}

fn megabytes(bytes: u64) -> f64 {
    bytes as f64 / 1_000_000.0
}

fn print(report: &Report) {
    println!("| Step | Syncs | Synced MB | Fresh MB | Ratio | Synced after VACUUM | Fresh after VACUUM | Free MB | Probe sync ms | Search ms | Fresh search ms | Graph differences |");
    println!("|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|");
    let time = |value: Option<f64>| value.map_or_else(String::new, |ms| format!("{ms:.1}"));
    for row in &report.checkpoints {
        let difference = row.difference;
        println!(
            "| {} | {} | {:.2} | {:.2} | {:.2} | {:.2} | {:.2} | {:.2} | {} | {} | {} | {} |",
            row.step,
            row.syncs,
            megabytes(pages(&row.synced)),
            megabytes(pages(&row.fresh)),
            pages(&row.synced) as f64 / pages(&row.fresh) as f64,
            megabytes(row.synced_vacuum_bytes),
            megabytes(row.fresh_vacuum_bytes),
            megabytes(row.synced.free_pages * row.synced.page_size),
            time(row.probe_sync_ms),
            time(row.search_ms_synced),
            time(row.search_ms_fresh),
            difference.nodes_only_synced
                + difference.nodes_only_fresh
                + difference.edges_only_synced
                + difference.edges_only_fresh,
        );
    }
    if let Some(last) = report.checkpoints.last() {
        println!("\n| Table or index at the last step | Fresh MB | Synced MB | of it unused |");
        println!("|---|---:|---:|---:|");
        for growth in largest_growth(&last.synced.objects, &last.fresh.objects, LARGEST) {
            println!(
                "| {} | {:.2} | {:.2} | {:.2} |",
                growth.name,
                megabytes(growth.fresh_bytes),
                megabytes(growth.synced_bytes),
                megabytes(growth.synced_unused),
            );
        }
        println!("\nRows that differ at the last step (synced, fresh):");
        let tables = last.synced.rows.keys().chain(last.fresh.rows.keys());
        let tables: std::collections::BTreeSet<&String> = tables.collect();
        for table in tables {
            let synced = last.synced.rows.get(table).copied().unwrap_or(0);
            let fresh = last.fresh.rows.get(table).copied().unwrap_or(0);
            if synced != fresh {
                println!("- {table}: {synced}, {fresh}");
            }
        }
    }
    if let Some(reclaim) = &report.reclaim {
        let forced = &reclaim.forced_sync;
        println!(
            "\nAfter the last step, with full-text segments merged before VACUUM: synced {:.2} MB, fresh {:.2} MB.",
            megabytes(reclaim.merge_and_vacuum_bytes),
            megabytes(reclaim.fresh_merge_and_vacuum_bytes),
        );
        println!(
            "After sync --force: {:.2} MB, of it {:.2} MB free pages.",
            megabytes(pages(forced)),
            megabytes(forced.free_pages * forced.page_size),
        );
    }
}

/// # Errors
///
/// Returns why a command, an edit or a measurement failed.
pub async fn run(args: SyncGrowthArgs) -> Result<bool, String> {
    if matches!(args.workload, Workload::Edits) && args.extensions.is_empty() {
        return Err("the edits workload needs --extension".into());
    }
    let report = measure(&args).await?;
    print(&report);
    Ok(true)
}
