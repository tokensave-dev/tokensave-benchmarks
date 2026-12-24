//! Prepares the benchmark workspace from Core and MCP source, and optionally
//! builds and runs `tokensave-bench` from it.

mod runner;

use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{self, Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use clap::{Parser, ValueEnum};
use serde_json::{json, Value};
use toml::Value as Toml;

const CORE_URL: &str = "https://github.com/tokensave-dev/tokensave-core.git";
const MCP_URL: &str = "https://github.com/tokensave-dev/tokensave-mcp.git";
const MAIN: &str = "refs/heads/main";
type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[derive(Clone, Copy, ValueEnum)]
enum Tier {
    Lite,
    Medium,
    Full,
}

impl Tier {
    fn name(self) -> &'static str {
        match self {
            Self::Lite => "lite",
            Self::Medium => "medium",
            Self::Full => "full",
        }
    }
}

#[derive(Parser)]
#[command(
    about = "Prepare a verified, locked benchmark workspace from Core and MCP source",
    after_help = "Example: cargo source-bench --patched -- index --project src --runs 3"
)]
struct Options {
    /// New directory for the prepared workspace. Without it, a run uses a new
    /// folder under target/source-bench.
    #[arg(long, required_unless_present = "command")]
    output: Option<PathBuf>,
    #[arg(long, default_value = MAIN)]
    core_ref: String,
    #[arg(long, default_value = MAIN)]
    mcp_ref: String,
    /// Optional local Git mirror for fetching the requested Core ref.
    #[arg(long, default_value = CORE_URL)]
    core_source: String,
    /// Optional local Git mirror for fetching the requested MCP ref.
    #[arg(long, default_value = MCP_URL)]
    mcp_source: String,
    #[arg(long, value_enum, default_value = "full")]
    tier: Tier,
    #[arg(long)]
    patched: bool,
    /// Use only Cargo's local dependency cache.
    #[arg(long)]
    offline: bool,
    /// Build tokensave-bench from the prepared workspace, and run it with
    /// these arguments.
    #[arg(last = true)]
    command: Vec<OsString>,
}

/// A verified workspace. The commits stay fixed, also if the branches move.
struct Prepared {
    directory: PathBuf,
    bench_sha: String,
    core_sha: String,
    mcp_sha: String,
    tier: Tier,
    patched: bool,
    offline: bool,
}

fn main() {
    match execute(&Options::parse()) {
        Ok(code) => process::exit(code),
        Err(error) => {
            eprintln!("source-bench: {error}");
            process::exit(1);
        }
    }
}

/// Returns the exit code of the benchmark, or 0 if there is none to run.
fn execute(options: &Options) -> Result<i32> {
    // Not canonicalized, because that gives verbatim paths on Windows, which
    // some programs cannot open.
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .ok_or("this program is not in the benchmark repository")?;
    let runs = source.join("target/source-bench");
    let output = match &options.output {
        Some(output) => output.clone(),
        None => runs.join(run_name()?),
    };
    let prepared = prepare(options, source, &output)?;
    if options.command.is_empty() {
        return Ok(0);
    }
    let target = match std::env::var_os("CARGO_TARGET_DIR") {
        Some(directory) => std::path::absolute(directory)?,
        None => runs.join("build"),
    };
    let runner = prepared.build(&target)?;
    runner.run(&prepared, &options.command)
}

fn run_name() -> Result<String> {
    let seconds = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    Ok(format!("run-{seconds}-{}", process::id()))
}

fn prepare(options: &Options, source: &Path, output: &Path) -> Result<Prepared> {
    let output = std::path::absolute(output)?;
    if output.symlink_metadata().is_ok() {
        return Err(format!("output already exists: {}", output.display()).into());
    }
    let parent = output.parent().ok_or("output needs a parent directory")?;
    fs::create_dir_all(parent)?;
    let staging = tempfile::tempdir_in(parent)?;
    let workspace = staging.path().join("workspace");
    fs::create_dir(&workspace)?;

    let core = workspace.join("core");
    let mcp = workspace.join("mcp");
    let benchmarks = workspace.join("benchmarks");
    let core_result = checkout(&core, &options.core_source, &options.core_ref);
    let mcp_result = checkout(&mcp, &options.mcp_source, &options.mcp_ref);
    let (core_sha, mcp_sha) = match (core_result, mcp_result) {
        (Ok(core), Ok(mcp)) => (core, mcp),
        (core, mcp) => {
            return Err(format!(
                "Core {} at {}: {}; MCP {} at {}: {}",
                options.core_source,
                options.core_ref,
                resolution(core),
                options.mcp_source,
                options.mcp_ref,
                resolution(mcp)
            )
            .into());
        }
    };

    for (name, source, upstream, reference) in [
        ("Core", &options.core_source, CORE_URL, &options.core_ref),
        ("MCP", &options.mcp_source, MCP_URL, &options.mcp_ref),
    ] {
        if let Some(notice) = mirror_notice(name, source, upstream, reference) {
            eprintln!("{notice}");
        }
    }

    let configure = || -> Result<String> {
        let bench_sha = git(source, &["rev-parse", "HEAD"])?;
        let bench_dirty =
            !git(source, &["status", "--porcelain", "--untracked-files=no"])?.is_empty();
        copy_tracked(source, &benchmarks)?;
        replace_dependencies(
            &benchmarks,
            &[("tokensave-core", "../core"), ("tokensave-mcp", "../mcp")],
        )?;
        replace_dependencies(&mcp, &[("tokensave-core", "../core")])?;

        let mut command = cargo();
        command.current_dir(&benchmarks).args([
            "metadata",
            "--format-version",
            "1",
            "--no-default-features",
            "--features",
            options.tier.name(),
        ]);
        if options.patched {
            command.args(["--config", ".cargo/patched-libsql.toml"]);
        }
        if options.offline {
            command.arg("--offline");
        }
        let metadata: Value = serde_json::from_slice(&run(&mut command)?)?;
        let core_package = package(&metadata, "tokensave-core", &core)?;
        let mcp_package = package(&metadata, "tokensave-mcp", &mcp)?;
        let bench_package = package(&metadata, "tokensave-benchmarks", &benchmarks)?;
        verify_edge(&metadata, bench_package, core_package)?;
        verify_edge(&metadata, bench_package, mcp_package)?;
        verify_edge(&metadata, mcp_package, core_package)?;

        let core_from = fetched_from(&options.core_source, CORE_URL);
        let mcp_from = fetched_from(&options.mcp_source, MCP_URL);
        fs::write(benchmarks.join(".source-revisions"), format!(
            "CORE_REVISION={core_sha}\nMCP_REVISION={mcp_sha}\nCORE_REPOSITORY={CORE_URL}\nMCP_REPOSITORY={MCP_URL}\nCORE_FETCHED_FROM={core_from}\nMCP_FETCHED_FROM={mcp_from}\nBENCH_REPO_COMMIT={bench_sha}\nBENCH_REPO_DIRTY={bench_dirty}\n"
        ))?;
        write_file_hashes(source, &workspace)?;
        let provenance = json!({
            "benchmarks": {"commit": bench_sha, "dirty": bench_dirty},
            "core": {"repository": CORE_URL, "fetched_from": core_from, "ref": options.core_ref, "commit": core_sha, "version": core_package["version"]},
            "mcp": {"repository": MCP_URL, "fetched_from": mcp_from, "ref": options.mcp_ref, "commit": mcp_sha, "version": mcp_package["version"]},
            "feature_tier": options.tier.name(),
            "db_backend": backend(options.patched),
        });
        fs::write(
            workspace.join("sources.json"),
            serde_json::to_string_pretty(&provenance)? + "\n",
        )?;
        fs::rename(&workspace, &output)?;
        Ok(bench_sha)
    };
    let bench_sha =
        configure().map_err(|error| format!("Core {core_sha}, MCP {mcp_sha}: {error}"))?;
    eprintln!(
        "Prepared Core {core_sha} and MCP {mcp_sha} in {}",
        output.display()
    );
    Ok(Prepared {
        directory: output,
        bench_sha,
        core_sha,
        mcp_sha,
        tier: options.tier,
        patched: options.patched,
        offline: options.offline,
    })
}

fn backend(patched: bool) -> &'static str {
    if patched {
        "patched"
    } else {
        "registry"
    }
}

fn cargo() -> Command {
    Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
}

/// Whether a commit was fetched from the recorded repository or from a local
/// mirror, whose commits may not exist upstream. Mirror paths are not recorded.
fn fetched_from(source: &str, upstream: &str) -> &'static str {
    if source == upstream {
        "repository"
    } else {
        "mirror"
    }
}

/// `main` of a local clone is the branch as the clone last had it.
fn mirror_notice(name: &str, source: &str, upstream: &str, reference: &str) -> Option<String> {
    (source != upstream && reference == MAIN).then(|| {
        format!(
            "{name}: using main of {source}, which can be older than the published main. In a \
             clone, refs/remotes/origin/main is the main of its last fetch."
        )
    })
}

/// Writes the Git hash of each source file, so that the build can tell whether
/// the workspace was edited. Cargo.lock is left out: reports have its hash.
fn write_file_hashes(source: &Path, workspace: &Path) -> Result<()> {
    let benchmarks = workspace.join("benchmarks");
    let mut paths = Vec::new();
    for (list, prefix) in [
        (source, ""),
        (&workspace.join("core"), "../core/"),
        (&workspace.join("mcp"), "../mcp/"),
    ] {
        let files = run(git_command(list).args(["ls-files", "-z"]))?;
        for name in std::str::from_utf8(&files)?.split_terminator('\0') {
            let path = format!("{prefix}{name}");
            // Links and submodules have no content of their own here.
            let regular = benchmarks.join(&path).symlink_metadata()?.is_file();
            if regular && path != "Cargo.lock" && !path.contains('\n') {
                paths.push(path);
            }
        }
    }
    // Absolute, because Git reads relative ones from the top of a repository
    // that contains the workspace.
    let absolute: String = paths
        .iter()
        .map(|path| format!("{}\n", benchmarks.join(path).display()))
        .collect();
    let list = benchmarks.join(".source-files");
    fs::write(&list, absolute)?;
    let mut command = git_command(&benchmarks);
    command
        .args(["hash-object", "--no-filters", "--stdin-paths"])
        .stdin(fs::File::open(&list)?);
    let output = checked(&mut command)?;
    let hashes = std::str::from_utf8(&output)?;
    let lines: Vec<String> = hashes
        .lines()
        .zip(&paths)
        .map(|(hash, path)| format!("{hash} {path}"))
        .collect();
    if lines.len() != paths.len() {
        return Err("Git did not hash every source file".into());
    }
    fs::write(list, lines.join("\n") + "\n")?;
    Ok(())
}

fn resolution(result: Result<String>) -> String {
    result.unwrap_or_else(|error| error.to_string())
}

fn checkout(path: &Path, source: &str, reference: &str) -> Result<String> {
    let local = Path::new(source);
    let local = local
        .exists()
        .then(|| std::path::absolute(local))
        .transpose()?;
    let remote = local
        .as_deref()
        .map(Path::as_os_str)
        .unwrap_or_else(|| OsStr::new(source));
    fs::create_dir(path)?;
    git(path, &["init", "--quiet", "--template="])?;
    run(git_command(path)
        .args(["fetch", "--quiet", "--depth=1", "--no-tags", "--"])
        .arg(remote)
        .arg(reference))?;
    let commit = git(path, &["rev-parse", "--verify", "FETCH_HEAD^{commit}"])?;
    git(path, &["checkout", "--quiet", "--detach", &commit])?;
    if git(path, &["rev-parse", "HEAD"])? != commit {
        return Err("checkout does not match the fetched commit".into());
    }
    Ok(commit)
}

fn copy_tracked(source: &Path, destination: &Path) -> Result<()> {
    let files = run(git_command(source).args(["ls-files", "-z"]))?;
    for name in std::str::from_utf8(&files)?.split_terminator('\0') {
        let from = source.join(name);
        let to = destination.join(name);
        if !from.symlink_metadata()?.is_file() {
            return Err(format!("expected a tracked regular file: {name}").into());
        }
        fs::create_dir_all(to.parent().ok_or("invalid tracked file path")?)?;
        fs::copy(from, to)?;
    }
    Ok(())
}

fn replace_dependencies(root: &Path, paths: &[(&str, &str)]) -> Result<()> {
    let path = root.join("Cargo.toml");
    let mut manifest: toml::Table = toml::from_str(&fs::read_to_string(&path)?)?;
    for (name, relative) in paths {
        let dependency = manifest
            .get_mut("dependencies")
            .and_then(|deps| deps.get_mut(*name))
            .ok_or_else(|| format!("{} has no direct {name} dependency", path.display()))?;
        if dependency.is_str() {
            *dependency = Toml::Table(toml::Table::new());
        }
        let fields = dependency
            .as_table_mut()
            .ok_or("expected a Cargo dependency table")?;
        for field in [
            "version",
            "git",
            "branch",
            "tag",
            "rev",
            "registry",
            "registry-index",
            "workspace",
        ] {
            fields.remove(field);
        }
        fields.insert("path".into(), Toml::String((*relative).into()));
    }
    fs::write(path, toml::to_string(&manifest)?)?;
    Ok(())
}

fn package<'a>(metadata: &'a Value, name: &str, root: &Path) -> Result<&'a Value> {
    let packages = metadata["packages"]
        .as_array()
        .ok_or("Cargo metadata omitted packages")?;
    let mut matching = packages.iter().filter(|package| package["name"] == name);
    let package = matching
        .next()
        .ok_or_else(|| format!("Cargo did not resolve {name}"))?;
    let manifest = package["manifest_path"]
        .as_str()
        .ok_or("Cargo omitted manifest_path")?;
    if matching.next().is_some()
        || !package["source"].is_null()
        || Path::new(manifest).canonicalize()? != root.join("Cargo.toml").canonicalize()?
    {
        return Err(format!(
            "Cargo did not resolve exactly one {name} from {}",
            root.display()
        )
        .into());
    }
    Ok(package)
}

fn verify_edge(metadata: &Value, parent: &Value, dependency: &Value) -> Result<()> {
    let nodes = metadata["resolve"]["nodes"]
        .as_array()
        .ok_or("Cargo metadata omitted the resolve graph")?;
    let linked = nodes
        .iter()
        .find(|node| node["id"] == parent["id"])
        .and_then(|node| node["dependencies"].as_array())
        .is_some_and(|deps| deps.contains(&dependency["id"]));
    if !linked {
        return Err(format!(
            "Cargo did not link {} to {}",
            parent["name"], dependency["name"]
        )
        .into());
    }
    Ok(())
}

fn git_command(path: &Path) -> Command {
    let mut command = Command::new("git");
    // Set in a Git hook, for example. They could select another repository.
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            command.env_remove(key);
        }
    }
    command
        .current_dir(path)
        .args(["-c", "core.hooksPath="])
        .env("GIT_TERMINAL_PROMPT", "0");
    command
}

fn git(path: &Path, args: &[&str]) -> Result<String> {
    Ok(String::from_utf8(run(git_command(path).args(args))?)?
        .trim()
        .to_owned())
}

fn run(command: &mut Command) -> Result<Vec<u8>> {
    checked(command.stdin(Stdio::null()))
}

fn checked(command: &mut Command) -> Result<Vec<u8>> {
    let output = command.output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "{:?} exited {}: {}",
            command.get_program(),
            output.status,
            stderr.trim()
        )
        .into());
    }
    Ok(output.stdout)
}

#[cfg(test)]
mod tests;
