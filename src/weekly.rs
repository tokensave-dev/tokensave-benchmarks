//! Weekly comparison of the current Core and MCP sources with the previous ones.
//!
//! Both source pairs are built with the same benchmark code. They run in turn
//! on the same machine, so hosted runners with other hardware each week still
//! give a valid comparison. A slowdown counts only if every round shows it.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use clap::Args;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};

use crate::index_bench::IndexBenchResult;
use crate::isolation::IsolatedEnv;
use crate::manifest::{self, BuildInfo, RunManifest};
use crate::mcp_bench::McpBenchResult;
use crate::retrieval::RetrievalSuiteResult;

const SCHEMA: &str = "tokensave-weekly-benchmarks/1";
const EMPTY_QUERIES: &str = "empty_queries";

#[derive(Args)]
pub struct WeeklyArgs {
    /// Checkout of the benchmark fixture.
    #[arg(long)]
    project: PathBuf,
    /// Immutable Git tree or commit identifying the fixture.
    #[arg(long)]
    fixture_revision: String,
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

const SKIPPED: [(&str, &str); 2] = [
    ("agent", "Agent trials need a model provider and a budget"),
    (
        "corpus",
        "Language corpora run in CI with the published release",
    ),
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

/// One value for each round.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Metric {
    suite: String,
    name: String,
    current: Vec<f64>,
    previous: Vec<f64>,
    change_pct: Vec<f64>,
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
    fixture_revision: String,
    rounds: u32,
    manifest: Option<RunManifest>,
    metrics: Vec<Metric>,
    regressions: Vec<String>,
    failures: Vec<String>,
    skips: BTreeMap<String, String>,
    passed: bool,
}

pub fn run(args: WeeklyArgs) -> Result<bool, String> {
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
            &args.fixture_revision,
        ]
        .into_iter()
        .all(|revision| is_commit(revision))
    {
        return Err(
            "weekly benchmarks require a source-pinned runner and a full fixture revision".into(),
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
        fixture_revision: args.fixture_revision.clone(),
        rounds: args.rounds,
        manifest: None,
        metrics: Vec::new(),
        regressions: Vec::new(),
        failures: Vec::new(),
        skips: SKIPPED
            .into_iter()
            .map(|(suite, reason)| (suite.into(), reason.into()))
            .collect(),
        passed: false,
    };

    let mut metrics: BTreeMap<(&str, String), Metric> = BTreeMap::new();
    for round in 0..args.rounds {
        // The order changes in each round, so that neither runner is always first.
        if round > 0 {
            runners.reverse();
        }
        for suite in &SUITES {
            for (role, runner) in &runners {
                let label = format!("{}-{role}-{}", suite.name, round + 1);
                match run_suite(runner, &project, &raw, suite, &label) {
                    Ok(outcome) => {
                        let sources = Sources::from(&outcome.manifest.build);
                        if *role == "current" {
                            report.manifest.get_or_insert(outcome.manifest);
                        } else {
                            report.previous.get_or_insert(sources);
                        }
                        for (name, value) in outcome.metrics {
                            let metric = metrics.entry((suite.name, name)).or_default();
                            if *role == "current" {
                                metric.current.push(value);
                            } else {
                                metric.previous.push(value);
                            }
                        }
                    }
                    Err(error) => report.failures.push(format!("{label}: {error}")),
                }
            }
        }
    }

    let repeat = report.previous.as_ref() == Some(&report.current);
    if report.previous.is_some() {
        report.status = if repeat { "repeat" } else { "compared" }.into();
    }
    for ((suite, name), mut metric) in metrics {
        metric.threshold_pct = threshold(&args, suite, &name);
        judge(&mut metric, args.rounds, repeat);
        if metric.regression {
            report.regressions.push(format!("{suite}: {name}"));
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

/// `None` for the correctness metric, where any increase counts.
fn threshold(args: &WeeklyArgs, suite: &str, metric: &str) -> Option<f64> {
    match (suite, metric) {
        (_, EMPTY_QUERIES) => None,
        (_, "post_index_rss_bytes") => Some(args.memory_threshold_pct),
        (_, "index_size_bytes") => Some(args.size_threshold_pct),
        ("mcp", _) => Some(args.mcp_threshold_pct),
        _ => Some(args.index_threshold_pct),
    }
}

/// A regression needs a result above the threshold in every planned round.
fn judge(metric: &mut Metric, rounds: u32, repeat: bool) {
    metric.change_pct = metric
        .current
        .iter()
        .zip(&metric.previous)
        .filter(|(_, previous)| **previous > 0.0)
        .map(|(current, previous)| (current / previous - 1.0) * 100.0)
        .collect();
    let rounds = rounds as usize;
    let worse = match metric.threshold_pct {
        Some(threshold) => {
            metric.change_pct.len() == rounds
                && metric.change_pct.iter().all(|change| *change > threshold)
        }
        None => {
            metric.current.len() == rounds
                && metric.previous.len() == rounds
                && metric
                    .current
                    .iter()
                    .zip(&metric.previous)
                    .all(|(current, previous)| current > previous)
        }
    };
    metric.regression = worse && !repeat;
}

fn run_suite(
    runner: &Path,
    project: &Path,
    raw: &Path,
    suite: &Suite,
    label: &str,
) -> Result<Outcome, String> {
    let env = IsolatedEnv::new("balanced").map_err(text)?;
    let output = raw.join(format!("{label}.json"));
    let log = File::create(raw.join(format!("{label}.log"))).map_err(text)?;
    let mut command = Command::new(runner);
    command
        .arg(suite.name)
        .arg("--project")
        .arg(project)
        .args(["--name", "weekly-fixture", "--out-json"])
        .arg(&output)
        .args(suite.flags);
    if suite.name == "mcp" {
        command.arg("--external-bin").arg(runner);
    }
    let status = env
        .configure_command(&mut command)
        .stdin(Stdio::null())
        .stdout(log.try_clone().map_err(text)?)
        .stderr(log)
        .status()
        .map_err(text)?;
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
    let empty = result
        .runs
        .iter()
        .filter(|run| run.error.is_none())
        .map(|run| run.report.aggregate.empty_queries)
        .max()
        .unwrap_or_default();
    Ok(Outcome {
        manifest: result.manifest,
        passed: result.passed,
        metrics: [(EMPTY_QUERIES.into(), empty as f64)].into(),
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
                runs.push(trend_entry(&read_json(&path)?));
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
                    "value": crate::stats::median(&metric.current),
                    "change_pct": crate::stats::median(&metric.change_pct),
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
    for failure in &report.failures {
        let _ = writeln!(output, "- **Failed:** {failure}");
    }
    for (suite, reason) in &report.skips {
        let _ = writeln!(output, "- Skipped {suite}: {reason}");
    }
    let _ = writeln!(
        output,
        "\nValues are medians of {} rounds. A regression needs a change above the threshold in every \
         round.\n\n| Metric | Previous | Current | Change per round | Threshold |\n| --- | ---: | ---: | --- | ---: |",
        report.rounds
    );
    for metric in &report.metrics {
        let median = |values: &[f64]| {
            crate::stats::median(values).map_or_else(|| "—".into(), |value| format!("{value:.1}"))
        };
        let changes: Vec<String> = metric
            .change_pct
            .iter()
            .map(|change| format!("{change:+.1}%"))
            .collect();
        let _ = writeln!(
            output,
            "| `{}/{}` | {} | {} | {}{} | {} |",
            metric.suite,
            metric.name,
            median(&metric.previous),
            median(&metric.current),
            changes.join(", "),
            if metric.regression {
                " **regression**"
            } else {
                ""
            },
            metric
                .threshold_pct
                .map_or_else(|| "any increase".into(), |percent| format!("+{percent}%")),
        );
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metric(current: &[f64], previous: &[f64], threshold_pct: Option<f64>) -> Metric {
        Metric {
            suite: "index".into(),
            name: "metric".into(),
            current: current.to_vec(),
            previous: previous.to_vec(),
            threshold_pct,
            ..Metric::default()
        }
    }

    fn is_regression(mut metric: Metric, repeat: bool) -> bool {
        judge(&mut metric, 3, repeat);
        metric.regression
    }

    #[test]
    fn a_slowdown_counts_only_if_every_round_shows_it() {
        let previous = [100.0; 3];
        let slower = metric(&[120.0, 111.0, 130.0], &previous, Some(10.0));
        assert!(is_regression(slower.clone(), false));
        assert!(!is_regression(slower, true), "unchanged sources");
        let once = metric(&[120.0, 105.0, 130.0], &previous, Some(10.0));
        assert!(!is_regression(once, false));
        let missing = metric(&[120.0, 120.0], &previous, Some(10.0));
        assert!(!is_regression(missing, false), "a round is missing");
        assert!(!is_regression(metric(&[120.0; 3], &[], Some(10.0)), false));
    }

    #[test]
    fn any_new_empty_query_is_a_regression() {
        assert!(is_regression(metric(&[1.0; 3], &[0.0; 3], None), false));
        assert!(!is_regression(metric(&[1.0; 3], &[1.0; 3], None), false));
        assert!(!is_regression(metric(&[0.0; 3], &[1.0; 3], None), false));
    }

    fn report(date: &str) -> Report {
        let mut slower = metric(&[120.0; 3], &[100.0; 3], Some(10.0));
        judge(&mut slower, 3, false);
        Report {
            schema: SCHEMA.into(),
            date: date.into(),
            status: "compared".into(),
            note: None,
            current: Sources::default(),
            previous: None,
            fixture_revision: String::new(),
            rounds: 3,
            manifest: None,
            metrics: vec![slower],
            regressions: Vec::new(),
            failures: Vec::new(),
            skips: BTreeMap::new(),
            passed: false,
        }
    }

    #[test]
    fn the_trend_has_all_reports_in_order() {
        let history = tempfile::tempdir().unwrap();
        write_json(&history.path().join("b.json"), &report("2026-12-27")).unwrap();
        write_json(&history.path().join("a.json"), &report("2026-12-20")).unwrap();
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
