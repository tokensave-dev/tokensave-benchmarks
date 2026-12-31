//! The retrieval benchmark on four pinned repositories, through the public
//! commands of any TokenSave binary.
//!
//! Each run builds a new index in an isolated home. The files that it writes are
//! the input of `benchmarks/retrieval/summarize.py`.

use std::fmt::Write;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use clap::Args;
use serde_json::Value;

use crate::isolation::IsolatedEnv;
use crate::manifest::{self, BuildInfo, HardwareInfo};
use crate::plugin_hooks::{check_out, checked};

/// A repository of the benchmark of December 6, 2026. Change the commit only
/// together with the baseline.
struct Repository {
    name: &'static str,
    url: &'static str,
    tag: &'static str,
    commit: &'static str,
}

const REPOSITORIES: [Repository; 4] = [
    // The history of tokensave-cli was rewritten after that run, which had commit
    // 52f8a3c8f22a4c8df818b5244faecd5ecdb92dcd. Both commits have the same tree
    // (5c06eadd097d8f4f634e477e2c3c0782eaff8500), so results stay comparable.
    Repository {
        name: "tokensave",
        url: "https://github.com/tokensave-dev/tokensave-cli.git",
        tag: "v7.19.1",
        commit: "8efb470c5322f76ad12100474070ed60260355c8",
    },
    Repository {
        name: "fastapi",
        url: "https://github.com/fastapi/fastapi.git",
        tag: "0.165.2",
        commit: "0124309edd2a59c8413716739e267c4f4e6e2d14",
    },
    Repository {
        name: "ripgrep",
        url: "https://github.com/BurntSushi/ripgrep.git",
        tag: "16.0.0",
        commit: "669cb4c755db20b26c3af3d923c042ae224c7496",
    },
    Repository {
        name: "vue-core",
        url: "https://github.com/vuejs/core.git",
        tag: "v3.5.47",
        commit: "4d464dc86a2861b6bc2aff36c3a5850ccb2d3f7c",
    },
];

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Args)]
pub struct RetrievalReposArgs {
    /// `tokensave`, or `tokensave-bench` for the sources that it was built with.
    #[arg(long = "external-bin")]
    binary: PathBuf,
    /// Keeps the checkouts in `repos/`, and uses the ones that are there.
    #[arg(long)]
    work: PathBuf,
    /// Empty or new directory for the reports.
    #[arg(long)]
    output: PathBuf,
    /// Independent index builds of each repository.
    #[arg(long, default_value_t = 5)]
    runs: u32,
    #[arg(long, default_value = "balanced")]
    cpu_usage: String,
    /// Run only these repositories.
    #[arg(long, value_delimiter = ',')]
    only: Vec<String>,
}

pub async fn run(args: RetrievalReposArgs) -> std::result::Result<bool, String> {
    execute(args).await.map_err(|error| error.to_string())
}

fn select(only: &[String]) -> Result<Vec<&'static Repository>> {
    if let Some(name) = only
        .iter()
        .find(|name| REPOSITORIES.iter().all(|repo| repo.name != **name))
    {
        return Err(format!("unknown repository {name}").into());
    }
    Ok(REPOSITORIES
        .iter()
        .filter(|repo| only.is_empty() || only.iter().any(|name| name == repo.name))
        .collect())
}

/// Creates the directory. Earlier reports are never mixed with new ones.
fn create_empty(directory: &Path) -> Result<()> {
    fs::create_dir_all(directory)?;
    if fs::read_dir(directory)?.next().is_some() {
        return Err(format!("{} is not empty", directory.display()).into());
    }
    Ok(())
}

async fn execute(args: RetrievalReposArgs) -> Result<bool> {
    if args.runs == 0 {
        return Err("--runs must be positive".into());
    }
    let repositories = select(&args.only)?;
    let binary = args.binary.canonicalize()?;
    create_empty(&args.output)?;
    let clones = args.work.join("repos");
    fs::create_dir_all(&clones)?;
    let clones = clones.canonicalize()?;

    let iso = IsolatedEnv::new(&args.cpu_usage)?;
    let version = checked(&iso, &clones, &binary, &["--version"]).await?;
    let hash = manifest::file_sha256(&binary).ok_or("could not hash the external binary")?;
    let hardware = HardwareInfo::collect();
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let mut info = String::new();
    writeln!(info, "date: {}", manifest::format_rfc3339(now.try_into()?))?;
    writeln!(info, "binary: {} sha256 {hash}", version.trim())?;
    let kernel = hardware.kernel.as_deref().unwrap_or_default();
    writeln!(
        info,
        "host: {} {kernel} {}, {} CPUs",
        hardware.os,
        hardware.arch,
        hardware.logical_cpus_label()
    )?;
    let runner = serde_json::to_string(&BuildInfo::current())?;
    writeln!(info, "runner_build: {runner}")?;
    writeln!(info, "runs: {}", args.runs)?;
    writeln!(
        info,
        "profiles: cpu_usage={} memory_usage=balanced (project default)",
        args.cpu_usage
    )?;
    let info_file = args.output.join("run-info.txt");
    fs::write(&info_file, &info)?;

    for repository in repositories {
        let clone = clones.join(repository.name);
        let files = prepare(&iso, repository, &clone).await?;
        for run in 1..=args.runs {
            println!("{} run {run}", repository.name);
            let (indexing, report) = measure(&binary, &clone, &args.cpu_usage)
                .await
                .map_err(|error| format!("{} run {run}: {error}", repository.name))?;
            let file = args
                .output
                .join(format!("{}-run{run}.json", repository.name));
            fs::write(file, report)?;
            writeln!(
                info,
                "{} run={run} ref={} commit={} files={files} init_s={:.9}",
                repository.name,
                repository.tag,
                repository.commit,
                indexing.as_secs_f64()
            )?;
            fs::write(&info_file, &info)?;
        }
    }
    info.push_str("done\n");
    fs::write(&info_file, &info)?;
    Ok(true)
}

/// Checks the repository out if needed, and returns the number of tracked files.
async fn prepare(iso: &IsolatedEnv, repository: &Repository, clone: &Path) -> Result<usize> {
    if !clone.join(".git").exists() {
        // An interrupted checkout must not look like a complete one in the next run.
        let partial = clone.with_extension("partial");
        if partial.exists() {
            fs::remove_dir_all(&partial)?;
        }
        check_out(iso, &partial, None, repository.url, repository.commit).await?;
        fs::rename(&partial, clone)?;
    }
    let git = Path::new("git");
    let head = checked(iso, clone, git, &["rev-parse", "HEAD"]).await?;
    if head.trim() != repository.commit {
        return Err(format!(
            "{} has commit {}, expected {} ({})",
            clone.display(),
            head.trim(),
            repository.commit,
            repository.tag
        )
        .into());
    }
    let files = checked(iso, clone, git, &["ls-files"]).await?;
    Ok(files.lines().count())
}

/// Builds the index in a new home and returns the time and the JSON report.
async fn measure(binary: &Path, clone: &Path, cpu_usage: &str) -> Result<(Duration, String)> {
    let iso = IsolatedEnv::new(cpu_usage)?;
    match fs::remove_dir_all(clone.join(".tokensave")) {
        Err(error) if error.kind() != ErrorKind::NotFound => return Err(error.into()),
        _ => {}
    }
    let started = Instant::now();
    let init = ["init", "--no-git-hook", "--cpu-usage", cpu_usage];
    checked(&iso, clone, binary, &init).await?;
    let indexing = started.elapsed();
    let report = checked(&iso, clone, binary, &["bench", "--json"]).await?;
    let parsed: Value = serde_json::from_str(&report)?;
    if parsed["results"].as_array().is_none_or(Vec::is_empty) {
        return Err("the report has no results".into());
    }
    Ok((indexing, report))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repositories_are_pinned_and_selected_by_name() {
        assert!(REPOSITORIES.iter().all(|repo| repo.commit.len() == 40));
        assert_eq!(select(&[]).unwrap().len(), 4);
        let one = select(&["ripgrep".to_owned()]).unwrap();
        assert_eq!(one[0].tag, "16.0.0");
        assert!(select(&["rg".to_owned()]).is_err());
    }

    #[tokio::test]
    async fn a_failed_checkout_does_not_block_the_next_run() {
        let iso = IsolatedEnv::new("balanced").unwrap();
        let directory = tempfile::tempdir().unwrap();
        let clone = directory.path().join("ripgrep");
        let missing = directory.path().join("missing");
        let broken = Repository {
            name: "ripgrep",
            url: Box::leak(missing.display().to_string().into_boxed_str()),
            tag: "16.0.0",
            commit: REPOSITORIES[0].commit,
        };
        for _ in 0..2 {
            let error = prepare(&iso, &broken, &clone).await.unwrap_err();
            assert!(error.to_string().contains("fetch"), "{error}");
            assert!(!clone.exists());
        }
    }

    #[test]
    fn a_directory_with_earlier_reports_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let output = directory.path().join("new/output");
        create_empty(&output).unwrap();
        fs::write(output.join("run-info.txt"), "").unwrap();
        assert!(create_empty(&output).is_err());
    }
}
