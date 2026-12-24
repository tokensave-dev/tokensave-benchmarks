use std::sync::{Mutex, MutexGuard, PoisonError};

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

const FAKE_RUNNER: &str = r##"
fn main() {
    let revisions = include_str!("../.source-revisions");
    let field = |name: &str| {
        let line = revisions.lines().find_map(|line| line.strip_prefix(name));
        line.unwrap_or_default().trim_start_matches('=')
    };
    match std::env::args().nth(1).as_deref() {
        Some("info") => println!(
            r#"{{"build": {{"core_revision": "{}", "mcp_revision": "{}",
                "feature_tier": "lite", "db_backend_kind": "registry"}}}}"#,
            field("CORE_REVISION"),
            field("MCP_REVISION"),
        ),
        Some("fail") => std::process::exit(7),
        _ => assert_eq!(tokensave_mcp::answer(), tokensave_core::answer()),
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

    /// Builds and runs the fake benchmark, and returns its exit code.
    fn run(&self, prepared: &Prepared, command: &str) -> Result<i32> {
        prepared.build_and_run(&self.path("target"), &[command.into()])
    }
}

const MAIN: &str = "refs/heads/main";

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
    assert_eq!(fixture.run(&before, "check")?, 0);
    assert_eq!(before.core_sha, first);

    // The next run takes the new main, and does not fall back to the first one.
    let after = fixture.prepare(MAIN, "after")?;
    assert_eq!(after.core_sha, broken);
    assert_names(
        &error_of(fixture.run(&after, "check")),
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
    assert_eq!(fixture.run(&prepared, "check")?, 0);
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
    let error = error_of(fixture.run(&prepared, "check"));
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
    assert_eq!(fixture.run(&prepared, "check")?, 0);

    // The build must not repair a lockfile that no longer fits.
    fs::write(&effective, outdated)?;
    assert_names(
        &error_of(fixture.run(&prepared, "check")),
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

#[test]
fn passes_on_the_exit_code_of_the_benchmark() -> Result<()> {
    let fixture = Fixture::new()?;
    let prepared = fixture.prepare(MAIN, "exit")?;
    assert_eq!(fixture.run(&prepared, "fail")?, 7);
    Ok(())
}

#[test]
fn a_runner_with_other_commits_is_refused() -> Result<()> {
    let fixture = Fixture::new()?;
    let mut prepared = fixture.prepare(MAIN, "other")?;
    prepared.core_sha = "0".repeat(40);
    assert_names(
        &error_of(fixture.run(&prepared, "check")),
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
