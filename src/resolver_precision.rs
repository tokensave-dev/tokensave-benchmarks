//! Compare TokenSave rename sites with references from pinned language servers.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use clap::Args;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::isolation::IsolatedEnv;
use crate::lsp::{self, LspClient};
use crate::manifest::{file_sha256, BuildInfo, HardwareInfo};
use crate::mcp_footprint::checked_output;
use crate::mcp_startup::copy_tree;
use crate::token_savior::read_metadata;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
/// Project-relative path, one-based line and one-based UTF-8 byte column.
type Site = (String, u64, u64);

const DEADLINE: Duration = Duration::from_secs(60);
const CONTENT_MODIFIED: i64 = -32801;
const RENAME_CLASSES: [&str; 4] = ["exact", "heuristic", "ambiguous", "text_only"];
const LIMITS: &str = "The language servers are comparison oracles, not proof of semantic truth. See the harness README for limits.";

#[derive(Args)]
pub struct ResolverPrecisionArgs {
    /// TokenSave CLI to measure.
    #[arg(long, alias = "tokensave")]
    external_bin: PathBuf,
    /// JSON with build_features, db_backend, extraction_mode, lock_sha256 and
    /// rustc for the TokenSave CLI.
    #[arg(long)]
    build_metadata: PathBuf,
    #[arg(long)]
    output: PathBuf,
    #[arg(long)]
    markdown: PathBuf,
    /// Language to run. Repeat it for several. Defaults to all.
    #[arg(long, value_parser = ["rust", "typescript", "python"])]
    language: Vec<String>,
    /// Directory with manifest.json and the fixtures.
    #[arg(long, default_value = concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/resolver-precision"))]
    suite: PathBuf,
}

#[derive(Deserialize)]
struct Manifest {
    languages: Vec<Language>,
}

#[derive(Deserialize)]
struct Language {
    name: String,
    language_id: String,
    fixture: PathBuf,
    fixture_sha256: String,
    server_command: Vec<String>,
    version_command: Vec<String>,
    server_version: String,
    #[serde(default)]
    dependency_versions: Vec<Dependency>,
}

#[derive(Deserialize)]
struct Dependency {
    command: Vec<String>,
    version: String,
}

#[derive(Deserialize)]
struct Probe {
    symbol: String,
    file: String,
    line: u64,
    column: u64,
    edge_kind: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Score {
    predicted: usize,
    oracle: usize,
    true_positive: usize,
}

impl Score {
    fn new(predicted: &BTreeSet<Site>, oracle: &BTreeSet<Site>) -> Self {
        Self {
            predicted: predicted.len(),
            oracle: oracle.len(),
            true_positive: predicted.intersection(oracle).count(),
        }
    }

    fn add(&mut self, other: Self) {
        self.predicted += other.predicted;
        self.oracle += other.oracle;
        self.true_positive += other.true_positive;
    }

    /// Appends the counts and ratios to the identifying fields of a row.
    fn row(self, mut fields: Value) -> Value {
        fields["predicted"] = json!(self.predicted);
        fields["oracle"] = json!(self.oracle);
        fields["true_positive"] = json!(self.true_positive);
        fields["false_positive"] = json!(self.predicted - self.true_positive);
        fields["false_negative"] = json!(self.oracle - self.true_positive);
        fields["precision"] = json!(ratio(self.true_positive, self.predicted));
        fields["recall"] = json!(ratio(self.true_positive, self.oracle));
        fields
    }
}

/// Totals by language and either edge kind or rename class.
type Totals = BTreeMap<(String, String), Score>;

#[derive(Default)]
struct Results {
    edge_kinds: Totals,
    rename_classes: Totals,
    probes: Vec<Value>,
    raw: Vec<Value>,
}

pub async fn run(args: ResolverPrecisionArgs) -> std::result::Result<(), String> {
    execute(args).await.map_err(|error| error.to_string())
}

async fn execute(args: ResolverPrecisionArgs) -> Result<()> {
    let binary = args.external_bin.canonicalize()?;
    let metadata = read_metadata(&args.build_metadata)?;
    let manifest_bytes = fs::read(args.suite.join("manifest.json"))?;
    let manifest: Manifest = serde_json::from_slice(&manifest_bytes)?;
    let version = {
        let iso = IsolatedEnv::new("balanced")?;
        let mut command = Command::new(&binary);
        iso.configure_command(&mut command);
        checked_output(command.arg("--version")).await?
    };
    let mut results = Results::default();
    for language in &manifest.languages {
        if args.language.is_empty() || args.language.contains(&language.name) {
            evaluate(language, &args.suite, &binary, &mut results)
                .await
                .map_err(|error| format!("{}: {error}", language.name))?;
        }
    }

    let rows = |totals: &Totals, key: &str| -> Vec<Value> {
        totals
            .iter()
            .map(|((language, value), score)| score.row(json!({"language": language, key: value})))
            .collect()
    };
    let mut classes = rows(&results.rename_classes, "rename_class");
    for (row, ((language, _), score)) in classes.iter_mut().zip(&results.rename_classes) {
        let sites = results
            .rename_classes
            .iter()
            .filter(|((other, _), _)| other == language);
        let total = sites.map(|(_, score)| score.predicted).sum();
        row["share"] = json!(ratio(score.predicted, total));
    }
    let report = json!({
        "schema_version": 1,
        "manifest_sha256": hex::encode(Sha256::digest(&manifest_bytes)),
        "binary_version": version.trim(),
        "binary_sha256": file_sha256(&binary).ok_or("could not hash external binary")?,
        "external_build": metadata,
        "runner_build": BuildInfo::current(),
        "hardware": HardwareInfo::collect(),
        "by_language_edge_kind": rows(&results.edge_kinds, "edge_kind"),
        "by_language_rename_class": classes,
        "probes": results.probes,
        "raw": results.raw,
    });
    for (path, content) in [
        (&args.output, serde_json::to_string_pretty(&report)? + "\n"),
        (&args.markdown, render(&report)),
    ] {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, content)?;
    }
    Ok(())
}

async fn evaluate(
    language: &Language,
    suite: &Path,
    binary: &Path,
    results: &mut Results,
) -> Result<()> {
    let fixture = suite.join(&language.fixture);
    let digest = fixture_digest(&fixture)?;
    if digest != language.fixture_sha256 {
        return Err(format!("fixture digest is {digest}; update the manifest on purpose").into());
    }
    let iso = IsolatedEnv::new("balanced")?;
    let project = iso.root().canonicalize()?.join(&language.name);
    copy_tree(&fixture, &project)?;
    let mut init = Command::new(binary);
    iso.configure_command(&mut init);
    checked_output(
        init.current_dir(&project)
            .arg("init")
            .arg(&project)
            .arg("--no-git-hook"),
    )
    .await?;

    let version = verify_version(
        &language.version_command,
        &language.server_version,
        &project,
        &iso,
    )
    .await?;
    let mut dependencies = Vec::new();
    for dependency in &language.dependency_versions {
        dependencies
            .push(verify_version(&dependency.command, &dependency.version, &project, &iso).await?);
    }

    let stderr = iso.root().join("language-server.stderr");
    let mut server = tool(&language.server_command, &project, &iso)?;
    server.stderr(Stdio::from(File::create(&stderr)?));
    let mut client = LspClient::spawn(server)?;
    let probes = evaluate_probes(language, &mut client, &project, binary, &iso, results).await;
    client.shutdown(Duration::from_secs(10)).await;
    let probes = probes.map_err(|error| {
        let log = fs::read_to_string(&stderr).unwrap_or_default();
        match log.trim_end().lines().last() {
            Some(line) => format!("{error} (server stderr: {line})"),
            None => error.to_string(),
        }
    })?;
    results.raw.push(json!({
        "language": language.name, "fixture_sha256": digest, "server_version_output": version,
        "dependency_version_outputs": dependencies, "probes": probes,
    }));
    Ok(())
}

async fn evaluate_probes(
    language: &Language,
    client: &mut LspClient,
    project: &Path,
    binary: &Path,
    iso: &IsolatedEnv,
    results: &mut Results,
) -> Result<Vec<Value>> {
    let root = lsp::path_to_uri(project);
    let mut params = json!({
        "processId": std::process::id(), "rootUri": root, "capabilities": {},
        "workspaceFolders": [{"uri": root, "name": language.name}],
    });
    if language.name == "typescript" {
        params["initializationOptions"] = json!({"tsserver": {"path": tsserver()?}});
    }
    result(
        client.request("initialize", params, DEADLINE).await?,
        "initialize",
    )?;
    client.notify("initialized", json!({})).await?;

    let probes: Vec<Value> = serde_json::from_slice(&fs::read(project.join("probes.json"))?)?;
    let mut opened = BTreeSet::new();
    let mut raw = Vec::new();
    for value in probes {
        let probe = Probe::deserialize(&value)?;
        let source = project.join(&probe.file);
        let uri = lsp::path_to_uri(&source);
        let text = fs::read_to_string(&source)?;
        if opened.insert(probe.file.clone()) {
            let document = json!({
                "uri": uri, "languageId": language.language_id, "version": 1, "text": text,
            });
            client
                .notify("textDocument/didOpen", json!({"textDocument": document}))
                .await?;
        }
        let line = usize::try_from(probe.line)?
            .checked_sub(1)
            .ok_or("lines start at 1")?;
        let character = text
            .lines()
            .nth(line)
            .and_then(|text| lsp::byte_column_to_lsp(text, usize::try_from(probe.column).ok()?))
            .ok_or_else(|| format!("{} is outside {}", probe.symbol, probe.file))?;
        let target = json!({
            "textDocument": {"uri": uri}, "position": {"line": line, "character": character},
        });
        let references = references(client, &target, &probe.symbol).await?;
        let references = locations(&references, project)?;
        let method = "textDocument/definition";
        let definitions = client.request(method, target, DEADLINE).await?;
        let definitions = locations(&result(definitions, method)?, project)?;
        let own = (probe.file.clone(), probe.line, probe.column);
        let oracle: BTreeSet<_> = references
            .iter()
            .filter(|site| **site != own)
            .cloned()
            .collect();

        let mut rename = Command::new(binary);
        iso.configure_command(&mut rename);
        rename
            .current_dir(project)
            .args(["tool", "rename", "--project"])
            .arg(project)
            .args(["--symbol", &probe.symbol, "--dry-run", "true", "--json"]);
        let envelope: Value = serde_json::from_str(&checked_output(&mut rename).await?)?;
        let plan = envelope["content"][0]["text"]
            .as_str()
            .ok_or("rename returned no text")?;
        let plan: Value = serde_json::from_str(plan)?;
        if envelope["isError"] == true || !plan["files"].is_array() {
            return Err(format!("rename of {} failed: {plan}", probe.symbol).into());
        }

        let score = Score::new(&rename_sites(&plan, None), &oracle);
        results.probes.push(score.row(json!({
            "language": language.name, "edge_kind": probe.edge_kind, "symbol": probe.symbol,
        })));
        let key = (language.name.clone(), probe.edge_kind);
        results.edge_kinds.entry(key).or_default().add(score);
        for class in RENAME_CLASSES {
            let score = Score::new(&rename_sites(&plan, Some(class)), &oracle);
            let key = (language.name.clone(), class.to_owned());
            results.rename_classes.entry(key).or_default().add(score);
        }
        raw.push(json!({
            "probe": value,
            "lsp_references": named(&references), "lsp_definitions": named(&definitions),
            "oracle_references": oracle, "oracle_definitions": BTreeSet::from_iter(&definitions),
            "tokensave": plan,
        }));
    }
    Ok(raw)
}

/// Repeats the request while the server is still loading the project.
async fn references(client: &mut LspClient, target: &Value, symbol: &str) -> Result<Value> {
    let method = "textDocument/references";
    let mut params = target.clone();
    params["context"] = json!({"includeDeclaration": true});
    let started = Instant::now();
    while started.elapsed() < DEADLINE {
        let response = client.request(method, params.clone(), DEADLINE).await?;
        if response["error"]["code"].as_i64() != Some(CONTENT_MODIFIED) {
            let references = result(response, method)?;
            if references.as_array().is_some_and(|sites| !sites.is_empty()) {
                return Ok(references);
            }
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    Err(format!("no references for fixture symbol {symbol}").into())
}

fn result(mut response: Value, method: &str) -> Result<Value> {
    match response.get("error") {
        Some(error) => Err(format!("{method} failed: {error}").into()),
        None => Ok(response["result"].take()),
    }
}

fn locations(result: &Value, root: &Path) -> Result<Vec<Site>> {
    let items = match result {
        Value::Null => &[],
        Value::Array(items) => items.as_slice(),
        item => std::slice::from_ref(item),
    };
    let mut sites = Vec::new();
    for item in items {
        // A server returns either Location or LocationLink objects.
        let uri = item["uri"].as_str().or_else(|| item["targetUri"].as_str());
        let range = item
            .get("range")
            .or_else(|| item.get("targetSelectionRange"));
        let start = range
            .map(|range| &range["start"])
            .ok_or("location has no range")?;
        let line = start["line"].as_u64().ok_or("location has no line")?;
        let character = start["character"]
            .as_u64()
            .ok_or("location has no character")?;
        let path = lsp::uri_to_path(uri.ok_or("location has no URI")?)?.canonicalize()?;
        let text = fs::read_to_string(&path)?;
        let text = text
            .lines()
            .nth(usize::try_from(line)?)
            .ok_or("location is outside its file")?;
        let column = lsp::lsp_column_to_byte(text, usize::try_from(character)?);
        let file = path.strip_prefix(root)?.to_string_lossy().into_owned();
        sites.push((file, line + 1, u64::try_from(column)?));
    }
    sites.sort();
    Ok(sites)
}

fn named(sites: &[Site]) -> Vec<Value> {
    let named = |(file, line, column): &Site| json!({"file": file, "line": line, "column": column});
    sites.iter().map(named).collect()
}

/// Located sites of a rename plan without definitions, optionally of one class.
fn rename_sites(plan: &Value, class: Option<&str>) -> BTreeSet<Site> {
    let files = plan["files"].as_array().into_iter().flatten();
    let listed = files.flat_map(|file| file["sites"].as_array().into_iter().flatten());
    listed
        .chain(plan["text_only"].as_array().into_iter().flatten())
        .filter(|site| site["kind"] != "definition")
        .filter(|site| class.is_none_or(|class| site["confidence"] == class))
        .filter_map(|site| {
            let column = site["column"].as_u64().filter(|column| *column > 0)?;
            Some((
                site["file"].as_str()?.to_owned(),
                site["line"].as_u64()?,
                column,
            ))
        })
        .collect()
}

fn ratio(numerator: usize, denominator: usize) -> Option<f64> {
    let ratio = numerator as f64 / denominator as f64;
    (denominator > 0).then(|| (ratio * 1e6).round() / 1e6)
}

fn fixture_digest(root: &Path) -> Result<String> {
    fn collect(directory: &Path, files: &mut Vec<PathBuf>) -> Result<()> {
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                collect(&entry.path(), files)?;
            } else {
                files.push(entry.path());
            }
        }
        Ok(())
    }
    let mut files = Vec::new();
    collect(root, &mut files)?;
    files.sort();
    let mut digest = Sha256::new();
    for file in files {
        digest.update(file.strip_prefix(root)?.to_string_lossy().as_bytes());
        digest.update(b"\0");
        digest.update(fs::read(&file)?);
        digest.update(b"\0");
    }
    Ok(hex::encode(digest.finalize()))
}

fn find_program(name: &str) -> Result<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .map(|directory| directory.join(name))
        .find(|candidate| candidate.is_file())
        .ok_or_else(|| format!("required executable not found on PATH: {name}").into())
}

/// The tsserver of the TypeScript package that provides the pinned `tsc`.
fn tsserver() -> Result<PathBuf> {
    let tsc = find_program("tsc")?.canonicalize()?;
    let package = tsc
        .parent()
        .and_then(Path::parent)
        .ok_or("unexpected tsc location")?;
    let server = package.join("lib/tsserver.js");
    if !server.is_file() {
        return Err(format!("{} not found", server.display()).into());
    }
    Ok(server)
}

fn tool(command: &[String], project: &Path, iso: &IsolatedEnv) -> Result<Command> {
    let (program, arguments) = command.split_first().ok_or("empty tool command")?;
    let mut command = Command::new(find_program(program)?);
    iso.configure_command(&mut command);
    // rustup finds its toolchains through HOME, which is isolated here.
    if std::env::var_os("RUSTUP_HOME").is_none() {
        if let Some(home) = std::env::var_os("HOME") {
            command.env("RUSTUP_HOME", Path::new(&home).join(".rustup"));
        }
    }
    command
        .env("CARGO_NET_OFFLINE", "true")
        .current_dir(project)
        .args(arguments);
    Ok(command)
}

async fn verify_version(
    command: &[String],
    expected: &str,
    project: &Path,
    iso: &IsolatedEnv,
) -> Result<String> {
    let output = checked_output(&mut tool(command, project, iso)?).await?;
    let actual = output.trim();
    if !actual.contains(expected) {
        return Err(format!("expected version containing {expected}, got {actual}").into());
    }
    Ok(actual.to_owned())
}

fn render(report: &Value) -> String {
    let mut lines = vec![
        "# Resolver precision result".to_owned(),
        String::new(),
        format!(
            "Generated from manifest revision `{}` with `{}`.",
            cell(&report["manifest_sha256"]),
            cell(&report["binary_version"])
        ),
    ];
    let edge_columns = [
        ("Language", "language"),
        ("Edge kind", "edge_kind"),
        ("Predicted", "predicted"),
        ("Oracle", "oracle"),
        ("TP", "true_positive"),
        ("FP", "false_positive"),
        ("FN", "false_negative"),
        ("Precision", "precision"),
        ("Recall", "recall"),
    ];
    let class_columns = [
        ("Language", "language"),
        ("Class", "rename_class"),
        ("Sites", "predicted"),
        ("Share", "share"),
        ("Oracle", "oracle"),
        ("TP", "true_positive"),
        ("FP", "false_positive"),
        ("Precision", "precision"),
    ];
    for (title, key, columns) in [
        (
            "References by language and edge kind",
            "by_language_edge_kind",
            &edge_columns[..],
        ),
        (
            "Rename classes",
            "by_language_rename_class",
            &class_columns[..],
        ),
    ] {
        let titles: Vec<_> = columns.iter().map(|(title, _)| *title).collect();
        lines.extend([
            format!("\n## {title}\n"),
            format!("| {} |", titles.join(" | ")),
            format!("|---|---|{}", "---:|".repeat(columns.len() - 2)),
        ]);
        for row in report[key].as_array().into_iter().flatten() {
            let cells: Vec<_> = columns.iter().map(|(_, key)| cell(&row[*key])).collect();
            lines.push(format!("| {} |", cells.join(" | ")));
        }
    }
    lines.push(format!("\n{LIMITS}\n"));
    lines.join("\n")
}

fn cell(value: &Value) -> String {
    match value {
        Value::Null => "n/a".into(),
        Value::String(text) => text.clone(),
        value => value.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn site(line: u64) -> Site {
        ("src/a.py".into(), line, 3)
    }

    #[test]
    fn scores_count_precision_and_recall_and_add_up() {
        let score = Score::new(&[site(2), site(4)].into(), &[site(2), site(6)].into());
        let row = score.row(json!({}));
        assert_eq!(
            (&row["false_positive"], &row["false_negative"]),
            (&json!(1), &json!(1))
        );
        assert_eq!(
            (&row["precision"], &row["recall"]),
            (&json!(0.5), &json!(0.5))
        );

        let mut total = score;
        total.add(Score::new(&[site(1)].into(), &[site(1)].into()));
        let row = total.row(json!({}));
        assert_eq!(
            (&row["precision"], &row["recall"]),
            (&json!(0.666667), &json!(0.666667))
        );
        assert_eq!(Score::default().row(json!({}))["precision"], Value::Null);
    }

    #[test]
    fn rename_sites_skip_definitions_and_unlocated_sites() {
        let site = |line: u64, column: u64, kind: &str, class: &str| json!({"file": "src/a.py", "line": line, "column": column, "kind": kind, "confidence": class});
        let plan = json!({
            "files": [{"sites": [
                site(1, 3, "definition", "exact"), site(2, 3, "calls", "exact"),
                site(3, 0, "calls", "exact"),
            ]}],
            "text_only": [site(4, 3, "comment", "text_only")],
        });
        assert_eq!(
            rename_sites(&plan, None),
            [self::site(2), self::site(4)].into()
        );
        assert_eq!(
            rename_sites(&plan, Some("text_only")),
            [self::site(4)].into()
        );
        assert!(rename_sites(&plan, Some("heuristic")).is_empty());
    }

    #[test]
    fn locations_are_relative_byte_positions() -> Result<()> {
        let scratch = tempfile::tempdir()?;
        let root = scratch.path().canonicalize()?;
        let file = root.join("a b.py");
        fs::write(&file, "é target\n")?;
        let start = json!({"start": {"line": 0, "character": 2}});
        let uri = lsp::path_to_uri(&file);
        let expected = [("a b.py".to_owned(), 1, 4)];
        assert_eq!(
            locations(&json!([{"uri": uri, "range": start}]), &root)?,
            expected
        );
        let link = json!({"targetUri": uri, "targetSelectionRange": start});
        assert_eq!(locations(&link, &root)?, expected);
        assert!(locations(&Value::Null, &root)?.is_empty());
        Ok(())
    }

    #[test]
    fn bundled_fixtures_match_the_manifest() -> Result<()> {
        let suite = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/resolver-precision");
        let manifest: Manifest = serde_json::from_slice(&fs::read(suite.join("manifest.json"))?)?;
        assert_eq!(manifest.languages.len(), 3);
        for language in manifest.languages {
            assert_eq!(
                fixture_digest(&suite.join(&language.fixture))?,
                language.fixture_sha256
            );
        }
        Ok(())
    }

    #[test]
    fn a_missing_language_server_is_an_error() {
        assert!(find_program("definitely-not-a-real-tokensave-program").is_err());
    }
}
