//! Reproducibility manifest recorded with every benchmark run.

use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokensave_core::db::migrations::read_schema_version;
use tokensave_core::host as core_host;
use tokensave_core::tokensave::{current_timestamp, TokenSave};

pub(crate) fn format_rfc3339(unix_secs: i64) -> String {
    let days = unix_secs.div_euclid(86_400);
    let secs_of_day = unix_secs.rem_euclid(86_400);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;
    // Howard Hinnant's civil-from-days algorithm (UTC).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}Z")
}

use crate::host;
use crate::process;

/// Runner version with the Core and MCP that it was built with. Reports store
/// the `--version` of an external binary, so they then name these commits.
pub const VERSION: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    " (",
    env!("TOKENSAVE_BENCH_ORIGINS"),
    ")"
);

pub const RESULT_SCHEMA: &str = "tokensave-benchmarks/1";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildInfo {
    pub bench_version: String,
    /// Commit of the benchmark code when it was built.
    #[serde(default)]
    pub bench_repo_commit: Option<String>,
    /// Whether the code had uncommitted changes when it was built.
    #[serde(default)]
    pub bench_repo_dirty: Option<bool>,
    /// `published` when Core and MCP are crates.io releases, `source` when
    /// both come from Git or a local path, and otherwise `mixed`.
    #[serde(default)]
    pub dependencies: String,
    pub core_version: String,
    pub mcp_version: String,
    pub host_version: String,
    pub rustc_version: String,
    pub cargo_lock_sha256: String,
    pub feature_tier: String,
    pub build_profile: String,
    pub opt_level: String,
    pub target: String,
    pub db_backend: String,
    pub db_backend_kind: String,
    pub libsql_version: String,
    pub extraction_mode: String,
    /// `registry`, `git` or `path` (a local override such as the
    /// workspace's `patch.crates-io` config).
    #[serde(default)]
    pub core_source: String,
    /// Git commit for a `git` source, or `TOKENSAVE_BENCH_CORE_REVISION` at
    /// build time for a `path` override; empty when unknown.
    #[serde(default)]
    pub core_revision: String,
    #[serde(default)]
    pub mcp_source: String,
    #[serde(default)]
    pub mcp_revision: String,
    #[serde(default)]
    pub core_repository: String,
    #[serde(default)]
    pub mcp_repository: String,
    /// `repository`, or `mirror` when `cargo source-bench` took the commit
    /// from another source, where it may not be on the upstream `main`.
    #[serde(default)]
    pub core_fetched_from: String,
    #[serde(default)]
    pub mcp_fetched_from: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HardwareInfo {
    pub os: String,
    pub kernel: Option<String>,
    pub arch: String,
    pub cpu_brand: Option<String>,
    /// `None` when the hardware information could not be collected.
    pub logical_cpus: Option<usize>,
    /// `None` when the hardware information could not be collected.
    pub total_memory_bytes: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecutionInfo {
    /// `"native"` (in-process `tokensave-core` / `tokensave-mcp`) or `"external"`.
    pub mode: String,
    pub external_binary: Option<String>,
    pub external_version: Option<String>,
    pub external_sha256: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DatasetRevision {
    pub name: String,
    pub source: String,
    pub git_ref: Option<String>,
    pub commit: Option<String>,
    pub tracked_files: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunManifest {
    pub schema: String,
    pub suite: String,
    pub timestamp_unix: i64,
    pub timestamp_utc: String,
    pub bench_repo_commit: Option<String>,
    pub bench_repo_dirty: Option<bool>,
    pub build: BuildInfo,
    pub sqlite_version: Option<String>,
    pub db_schema_version: Option<u32>,
    pub hardware: HardwareInfo,
    pub execution: ExecutionInfo,
    pub cpu_usage_profile: String,
    pub memory_usage_profile: String,
    pub cache_state: String,
    pub random_seed: Option<u64>,
    pub warmup_count: usize,
    pub repetition_count: usize,
    pub datasets: Vec<DatasetRevision>,
    pub methodology_disclosures: Vec<String>,
}

impl BuildInfo {
    pub fn current() -> Self {
        let commit = env!("TOKENSAVE_BENCH_BENCH_REPO_COMMIT");
        Self {
            bench_version: env!("CARGO_PKG_VERSION").to_string(),
            bench_repo_commit: (!commit.is_empty()).then(|| commit.to_string()),
            bench_repo_dirty: env!("TOKENSAVE_BENCH_BENCH_REPO_DIRTY").parse().ok(),
            dependencies: dependencies().to_string(),
            core_version: core_host::CORE_VERSION.to_string(),
            mcp_version: tokensave_mcp::VERSION.to_string(),
            host_version: core_host::version().to_string(),
            rustc_version: env!("TOKENSAVE_BENCH_RUSTC_VERSION").to_string(),
            cargo_lock_sha256: env!("TOKENSAVE_BENCH_CARGO_LOCK_SHA256").to_string(),
            feature_tier: env!("TOKENSAVE_BENCH_FEATURE_TIER").to_string(),
            build_profile: env!("TOKENSAVE_BENCH_BUILD_PROFILE").to_string(),
            opt_level: env!("TOKENSAVE_BENCH_OPT_LEVEL").to_string(),
            target: env!("TOKENSAVE_BENCH_TARGET").to_string(),
            db_backend: env!("TOKENSAVE_BENCH_LIBSQL_BACKEND").to_string(),
            db_backend_kind: env!("TOKENSAVE_BENCH_LIBSQL_BACKEND_KIND").to_string(),
            libsql_version: env!("TOKENSAVE_BENCH_LIBSQL_VERSION").to_string(),
            extraction_mode: host::extraction_mode().to_string(),
            core_source: env!("TOKENSAVE_BENCH_CORE_SOURCE").to_string(),
            core_revision: env!("TOKENSAVE_BENCH_CORE_REVISION").to_string(),
            mcp_source: env!("TOKENSAVE_BENCH_MCP_SOURCE").to_string(),
            mcp_revision: env!("TOKENSAVE_BENCH_MCP_REVISION").to_string(),
            core_repository: env!("TOKENSAVE_BENCH_CORE_REPOSITORY").to_string(),
            mcp_repository: env!("TOKENSAVE_BENCH_MCP_REPOSITORY").to_string(),
            core_fetched_from: env!("TOKENSAVE_BENCH_CORE_FETCHED_FROM").to_string(),
            mcp_fetched_from: env!("TOKENSAVE_BENCH_MCP_FETCHED_FROM").to_string(),
        }
    }
}

/// Where Core and MCP come from. See [`BuildInfo::dependencies`].
fn dependencies() -> &'static str {
    dependency_kind(
        env!("TOKENSAVE_BENCH_CORE_SOURCE"),
        env!("TOKENSAVE_BENCH_MCP_SOURCE"),
    )
}

fn dependency_kind(core: &str, mcp: &str) -> &'static str {
    let from_source = |source: &str| matches!(source, "git" | "path");
    match (core, mcp) {
        ("registry", "registry") => "published",
        _ if from_source(core) && from_source(mcp) => "source",
        _ => "mixed",
    }
}

/// The program that a benchmark tests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tested {
    /// The Core and MCP that the runner was built with.
    Runner,
    /// A program given on the command line.
    External,
    /// The Core and MCP that a `cargo bench` target was built with.
    CargoBench,
}

/// A line for stderr when this runner does not have both Core and MCP from
/// source.
pub fn published_notice(tested: Tested) -> Option<String> {
    let origins = env!("TOKENSAVE_BENCH_ORIGINS");
    (dependencies() != "source").then(|| match tested {
        Tested::Runner => format!(
            "tokensave-bench: this tests {origins}, not the latest main. \
             For main, use `cargo source-bench -- <command>`."
        ),
        Tested::CargoBench => format!(
            "This tests {origins}, not the latest main. For main, run it in a \
             workspace from `cargo source-bench --output DIRECTORY`."
        ),
        Tested::External => format!(
            "tokensave-bench: this tests the program that you pass. \
             The runner itself was built with {origins}."
        ),
    })
}

impl HardwareInfo {
    pub fn collect() -> Self {
        let sys = sysinfo::System::new_with_specifics(
            sysinfo::RefreshKind::nothing()
                .with_memory(sysinfo::MemoryRefreshKind::nothing().with_ram())
                .with_cpu(sysinfo::CpuRefreshKind::nothing()),
        );
        Self::from_system(sys.ok().as_ref())
    }

    /// The processor count for text reports, or `unknown`.
    pub fn logical_cpus_label(&self) -> String {
        self.logical_cpus
            .map_or_else(|| "unknown".to_string(), |count| count.to_string())
    }

    /// Describes `system`, or only the operating system when sysinfo could not
    /// initialize. A count or size of zero is not a measurement, so it is `None`.
    fn from_system(system: Option<&sysinfo::System>) -> Self {
        let cpus = system.map_or(&[][..], sysinfo::System::cpus);
        let cpu_brand = cpus.first().map(|c| c.brand().trim().to_string());
        Self {
            os: sysinfo::System::long_os_version()
                .unwrap_or_else(|_| std::env::consts::OS.to_string()),
            kernel: sysinfo::System::kernel_version().ok(),
            arch: std::env::consts::ARCH.to_string(),
            cpu_brand,
            logical_cpus: Some(cpus.len()).filter(|&count| count > 0),
            total_memory_bytes: system
                .map(sysinfo::System::total_memory)
                .filter(|&bytes| bytes > 0),
        }
    }
}

pub fn git_stdout(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

pub fn file_sha256(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    Some(hex::encode(hasher.finalize()))
}

pub async fn query_db_info(cg: &TokenSave) -> (Option<String>, Option<u32>) {
    let sqlite_version = match cg
        .db()
        .conn()
        .query("SELECT sqlite_version()", ())
        .await
    {
        Ok(mut rows) => rows
            .next()
            .await
            .ok()
            .flatten()
            .and_then(|row| row.get::<String>(0).ok()),
        Err(_) => None,
    };
    let schema_version = read_schema_version(cg.db().conn()).await.ok();
    (sqlite_version, schema_version)
}

pub async fn detect_external_execution(binary: &Path) -> ExecutionInfo {
    let mut command = Command::new(binary);
    command.arg("--version");
    let version = process::output(command, Duration::from_secs(60))
        .await
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
    let sha256 = file_sha256(binary);
    ExecutionInfo {
        mode: "external".to_string(),
        external_binary: Some(binary.display().to_string()),
        external_version: version,
        external_sha256: sha256,
    }
}

pub fn native_execution() -> ExecutionInfo {
    ExecutionInfo {
        mode: "native".to_string(),
        external_binary: None,
        external_version: None,
        external_sha256: None,
    }
}

pub fn build_manifest(
    suite: &str,
    execution: ExecutionInfo,
    sqlite_version: Option<String>,
    db_schema_version: Option<u32>,
    cpu_usage_profile: &str,
    cache_state: &str,
    random_seed: Option<u64>,
    warmup_count: usize,
    repetition_count: usize,
    datasets: Vec<DatasetRevision>,
    mut disclosures: Vec<String>,
) -> RunManifest {
    let ts = current_timestamp();
    let build = BuildInfo::current();

    if execution.mode == "native" && build.extraction_mode == "in-process" {
        disclosures.push(
            "Native tokensave-bench runs extraction in-process (Rayon) because \
             tokensave-core gates subprocess workers on executable stem == 'tokensave'."
                .to_string(),
        );
    }

    RunManifest {
        schema: RESULT_SCHEMA.to_string(),
        suite: suite.to_string(),
        timestamp_unix: ts,
        timestamp_utc: format_rfc3339(ts),
        bench_repo_commit: build.bench_repo_commit.clone(),
        bench_repo_dirty: build.bench_repo_dirty,
        build,
        sqlite_version,
        db_schema_version,
        hardware: HardwareInfo::collect(),
        execution,
        cpu_usage_profile: cpu_usage_profile.to_string(),
        memory_usage_profile: "balanced".to_string(),
        cache_state: cache_state.to_string(),
        random_seed,
        warmup_count,
        repetition_count,
        datasets,
        methodology_disclosures: disclosures,
    }
}

/// Where Criterion keeps its results, matching Criterion 0.5's precedence:
/// `CRITERION_HOME`, then `CARGO_TARGET_DIR/criterion`, then
/// `target/criterion`. Cargo sets `CRITERION_HOME` from `.cargo/config.toml`,
/// unless the caller did.
pub fn criterion_directory() -> PathBuf {
    criterion_directory_from(
        std::env::var_os("CRITERION_HOME").as_deref(),
        std::env::var_os("CARGO_TARGET_DIR").as_deref(),
    )
}

fn criterion_directory_from(
    criterion_home: Option<&OsStr>,
    cargo_target_dir: Option<&OsStr>,
) -> PathBuf {
    if let Some(home) = criterion_home.filter(|value| !value.is_empty()) {
        PathBuf::from(home)
    } else if let Some(target_dir) = cargo_target_dir.filter(|value| !value.is_empty()) {
        PathBuf::from(target_dir).join("criterion")
    } else {
        PathBuf::from("target/criterion")
    }
}

/// Configured sample count after Criterion 0.5 has validated its arguments.
/// A positional filter following `--` cannot override the sample count.
pub fn criterion_sample_size(arguments: &[String], default: usize) -> usize {
    let mut args = arguments.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        let value = match arg {
            "--" => break,
            "--sample-size" => args.next(),
            _ => arg.strip_prefix("--sample-size="),
        };
        if let Some(size) = value.and_then(|text| text.parse().ok()) {
            return size;
        }
    }
    default
}

/// Whether Criterion measures and stores results with these arguments. It only
/// tests every benchmark once if Cargo does not pass `--bench`, and skips
/// saving under `--load-baseline` or `--discard-baseline`.
pub fn criterion_stores_results(arguments: &[String]) -> bool {
    let has = |option: &str| {
        arguments
            .iter()
            .any(|argument| argument.split('=').next() == Some(option))
    };
    has("--bench")
        && ![
            "--test",
            "--list",
            "--profile-time",
            "--load-baseline",
            "--discard-baseline",
        ]
        .into_iter()
        .any(has)
}

impl RunManifest {
    /// Writes the manifest of a `cargo bench` target, which has no report of its
    /// own, to `<name>.manifest.json` in `directory`.
    pub fn write(&self, directory: &Path, name: &str) -> io::Result<PathBuf> {
        std::fs::create_dir_all(directory)?;
        let path = directory.join(format!("{name}.manifest.json"));
        std::fs::write(&path, serde_json::to_string_pretty(self)? + "\n")?;
        Ok(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hardware_that_cannot_be_collected_is_null_and_not_zero() {
        let hardware = serde_json::to_value(HardwareInfo::from_system(None))
            .expect("hardware information serializes");
        for field in ["cpu_brand", "logical_cpus", "total_memory_bytes"] {
            assert_eq!(
                hardware.get(field),
                Some(&serde_json::Value::Null),
                "{field}"
            );
        }
    }

    #[test]
    fn collected_hardware_has_processors_and_memory() {
        let hardware = HardwareInfo::collect();
        assert!(hardware.logical_cpus.is_some(), "{hardware:?}");
        assert!(hardware.total_memory_bytes.is_some(), "{hardware:?}");
    }

    #[test]
    fn a_cargo_bench_manifest_names_the_commits_and_datasets() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let dataset = DatasetRevision {
            name: "example".to_string(),
            source: "https://example.com/example".to_string(),
            git_ref: Some("v1".to_string()),
            commit: Some("0123456789abcdef0123456789abcdef01234567".to_string()),
            tracked_files: None,
        };
        let manifest = build_manifest(
            "large-repos",
            native_execution(),
            None,
            None,
            "balanced",
            "warm",
            None,
            0,
            10,
            vec![dataset],
            Vec::new(),
        );
        let path = manifest
            .write(&directory.path().join("criterion"), "large-repos")
            .expect("written manifest");
        assert!(path.ends_with("criterion/large-repos.manifest.json"));
        let text = std::fs::read_to_string(path).expect("readable manifest");
        let read: RunManifest = serde_json::from_str(&text).expect("valid manifest");
        assert_eq!(read.build.core_revision, manifest.build.core_revision);
        assert_eq!(read.build.mcp_revision, manifest.build.mcp_revision);
        assert_eq!(read.datasets[0].commit, manifest.datasets[0].commit);
    }

    #[test]
    fn criterion_samples_follow_the_command_line() {
        let samples = |args: &[&str]| {
            let args: Vec<_> = args.iter().map(ToString::to_string).collect();
            criterion_sample_size(&args, 10)
        };
        assert_eq!(samples(&["--bench"]), 10);
        assert_eq!(samples(&["filter", "--sample-size", "24", "--bench"]), 24);
        assert_eq!(samples(&["--bench", "--sample-size=17"]), 17);
        assert_eq!(samples(&["--bench", "--", "--sample-size=17"]), 10);
    }

    #[test]
    fn only_runs_that_store_results_need_a_manifest() {
        let stores = |arguments: &[&str]| {
            let arguments: Vec<String> = arguments.iter().map(ToString::to_string).collect();
            criterion_stores_results(&arguments)
        };
        assert!(stores(&["scipy/", "--bench"]));
        assert!(stores(&["--save-baseline", "before", "--bench"]));
        assert!(!stores(&[]));
        assert!(!stores(&["--test", "--bench"]));
        assert!(!stores(&["--list", "--bench"]));
        assert!(!stores(&["--profile-time=5", "--bench"]));
        assert!(!stores(&["--load-baseline", "before", "--bench"]));
        assert!(!stores(&["--discard-baseline", "--bench"]));
    }

    #[test]
    fn criterion_directory_follows_criterion_precedence() {
        let home = Some(OsStr::new("/tmp/custom-criterion"));
        let target = Some(OsStr::new("/tmp/custom-target"));
        let empty = Some(OsStr::new(""));
        assert_eq!(
            criterion_directory_from(home, target),
            PathBuf::from("/tmp/custom-criterion")
        );
        assert_eq!(
            criterion_directory_from(None, target),
            PathBuf::from("/tmp/custom-target/criterion")
        );
        assert_eq!(
            criterion_directory_from(empty, target),
            PathBuf::from("/tmp/custom-target/criterion")
        );
        assert_eq!(
            criterion_directory_from(empty, empty),
            PathBuf::from("target/criterion")
        );
        assert_eq!(
            criterion_directory_from(None, None),
            PathBuf::from("target/criterion")
        );
    }

    #[test]
    fn labels_where_core_and_mcp_come_from() {
        assert_eq!(dependency_kind("registry", "registry"), "published");
        assert_eq!(dependency_kind("path", "path"), "source");
        assert_eq!(dependency_kind("git", "path"), "source");
        assert_eq!(dependency_kind("path", "registry"), "mixed");
        assert_eq!(dependency_kind("registry", "git"), "mixed");
        assert_eq!(dependency_kind("unknown", "path"), "mixed");
    }

    #[test]
    fn the_notice_and_the_version_name_what_was_built() {
        let build = BuildInfo::current();
        for tested in [Tested::Runner, Tested::External, Tested::CargoBench] {
            let silent = published_notice(tested).is_none();
            assert_eq!(silent, build.dependencies == "source");
        }
        if let Some(notice) = published_notice(Tested::External) {
            assert!(!notice.contains("source-bench"), "{notice}");
        }
        for (source, version, revision) in [
            (
                &build.core_source,
                &build.core_version,
                &build.core_revision,
            ),
            (&build.mcp_source, &build.mcp_version, &build.mcp_revision),
        ] {
            let expected = if source == "registry" {
                version
            } else {
                revision
            };
            assert!(VERSION.contains(expected), "{VERSION} lacks {expected}");
        }
    }

    #[test]
    fn earlier_reports_without_the_new_fields_can_be_read() -> serde_json::Result<()> {
        let mut build = serde_json::to_value(BuildInfo::current())?;
        if let Some(fields) = build.as_object_mut() {
            for field in ["bench_repo_commit", "bench_repo_dirty", "dependencies"] {
                assert!(fields.remove(field).is_some());
            }
        }
        let build: BuildInfo = serde_json::from_value(build)?;
        assert_eq!(build.bench_repo_commit, None);
        assert!(build.dependencies.is_empty());
        Ok(())
    }
}
