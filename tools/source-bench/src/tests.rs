use std::sync::{Mutex, MutexGuard, PoisonError};

use super::runner::Runner;
use super::*;

/// One fixture at a time. A program that another test thread starts while a
/// runner is copied could keep the copy open, and it could then not be run.
static FIXTURE: Mutex<()> = Mutex::new(());

/// Local Git repositories with small crates in place of Core, MCP and the
/// benchmarks. They have no other dependencies, so no test needs the network.
struct Fixture {
    scratch: tempfile::TempDir,
    _only: MutexGuard<'static, ()>,
}

/// The real build script, so the tests cover what it writes into a runner.
const BUILD_SCRIPT: &str = include_str!("../../../build.rs");

const FAKE_RUNNER: &str = r##"
fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("info") => {
            let mut fields = Vec::new();
            for (name, value) in [
                ("dependencies", dependencies()),
                ("core_revision", env!("TOKENSAVE_BENCH_CORE_REVISION")),
                ("mcp_revision", env!("TOKENSAVE_BENCH_MCP_REVISION")),
                ("core_fetched_from", env!("TOKENSAVE_BENCH_CORE_FETCHED_FROM")),
                ("bench_repo_commit", env!("TOKENSAVE_BENCH_BENCH_REPO_COMMIT")),
                ("dirty", env!("TOKENSAVE_BENCH_BENCH_REPO_DIRTY")),
                ("cargo_lock_sha256", env!("TOKENSAVE_BENCH_CARGO_LOCK_SHA256")),
                ("feature_tier", env!("TOKENSAVE_BENCH_FEATURE_TIER")),
                ("db_backend_kind", env!("TOKENSAVE_BENCH_LIBSQL_BACKEND_KIND")),
                ("extraction_mode", "in-process"),
                ("rustc_version", "rustc 1.2.3 (abc 2026-01-01)"),
            ] {
                fields.push(format!("{name:?}: {value:?}"));
            }
            println!("{{\"build\": {{{}}}}}", fields.join(", "));
        }
        Some("fail") => std::process::exit(7),
        Some("wait") => {
            let inherited = std::env::var_os("TOKENSAVE_BIN").is_some();
            println!("ready {} {inherited}", std::process::id());
            std::thread::sleep(std::time::Duration::from_secs(60));
        }
        _ => assert_eq!(tokensave_mcp::answer(), tokensave_core::answer()),
    }
}

fn dependencies() -> &'static str {
    match (env!("TOKENSAVE_BENCH_CORE_SOURCE"), env!("TOKENSAVE_BENCH_MCP_SOURCE")) {
        ("path", "path") => "source",
        _ => "other",
    }
}
"##;

impl Fixture {
    fn new() -> Result<Self> {
        let fixture = Self {
            scratch: tempfile::tempdir()?,
            _only: FIXTURE.lock().unwrap_or_else(PoisonError::into_inner),
        };
        let features = "[features]\nlite = []\n";
        let pin = "version = \"=0.1.0\"";
        fixture.repository(
            "core",
            &manifest("tokensave-core", ""),
            "lib.rs",
            "pub fn answer() -> u32 { 1 }",
        )?;
        fixture.repository(
            "mcp",
            &manifest(
                "tokensave-mcp",
                &format!("[dependencies]\ntokensave-core = {{ {pin} }}\n"),
            ),
            "lib.rs",
            "pub fn answer() -> u32 { tokensave_core::answer() }",
        )?;
        fixture.repository(
            "benchmarks",
            &manifest(
                "tokensave-benchmarks",
                &format!(
                    "{features}[[bin]]\nname = \"tokensave-bench\"\npath = \"src/main.rs\"\n\
                     [dependencies]\ntokensave-core = {{ {pin} }}\ntokensave-mcp = {{ {pin} }}\n"
                ),
            ),
            "main.rs",
            FAKE_RUNNER,
        )?;
        fixture.commit("benchmarks", "build.rs", BUILD_SCRIPT)?;
        Ok(fixture)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.scratch.path().join(name)
    }

    fn repository(&self, name: &str, manifest: &str, file: &str, code: &str) -> Result<String> {
        let root = self.path(name);
        fs::create_dir_all(root.join("src"))?;
        git(&root, &["init", "--quiet", "--template=", "-b", "main"])?;
        fs::write(root.join("Cargo.toml"), manifest)?;
        self.commit(name, &format!("src/{file}"), code)
    }

    /// Commits a file on `main` and returns the new commit.
    fn commit(&self, name: &str, file: &str, content: &str) -> Result<String> {
        let root = self.path(name);
        fs::write(root.join(file), content)?;
        git(&root, &["add", "."])?;
        commit(&root, "change")
    }

    fn options(&self, core_ref: &str, mcp_ref: &str) -> Options {
        Options {
            output: None,
            core_ref: core_ref.into(),
            mcp_ref: mcp_ref.into(),
            core_source: self.path("core").display().to_string(),
            mcp_source: self.path("mcp").display().to_string(),
            tier: Tier::Lite,
            patched: false,
            offline: true,
            command: Vec::new(),
        }
    }

    fn prepare(&self, core_ref: &str, output: &str) -> Result<Prepared> {
        prepare(
            &self.options(core_ref, MAIN),
            &self.path("benchmarks"),
            &self.path(output),
        )
    }

    fn build(&self, prepared: &Prepared) -> Result<Runner> {
        prepared.build(&self.path("target"))
    }
}

/// Runs the fake benchmark beside the tests. `Runner::run` replaces the
/// process on Unix, so `run_fixture` tests that in a process of its own.
fn check(runner: &Runner) -> Result<()> {
    run(Command::new(&runner.path).arg("check")).map(drop)
}

fn manifest(name: &str, rest: &str) -> String {
    format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n{rest}")
}

fn commit(root: &Path, message: &str) -> Result<String> {
    let identity = [
        "user.name=Benchmark",
        "user.email=benchmark@example.invalid",
    ];
    git(
        root,
        &[
            "-c",
            identity[0],
            "-c",
            identity[1],
            "-c",
            "commit.gpgSign=false",
            "commit",
            "--allow-empty",
            "--quiet",
            "-m",
            message,
        ],
    )?;
    git(root, &["rev-parse", "HEAD"])
}

fn error_of<T>(result: Result<T>) -> String {
    match result {
        Ok(_) => String::from("no error"),
        Err(error) => error.to_string(),
    }
}

fn assert_names(error: &str, expected: &[&str]) {
    for text in expected {
        assert!(error.contains(text), "{error:?} does not name {text}");
    }
}

#[test]
fn every_run_takes_the_main_of_its_start() -> Result<()> {
    let fixture = Fixture::new()?;
    let first = git(&fixture.path("core"), &["rev-parse", "HEAD"])?;
    let before = fixture.prepare(MAIN, "before")?;
    assert_eq!(before.core_sha, first);

    // This change on main does not compile. The run that has started must not
    // see it, not even when it builds.
    let broken = fixture.commit("core", "src/lib.rs", "pub fn answer() -> u32 { missing }")?;
    check(&fixture.build(&before)?)?;
    assert_eq!(before.core_sha, first);

    // The next run takes the new main, and does not fall back to the first one.
    let after = fixture.prepare(MAIN, "after")?;
    assert_eq!(after.core_sha, broken);
    assert_names(
        &error_of(fixture.build(&after)),
        &[&broken, &after.mcp_sha, "build"],
    );
    Ok(())
}

#[test]
fn a_pinned_commit_is_built_after_main_moved() -> Result<()> {
    let fixture = Fixture::new()?;
    let pinned = git(&fixture.path("core"), &["rev-parse", "HEAD"])?;
    fixture.commit("core", "src/lib.rs", "pub fn answer() -> u32 { missing }")?;
    let prepared = fixture.prepare(&pinned, "pinned")?;
    assert_eq!(prepared.core_sha, pinned);
    check(&fixture.build(&prepared)?)?;
    let sources: Value =
        serde_json::from_slice(&fs::read(fixture.path("pinned").join("sources.json"))?)?;
    assert_eq!(sources["core"]["commit"], pinned.as_str());
    assert_eq!(sources["mcp"]["commit"], prepared.mcp_sha.as_str());
    Ok(())
}

#[test]
fn a_missing_ref_or_commit_leaves_no_workspace() -> Result<()> {
    let fixture = Fixture::new()?;
    let mcp = git(&fixture.path("mcp"), &["rev-parse", "HEAD"])?;
    for reference in ["refs/heads/missing", &"0".repeat(40)] {
        let error = error_of(fixture.prepare(reference, "missing"));
        assert_names(&error, &[reference, MAIN, &mcp]);
        assert!(!fixture.path("missing").exists());
    }
    Ok(())
}

#[test]
fn sources_that_do_not_fit_together_name_the_pair() -> Result<()> {
    let fixture = Fixture::new()?;
    let core = fixture.commit("core", "src/lib.rs", "pub fn renamed() -> u32 { 1 }")?;
    let prepared = fixture.prepare(MAIN, "incompatible")?;
    let error = error_of(fixture.build(&prepared));
    assert_names(&error, &[&core, &prepared.mcp_sha, "build"]);
    assert!(!fixture.path("incompatible/tokensave-bench").exists());
    Ok(())
}

#[test]
fn an_outdated_lockfile_is_updated_in_the_copy_only() -> Result<()> {
    let fixture = Fixture::new()?;
    // Core got a new version since the benchmarks were locked.
    let outdated = "version = 4\n\n[[package]]\nname = \"tokensave-core\"\nversion = \"0.0.9\"\n";
    fixture.commit("benchmarks", "Cargo.lock", outdated)?;
    fixture.commit(
        "core",
        "Cargo.toml",
        &manifest("tokensave-core", "").replace("0.1.0", "0.2.0"),
    )?;
    let prepared = fixture.prepare(MAIN, "locked")?;
    let effective = fixture.path("locked/benchmarks/Cargo.lock");
    let lock = fs::read_to_string(&effective)?;
    assert!(lock.contains("0.2.0") && !lock.contains("0.0.9"), "{lock}");
    let original = fixture.path("benchmarks/Cargo.lock");
    assert_eq!(fs::read_to_string(original)?, outdated);
    check(&fixture.build(&prepared)?)?;

    // The build must not repair a lockfile that no longer fits.
    fs::write(&effective, outdated)?;
    assert_names(
        &error_of(fixture.build(&prepared)),
        &[&prepared.core_sha, &prepared.mcp_sha, "build"],
    );
    assert_eq!(fs::read_to_string(effective)?, outdated);
    Ok(())
}

#[test]
fn a_dependency_that_cannot_be_resolved_names_the_pair() -> Result<()> {
    let fixture = Fixture::new()?;
    let unavailable = "[dependencies]\nabsent = { path = \"../absent\" }\n";
    let core = fixture.commit(
        "core",
        "Cargo.toml",
        &manifest("tokensave-core", unavailable),
    )?;
    let mcp = git(&fixture.path("mcp"), &["rev-parse", "HEAD"])?;
    assert_names(&error_of(fixture.prepare(MAIN, "absent")), &[&core, &mcp]);
    assert!(!fixture.path("absent").exists());
    Ok(())
}

const ACTION: &str = "SOURCE_BENCH_TEST_ACTION";

/// Started by the next two tests in a process that the runner can replace.
#[test]
#[ignore = "needs a process of its own"]
fn run_fixture() -> Result<()> {
    let Some(action) = std::env::var_os(ACTION) else {
        return Ok(());
    };
    let fixture = Fixture::new()?;
    let prepared = fixture.prepare(MAIN, "run")?;
    let code = fixture.build(&prepared)?.run(&prepared, &[action])?;
    process::exit(code);
}

fn start_fixture(action: &str, scratch: &Path) -> Result<Command> {
    let mut command = Command::new(std::env::current_exe()?);
    command
        .args(["--exact", "tests::run_fixture", "--ignored", "--nocapture"])
        .env(ACTION, action)
        .env("TOKENSAVE_BIN", "another-program")
        // A replaced process does not delete its scratch directory.
        .env("TMPDIR", scratch)
        .env("TMP", scratch)
        .stdin(Stdio::null());
    Ok(command)
}

#[test]
fn passes_on_the_exit_code_of_the_benchmark() -> Result<()> {
    let scratch = tempfile::tempdir()?;
    let output = start_fixture("fail", scratch.path())?.output()?;
    let errors = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(7), "{errors}");
    assert!(errors.contains("starting tokensave-bench"), "{errors}");
    Ok(())
}

#[cfg(unix)]
#[test]
fn a_signal_reaches_the_benchmark() -> Result<()> {
    use std::io::{BufRead, BufReader};
    use std::os::unix::process::ExitStatusExt;

    const SIGTERM: i32 = 15;
    let scratch = tempfile::tempdir()?;
    let mut child = start_fixture("wait", scratch.path())?
        .stdout(Stdio::piped())
        .spawn()?;
    let stdout = child.stdout.take().ok_or("the test has no stdout")?;
    let mut ready = None;
    for line in BufReader::new(stdout).lines() {
        let line = line?;
        if let Some(position) = line.find("ready ") {
            ready = Some(line[position..].to_owned());
            break;
        }
    }
    // The benchmark has the process ID of the program that was started, and
    // does not see TOKENSAVE_BIN.
    assert_eq!(ready, Some(format!("ready {} false", child.id())));
    run(Command::new("kill").args(["-TERM", &child.id().to_string()]))?;
    assert_eq!(child.wait()?.signal(), Some(SIGTERM));
    Ok(())
}

#[test]
fn an_edited_workspace_does_not_report_clean_commits() -> Result<()> {
    let fixture = Fixture::new()?;
    for (file, field) in [
        ("core/src/lib.rs", "core_revision"),
        ("mcp/src/lib.rs", "mcp_revision"),
        ("mcp/Cargo.toml", "mcp_revision"),
    ] {
        let name = file.replace('/', "-");
        let prepared = fixture.prepare(MAIN, &name)?;
        // Unedited, and then edited after a build that was clean.
        check(&fixture.build(&prepared)?)?;
        let path = fixture.path(&name).join(file);
        let edited = format!("{}\n{} edited\n", fs::read_to_string(&path)?, comment(file));
        fs::write(&path, edited)?;
        assert_names(&error_of(fixture.build(&prepared)), &[field, "-dirty"]);
    }

    let prepared = fixture.prepare(MAIN, "benchmarks-edited")?;
    assert_eq!(fixture.build(&prepared)?.build["dirty"], "false");
    let path = fixture.path("benchmarks-edited/benchmarks/src/main.rs");
    fs::write(&path, fs::read_to_string(&path)? + "\n// edited\n")?;
    assert_eq!(fixture.build(&prepared)?.build["dirty"], "true");
    Ok(())
}

fn comment(file: &str) -> &'static str {
    if file.ends_with(".rs") {
        "//"
    } else {
        "#"
    }
}

#[test]
fn a_kept_lockfile_and_the_origin_describe_the_build() -> Result<()> {
    let fixture = Fixture::new()?;
    let prepared = fixture.prepare(MAIN, "kept")?;
    let runner = fixture.build(&prepared)?;
    assert_eq!(runner.build["core_fetched_from"], "mirror");
    assert_eq!(
        fs::read(fixture.path("kept/Cargo.lock"))?,
        fs::read(fixture.path("kept/benchmarks/Cargo.lock"))?
    );
    Ok(())
}

#[test]
fn a_suite_without_a_program_tests_the_built_runner() -> Result<()> {
    let runner = Runner {
        path: "built".into(),
        build: json!({
            "feature_tier": "lite", "db_backend_kind": "patched",
            "extraction_mode": "in-process", "rustc_version": "rustc 1.2.3 (abc 2026-01-01)",
        }),
    };
    let added = |arguments: &[&str]| {
        let arguments: Vec<OsString> = arguments.iter().map(OsString::from).collect();
        runner.own_program(Path::new("lock"), &arguments)
    };
    assert_eq!(
        added(&["mcp-calls", "--features=full", "--output", "out"]),
        [
            "--external-bin",
            "built",
            "--db-backend",
            "patched",
            "--extraction-mode",
            "in-process",
            "--lockfile",
            "lock",
            "--rustc-version",
            "1.2.3",
        ]
    );
    assert_eq!(added(&["retrieval-repos"]), ["--external-bin", "built"]);
    assert!(added(&["corpus", "--external-bin", "other"]).is_empty());
    assert!(added(&["corpus", "--binary=other"]).is_empty());
    // These need the real CLI, or test the runner itself.
    assert!(added(&["plugin-hooks"]).is_empty());
    assert!(added(&["workspace"]).is_empty());
    assert!(added(&["index"]).is_empty());
    Ok(())
}

#[test]
fn warns_about_the_main_of_a_mirror() {
    let notice = |source, reference| mirror_notice("Core", source, CORE_URL, reference);
    assert!(notice("../tokensave-core", MAIN).is_some_and(|text| text.contains("older")));
    assert!(notice("../tokensave-core", "refs/remotes/origin/main").is_none());
    assert!(notice(CORE_URL, MAIN).is_none());
}

#[test]
fn a_runner_with_other_commits_is_refused() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut prepared = fixture.prepare(MAIN, "other")?;
    prepared.core_sha = "0".repeat(40);
    assert_names(
        &error_of(fixture.build(&prepared)),
        &["the runner reports core_revision", &prepared.core_sha],
    );
    Ok(())
}

#[test]
fn only_a_run_may_leave_out_the_output() -> Result<()> {
    assert!(Options::try_parse_from(["source-bench", "--patched"]).is_err());
    let prepare = Options::try_parse_from(["source-bench", "--output", "new"])?;
    assert!(prepare.command.is_empty());
    let run = Options::try_parse_from(["source-bench", "--patched", "--", "index", "--runs", "1"])?;
    assert_eq!(run.command, ["index", "--runs", "1"]);
    assert_eq!((run.core_ref.as_str(), run.mcp_ref.as_str()), (MAIN, MAIN));
    assert!(run.output.is_none());
    Ok(())
}

#[test]
fn resolves_moving_main_and_keeps_commit_pinned() -> Result<()> {
    let scratch = tempfile::tempdir()?;
    let upstream = scratch.path().join("upstream");
    fs::create_dir(&upstream)?;
    git(&upstream, &["init", "--quiet", "--template=", "-b", "main"])?;
    let commit = |message| commit(&upstream, message);
    let source = upstream.to_str().ok_or("expected a UTF-8 test path")?;
    let first = commit("first")?;
    git(&upstream, &["-c", "tag.gpgSign=false", "tag", "v1"])?;
    let initial = scratch.path().join("initial");
    assert_eq!(checkout(&initial, source, "refs/heads/main")?, first);

    let second = commit("second")?;
    assert_ne!(first, second);
    assert_eq!(
        checkout(&scratch.path().join("latest"), source, "refs/heads/main")?,
        second
    );
    assert_eq!(git(&initial, &["rev-parse", "HEAD"])?, first);
    assert_eq!(
        checkout(&scratch.path().join("commit"), source, &first)?,
        first
    );
    assert_eq!(
        checkout(&scratch.path().join("tag"), source, "refs/tags/v1")?,
        first
    );
    assert!(checkout(
        &scratch.path().join("missing"),
        source,
        "refs/heads/missing"
    )
    .is_err());
    Ok(())
}

#[test]
fn preserves_feature_flags_when_replacing_a_version_pin() -> Result<()> {
    let scratch = tempfile::tempdir()?;
    let manifest = scratch.path().join("Cargo.toml");
    fs::write(
        &manifest,
        r#"
[dependencies]
tokensave-core = { version = "=0.1.9", default-features = false, features = ["clap"] }
"#,
    )?;
    replace_dependencies(scratch.path(), &[("tokensave-core", "../core")])?;
    let contents: toml::Table = toml::from_str(&fs::read_to_string(manifest)?)?;
    let dependency = &contents["dependencies"]["tokensave-core"];
    assert_eq!(dependency["path"].as_str(), Some("../core"));
    assert_eq!(dependency["default-features"].as_bool(), Some(false));
    assert_eq!(dependency["features"][0].as_str(), Some("clap"));
    assert!(dependency.get("version").is_none());
    Ok(())
}

#[test]
fn records_whether_a_mirror_was_used() {
    assert_eq!(fetched_from(CORE_URL, CORE_URL), "repository");
    assert_eq!(fetched_from("../tokensave-core", CORE_URL), "mirror");
}

#[test]
fn rejects_a_registry_or_duplicate_core() -> Result<()> {
    let scratch = tempfile::tempdir()?;
    let manifest = scratch.path().join("Cargo.toml");
    fs::write(&manifest, "")?;
    let local = json!({"name": "tokensave-core", "manifest_path": manifest, "source": null});
    let registry = json!({"name": "tokensave-core", "source": "registry+https://example.com"});
    assert!(package(
        &json!({"packages": [&local]}),
        "tokensave-core",
        scratch.path()
    )
    .is_ok());
    assert!(package(
        &json!({"packages": [&registry]}),
        "tokensave-core",
        scratch.path()
    )
    .is_err());
    assert!(package(
        &json!({"packages": [&local, &registry]}),
        "tokensave-core",
        scratch.path()
    )
    .is_err());
    Ok(())
}
