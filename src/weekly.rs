//! Weekly comparison of the current Core and MCP sources with the previous ones.
//!
//! Both source pairs are built with the same benchmark code. They run in turn
//! on the same machine, so hosted runners with other hardware each week still
//! give a valid comparison. A slowdown counts only if every round shows it.
//!
//! The project is a pinned repository. Its graph must not lose content without
//! notice: a faster index that is missing links is not an improvement.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use clap::Args;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::index_bench::IndexBenchResult;
use crate::isolation::IsolatedEnv;
use crate::manifest::{self, BuildInfo, RunManifest};
use crate::mcp_bench::McpBenchResult;
use crate::process;
use crate::retrieval::RetrievalSuiteResult;
use crate::stats;

const SCHEMA: &str = "tokensave-weekly-benchmarks/1";
/// Start of the names of metrics that are 1 for a query without results.
const EMPTY: &str = "empty: ";
/// Counts of the graph. A small change is a warning, because it can be intended.
const GRAPH_COUNTS: [&str; 3] = ["files", "nodes", "edges"];
/// Smaller changes of a time are not a regression, whatever the percentage.
const MIN_TIME_CHANGE_US: f64 = 100.0;
/// A larger loss of files, nodes or edges is a regression.
const GRAPH_LOSS_PCT: f64 = 5.0;
/// A suite took about 15 seconds on a laptop. After a timeout it does not run again with
/// the same runner, so that a hang does not cost the whole report.
const SUITE_DEADLINE: Duration = Duration::from_secs(600);
/// A function of the pinned project. Both runners must send the same queries.
const PROBE_SYMBOL: &str = "matcher_rust";

#[derive(Args)]
pub struct WeeklyArgs {
    /// Checkout of the pinned project.
    #[arg(long)]
    project: PathBuf,
    /// Its exact commit.
    #[arg(long)]
    project_revision: String,
    /// Output directory. A new raw/ subdirectory holds suite results and logs.
    #[arg(long)]
    output: PathBuf,
    /// The same benchmark code, built with the previous Core and MCP sources.
    #[arg(long)]
    previous_runner: Option<PathBuf>,
    /// Why there is no previous runner.
    #[arg(long, default_value = "No previous source pair")]
    previous_note: String,
    /// Directory with earlier reports, for the trend in website.json.
    #[arg(long)]
    history: Option<PathBuf>,
    /// Rounds in which both runners take turns.
    #[arg(long, default_value_t = 3, value_parser = clap::value_parser!(u32).range(1..))]
    rounds: u32,
    #[arg(long, default_value_t = 10.0)]
    index_threshold_pct: f64,
    #[arg(long, default_value_t = 15.0)]
    mcp_threshold_pct: f64,
    #[arg(long, default_value_t = 10.0)]
    memory_threshold_pct: f64,
    #[arg(long, default_value_t = 15.0)]
    size_threshold_pct: f64,
}

/// One suite of the weekly run. A new suite needs an entry in `SUITES`.
struct Suite {
    name: &'static str,
    flags: &'static [&'static str],
    /// Reads the metrics from the suite's JSON report.
    read: fn(&Path) -> Result<Outcome, String>,
}

const SUITES: [Suite; 3] = [
    Suite {
        name: "index",
        flags: &["--runs", "5", "--sync-iterations", "20"],
        read: read_index,
    },
    Suite {
        name: "retrieval",
        flags: &["--runs", "3"],
        read: read_retrieval,
    },
    Suite {
        name: "mcp",
        flags: &["--warmup", "10", "--iterations", "100"],
        read: read_mcp,
    },
];

const SKIPPED: [(&str, &str); 6] = [
    ("agent", "Agent trials need a model provider and a budget"),
    (
        "corpus",
        "Language corpora run in CI with the published release",
    ),
    ("database", "Run by the scheduled comprehensive workflow"),
    ("cpu", "CPU profiles are started by hand"),
    ("mcp-startup", "Startup is measured by hand on Linux"),
    ("resolution", "Resolver precision is measured by hand"),
];

/// What one run of a suite gave.
struct Outcome {
    manifest: RunManifest,
    passed: bool,
    metrics: BTreeMap<String, f64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Sources {
    core_revision: String,
    core_version: String,
    core_repository: String,
    mcp_revision: String,
    mcp_version: String,
    mcp_repository: String,
}

impl From<&BuildInfo> for Sources {
    fn from(build: &BuildInfo) -> Self {
        Self {
            core_revision: build.core_revision.clone(),
            core_version: build.core_version.clone(),
            core_repository: build.core_repository.clone(),
            mcp_revision: build.mcp_revision.clone(),
            mcp_version: build.mcp_version.clone(),
            mcp_repository: build.mcp_repository.clone(),
        }
    }
}

/// One value for each round. `None` if the suite failed in that round.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Metric {
    suite: String,
    name: String,
    current: Vec<Option<f64>>,
    previous: Vec<Option<f64>>,
    change_pct: Vec<Option<f64>>,
    threshold_pct: Option<f64>,
    regression: bool,
}

#[derive(Debug, Serialize, Deserialize)]
struct Report {
    schema: String,
    date: String,
    /// `compared`, `repeat` for unchanged sources, or `not_compared`.
    status: String,
    note: Option<String>,
    current: Sources,
    previous: Option<Sources>,
    project_revision: String,
    rounds: u32,
    manifest: Option<RunManifest>,
    metrics: Vec<Metric>,
    regressions: Vec<String>,
    /// Changes of the graph, which can be intended.
    warnings: Vec<String>,
    failures: Vec<String>,
    skips: BTreeMap<String, String>,
    passed: bool,
}

pub async fn run(args: WeeklyArgs) -> Result<bool, String> {
    let thresholds = [
        args.index_threshold_pct,
        args.mcp_threshold_pct,
        args.memory_threshold_pct,
        args.size_threshold_pct,
    ];
    if thresholds
        .iter()
        .any(|value| !value.is_finite() || *value < 0.0)
    {
        return Err("weekly thresholds must be finite nonnegative percentages".into());
    }
    let build = BuildInfo::current();
    let from_source = |source: &str| matches!(source, "path" | "git");
    if !from_source(&build.core_source)
        || !from_source(&build.mcp_source)
        || ![
            &build.core_revision,
            &build.mcp_revision,
            &args.project_revision,
        ]
        .into_iter()
        .all(|revision| is_commit(revision))
    {
        return Err(
            "weekly benchmarks require a source-pinned runner and a full project revision".into(),
        );
    }
    let project = args.project.canonicalize().map_err(text)?;
    fs::create_dir_all(&args.output).map_err(text)?;
    let raw = args.output.join("raw");
    fs::create_dir(&raw).map_err(|error| format!("create {}: {error}", raw.display()))?;

    let current = std::env::current_exe().map_err(text)?;
    let mut runners = vec![("current", current)];
    if let Some(previous) = &args.previous_runner {
        runners.push(("previous", previous.canonicalize().map_err(text)?));
    }
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(text)?
        .as_secs();
    let seconds = i64::try_from(seconds).map_err(text)?;
    let mut report = Report {
        schema: SCHEMA.into(),
        date: manifest::format_rfc3339(seconds),
        status: "not_compared".into(),
        note: args
            .previous_runner
            .is_none()
            .then(|| args.previous_note.clone()),
        current: Sources::from(&build),
        previous: None,
        project_revision: args.project_revision.clone(),
        rounds: args.rounds,
        manifest: None,
        metrics: Vec::new(),
        regressions: Vec::new(),
        warnings: Vec::new(),
        failures: Vec::new(),
        skips: SKIPPED
            .into_iter()
            .map(|(suite, reason)| (suite.into(), reason.into()))
            .collect(),
        passed: false,
    };

    let rounds = args.rounds as usize;
    let mut metrics: BTreeMap<(&str, String), Metric> = BTreeMap::new();
    let mut failed: BTreeMap<(&str, &str), usize> = BTreeMap::new();
    let mut timed_out: BTreeSet<(&str, &str)> = BTreeSet::new();
    for round in 0..rounds {
        // The order changes in each round, so that neither runner is always first.
        if round > 0 {
            runners.reverse();
        }
        for suite in &SUITES {
            for (role, runner) in &runners {
                let label = format!("{}-{role}-{}", suite.name, round + 1);
                if timed_out.contains(&(suite.name, *role)) {
                    report
                        .failures
                        .push(format!("{label}: left out after a timeout"));
                    *failed.entry((suite.name, role)).or_default() += 1;
                    continue;
                }
                let started = Instant::now();
                let outcome = match run_suite(runner, &project, &raw, suite, &label).await {
                    Ok(outcome) => outcome,
                    Err(error) => {
                        report.failures.push(format!("{label}: {error}"));
                        if started.elapsed() >= SUITE_DEADLINE {
                            timed_out.insert((suite.name, role));
                        }
                        *failed.entry((suite.name, role)).or_default() += 1;
                        continue;
                    }
                };
                let sources = Sources::from(&outcome.manifest.build);
                let first = report
                    .manifest
                    .get_or_insert_with(|| outcome.manifest.clone());
                if !same_method(first, &outcome.manifest) {
                    return Err(format!(
                        "{label}: the runners differ in more than the Core and MCP sources"
                    ));
                }
                if *role == "previous" {
                    report.previous.get_or_insert(sources);
                }
                for (name, value) in outcome.metrics {
                    let metric = metrics
                        .entry((suite.name, name))
                        .or_insert_with(|| Metric::new(rounds));
                    let values = if *role == "current" {
                        &mut metric.current
                    } else {
                        &mut metric.previous
                    };
                    values[round] = Some(value);
                }
            }
        }
    }
    // A suite that always fails now, and never did before, is a regression.
    if args.previous_runner.is_some() {
        for suite in &SUITES {
            let count = |role| failed.get(&(suite.name, role)).copied().unwrap_or(0);
            if count("current") == rounds && count("previous") == 0 {
                report.regressions.push(format!("{}: fails", suite.name));
            }
        }
    }

    let repeat = report.previous.as_ref() == Some(&report.current);
    if report.previous.is_some() {
        report.status = if repeat { "repeat" } else { "compared" }.into();
    }
    for ((suite, name), mut metric) in metrics {
        metric.threshold_pct = threshold(&args, suite, &name);
        judge(&mut metric, &name, repeat);
        if GRAPH_COUNTS.contains(&name.as_str()) {
            if let Some((previous, current)) = steady_change(&metric) {
                report.warnings.push(format!(
                    "{name} in the graph: {previous} before, {current} now"
                ));
            }
        }
        if metric.regression {
            report.regressions.push(format!("{suite}: {name}"));
        }
        if disappeared(&metric) && !failed.contains_key(&(suite, "current")) {
            report
                .regressions
                .push(format!("{suite}: {name} is no longer measured"));
        }
        metric.suite = suite.into();
        metric.name = name;
        report.metrics.push(metric);
    }
    report.passed = report.failures.is_empty() && report.regressions.is_empty();

    write_json(&args.output.join("weekly.json"), &report)?;
    fs::write(args.output.join("weekly.md"), markdown(&report)).map_err(text)?;
    let trend = trend(args.history.as_deref(), &report)?;
    write_json(&args.output.join("website.json"), &trend)?;
    Ok(report.passed)
}

fn text(error: impl std::fmt::Display) -> String {
    error.to_string()
}

fn is_commit(revision: &str) -> bool {
    revision.len() == 40 && revision.bytes().all(|byte| byte.is_ascii_hexdigit())
}

impl Metric {
    fn new(rounds: usize) -> Self {
        Self {
            current: vec![None; rounds],
            previous: vec![None; rounds],
            ..Self::default()
        }
    }

    /// The values of the rounds in which both runners passed.
    fn pairs(&self) -> impl Iterator<Item = Option<(f64, f64)>> + '_ {
        self.previous
            .iter()
            .zip(&self.current)
            .map(|(previous, current)| previous.zip(*current))
    }
}

/// `None` for metrics without a percentage. A negative threshold means that a
/// lower value is worse.
fn threshold(args: &WeeklyArgs, suite: &str, metric: &str) -> Option<f64> {
    match (suite, metric) {
        ("retrieval", _) => None,
        (_, name) if GRAPH_COUNTS.contains(&name) => Some(-GRAPH_LOSS_PCT),
        (_, "post_index_rss_bytes") => Some(args.memory_threshold_pct),
        (_, "index_size_bytes") => Some(args.size_threshold_pct),
        ("mcp", _) => Some(args.mcp_threshold_pct),
        _ => Some(args.index_threshold_pct),
    }
}

/// A regression needs a worse result in every round.
fn judge(metric: &mut Metric, name: &str, repeat: bool) {
    metric.change_pct = metric
        .pairs()
        .map(|pair| {
            pair.filter(|(previous, _)| *previous > 0.0)
                .map(|(previous, current)| (current / previous - 1.0) * 100.0)
        })
        .collect();
    let least = if name.ends_with("_us") {
        MIN_TIME_CHANGE_US
    } else {
        0.0
    };
    let worse = |pair: Option<(f64, f64)>| {
        let Some((previous, current)) = pair else {
            return false;
        };
        match metric.threshold_pct {
            Some(threshold) if threshold < 0.0 => current < previous * (1.0 + threshold / 100.0),
            Some(threshold) => {
                current > previous * (1.0 + threshold / 100.0) && current - previous > least
            }
            None => name.starts_with(EMPTY) && current > previous,
        }
    };
    let worse_in_all = metric.pairs().all(worse);
    metric.regression = worse_in_all && !repeat;
}

/// Whether only the previous runner has this metric.
fn disappeared(metric: &Metric) -> bool {
    metric.current.iter().all(Option::is_none) && metric.previous.iter().any(Option::is_some)
}

/// The values before and now, if they differ and are the same in every round.
fn steady_change(metric: &Metric) -> Option<(f64, f64)> {
    let first = metric.pairs().next().flatten()?;
    (first.0 != first.1 && metric.pairs().all(|pair| pair == Some(first))).then_some(first)
}

/// Whether two runs differ at most in the Core and MCP sources.
fn same_method(a: &RunManifest, b: &RunManifest) -> bool {
    a.bench_repo_commit == b.bench_repo_commit
        && a.bench_repo_dirty == b.bench_repo_dirty
        && a.build.db_backend == b.build.db_backend
        && a.build.feature_tier == b.build.feature_tier
        && a.build.extraction_mode == b.build.extraction_mode
        && a.build.rustc_version == b.build.rustc_version
        && a.build.build_profile == b.build.build_profile
        && a.build.opt_level == b.build.opt_level
}

async fn run_suite(
    runner: &Path,
    project: &Path,
    raw: &Path,
    suite: &Suite,
    label: &str,
) -> Result<Outcome, String> {
    let env = IsolatedEnv::new("balanced").map_err(text)?;
    let output = raw.join(format!("{label}.json"));
    let mut command = Command::new(runner);
    command
        .arg(suite.name)
        .arg("--project")
        .arg(project)
        .args(["--name", "weekly-project", "--out-json"])
        .arg(&output)
        .args(suite.flags);
    if suite.name == "mcp" {
        command
            .arg("--external-bin")
            .arg(runner)
            .args(["--probe-symbol", PROBE_SYMBOL]);
    }
    env.configure_command(&mut command);
    let finished = process::output(command, SUITE_DEADLINE).await?;
    let log = [finished.stdout, finished.stderr].concat();
    fs::write(raw.join(format!("{label}.log")), log).map_err(text)?;
    let status = finished.status;
    if !output.is_file() {
        return Err(format!("exited with {status} before writing a report"));
    }
    let outcome = (suite.read)(&output)?;
    if !status.success() || !outcome.passed {
        return Err(format!("failed with {status}, see raw/{label}.json"));
    }
    Ok(outcome)
}

fn read_index(path: &Path) -> Result<Outcome, String> {
    let result: IndexBenchResult = read_json(path)?;
    let metrics = [
        ("cold_index_p50_us", result.cold_full_index.p50_us),
        ("noop_sync_p50_us", result.warm_noop_sync.p50_us),
        ("edit_sync_p50_us", result.incremental_edit_sync.p50_us),
        ("index_size_bytes", result.db_size_bytes as f64),
        ("files", result.files as f64),
        ("nodes", result.nodes as f64),
        ("edges", result.edges as f64),
        (
            "post_index_rss_bytes",
            result.memory_after_index.rss_bytes as f64,
        ),
    ];
    Ok(Outcome {
        manifest: result.manifest,
        passed: result.passed,
        metrics: metrics.map(|(name, value)| (name.into(), value)).into(),
    })
}

fn read_retrieval(path: &Path) -> Result<Outcome, String> {
    let result: RetrievalSuiteResult = read_json(path)?;
    let mut metrics = BTreeMap::new();
    for query in result
        .runs
        .iter()
        .filter(|run| run.error.is_none())
        .flat_map(|run| &run.report.results)
    {
        let empty = metrics
            .entry(format!("{EMPTY}{}", query.task))
            .or_insert(0.0_f64);
        *empty = empty.max(f64::from(u8::from(query.empty_context)));
    }
    Ok(Outcome {
        manifest: result.manifest,
        passed: result.passed,
        metrics,
    })
}

fn read_mcp(path: &Path) -> Result<Outcome, String> {
    let result: McpBenchResult = read_json(path)?;
    let metrics = result
        .direct_handler
        .iter()
        .chain(&result.mcp_inprocess_roundtrip)
        .chain(&result.mcp_stdio_roundtrip)
        .filter(|workload| workload.summary.samples > 0)
        .map(|workload| {
            (
                format!("{}/{}_p50_us", workload.path, workload.tool),
                workload.summary.p50_us,
            )
        })
        .collect();
    Ok(Outcome {
        passed: result.passed && !result.mcp_stdio_roundtrip.is_empty(),
        manifest: result.manifest,
        metrics,
    })
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T, String> {
    let data = fs::read(path).map_err(|error| format!("read {}: {error}", path.display()))?;
    serde_json::from_slice(&data).map_err(|error| format!("parse {}: {error}", path.display()))
}

fn write_json(path: &Path, value: &impl Serialize) -> Result<(), String> {
    let data = serde_json::to_string_pretty(value).map_err(text)?;
    fs::write(path, data + "\n").map_err(text)
}

/// Absolute values of all runs, oldest first. Runs on other hardware are
/// listed with their CPU, because only values of one run can be compared.
fn trend(history: Option<&Path>, report: &Report) -> Result<Value, String> {
    let mut runs = Vec::new();
    if let Some(directory) = history {
        for entry in fs::read_dir(directory).map_err(text)? {
            let path = entry.map_err(text)?.path();
            if path
                .extension()
                .is_some_and(|extension| extension == "json")
            {
                match read_json(&path) {
                    Ok(report) => runs.push(trend_entry(&report)),
                    // One damaged or older report must not stop all later runs.
                    Err(error) => eprintln!("left out of the trend: {error}"),
                }
            }
        }
    }
    runs.push(trend_entry(report));
    runs.sort_by(|a, b| a["date"].as_str().cmp(&b["date"].as_str()));
    Ok(json!({"schema": "tokensave-weekly-trend/1", "runs": runs}))
}

fn trend_entry(report: &Report) -> Value {
    let metrics: BTreeMap<String, Value> = report
        .metrics
        .iter()
        .map(|metric| {
            (
                format!("{}/{}", metric.suite, metric.name),
                json!({
                    "value": middle(&metric.current),
                    "change_pct": middle(&metric.change_pct),
                    "regression": metric.regression,
                }),
            )
        })
        .collect();
    json!({
        "date": report.date,
        "status": report.status,
        "passed": report.passed,
        "core": report.current.core_revision,
        "mcp": report.current.mcp_revision,
        "cpu": report.manifest.as_ref().and_then(|manifest| manifest.hardware.cpu_brand.clone()),
        "metrics": metrics,
    })
}

/// Median of the rounds that have a value.
fn middle(values: &[Option<f64>]) -> Option<f64> {
    let values: Vec<f64> = values.iter().flatten().copied().collect();
    stats::median(&values)
}

fn markdown(report: &Report) -> String {
    let mut output = format!(
        "# Weekly TokenSave benchmarks\n\n- Result: {}\n- Comparison: {}\n- Core `{}` and MCP `{}`\n",
        if report.passed { "passed" } else { "failed" },
        report.status,
        report.current.core_revision,
        report.current.mcp_revision,
    );
    if let Some(previous) = &report.previous {
        let _ = writeln!(
            output,
            "- Previous Core `{}` and MCP `{}`",
            previous.core_revision, previous.mcp_revision
        );
    }
    if let Some(note) = &report.note {
        let _ = writeln!(output, "- {note}");
    }
    for regression in &report.regressions {
        let _ = writeln!(output, "- **Regression:** {regression}");
    }
    for warning in &report.warnings {
        let _ = writeln!(output, "- **Changed:** {warning}");
    }
    for failure in &report.failures {
        let _ = writeln!(output, "- **Failed:** {failure}");
    }
    for (suite, reason) in &report.skips {
        let _ = writeln!(output, "- Skipped {suite}: {reason}");
    }
    let _ = writeln!(
        output,
        "\nValues are medians of {} rounds. A regression needs a change above the threshold in every \
         round, and at least 0.1 ms for a time.\n\n| Metric | Previous | Current | Change per round | Threshold |\n| --- | ---: | ---: | --- | ---: |",
        report.rounds
    );
    for metric in &report.metrics {
        let value = |values: &[Option<f64>]| {
            middle(values).map_or_else(|| "—".into(), |value| format!("{value:.1}"))
        };
        let changes: Vec<String> = metric
            .change_pct
            .iter()
            .map(|change| change.map_or_else(|| "—".into(), |change| format!("{change:+.1}%")))
            .collect();
        let _ = writeln!(
            output,
            "| `{}/{}` | {} | {} | {}{} | {} |",
            metric.suite,
            metric.name,
            value(&metric.previous),
            value(&metric.current),
            changes.join(", "),
            if metric.regression {
                " **regression**"
            } else {
                ""
            },
            metric
                .threshold_pct
                .map_or_else(|| "—".into(), |percent| format!("{percent:+}%")),
        );
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metric(current: &[f64], previous: &[f64], threshold_pct: Option<f64>) -> Metric {
        let values = |values: &[f64]| (0..3).map(|round| values.get(round).copied()).collect();
        Metric {
            suite: "index".into(),
            name: "metric".into(),
            current: values(current),
            previous: values(previous),
            threshold_pct,
            ..Metric::default()
        }
    }

    fn is_regression(mut metric: Metric, name: &str, repeat: bool) -> bool {
        judge(&mut metric, name, repeat);
        metric.regression
    }

    #[test]
    fn a_slowdown_counts_only_if_every_round_shows_it() {
        let previous = [1000.0; 3];
        let slower = metric(&[1200.0, 1110.0, 1300.0], &previous, Some(10.0));
        assert!(is_regression(slower.clone(), "sync_us", false));
        assert!(!is_regression(slower, "sync_us", true), "unchanged sources");
        let once = metric(&[1200.0, 1050.0, 1300.0], &previous, Some(10.0));
        assert!(!is_regression(once, "sync_us", false));
        let missing = metric(&[1200.0, 1200.0], &previous, Some(10.0));
        assert!(!is_regression(missing, "sync_us", false), "a round failed");
        let alone = metric(&[1200.0; 3], &[], Some(10.0));
        assert!(!is_regression(alone, "sync_us", false));
    }

    #[test]
    fn tiny_time_changes_are_ignored() {
        let microseconds = metric(&[40.0; 3], &[20.0; 3], Some(15.0));
        assert!(!is_regression(microseconds.clone(), "call_us", false));
        assert!(is_regression(microseconds, "size_bytes", false));
    }

    #[test]
    fn any_new_empty_query_is_a_regression() {
        let name = format!("{EMPTY}How?");
        let check = |current: f64, previous: f64| {
            is_regression(metric(&[current; 3], &[previous; 3], None), &name, false)
        };
        assert!(check(1.0, 0.0));
        assert!(!check(1.0, 1.0));
        assert!(!check(0.0, 1.0));
    }

    #[test]
    fn a_changed_graph_is_a_warning() {
        let fewer = metric(&[90.0; 3], &[100.0; 3], None);
        assert_eq!(steady_change(&fewer), Some((100.0, 90.0)));
        assert!(!is_regression(fewer, "edges", false));
        let loss = |current: f64| metric(&[current; 3], &[100.0; 3], Some(-GRAPH_LOSS_PCT));
        assert!(is_regression(loss(90.0), "edges", false));
        assert!(!is_regression(loss(96.0), "edges", false));
        assert!(!is_regression(loss(200.0), "edges", false));
        assert_eq!(steady_change(&metric(&[100.0; 3], &[100.0; 3], None)), None);
        assert_eq!(steady_change(&metric(&[90.0; 3], &[], None)), None);
    }

    #[test]
    fn a_metric_that_only_the_previous_runner_has_disappeared() {
        assert!(disappeared(&metric(&[], &[1.0; 3], None)));
        assert!(!disappeared(&metric(&[1.0], &[1.0; 3], None)));
        assert!(!disappeared(&metric(&[1.0; 3], &[], None)));
    }

    fn report(date: &str) -> Report {
        let mut slower = metric(&[1200.0; 3], &[1000.0; 3], Some(10.0));
        judge(&mut slower, "sync_us", false);
        Report {
            schema: SCHEMA.into(),
            date: date.into(),
            status: "compared".into(),
            note: None,
            current: Sources::default(),
            previous: None,
            project_revision: String::new(),
            rounds: 3,
            manifest: None,
            metrics: vec![slower],
            regressions: Vec::new(),
            warnings: Vec::new(),
            failures: Vec::new(),
            skips: BTreeMap::new(),
            passed: false,
        }
    }

    #[test]
    fn the_trend_has_all_readable_reports_in_order() {
        let history = tempfile::tempdir().unwrap();
        write_json(&history.path().join("b.json"), &report("2026-12-27")).unwrap();
        write_json(&history.path().join("a.json"), &report("2026-12-20")).unwrap();
        fs::write(history.path().join("damaged.json"), "{").unwrap();
        fs::write(history.path().join("notes.md"), "no report").unwrap();
        let trend = trend(Some(history.path()), &report("2027-01-03")).unwrap();
        let runs = trend["runs"].as_array().unwrap();
        let dates: Vec<_> = runs.iter().filter_map(|run| run["date"].as_str()).collect();
        assert_eq!(dates, ["2026-12-20", "2026-12-27", "2027-01-03"]);
        assert_eq!(runs[0]["metrics"]["index/metric"]["regression"], true);
    }

    #[test]
    fn the_summary_marks_regressions() {
        let summary = markdown(&report("2026-12-27"));
        assert!(summary.contains("+20.0%, +20.0%, +20.0% **regression**"));
    }
}
