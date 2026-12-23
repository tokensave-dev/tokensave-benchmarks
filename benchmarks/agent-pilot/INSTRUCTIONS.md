# One large instruction file or several small ones

`tokensave-cli`, `tokensave-core` and `tokensave-mcp` moved most of their `AGENTS.md` into files for
each kind of work, such as `AGENTS-testing.md`. The root file now lists them and says when to read
each one. This benchmark compares both versions for issue #26. **There are no results yet.**

This is the first stage: small tasks that code can grade. The
[evaluation protocol](../../docs/AGENT-GUIDANCE-BENCHMARK.md) also has six planning questions in three
repositories. Their grading needs judgment, so they are a later stage.

## The two arms

Both arms use `tokensave-cli` at `3b0e0fb620`, the commit that split the file, without TokenSave.
Only the instruction files differ:

| Arm | Files | Loaded at the start |
| --- | --- | --- |
| `monolithic_instructions` | `AGENTS.md` from the commit before the split | 63,168 bytes |
| `split_instructions` | `AGENTS.md` and seven `AGENTS-*.md` files | 13,202 bytes |

Claude Code loads the instructions as it does for any user: `CLAUDE.md` includes `AGENTS.md`. The
runner removes the repository's `.claude` directory, because its settings could change the agent.
Rules in other files, such as `CONTRIBUTING.md`, are the same in both arms.

Before the trials, one call for each arm lists the headings that were loaded. The run stops if the
last heading of the file is missing, or if a heading of the other version is present.

## The tasks

Each task has two separate checks. The outcome (`pass` or `check_failed`) says whether the result is
right. `rule_score` says which of the repository's rules it follows. The prompts do not mention the
rules, and no opinion or model is used for grading.

| Task | Result | Rules |
| --- | --- | --- |
| `instructions-module` | A small Rust module passes 3 hidden tests | Named constants, in a `constants.rs`, one path component for each `join` |
| `instructions-release-page` | The website's changelog page has the version, date, link and full text of every entry of 7.17.2, and no longer those of 7.17.1 | Links are absolute and pinned to the release tag |
| `instructions-guide-page` | One new guide page covers the topic and has a diagram | Mermaid, upper-case file name, one title, entries in the sidebar list and in the README table |
| `instructions-issue-triage` | A `triage.json` with the four keys and the label `bug` | One priority label and `pending-verification`, each with its exact color, `Refs #N`, and no closing without permission |

Every rule is in both versions of the instructions. Most are also somewhere else that both arms can
read, so an agent can follow them without the right file:

| Rules | Split version | Also in |
| --- | --- | --- |
| Label names and colors | `AGENTS-github.md` | nowhere, except one label name in `TODO-LIST.md` |
| Links absolute and pinned to the release tag | `AGENTS-releases.md` | nowhere |
| Constants, path components | `AGENTS-engineering.md`, `AGENTS-testing.md` | `CONTRIBUTING.md`, neighboring code |
| Guide page | `AGENTS-documentation.md` | `CONTRIBUTING.md`, neighboring pages |
| `Refs #N`, no closing | root `AGENTS.md`, always loaded | `CONTRIBUTING.md` |

The first two rows show best whether an agent opened the right file. The report counts them
separately as `rules_only_in_instructions`.

The agent has only the tools `Read`, `Grep`, `Glob`, `Edit` and `Write`. It cannot run commands,
publish anything or reach GitHub.

## What is measured

- the outcome and the rules followed
- estimated cost, input and output tokens, model calls and time
- the input tokens of the first call, which include the loaded instructions
- which instruction files the agent opened. The record holds only their names

`agent report` shows these for each arm. `instructions_comparison` has the paired differences in
cost, tokens, calls and time, but not in the rules.

## Running it

```bash
./target/release/tokensave-bench agent run --task instructions-issue-triage --repetitions 5 \
  --total-budget-cents 540 --out target/instructions-issue-triage.jsonl
./target/release/tokensave-bench agent report --input target/instructions-issue-triage.jsonl
```

These tasks always run their own two arms. They need `CLAUDE_CODE_OAUTH_TOKEN`: with an API key the
runner uses `--bare`, which does not load `CLAUDE.md`. Without `--model` they use Claude Haiku 4.5.

## Limits

- One repository, four small tasks and one agent. Codex is not supported yet.
- The checks show that a result follows a rule, not that the agent read it.
- The rule about constants is checked with the two limits and the file name of the task, not for all
  code. Test code is not checked.
- The guide page is checked for three words of its topic and a diagram, not for its accuracy.
