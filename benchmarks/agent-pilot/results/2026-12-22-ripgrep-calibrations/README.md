# Calibration of the two ripgrep tasks, 2026-12-22

> **Isolation not verified** (added on 2026-12-24): agents could open files outside their checkout,
> including the held-out tests. No record shows that one did, and the records cannot rule it out.
> See [`ISOLATION.md`](../../ISOLATION.md).

The third calibration of `ripgrep-posix-classes`, the first with its revised prompt and
grader, and the first calibration of `ripgrep-loop-error-impact` (Refs #3, #71). Each task
ran two repetitions of `baseline` and `tokensave_guided`. The runs check the tasks and
their limits. They are too small to compare the arms and are not pooled with any other run.

**`ripgrep-posix-classes` passed 1 of 4 trials and `ripgrep-loop-error-impact` 3 of 4. No
trial reached a limit. One of the four guided trials called TokenSave.**

## Result

| | `ripgrep-posix-classes` | `ripgrep-loop-error-impact` |
|---|---:|---:|
| Baseline passed | 0 of 2 | 2 of 2 |
| Guided passed | 1 of 2 | 1 of 2 |
| Outcomes | `pass` (1), `check_failed` (2), `grader_compile_failed` (1) | `pass` (3), `wrong_answer` (1) |
| Most turns in one call | 46 of 60 | 25 of 40 |
| Highest trial cost | $0.588 of $0.70 | $0.194 of $0.45 |
| Guided trials that called TokenSave | 0 of 2 | 1 of 2 |
| Charged, including the preflight | $1.69 of $3.50 | $0.63 of $2.25 |

### `ripgrep-posix-classes`: held-out tests

| Repetition | Arm | Failed of 6 |
|---:|---|---|
| 0 | Baseline | 4 |
| 0 | Guided | 4 |
| 1 | Guided | none |
| 1 | Baseline | not run, the patched crate did not compile |

Both `check_failed` trials failed the same four tests:
`posix_classes_can_be_negated`, `posix_classes_combine_with_characters_ranges_and_classes`,
`posix_classes_match_exactly_their_ascii_members` and `posix_classes_work_inside_file_name_globs`.
The guided one has no `patched` counts, because a test binary exited without a libtest summary.

### `ripgrep-loop-error-impact`: the answer

Three trials gave the exact set of five functions. The guided trial in repetition 0 gave
four and no others. It missed `crates/ignore/src/lib.rs::fmt`. It is also the only trial
that called TokenSave, five times. One trial does not show that the calls caused the miss.

## Trials

| Task | Repetition | Arm | Outcome | Wall time | Estimated cost | Total input tokens | Turns | Native retrieval calls | TokenSave calls | Index preparation |
|---|---:|---|---|---:|---:|---:|---:|---:|---:|---:|
| `ripgrep-posix-classes` | 0 | Baseline | `check_failed` | 174.7 s | $0.331 | 756,474 | 15 | 9 | n/a | n/a |
| `ripgrep-posix-classes` | 0 | Guided | `check_failed` | 226.7 s | $0.588 | 2,688,972 | 46 | 30 | 0 | 1.3 s |
| `ripgrep-posix-classes` | 1 | Guided | `pass` | 217.0 s | $0.424 | 1,408,225 | 26 | 22 | 0 | 1.3 s |
| `ripgrep-posix-classes` | 1 | Baseline | `grader_compile_failed` | 209.1 s | $0.319 | 393,391 | 9 | 6 | n/a | n/a |
| `ripgrep-loop-error-impact` | 0 | Baseline | `pass` | 94.8 s | $0.162 | 438,846 | 21 | 20 | n/a | n/a |
| `ripgrep-loop-error-impact` | 0 | Guided | `wrong_answer` | 99.8 s | $0.194 | 581,026 | 25 | 18 | 5 | 1.3 s |
| `ripgrep-loop-error-impact` | 1 | Guided | `pass` | 62.9 s | $0.133 | 498,171 | 20 | 19 | 0 | 1.3 s |
| `ripgrep-loop-error-impact` | 1 | Baseline | `pass` | 57.7 s | $0.108 | 274,771 | 14 | 13 | n/a | n/a |

Rows follow run order. "Native retrieval calls" counts Read, Glob and Grep; edits are not
included. Total input tokens include cache reads and cache writes. The computer was in
normal use, so the wall times are only a guide.

## What follows

- **`ripgrep-posix-classes`:** no guided trial called TokenSave in any of its three
  calibrations (0 of 6; the first two used the earlier prompt). A main run would mostly
  measure the rules text, so none is proposed.
- **`ripgrep-loop-error-impact`:** outcomes vary and the limits have room, so it can go to a
  main run. That run needs its own plan, posted first.

## How the run was planned

The [plan on #3](https://github.com/tokensave-dev/tokensave-benchmarks/issues/3#issuecomment-7950942335)
was posted before any trial, and the run followed it. Three earlier attempts at
`ripgrep-posix-classes` stopped at the preflight call, before any trial, as the
[status on #3](https://github.com/tokensave-dev/tokensave-benchmarks/issues/3) reports. No
trial was repeated, dropped or added.

## Environment

- **TokenSave under test:** the binary of the
  [isolated caller-search run](../2026-12-21-helix-home-path-callers-isolated-20),
  SHA-256 `5b270c273338e34dfbe0e25fa7df57fee3f64feaae7ffe9611e6b0203843d53c`
  (`tokensave 8.0.0-rc.6` plus a backport of tokensave-core#113), built separately
- `claude-haiku-4-5-20251001`, Claude Code 2.1.354 checked with `--expect-claude-version`,
  Rust 1.100.1, seed 948
- ripgrep at `13e024427a291fc90c1d7310d00b5f6218fe3aef`
- Runner: `874bccdd1d5bb91c400c1fad3f5eb5887e3eef0c`, dev profile, default `full` features.
  Prompt SHA-256 `34ea5045…` for `ripgrep-posix-classes` and `645edef0…` for
  `ripgrep-loop-error-impact`, as in the records.
- Login: `CLAUDE_CODE_OAUTH_TOKEN` from `claude setup-token`, with an isolated `HOME`

```sh
CLAUDE_CODE_OAUTH_TOKEN=... tokensave-bench agent run --task ripgrep-posix-classes \
  --arms baseline,tokensave_guided --repetitions 2 --seed 948 --max-turns 60 \
  --trial-budget-cents 70 --total-budget-cents 350 \
  --tokensave <binary> --expect-claude-version 2.1.354 --out ripgrep-posix-classes.jsonl
CLAUDE_CODE_OAUTH_TOKEN=... tokensave-bench agent run --task ripgrep-loop-error-impact \
  --arms baseline,tokensave_guided --repetitions 2 --seed 948 --max-turns 40 \
  --trial-budget-cents 45 --total-budget-cents 225 \
  --tokensave <binary> --expect-claude-version 2.1.354 --out ripgrep-loop-error-impact.jsonl
tokensave-bench agent report --input <task>.jsonl > <task>.report.json
```

The records hold no prompts, answers, patches, tool arguments or credentials.
