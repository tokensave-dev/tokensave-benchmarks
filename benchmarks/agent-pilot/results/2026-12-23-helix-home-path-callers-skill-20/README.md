# Caller search with TokenSave's skill, 20 repetitions

> **Isolation not verified** (added on 2026-12-24): the agents with TokenSave could query other
> indexed projects on the machine. No record shows that one did, and the records cannot rule it
> out. See [`ISOLATION.md`](../../ISOLATION.md).

Does the `code-exploration` skill for Claude Code change the cost of a caller search when the
TokenSave tools are available? Claude Haiku 4.5, task `helix-home-path-callers`, 60 trials on
2026-12-23. The [plan](https://github.com/tokensave-dev/tokensave-benchmarks/issues/3#issuecomment-7972434691)
was posted before any trial.

## Result

**No difference shown for the skill.** The cost ratio of tools plus skill against tools only is
0.98, with a 95% interval from 0.76 to 1.25. The skill was offered in all 20 trials of its arm,
and the agent activated it in none. So this run tests offering the skill, not its text.

| | Native tools (A) | TokenSave tools (B) | Tools + skill (D) |
|---|---:|---:|---:|
| Passed (full answer) | 20 of 20 | 19 of 20 | 18 of 20 |
| Used TokenSave | n/a | 19 of 20 | 20 of 20 |
| Skill activated | n/a | n/a | 0 of 20 |
| Estimated cost, all trials | $1.916 | $0.974 | $0.967 |
| Cost per pass | $0.096 | $0.051 | $0.054 |
| Median input tokens | 274,614.5 | 68,330.5 | 75,189.5 |
| Input tokens of the first call | 7,334 to 7,336 | 9,799 to 9,801 | 9,839 to 9,843 |

| Comparison | Cost ratio (95% interval) | Agent time, both passed | Fisher p | McNemar p |
|---|---:|---:|---:|---:|
| **D/B, the skill (deciding measure)** | **0.98 (0.76 to 1.25)** | 1.18 (0.85 to 1.64) | 1.000 | 1.000 |
| B/A, the tools | 0.50 (0.42 to 0.61) | 0.46 (0.37 to 0.57) | 1.000 | 1.000 |
| D/A, tools and skill | 0.49 (0.40 to 0.60) | 0.50 (0.41 to 0.61) | 0.487 | 0.500 |

- **The tools alone cost about half as much as native tools,** without rules or a skill. The runs
  with the rules text found similar ratios on this task, but they are not comparable: here every
  arm also had the `Skill` tool.
- **Offering the skill adds about 42 tokens** to the first call, for its name and description.
- **Failures:** all three failed trials used TokenSave. Each named two functions, and none of the
  seven expected callers. No difference in passes is shown.

## Limits

- One task and one model. An agent may activate the skill in other tasks.
- The interval for the skill is wide. It does not exclude a saving or an added cost of about 25%.
- Both arms with TokenSave have no rules text, which `tokensave install` normally writes.
- The skill comes from an open pull request and can still change.
- Costs are Claude Code's estimates. The provider's prompt cache was warm at the start of every
  trial.
- The calibration is not pooled with this run.

## Calibration

`calibration.jsonl` has 2 repetitions per arm, run before the main run to check the setup. Native
passed 2 of 2, tools 2 of 2, and tools plus skill 1 of 2. The skill was never activated.
Nothing changed between the two runs.

## Setup

- **Runner:** `a73a571` (#80), debug build. `build` in the records describes the runner
- **Skill:** tokensave-dev/tokensave-plugins#31 at `c5384fea700f`, SHA-256
  `c0f6f29136b8978e661e5c63ae21aaf7ad9e3377e2282d98b08c0cfa19508e71`
- **TokenSave under test:** the binary of the
  [isolated caller-search run](../2026-12-21-helix-home-path-callers-isolated-20), SHA-256
  `5b270c273338e34dfbe0e25fa7df57fee3f64feaae7ffe9611e6b0203843d53c`. It is `tokensave 8.0.0-rc.6`
  plus a backport of tokensave-core#113, not the published build
- **Claude Code** 2.1.354, seed 948, 30 turns, isolated home, token login
- **Charged against the limits,** including the preflights: $4.17 of $13.42, and $0.46 of $1.54 for
  the calibration

```sh
tokensave-bench agent run --skill SKILL.md --task helix-home-path-callers --repetitions 20 \
  --trial-budget-cents 22 --total-budget-cents 1342 --tokensave <binary> \
  --expect-claude-version 2.1.354 --out trials.jsonl
```

## Trials

| Repetition | Arm | Outcome | Wall time | Estimated cost | Total input tokens | Turns | Native retrieval calls | TokenSave calls | Index preparation |
|---:|---|---|---:|---:|---:|---:|---:|---:|---:|
| 19 | Native | `pass` | 32.0 s | $0.074 | 217,661 | 12 | 11 | 0 | n/a |
| 19 | Tools | `pass` | 12.6 s | $0.044 | 47,801 | 5 | 2 | 2 | 4.0 s |
| 19 | Tools + skill | `pass` | 18.1 s | $0.037 | 65,451 | 5 | 1 | 3 | 3.4 s |
| 17 | Tools | `pass` | 13.6 s | $0.040 | 60,373 | 5 | 1 | 3 | 3.5 s |
| 17 | Tools + skill | `pass` | 22.1 s | $0.045 | 104,529 | 7 | 3 | 3 | 3.5 s |
| 17 | Native | `pass` | 32.2 s | $0.074 | 227,170 | 13 | 12 | 0 | n/a |
| 0 | Tools + skill | `pass` | 23.7 s | $0.048 | 106,609 | 10 | 6 | 3 | 3.4 s |
| 0 | Native | `pass` | 42.1 s | $0.074 | 172,690 | 17 | 16 | 0 | n/a |
| 0 | Tools | `pass` | 19.9 s | $0.038 | 79,068 | 6 | 2 | 3 | 4.2 s |
| 14 | Native | `pass` | 38.7 s | $0.097 | 294,053 | 15 | 14 | 0 | n/a |
| 14 | Tools | `pass` | 14.9 s | $0.041 | 59,866 | 4 | 1 | 2 | 3.4 s |
| 14 | Tools + skill | `pass` | 30.6 s | $0.068 | 115,919 | 11 | 6 | 4 | 3.4 s |
| 6 | Tools | `pass` | 34.2 s | $0.084 | 291,107 | 14 | 13 | 0 | 3.4 s |
| 6 | Tools + skill | `wrong_answer` | 38.9 s | $0.055 | 97,534 | 7 | 3 | 3 | 3.4 s |
| 6 | Native | `pass` | 46.3 s | $0.123 | 453,600 | 19 | 18 | 0 | n/a |
| 11 | Tools + skill | `pass` | 20.5 s | $0.049 | 83,166 | 5 | 2 | 2 | 3.4 s |
| 11 | Native | `pass` | 39.6 s | $0.095 | 263,553 | 13 | 12 | 0 | n/a |
| 11 | Tools | `pass` | 15.1 s | $0.042 | 60,358 | 5 | 1 | 3 | 3.5 s |
| 8 | Native | `pass` | 36.2 s | $0.079 | 234,992 | 13 | 12 | 0 | n/a |
| 8 | Tools | `pass` | 25.6 s | $0.055 | 103,700 | 8 | 2 | 5 | 4.2 s |
| 8 | Tools + skill | `pass` | 28.0 s | $0.066 | 134,667 | 9 | 6 | 2 | 3.8 s |
| 1 | Tools | `pass` | 16.4 s | $0.047 | 77,896 | 5 | 1 | 3 | 4.1 s |
| 1 | Tools + skill | `pass` | 15.9 s | $0.048 | 68,125 | 5 | 2 | 2 | 4.3 s |
| 1 | Native | `pass` | 44.4 s | $0.090 | 280,007 | 14 | 13 | 0 | n/a |
| 7 | Tools + skill | `pass` | 17.8 s | $0.035 | 55,308 | 6 | 3 | 2 | 3.9 s |
| 7 | Native | `pass` | 75.4 s | $0.170 | 709,398 | 28 | 27 | 0 | n/a |
| 7 | Tools | `pass` | 17.6 s | $0.035 | 54,047 | 5 | 1 | 3 | 3.9 s |
| 15 | Native | `pass` | 38.0 s | $0.081 | 269,222 | 15 | 14 | 0 | n/a |
| 15 | Tools | `pass` | 13.8 s | $0.040 | 60,009 | 4 | 1 | 2 | 3.8 s |
| 15 | Tools + skill | `pass` | 38.6 s | $0.079 | 288,652 | 16 | 11 | 4 | 7.4 s |
| 5 | Tools | `pass` | 35.4 s | $0.080 | 212,324 | 10 | 6 | 3 | 7.7 s |
| 5 | Tools + skill | `pass` | 11.2 s | $0.026 | 37,511 | 3 | 0 | 2 | 5.7 s |
| 5 | Native | `pass` | 35.5 s | $0.091 | 257,452 | 13 | 12 | 0 | n/a |
| 2 | Tools + skill | `pass` | 17.9 s | $0.042 | 58,742 | 4 | 0 | 3 | 3.8 s |
| 2 | Native | `pass` | 36.8 s | $0.085 | 240,309 | 12 | 11 | 0 | n/a |
| 2 | Tools | `pass` | 13.0 s | $0.039 | 59,894 | 4 | 1 | 2 | 4.0 s |
| 18 | Native | `pass` | 61.0 s | $0.137 | 575,234 | 25 | 24 | 0 | n/a |
| 18 | Tools | `pass` | 10.5 s | $0.026 | 37,527 | 3 | 0 | 2 | 3.5 s |
| 18 | Tools + skill | `pass` | 47.9 s | $0.096 | 334,259 | 17 | 12 | 4 | 3.9 s |
| 13 | Tools | `pass` | 17.6 s | $0.041 | 73,426 | 6 | 1 | 4 | 7.7 s |
| 13 | Tools + skill | `pass` | 22.2 s | $0.057 | 103,757 | 6 | 2 | 3 | 5.7 s |
| 13 | Native | `pass` | 36.8 s | $0.082 | 262,344 | 14 | 13 | 0 | n/a |
| 16 | Tools + skill | `pass` | 16.9 s | $0.035 | 68,368 | 5 | 2 | 2 | 4.9 s |
| 16 | Native | `pass` | 52.6 s | $0.121 | 440,825 | 20 | 19 | 0 | n/a |
| 16 | Tools | `pass` | 30.6 s | $0.062 | 185,319 | 11 | 7 | 3 | 3.3 s |
| 9 | Native | `pass` | 24.7 s | $0.053 | 88,670 | 10 | 9 | 0 | n/a |
| 9 | Tools | `pass` | 21.7 s | $0.049 | 63,235 | 5 | 1 | 3 | 3.3 s |
| 9 | Tools + skill | `wrong_answer` | 19.2 s | $0.046 | 82,011 | 6 | 2 | 3 | 3.4 s |
| 10 | Tools | `pass` | 30.1 s | $0.070 | 140,892 | 12 | 8 | 3 | 3.3 s |
| 10 | Tools + skill | `pass` | 17.3 s | $0.035 | 66,661 | 5 | 2 | 2 | 3.4 s |
| 10 | Native | `pass` | 37.4 s | $0.085 | 284,379 | 15 | 14 | 0 | n/a |
| 4 | Tools + skill | `pass` | 24.1 s | $0.037 | 37,248 | 3 | 0 | 2 | 3.4 s |
| 4 | Native | `pass` | 40.9 s | $0.096 | 358,520 | 18 | 17 | 0 | n/a |
| 4 | Tools | `pass` | 15.8 s | $0.042 | 59,981 | 4 | 1 | 2 | 3.4 s |
| 12 | Native | `pass` | 52.4 s | $0.114 | 410,030 | 19 | 18 | 0 | n/a |
| 12 | Tools | `pass` | 24.1 s | $0.056 | 122,366 | 7 | 3 | 3 | 3.3 s |
| 12 | Tools + skill | `pass` | 14.2 s | $0.030 | 50,889 | 5 | 1 | 3 | 3.4 s |
| 3 | Tools | `wrong_answer` | 32.1 s | $0.042 | 79,566 | 6 | 3 | 2 | 3.4 s |
| 3 | Tools + skill | `pass` | 15.5 s | $0.032 | 54,241 | 5 | 1 | 3 | 3.3 s |
| 3 | Native | `pass` | 43.4 s | $0.096 | 323,479 | 17 | 16 | 0 | n/a |

Rows follow run order. Total input tokens include cache reads and cache writes.
