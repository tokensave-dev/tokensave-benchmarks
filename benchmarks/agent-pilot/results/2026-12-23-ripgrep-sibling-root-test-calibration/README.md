# Calibration of a second test-writing task

> **Isolation not verified** (added on 2026-12-24): the agents with TokenSave could query other
> indexed projects on the machine. No record shows that one did, and the records cannot rule it
> out. See [`ISOLATION.md`](../../ISOLATION.md).

Can `ripgrep-sibling-root-test` (#82) compare the arms? Claude Haiku 4.5, 2 repetitions of 2 arms
on 2026-12-23. The [plan](https://github.com/tokensave-dev/tokensave-benchmarks/issues/3#issuecomment-7974429210)
was posted before any trial.

## Result

**0 of 4 trials passed, so the task is dropped.** The plan fixed this rule in advance: drop it
after 0 or 4 passes. The task is no longer in the runner. #82 holds its prompt, patch and
reference test.

| Outcome | Trials | Meaning |
|---|---:|---|
| `patch_out_of_scope` | 2, both native | The agent changed or added a file that the task does not allow |
| `agent_failed` | 1, TokenSave | Reached the limit of 40 turns |
| `fails_on_fixed` | 1, TokenSave | 10 of its 16 tests failed with the fix in place |

- **The arms are not compared.** Four trials only screen the task.
- **TokenSave was not used** in either trial of its arm, although it was available.
- **The reference test worked:** it passed with the fix and failed without it before the trials.
- **This is the second test-writing task to fail its calibration.** `helix-undo-branch-test`
  passed 1 of 12. In both tasks the agent cannot run its tests. That may be why they fail, but
  these runs do not test it.
- **Limit:** the records do not hold file paths, so they do not show which files were out of scope.

## Setup

- **Runner:** `f4b8ca9` (#82), debug build. `build` in the records describes the runner
- **TokenSave under test:** the binary of the
  [isolated caller-search run](../2026-12-21-helix-home-path-callers-isolated-20), SHA-256
  `5b270c273338e34dfbe0e25fa7df57fee3f64feaae7ffe9611e6b0203843d53c`. It is `tokensave 8.0.0-rc.6`
  plus a backport of tokensave-core#113, not the published build
- **Claude Code** 2.1.354, seed 948, 40 turns, isolated home, token login
- **Cost:** $1.39 estimated for the trials. $1.42 was charged against the limit of $2.25, including
  the preflight. The plan expected about $1

```sh
tokensave-bench agent run --task ripgrep-sibling-root-test --arms baseline,tokensave_guided \
  --repetitions 2 --trial-budget-cents 45 --total-budget-cents 225 --tokensave <binary> \
  --expect-claude-version 2.1.354 --out trials.jsonl
```

## Trials

| Repetition | Arm | Outcome | Wall time | Estimated cost | Total input tokens | Turns | Native retrieval calls | TokenSave calls |
|---:|---|---|---:|---:|---:|---:|---:|---:|
| 0 | Native | `patch_out_of_scope` | 217.8 s | $0.285 | 784,403 | 24 | 20 | 0 |
| 0 | TokenSave with rules | `agent_failed` | 203.9 s | $0.388 | 1,704,819 | 41 | 28 | 0 |
| 1 | TokenSave with rules | `fails_on_fixed` | 177.9 s | $0.336 | 1,155,917 | 34 | 28 | 0 |
| 1 | Native | `patch_out_of_scope` | 226.4 s | $0.380 | 1,171,513 | 28 | 19 | 0 |

Rows follow run order. Total input tokens include cache reads and cache writes.
