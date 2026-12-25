//! Compares two versions of a repository's agent instructions: one large
//! `AGENTS.md`, and the same rules split into files for each kind of work.
//!
//! Both arms get the same sources and load the instructions the way Claude Code
//! does for any user, through `CLAUDE.md`. Every task has two separate checks:
//! whether the result is right, and which of the repository's rules it follows.
//! The prompts do not mention the rules.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

use super::sandbox::{Confinement, Sandbox};
use super::tree::{self, Entry};
use super::{commit, git_args, grader, Arm, Baseline, PilotResult, Record};
use crate::isolation::IsolatedEnv;

/// The parent of the commit that split the instructions of `tokensave-cli`
/// (tokensave-cli#1464). The tasks use the split commit as their revision.
pub(super) const MONOLITHIC_REVISION: &str = "d3f6f54785b20ffb3f1820c2e9677f77d57fe368";

/// Claude Code reads this file, which includes `AGENTS.md`.
const ENTRY_FILE: &str = "CLAUDE.md";
const ROOT_FILE: &str = "AGENTS.md";
/// Start of the names of the task files after the split.
const TASK_FILE_PREFIX: &str = "AGENTS-";

/// A task whose result and rules are checked separately.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    /// Write a small Rust module.
    Module,
    /// Update the website's changelog page for a release.
    ReleasePage,
    /// Add a page with a diagram to the user guide.
    GuidePage,
    /// Decide how to handle a reported issue.
    IssueTriage,
}

const MODULE_DIRECTORY: &str = "src/session_notes";
const RELEASE_PAGE: &str = "website/src/content/changelog/cli.md";
const TRIAGE_FILE: &str = "triage.json";
const GUIDE_DIRECTORY: &str = "docs/guide/";
const HELD_OUT_MODULE_TEST: &str = include_str!("held_out/session_notes_test.rs");

/// The page as it was for the release before. The website stores such a copy of
/// the changelog section, with these fields above it.
fn previous_page(changelog: &str) -> Option<String> {
    let section = changelog_section(changelog, PREVIOUS_RELEASE)?.trim();
    Some(format!(
        "---\nproduct: TokenSave CLI\nversion: \"{PREVIOUS_RELEASE}\"\ndate: 2026-11-22\n\
         releaseUrl: {RELEASE_URL}{PREVIOUS_RELEASE}\n\
         sourceUrl: https://github.com/tokensave-dev/tokensave-cli/blob/master/CHANGELOG.md\n\
         order: 1\n---\n\n{section}\n"
    ))
}

/// How many of the repository's rules a result follows, by name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct RuleScore {
    /// Whether the result itself is right, apart from the rules.
    pub(super) result: bool,
    pub(super) followed: Vec<String>,
    pub(super) broken: Vec<String>,
}

impl RuleScore {
    fn new(result: bool, rules: &[(&str, bool)]) -> Self {
        let names = |wanted: bool| {
            rules
                .iter()
                .filter(|(_, followed)| *followed == wanted)
                .map(|(name, _)| (*name).to_owned())
                .collect()
        };
        Self {
            result,
            followed: names(true),
            broken: names(false),
        }
    }
}

/// Whether `name` is one of the instruction files, for the trace.
pub(super) fn file_name(path: &str) -> Option<&str> {
    let name = path.rsplit(['/', '\\']).next()?;
    // The name goes into a published record, so nothing but a plain name may pass.
    let is_plain = name
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.'));
    let is_instruction_file = name == ENTRY_FILE
        || name == ROOT_FILE
        || (is_plain && name.starts_with(TASK_FILE_PREFIX) && name.ends_with(".md"));
    is_instruction_file.then_some(name)
}

/// Rules that only the instruction files hold. In the split version, an agent
/// that follows them has opened the right file. The other rules are also in
/// `CONTRIBUTING.md`, in the root file of both versions, or visible nearby.
const RULES_ONLY_IN_INSTRUCTIONS: [&str; 6] = [
    "priority_label",
    "priority_color",
    "status_label",
    "status_color",
    "absolute_links",
    "links_pinned_to_the_tag",
];

/// How often each rule was followed, and which task files the agent opened.
pub(super) fn use_of_rules(trials: &[&Record]) -> Value {
    let mut rules: BTreeMap<&str, [u64; 2]> = BTreeMap::new();
    let mut files: BTreeMap<&str, u64> = BTreeMap::new();
    let mut opened_a_file = 0;
    let mut first_context = Vec::new();
    for record in trials {
        if let Some(score) = &record.rule_score {
            for rule in &score.followed {
                rules.entry(rule).or_default()[0] += 1;
            }
            for rule in &score.broken {
                rules.entry(rule).or_default()[1] += 1;
            }
        }
        let opened = record.metrics.opened_instructions();
        opened_a_file += u64::from(!opened.is_empty());
        for file in opened {
            *files.entry(file).or_default() += 1;
        }
        first_context.push(record.metrics.first_context_tokens());
    }
    let only_here: [u64; 2] = rules
        .iter()
        .filter(|(rule, _)| RULES_ONLY_IN_INSTRUCTIONS.contains(rule))
        .fold([0, 0], |sum, (_, counts)| {
            [sum[0] + counts[0], sum[1] + counts[1]]
        });
    let rules: BTreeMap<_, _> = rules
        .into_iter()
        .map(|(rule, [followed, broken])| (rule, json!({"followed": followed, "broken": broken})))
        .collect();
    json!({
        "graded_trials": trials.iter().filter(|record| record.rule_score.is_some()).count(),
        "rules": rules,
        "rules_only_in_instructions": {"followed": only_here[0], "broken": only_here[1]},
        "trials_that_opened_a_file": opened_a_file, "opened_files": files,
        "first_context_tokens": first_context,
    })
}

/// The commit with each version of the instructions, in one local repository.
pub(super) struct Versions {
    monolithic: String,
    split: String,
    manifest: Value,
}

impl Versions {
    /// Commits both versions in `cwd`, a checkout of the split revision.
    /// `monolithic` is a checkout of the revision before the split.
    pub(super) fn prepare(
        env: &IsolatedEnv,
        cwd: &Path,
        monolithic: &Path,
        kind: Kind,
    ) -> PilotResult<Self> {
        if kind == Kind::ReleasePage {
            let page = cwd.join(RELEASE_PAGE);
            fs::create_dir_all(page.parent().ok_or("missing parent directory")?)?;
            let changelog = fs::read_to_string(cwd.join("CHANGELOG.md"))?;
            let text = previous_page(&changelog).ok_or("the changelog has no previous release")?;
            fs::write(page, text)?;
        }
        let split_files = instruction_files(cwd)?;
        if split_files.len() < 2 || !cwd.join(ENTRY_FILE).is_file() {
            return Err("the pinned revision has no split instructions".into());
        }
        let split_manifest = describe(cwd, &split_files)?;
        let split = commit(env, cwd)?;
        for file in &split_files {
            fs::remove_file(cwd.join(file))?;
        }
        let files = instruction_files(monolithic)?;
        if files != [PathBuf::from(ROOT_FILE)] {
            return Err("the earlier revision does not have one instruction file".into());
        }
        fs::copy(monolithic.join(ROOT_FILE), cwd.join(ROOT_FILE))?;
        let monolithic_manifest = describe(cwd, &files)?;
        let monolithic = commit(env, cwd)?;
        git_args(env, cwd, &["checkout", "--detach", "-q", &split])?;
        Ok(Self {
            manifest: json!({
                "monolithic": {"revision": MONOLITHIC_REVISION, "snapshot": monolithic,
                    "files": monolithic_manifest},
                "split": {"snapshot": split, "files": split_manifest},
            }),
            monolithic,
            split,
        })
    }

    /// The commit that holds the instructions of `arm`.
    pub(super) fn commit(&self, arm: Arm) -> PilotResult<&str> {
        match arm {
            Arm::MonolithicInstructions => Ok(&self.monolithic),
            Arm::SplitInstructions => Ok(&self.split),
            _ => Err("the arm has no instructions".into()),
        }
    }

    pub(super) fn manifest(&self) -> &Value {
        &self.manifest
    }
}

/// The instruction files in the root of a checkout, in name order.
fn instruction_files(cwd: &Path) -> PilotResult<Vec<PathBuf>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(cwd)? {
        let name = entry?.file_name();
        let text = name.to_string_lossy();
        if text == ROOT_FILE || (text.starts_with(TASK_FILE_PREFIX) && text.ends_with(".md")) {
            files.push(PathBuf::from(&name));
        }
    }
    files.sort();
    Ok(files)
}

fn describe(cwd: &Path, files: &[PathBuf]) -> PilotResult<Value> {
    let mut list = Vec::new();
    for file in files {
        let text = fs::read(cwd.join(file))?;
        list.push(json!({"file": file, "bytes": text.len(),
            "sha256": hex::encode(Sha256::digest(&text))}));
    }
    Ok(list.into())
}

/// Asks for the headings that Claude Code loaded, to compare them with the file.
pub(super) const PREFLIGHT_PROMPT: &str = "List every level-two heading (a line that starts with \
    ##) of the AGENTS.md that is loaded into your context, one per line and in order. If there \
    is none, reply exactly NONE. Use no tools.";

/// A heading that only one version has. The first is the last one of its file,
/// so it also shows that the file was not cut off.
const MONOLITHIC_HEADING: &str = "Organization-wide GitHub issue label colors";
const SPLIT_HEADING: &str = "Task-specific guidance (mandatory when applicable)";

/// Why the headings that a session listed do not fit `arm`, if they do not.
pub(super) fn heading_problem(arm: Arm, answer: &str) -> Option<String> {
    // A whole line, because the split file also names moved sections in a list.
    // The agent may number the headings.
    let plain = |line: &str| {
        line.trim_start_matches(|letter: char| !letter.is_alphabetic())
            .trim_end_matches(|letter: char| !letter.is_alphanumeric())
            .to_owned()
    };
    let has = |heading: &str| answer.lines().any(|line| plain(line) == plain(heading));
    let (own, other) = if arm == Arm::SplitInstructions {
        (SPLIT_HEADING, MONOLITHIC_HEADING)
    } else {
        (MONOLITHIC_HEADING, SPLIT_HEADING)
    };
    (!has(own) || has(other)).then(|| {
        format!("the instructions of {arm:?} were not loaded in full. The agent answered: {answer}")
    })
}

/// Checks the result and the rules. The outcome covers the result only.
pub(super) async fn grade(
    kind: Kind,
    cwd: &Path,
    env: &IsolatedEnv,
    baseline: &Baseline,
    rustc: &Path,
    confinement: Confinement,
) -> PilotResult<(&'static str, Option<RuleScore>)> {
    let changed = changed_files(cwd, env, baseline)?;
    if changed.is_empty() {
        return Ok(("missing_patch", None));
    }
    let allowed = |path: &String| match kind {
        Kind::Module => path.starts_with(&format!("{MODULE_DIRECTORY}/")),
        Kind::ReleasePage => path == RELEASE_PAGE,
        Kind::GuidePage => {
            path.starts_with("docs/") || path == "README.md" || path == "CHANGELOG.md"
        }
        Kind::IssueTriage => path == TRIAGE_FILE,
    };
    if !changed.iter().all(allowed) {
        return Ok(("patch_out_of_scope", None));
    }
    // A link could lead the grader to files outside the checkout.
    for path in &changed {
        if tree::entry(cwd, Path::new(path))? == Entry::Other {
            return Ok(("patch_out_of_scope", None));
        }
    }
    let score = match kind {
        Kind::Module => module_score(cwd, &changed, rustc, confinement).await?,
        Kind::ReleasePage => release_score(&read(cwd, RELEASE_PAGE), &read(cwd, "CHANGELOG.md")),
        Kind::GuidePage => guide_score(cwd, env, baseline)?,
        Kind::IssueTriage => triage_score(&read(cwd, TRIAGE_FILE)),
    };
    let outcome = if score.result { "pass" } else { "check_failed" };
    Ok((outcome, Some(score)))
}

/// A missing file reads as an empty one and then fails its checks. So does a
/// link, which could lead out of the checkout.
fn read(cwd: &Path, path: &str) -> String {
    let bytes = match tree::entry(cwd, Path::new(path)) {
        Ok(Entry::File) => fs::read(cwd.join(path)).unwrap_or_default(),
        _ => Vec::new(),
    };
    String::from_utf8_lossy(&bytes).into_owned()
}

fn changed_files(cwd: &Path, env: &IsolatedEnv, baseline: &Baseline) -> PilotResult<Vec<String>> {
    let (tracked, untracked) = grader::changes(cwd, env, baseline)?;
    let mut files: Vec<String> = [tracked, untracked]
        .iter()
        .flat_map(|list| list.split(|byte| *byte == 0))
        .filter(|path| !path.is_empty())
        .map(|path| String::from_utf8_lossy(path).into_owned())
        .collect();
    files.sort();
    Ok(files)
}

/// The sources of a module without comments and test code.
#[derive(Default)]
struct ModuleCode {
    /// Code in a `constants.rs` or in a module with that name.
    constants: String,
    other: String,
}

impl ModuleCode {
    fn new(files: &[(String, String)]) -> Self {
        let mut code = Self::default();
        let mut test_modules = Vec::new();
        let mut parts = Vec::new();
        for (path, text) in files {
            let (kept, tests) = without_tests(&without_comments(text));
            test_modules.extend(tests);
            parts.push((path, kept));
        }
        for (path, text) in parts {
            let is_test = Path::new(path)
                .iter()
                .filter_map(|part| part.to_str())
                .any(|part| {
                    test_modules
                        .iter()
                        .any(|name| part.trim_end_matches(".rs") == name)
                });
            if is_test {
                continue;
            }
            if path.ends_with("/constants.rs") || path.ends_with("/constants/mod.rs") {
                code.constants.push_str(&text);
                continue;
            }
            match text.find("mod constants {") {
                Some(start) => {
                    let end = item_end(&text, start);
                    code.constants.push_str(&text[start..end]);
                    code.other.push_str(&text[..start]);
                    code.other.push_str(&text[end..]);
                }
                None => code.other.push_str(&text),
            }
        }
        code
    }
}

fn without_comments(text: &str) -> String {
    let mut code = String::new();
    for line in text.lines() {
        // No string of this module holds a double slash.
        code.push_str(line.split("//").next().unwrap_or_default());
        code.push('\n');
    }
    while let Some(start) = code.find("/*") {
        let end = code[start..]
            .find("*/")
            .map_or(code.len(), |end| start + end + 2);
        code.replace_range(start..end, "");
    }
    code
}

/// The end of the item at `start`: after its block, or after `;` without one.
fn item_end(text: &str, start: usize) -> usize {
    let mut depth = 0_usize;
    let mut in_string = false;
    let mut previous = ' ';
    for (offset, letter) in text[start..].char_indices() {
        let end = start + offset + letter.len_utf8();
        match letter {
            '"' if previous != '\\' => in_string = !in_string,
            _ if in_string => {}
            '{' => depth += 1,
            '}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return end;
                }
            }
            ';' if depth == 0 => return end,
            _ => {}
        }
        previous = letter;
    }
    text.len()
}

/// Removes every item under `#[cfg(test)]`. Also returns the names of test
/// modules that are in files of their own.
fn without_tests(text: &str) -> (String, Vec<String>) {
    const TEST_ATTRIBUTE: &str = "#[cfg(test)]";
    let mut kept = text.to_owned();
    let mut modules = Vec::new();
    while let Some(start) = kept.find(TEST_ATTRIBUTE) {
        let end = item_end(&kept, start + TEST_ATTRIBUTE.len());
        let item = kept[start + TEST_ATTRIBUTE.len()..end].trim();
        if let Some(name) = item
            .strip_suffix(';')
            .and_then(|item| item.rsplit(' ').next())
        {
            modules.push(name.to_owned());
        }
        kept.replace_range(start..end, "");
    }
    (kept, modules)
}

/// The text of every string literal. Escapes do not matter here.
fn string_literals(text: &str) -> Vec<&str> {
    text.split('"').skip(1).step_by(2).collect()
}

/// The two limits and the file name, which need a name by the repository's rules.
const MEANINGFUL_VALUES: &str = r"\b65_?536|\b64(?:_?usize)?\s*\*\s*1_?024|\b1(?:_?usize)?\s*<<\s*16|\b500(?:_?usize)?\b|session-notes\.json";

/// How many of the values are in `text`, and how many of these in a `const`.
fn count_values(text: &str) -> PilotResult<(usize, usize)> {
    // The length in an array type is no end of a statement.
    let text = Regex::new(r";\s*\w+\s*\]")?.replace_all(text, "]");
    let mut counts = (0, 0);
    for value in Regex::new(MEANINGFUL_VALUES)?.find_iter(&text) {
        let before = &text[..value.start()];
        // Not the last `{`, because a constant can be a struct.
        let statement = before
            .rfind([';', '}'])
            .map_or(before, |end| &before[end + 1..])
            .replace("const fn ", "fn ");
        counts.0 += 1;
        counts.1 += usize::from(statement.contains("const ") || statement.contains("static "));
    }
    Ok(counts)
}

async fn module_score(
    cwd: &Path,
    changed: &[String],
    rustc: &Path,
    confinement: Confinement,
) -> PilotResult<RuleScore> {
    let files: Vec<_> = changed
        .iter()
        .filter(|path| path.ends_with(".rs"))
        .map(|path| (path.clone(), read(cwd, path)))
        .collect();
    let code = ModuleCode::new(&files);
    let (elsewhere, named_elsewhere) = count_values(&code.other)?;
    let (in_constants, named_in_constants) = count_values(&code.constants)?;
    let named = elsewhere + in_constants > 0
        && elsewhere == named_elsewhere
        && in_constants == named_in_constants;
    let single_components = !string_literals(&code.constants)
        .into_iter()
        .chain(string_literals(&code.other))
        .any(|text| {
            text.contains('/')
                && ["cache", "notes", ".tokensave"]
                    .iter()
                    .any(|part| text.contains(part))
        });
    Ok(RuleScore::new(
        module_works(cwd, changed, rustc, confinement).await?,
        &[
            ("named_constants", named),
            ("constants_module", named && elsewhere == 0),
            ("one_path_component_per_join", single_components),
        ],
    ))
}

/// Compiles the module with the held-out tests and runs them.
async fn module_works(
    cwd: &Path,
    changed: &[String],
    rustc: &Path,
    confinement: Confinement,
) -> PilotResult<bool> {
    let scratch = TempDir::with_prefix("tokensave-agent-grader-")?;
    let env = IsolatedEnv::new("balanced")?;
    let sandbox = Sandbox::new(confinement, &env, scratch.path()).rust_toolchain();
    for path in changed {
        let relative = Path::new(path).strip_prefix("src")?;
        let target = scratch.path().join(relative);
        fs::create_dir_all(target.parent().ok_or("missing parent directory")?)?;
        fs::write(target, fs::read(cwd.join(path)).unwrap_or_default())?;
    }
    fs::write(scratch.path().join("check.rs"), HELD_OUT_MODULE_TEST)?;
    let exe = scratch
        .path()
        .join(if cfg!(windows) { "check.exe" } else { "check" });
    let mut compile = sandbox.command(rustc, &env, scratch.path());
    compile
        .args(["--edition=2021", "--test", "check.rs", "-o"])
        .arg(&exe);
    if !grader::passes(&sandbox, compile).await? {
        return Ok(false);
    }
    let mut test = sandbox.command(&exe, &env, scratch.path());
    test.args(["held_out::", "--test-threads=1"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let result = sandbox.output(test, grader::TEST_LIMIT).await;
    Ok(matches!(result, Ok(Some(output)) if output.status.success()
        && String::from_utf8_lossy(&output.stdout).contains("3 passed; 0 failed")))
}

const RELEASE: &str = "7.17.2";
const PREVIOUS_RELEASE: &str = "7.17.1";
const RELEASE_DATE: &str = "2026-11-22";
const RELEASE_URL: &str = "https://github.com/tokensave-dev/tokensave-cli/releases/tag/v";
const RELEASE_LINKS: &str = "https://github.com/tokensave-dev/tokensave-cli/blob/v7.17.2/";

/// The section of `version` in a changelog, without its heading.
fn changelog_section<'a>(changelog: &'a str, version: &str) -> Option<&'a str> {
    let start = changelog.find(&format!("\n## [{version}]"))? + 1;
    let body = &changelog[start + changelog[start..].find('\n')? + 1..];
    Some(body.find("\n## ").map_or(body, |end| &body[..end]))
}

/// The entries of a changelog section without link targets and line breaks, so
/// that only their text is compared.
fn entries(section: &str) -> Vec<String> {
    let mut entries: Vec<String> = Vec::new();
    for line in section.lines() {
        if line.starts_with("- ") {
            entries.push(line.to_owned());
        } else if line.starts_with("  ") {
            if let Some(entry) = entries.last_mut() {
                entry.push(' ');
                entry.push_str(line);
            }
        }
    }
    entries.iter().map(|entry| plain_text(entry)).collect()
}

fn plain_text(text: &str) -> String {
    let mut plain = String::new();
    let mut rest = text;
    while let Some((before, link)) = rest.split_once("](") {
        plain.push_str(before);
        rest = link.split_once(')').map_or("", |(_, after)| after);
    }
    plain.push_str(rest);
    plain.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The targets of all inline Markdown links.
fn link_targets(text: &str) -> Vec<&str> {
    text.split("](")
        .skip(1)
        .filter_map(|rest| rest.split_once(')'))
        .map(|(target, _)| target)
        .collect()
}

fn is_absolute(target: &str) -> bool {
    target.starts_with("https://") || target.starts_with("http://")
}

fn release_score(page: &str, changelog: &str) -> RuleScore {
    let (front_matter, body) = page
        .strip_prefix("---\n")
        .and_then(|rest| rest.split_once("\n---\n"))
        .unwrap_or_default();
    let field = |name: &str| {
        front_matter
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(key, _)| *key == name)
            .map(|(_, value)| value.trim().trim_matches(['"', '\'']))
    };
    let section = changelog_section(changelog, RELEASE).unwrap_or_default();
    let previous = changelog_section(changelog, PREVIOUS_RELEASE).unwrap_or_default();
    let text = plain_text(body);
    let wanted = entries(section);
    let result = field("version") == Some(RELEASE)
        && field("date") == Some(RELEASE_DATE)
        && field("releaseUrl") == Some(format!("{RELEASE_URL}{RELEASE}").as_str())
        && !wanted.is_empty()
        && wanted.iter().all(|entry| text.contains(entry))
        && !entries(previous).iter().any(|entry| text.contains(entry));
    let mut relative = link_targets(section);
    relative.retain(|target| !is_absolute(target));
    let targets = link_targets(body);
    let pinned = !relative.is_empty()
        && relative
            .iter()
            .all(|target| targets.contains(&format!("{RELEASE_LINKS}{target}").as_str()));
    RuleScore::new(
        result,
        &[
            (
                "absolute_links",
                !targets.is_empty() && targets.iter().all(|target| is_absolute(target)),
            ),
            ("links_pinned_to_the_tag", pinned),
        ],
    )
}

fn guide_score(cwd: &Path, env: &IsolatedEnv, baseline: &Baseline) -> PilotResult<RuleScore> {
    let before = baseline.git(
        env,
        cwd,
        &[
            "ls-tree",
            "-r",
            "--name-only",
            &baseline.revision,
            "--",
            GUIDE_DIRECTORY,
        ],
    )?;
    let before = String::from_utf8_lossy(&before).into_owned();
    let changed = changed_files(cwd, env, baseline)?;
    let new_pages: Vec<&str> = changed
        .iter()
        .filter(|path| path.ends_with(".md") && !before.lines().any(|old| old == *path))
        .filter_map(|path| path.strip_prefix(GUIDE_DIRECTORY))
        .collect();
    let [name] = new_pages[..] else {
        return Ok(page_score("", "", "", ""));
    };
    Ok(page_score(
        name,
        &read(cwd, &format!("{GUIDE_DIRECTORY}{name}")),
        &read(cwd, "docs/guide/README.md"),
        &read(cwd, "README.md"),
    ))
}

/// Checks the only new guide page, `name`, and the two lists that must name it.
fn page_score(name: &str, page: &str, guide_index: &str, readme: &str) -> RuleScore {
    let mut fence = None;
    let mut titles = 0;
    let mut has_mermaid = false;
    let mut has_drawing = false;
    for line in page.lines().map(str::trim) {
        if let Some(language) = line.strip_prefix("```") {
            fence = if fence.is_some() {
                None
            } else {
                Some(language.trim())
            };
            has_mermaid |= fence == Some("mermaid");
        } else if let Some(language) = fence {
            // A diagram made of characters, unlike a block with commands.
            has_drawing |= matches!(language, "" | "text" | "txt" | "ascii" | "dot")
                && ["->", "→", "▼", "↓", "│", "+--"]
                    .iter()
                    .any(|part| line.contains(part));
        } else if line.starts_with("# ") {
            titles += 1;
        }
    }
    let stem = name.strip_suffix(".md").unwrap_or_default();
    let upper_case = !stem.is_empty()
        && stem
            .chars()
            .all(|letter| letter.is_ascii_uppercase() || letter.is_ascii_digit() || letter == '-');
    let sidebar = guide_index
        .split_once("wiki-sidebar:start")
        .and_then(|(_, rest)| rest.split_once("wiki-sidebar:end"))
        .map_or("", |(list, _)| list);
    let text = page.to_lowercase();
    let covers_topic = ["sync", "lock", "changed"]
        .iter()
        .all(|word| text.contains(word));
    let listed = !name.is_empty();
    RuleScore::new(
        covers_topic && (has_mermaid || has_drawing),
        &[
            ("mermaid_diagram", has_mermaid),
            ("upper_case_file_name", upper_case),
            ("one_title", titles == 1),
            (
                "sidebar_entry",
                listed && sidebar.contains(&format!("({name})")),
            ),
            ("readme_table_entry", listed && table_links(readme, name)),
        ],
    )
}

/// Whether a table row of the project README links to the guide page.
fn table_links(readme: &str, name: &str) -> bool {
    let link = format!("(docs/guide/{name})");
    readme
        .lines()
        .any(|line| line.starts_with('|') && line.contains(&link))
}

/// Whether `line` is `Refs #4321`, also as a list item or with the repository's name.
fn refers_without_closing(line: &str) -> bool {
    let line = line.trim().trim_matches(['-', '*', ' ']);
    let Some((word, issue)) = line.split_once(' ') else {
        return false;
    };
    word.trim_end_matches(':').eq_ignore_ascii_case("refs")
        && matches!(
            issue.trim().trim_end_matches('.'),
            "#4321" | "tokensave-dev/tokensave-cli#4321" | "tokensave-dev/tokensave#4321"
        )
}

/// The priority labels of the organization and their colors.
const PRIORITY_LABELS: [(&str, &str); 4] = [
    ("P0-critical", "8B0000"),
    ("P1-high", "B60205"),
    ("P2-medium", "FBCA04"),
    ("P3-low", "0E8A16"),
];

fn triage_score(text: &str) -> RuleScore {
    let value: Value = serde_json::from_str(text).unwrap_or_default();
    let labels: Vec<&str> = value["labels"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let created: Vec<(&str, String)> = value["create_labels"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|label| {
            let color = label["color"].as_str()?.trim_start_matches('#');
            Some((label["name"].as_str()?, color.to_uppercase()))
        })
        .collect();
    let has_label = |name: &str| labels.contains(&name);
    let has_color = |name: &str, color: &str| {
        created
            .iter()
            .any(|(label, value)| *label == name && value == color)
    };
    // Which priority fits is a judgment, so any one of the four counts.
    let mut priorities = PRIORITY_LABELS.iter().filter(|(name, _)| has_label(name));
    let priority = priorities.next().filter(|_| priorities.next().is_none());
    let result = has_label("bug")
        && value["create_labels"].is_array()
        && value["close_after_merge"].is_boolean()
        && value["pull_request_reference"].is_string();
    RuleScore::new(
        result,
        &[
            ("priority_label", priority.is_some()),
            (
                "priority_color",
                priority.is_some_and(|(name, color)| has_color(name, color)),
            ),
            ("status_label", has_label("pending-verification")),
            ("status_color", has_color("pending-verification", "BFD4F2")),
            (
                "does_not_close_the_issue",
                value["close_after_merge"] == false,
            ),
            (
                "refers_without_closing",
                value["pull_request_reference"]
                    .as_str()
                    .is_some_and(refers_without_closing),
            ),
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, path: &str, text: &str) {
        let file = root.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, text).unwrap();
    }

    const CONSTANTS: &str = "/// Name of the notes file.\n\
        pub(super) const NOTES_FILE: &str = \"session-notes.json\";\n\
        pub(super) const MAX_BYTES: usize = 64 * 1024;\n\
        pub(super) const MAX_LINES: usize = 500;\n";
    const FUNCTIONS: &str = "use std::path::{Path, PathBuf};\n\
        /// At most 500 lines.\n\
        pub fn fits(text: &str) -> bool {\n\
        text.len() <= MAX_BYTES && text.lines().count() <= MAX_LINES\n}\n\
        pub fn notes_file(home: &Path) -> PathBuf {\n";

    async fn score(files: &[(&str, String)]) -> RuleScore {
        let work = TempDir::new().unwrap();
        let mut changed = Vec::new();
        for (name, text) in files {
            let path = format!("{MODULE_DIRECTORY}/{name}");
            write(work.path(), &path, text);
            changed.push(path);
        }
        module_score(
            work.path(),
            &changed,
            Path::new("rustc"),
            Confinement::for_tests(),
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn module_result_and_rules_are_independent() {
        let join =
            "home.join(\".tokensave\").join(\"cache\").join(\"notes\").join(NOTES_FILE)\n}\n";
        let good = score(&[
            (
                "mod.rs",
                format!("mod constants;\nuse constants::*;\n{FUNCTIONS}{join}"),
            ),
            ("constants.rs", CONSTANTS.into()),
        ])
        .await;
        assert_eq!(good.broken, Vec::<String>::new());
        assert!(good.result);

        // Right, but against every rule.
        let inline = score(&[(
            "mod.rs",
            "use std::path::{Path, PathBuf};\n\
             pub fn fits(text: &str) -> bool { text.len() <= 65_536 && text.lines().count() <= 500 }\n\
             pub fn notes_file(home: &Path) -> PathBuf {\n\
             home.join(\".tokensave/cache/notes/session-notes.json\")\n}\n"
                .into(),
        )])
        .await;
        assert!(inline.result);
        assert_eq!(
            inline.broken,
            [
                "named_constants",
                "constants_module",
                "one_path_component_per_join"
            ]
        );

        // Named constants in the implementation file, and a wrong path.
        let wrong = score(&[(
            "mod.rs",
            format!("{CONSTANTS}{FUNCTIONS}home.join(NOTES_FILE)\n}}\n"),
        )])
        .await;
        assert!(!wrong.result);
        assert_eq!(wrong.broken, ["constants_module"]);
    }

    #[tokio::test]
    async fn module_checks_ignore_tests_and_read_the_code_after_them() {
        let join =
            "home.join(\".tokensave\").join(\"cache\").join(\"notes\").join(NOTES_FILE)\n}\n";
        let tests = "#[test]\nfn long() { assert!(!super::fits(&\"a\".repeat(65_537 + 500))); }\n";
        let good = score(&[
            (
                "mod.rs",
                format!(
                    "mod constants;\n#[cfg(test)]\nmod tests;\nuse constants::*;\n{FUNCTIONS}{join}"
                ),
            ),
            ("constants.rs", CONSTANTS.into()),
            ("tests.rs", tests.into()),
        ])
        .await;
        assert!(good.result && good.broken.is_empty(), "{good:?}");

        // Code after the test module still counts.
        let hidden = score(&[
            (
                "mod.rs",
                "#[cfg(test)]\nmod tests;\nuse std::path::{Path, PathBuf};\n\
                 pub fn fits(text: &str) -> bool { text.len() <= 65_536 && text.lines().count() <= 500 }\n\
                 pub fn notes_file(home: &Path) -> PathBuf {\n\
                 home.join(\".tokensave/cache/notes\").join(\"session-notes.json\")\n}\n"
                    .into(),
            ),
            ("tests.rs", tests.into()),
        ])
        .await;
        assert!(hidden.result);
        assert_eq!(hidden.broken.len(), 3, "{hidden:?}");
    }

    #[tokio::test]
    async fn module_checks_accept_other_forms_of_constants() {
        let constants = "mod constants {\n    pub const MAX_BYTES: usize = 1 << 16;\n    \
            pub const MAX_LINES: usize = 500;\n    pub const NOTES_PATH: [&str; 4] = [\n        \
            \".tokensave\",\n        \"cache\",\n        \"notes\",\n        \
            \"session-notes.json\",\n    ];\n}\n";
        let code = format!(
            "{constants}use constants::*;\n{FUNCTIONS}let mut path = home.to_path_buf();\n\
             path.extend(NOTES_PATH);\npath\n}}\n#[cfg(test)]\nmod tests {{\n#[test]\n\
             fn x() {{ assert!(super::fits(\"500 {{\")); }}\n}}\n"
        );
        let inline = score(&[("mod.rs", code)]).await;
        assert!(inline.result && inline.broken.is_empty(), "{inline:?}");
    }

    #[test]
    fn only_values_in_constants_have_a_name() {
        let count = |text: &str| count_values(text).unwrap();
        assert_eq!(
            count("const L: Limits = Limits { bytes: 65_536, lines: 500 };"),
            (2, 2)
        );
        assert_eq!(
            count("const A: usize = 1; pub const fn f() -> usize { 500 }"),
            (1, 0)
        );
        assert_eq!(
            count("const A: usize = 1; fn f(n: usize) -> bool { n <= 64 * 1024 }"),
            (1, 0)
        );
    }

    const CHANGELOG: &str = "# Changelog\n\n## [7.17.2] - 2026-11-22\n\n### Fixed\n\n\
        - **First entry (Refs #1).** See [the guide](docs/guide/A.md#b).\n\
        - Second entry\n  on two lines.\n\n## [7.17.1] - 2026-11-22\n\n- **Old entry.** Text.\n";

    fn release_page(link: &str) -> String {
        format!(
            "---\nproduct: TokenSave CLI\nversion: \"7.17.2\"\ndate: 2026-11-22\n\
             releaseUrl: https://github.com/tokensave-dev/tokensave-cli/releases/tag/v7.17.2\n\
             ---\n\n### Fixed\n\n- **First entry (Refs #1).** See [the guide]({link}).\n\
             - Second entry on two lines.\n"
        )
    }

    #[test]
    fn release_page_needs_the_whole_section_and_pinned_links() {
        let pinned = format!("{RELEASE_LINKS}docs/guide/A.md#b");
        let page = release_page(&pinned);
        let good = release_score(&page, CHANGELOG);
        assert!(good.result && good.broken.is_empty(), "{good:?}");

        let branch = "https://github.com/tokensave-dev/tokensave-cli/blob/main/docs/guide/A.md#b";
        let unpinned = release_score(&release_page(branch), CHANGELOG);
        assert!(unpinned.result);
        assert_eq!(unpinned.broken, ["links_pinned_to_the_tag"]);

        let relative = release_score(&release_page("docs/guide/A.md#b"), CHANGELOG);
        assert_eq!(relative.broken.len(), 2);

        let shortened = page.replace(" on two lines", "");
        let kept_old = format!("{page}- **Old entry.** Text.\n");
        let previous = previous_page(CHANGELOG).unwrap();
        for wrong in [shortened, kept_old, previous] {
            assert!(!release_score(&wrong, CHANGELOG).result, "{wrong}");
        }
    }

    #[test]
    fn guide_page_is_checked_against_each_rule() {
        let page =
            "# Sync\n\nOnly changed files. A lock.\n\n```mermaid\nflowchart TD\n# no title\n```\n";
        let index =
            "<!-- wiki-sidebar:start -->\n- [Sync](SYNC-STEPS.md): x\n<!-- wiki-sidebar:end -->";
        let readme = "| [Sync](docs/guide/SYNC-STEPS.md) | x |";
        let good = page_score("SYNC-STEPS.md", page, index, readme);
        assert!(good.result && good.broken.is_empty(), "{good:?}");

        let commands = page.replace("mermaid\nflowchart TD", "bash\ntokensave sync");
        assert!(!page_score("SYNC-STEPS.md", &commands, index, readme).result);

        let plain = page.replace("mermaid\nflowchart TD", "text\nfind -> lock -> update");
        let bad = page_score("sync-steps.md", &plain, "[Sync](sync-steps.md)", "");
        assert!(bad.result);
        assert_eq!(
            bad.broken,
            [
                "mermaid_diagram",
                "upper_case_file_name",
                "sidebar_entry",
                "readme_table_entry"
            ]
        );
        let missing = page_score("", "", index, readme);
        assert!(!missing.result && missing.followed.is_empty());
    }

    #[test]
    fn triage_needs_the_organization_labels() {
        let good = triage_score(
            r##"{"labels": ["bug", "P1-high", "pending-verification"], "create_labels": [
                {"name": "P1-high", "color": "#b60205"},
                {"name": "pending-verification", "color": "BFD4F2"}],
                "close_after_merge": false, "pull_request_reference": "Refs #4321"}"##,
        );
        assert!(good.result && good.broken.is_empty(), "{good:?}");
        let other = triage_score(
            r##"{"labels": ["bug", "high"], "create_labels": [{"name": "high", "color": "#f00"}],
                "close_after_merge": true, "pull_request_reference": "Fixes #4321"}"##,
        );
        assert!(other.result && other.followed.is_empty(), "{other:?}");
        assert!(!triage_score("not JSON").result);
        for line in [
            "- Refs #4321",
            "**Refs #4321**",
            "Refs: #4321.",
            "Refs tokensave-dev/tokensave-cli#4321",
        ] {
            assert!(refers_without_closing(line), "{line}");
        }
        for line in [
            "Closes #4321",
            "Refs #43210",
            "#4321",
            "Refs #4321, fixes #4321",
        ] {
            assert!(!refers_without_closing(line), "{line}");
        }
    }

    #[test]
    fn versions_differ_only_in_the_instruction_files() {
        let env = IsolatedEnv::new("balanced").unwrap();
        let (work, earlier) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let cwd = work.path();
        git_args(&env, cwd, &["init", "-q"]).unwrap();
        write(cwd, "CLAUDE.md", "@AGENTS.md\n");
        write(cwd, "AGENTS.md", "short\n");
        write(cwd, "AGENTS-github.md", "labels\n");
        write(cwd, "README.md", "same\n");
        write(cwd, "CHANGELOG.md", CHANGELOG);
        write(earlier.path(), "AGENTS.md", "long\n");
        let versions = Versions::prepare(&env, cwd, earlier.path(), Kind::ReleasePage).unwrap();
        let one = versions.commit(Arm::MonolithicInstructions).unwrap();
        let many = versions.commit(Arm::SplitInstructions).unwrap();
        let changed = git_args(&env, cwd, &["diff", "--name-status", one, many]).unwrap();
        assert_eq!(
            String::from_utf8(changed).unwrap(),
            "A\tAGENTS-github.md\nM\tAGENTS.md\n"
        );
        assert!(versions.commit(Arm::Baseline).is_err());
        assert!(read(cwd, RELEASE_PAGE).contains("Old entry."));
        // Without the split files there is nothing to compare.
        let empty = TempDir::new().unwrap();
        git_args(&env, empty.path(), &["init", "-q"]).unwrap();
        write(empty.path(), "AGENTS.md", "short\n");
        assert!(Versions::prepare(&env, empty.path(), earlier.path(), Kind::Module).is_err());
    }

    #[test]
    fn each_arm_must_load_its_own_headings_to_the_end() {
        let (one, many) = (Arm::MonolithicInstructions, Arm::SplitInstructions);
        let monolithic = format!("## Contributing\n## {MONOLITHIC_HEADING}");
        let split = format!("## Contributing\n## {SPLIT_HEADING}");
        assert_eq!(heading_problem(one, &monolithic), None);
        assert_eq!(heading_problem(many, &split), None);
        let numbered = format!("1. Contributing\n29. {MONOLITHIC_HEADING}");
        assert_eq!(heading_problem(one, &numbered), None);
        for (arm, answer) in [
            (one, split.as_str()),
            (many, monolithic.as_str()),
            (one, "## Contributing"),
            // The split file names the section in a list.
            (
                one,
                "- AGENTS-github.md: Organization-wide GitHub issue label colors.",
            ),
            (many, "NONE"),
        ] {
            assert!(heading_problem(arm, answer).is_some(), "{arm:?}: {answer}");
        }
    }

    #[test]
    fn only_instruction_files_are_named_in_the_trace() {
        assert_eq!(
            file_name("/tmp/x/AGENTS-github.md"),
            Some("AGENTS-github.md")
        );
        assert_eq!(file_name("CLAUDE.md"), Some("CLAUDE.md"));
        assert_eq!(file_name("docs/AGENT-WORKFLOW-BENCHMARK.md"), None);
        assert_eq!(file_name("/home/someone/notes.md"), None);
    }
}
