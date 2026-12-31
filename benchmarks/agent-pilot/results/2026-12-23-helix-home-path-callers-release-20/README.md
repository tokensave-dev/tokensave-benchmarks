# Caller search with releases 8.0.0-rc.7 and rc.5, 20 repetitions

> **Isolation not verified** (added on 2026-12-24): the agents with TokenSave could query other
> indexed projects on the machine. No record shows that one did, and the records cannot rule it
> out. See [`ISOLATION.md`](../../ISOLATION.md).

Does 8.0.0-rc.7 cost more or answer worse than rc.5, the last release with another engine? Claude
Haiku 4.5, task `helix-home-path-callers`, 60 trials on 2026-12-23. The
[plan](https://github.com/tokensave-dev/tokensave-benchmarks/issues/3#issuecomment-7982366323) was
posted before any trial.

## Result

**Inconclusive for cost, and no regression shown in passes.** rc.7 cost 1.16 times as much as rc.5,
with a 95% interval from 0.98 to 1.38. The interval includes 1.00, so no difference is shown. It
also reaches the threshold of 1.27, so the run cannot rule out a regression of that size.

| | Native tools | rc.7 | rc.5 |
|---|---:|---:|---:|
| Passed (full answer) | 20 of 20 | 15 of 20 | 14 of 20 |
| Used TokenSave | n/a | 20 of 20 | 20 of 20 |
| Estimated cost, all trials | $1.764 | $1.122 | $0.931 |
| Cost per pass | $0.088 | $0.075 | $0.067 |
| Median input tokens | 270,302 | 95,757.5 | 85,964 |
| Input tokens of the first call | 6,729 to 6,732 | 9,608 to 9,611 | 10,643 to 10,645 |

| Comparison | Cost ratio (95% interval) | Agent time, both passed | Fisher p | McNemar p |
|---|---:|---:|---:|---:|
| **rc.7 / rc.5 (deciding measure)** | **1.16 (0.98 to 1.38)** | 1.19 (0.74 to 1.91) | 1.000 | 1.000 |
| rc.7 / native | 0.60 (0.49 to 0.72) | 0.75 (0.62 to 0.92) | 0.047 | 0.062 |
| rc.5 / native | 0.51 (0.45 to 0.59) | 0.66 (0.52 to 0.84) | 0.020 | 0.031 |

- **Both releases cost less than native tools but passed less often.** Native tools gave the full
  answer in every trial.
- **rc.7 starts about 1,030 tokens smaller,** because its rules and tool descriptions are shorter.
  No saving over the whole session is shown.

## Why the releases passed less often

9 of the 11 failed answers miss exactly one caller, `helix-stdx/src/path.rs::expand`: 3 with rc.7
and 6 with rc.5. Asked directly and without a model, `tokensave_callers` in both releases links that
call to a test function with the same name, `tests::expand_tilde`, and marks it as confirmed. For
the real function it lists `expand` only as an uncertain call site.

This is the bug that tokensave-core#113 fixed on 2026-12-20. The fix is in `tokensave-core` 0.1.11,
and rc.7 uses 0.1.9. rc.6 with a backport of the fix lists `expand` as a confirmed caller, and it
passed 19 of 20 in the [run of 2026-12-21](../2026-12-21-helix-home-path-callers-isolated-20). That
run also differs in other ways, so the two are not compared statistically.

## Limits

- One task and one model do not judge a whole release.
- The releases differ in engine, rules and tool descriptions. A difference could not be traced to
  one of them.
- The p-values are not corrected for the number of comparisons.
- **Times are less reliable than usual.** Another program compiled code on the same machine during
  much of the run. It ran in 81 of 144 load samples, one every 20 seconds. The cost depends on tokens, not on speed.
- Costs are Claude Code's estimates. The provider's prompt cache was warm at the start of every
  trial.

## Calibration

`calibration.jsonl` has 2 repetitions per arm, run before the main run to check the setup. Native
passed 2 of 2, rc.7 1 of 2 and rc.5 1 of 2. Nothing changed between the two runs, and they are not
pooled.

## Setup

- **Runner:** `274035c4` is the start of the binary's SHA-256, built from the code of #84, debug
  build. `build` in the records describes the runner
- **Releases:** the published Linux x86-64 archives, checked against their published SHA-256.
  Program SHA-256:
  - rc.7 `3aaf809ba54a9be0c591bd196500d8dd98f56d829e27c8d51770e7edf4b2267e`
  - rc.5 `5b2dc646198d60e4c15adef3ca45cbf2e61b4ef58eb37aef4b59cf1fde4faefa`
- **Why not rc.6:** it has the same `tokensave-core` and `tokensave-mcp` versions as rc.7, and gives
  Claude Code the same rules and tool descriptions
- **Claude Code** 2.1.354, seed 948, 30 turns, isolated home, token login
- **Charged against the limits,** including the preflights: $4.12 of $13.42, and $0.53 of $1.54 for
  the calibration

```sh
tokensave-bench agent run --task helix-home-path-callers --repetitions 20 \
  --trial-budget-cents 22 --total-budget-cents 1342 --tokensave <rc.7> \
  --previous-tokensave <rc.5> --expect-claude-version 2.1.354 --out trials.jsonl
```

## Trials

| Repetition | Arm | Outcome | Wall time | Estimated cost | Total input tokens | Turns | Native retrieval calls | TokenSave calls | Index preparation |
|---:|---|---|---:|---:|---:|---:|---:|---:|---:|
| 19 | Native | `pass` | 38.4 s | $0.085 | 265,327 | 14 | 13 | 0 | n/a |
| 19 | rc.7 | `pass` | 18.8 s | $0.050 | 89,487 | 6 | 0 | 4 | 5.3 s |
| 19 | rc.5 | `pass` | 45.5 s | $0.068 | 185,445 | 11 | 8 | 2 | 4.8 s |
| 17 | rc.7 | `wrong_answer` | 27.0 s | $0.053 | 85,350 | 6 | 1 | 4 | 5.2 s |
| 17 | rc.5 | `wrong_answer` | 19.4 s | $0.034 | 40,652 | 3 | 0 | 2 | 11.4 s |
| 17 | Native | `pass` | 44.9 s | $0.097 | 308,461 | 15 | 14 | 0 | n/a |
| 0 | rc.5 | `pass` | 34.8 s | $0.054 | 111,721 | 7 | 0 | 5 | 8.4 s |
| 0 | Native | `pass` | 41.7 s | $0.089 | 297,266 | 16 | 15 | 0 | n/a |
| 0 | rc.7 | `pass` | 26.5 s | $0.048 | 83,646 | 8 | 0 | 6 | 5.0 s |
| 14 | Native | `pass` | 32.2 s | $0.074 | 194,853 | 11 | 10 | 0 | n/a |
| 14 | rc.7 | `wrong_answer` | 11.1 s | $0.022 | 35,717 | 4 | 0 | 3 | 7.9 s |
| 14 | rc.5 | `pass` | 19.8 s | $0.036 | 58,341 | 4 | 1 | 2 | 5.8 s |
| 6 | rc.7 | `pass` | 20.7 s | $0.033 | 73,316 | 6 | 0 | 5 | 7.0 s |
| 6 | rc.5 | `wrong_answer` | 11.4 s | $0.023 | 38,276 | 3 | 0 | 2 | 7.4 s |
| 6 | Native | `pass` | 36.5 s | $0.075 | 220,456 | 13 | 12 | 0 | n/a |
| 11 | rc.5 | `pass` | 17.8 s | $0.040 | 73,352 | 9 | 1 | 6 | 4.6 s |
| 11 | Native | `pass` | 45.8 s | $0.099 | 367,300 | 19 | 18 | 0 | n/a |
| 11 | rc.7 | `wrong_answer` | 17.8 s | $0.030 | 36,543 | 3 | 0 | 2 | 3.7 s |
| 8 | Native | `pass` | 38.2 s | $0.084 | 272,436 | 15 | 14 | 0 | n/a |
| 8 | rc.7 | `pass` | 38.7 s | $0.072 | 151,747 | 9 | 0 | 7 | 8.6 s |
| 8 | rc.5 | `pass` | 27.5 s | $0.058 | 146,038 | 15 | 0 | 14 | 7.3 s |
| 1 | rc.7 | `pass` | 27.4 s | $0.041 | 48,990 | 4 | 0 | 2 | 5.1 s |
| 1 | rc.5 | `pass` | 27.9 s | $0.052 | 88,226 | 5 | 0 | 4 | 4.7 s |
| 1 | Native | `pass` | 51.8 s | $0.097 | 259,442 | 14 | 13 | 0 | n/a |
| 7 | rc.5 | `wrong_answer` | 29.0 s | $0.045 | 80,992 | 6 | 0 | 5 | 4.5 s |
| 7 | Native | `pass` | 43.0 s | $0.089 | 282,222 | 15 | 14 | 0 | n/a |
| 7 | rc.7 | `pass` | 25.3 s | $0.050 | 70,543 | 5 | 0 | 3 | 8.0 s |
| 15 | Native | `pass` | 44.5 s | $0.093 | 299,389 | 16 | 15 | 0 | n/a |
| 15 | rc.7 | `pass` | 28.9 s | $0.053 | 102,967 | 8 | 0 | 6 | 5.4 s |
| 15 | rc.5 | `pass` | 24.6 s | $0.045 | 98,508 | 9 | 0 | 8 | 4.3 s |
| 5 | rc.7 | `pass` | 52.8 s | $0.087 | 179,431 | 11 | 2 | 7 | 3.8 s |
| 5 | rc.5 | `pass` | 26.4 s | $0.047 | 101,516 | 7 | 0 | 6 | 10.4 s |
| 5 | Native | `pass` | 41.0 s | $0.086 | 267,514 | 14 | 13 | 0 | n/a |
| 2 | rc.5 | `pass` | 62.8 s | $0.078 | 142,937 | 9 | 4 | 4 | 4.6 s |
| 2 | Native | `pass` | 36.9 s | $0.077 | 242,093 | 14 | 13 | 0 | n/a |
| 2 | rc.7 | `pass` | 35.4 s | $0.079 | 172,125 | 12 | 0 | 10 | 3.6 s |
| 18 | Native | `pass` | 39.1 s | $0.078 | 217,987 | 13 | 12 | 0 | n/a |
| 18 | rc.7 | `pass` | 28.0 s | $0.064 | 131,332 | 14 | 0 | 12 | 7.2 s |
| 18 | rc.5 | `pass` | 23.2 s | $0.051 | 94,301 | 6 | 0 | 4 | 5.0 s |
| 13 | rc.7 | `wrong_answer` | 31.7 s | $0.060 | 129,590 | 13 | 0 | 11 | 3.8 s |
| 13 | rc.5 | `pass` | 45.6 s | $0.055 | 86,206 | 6 | 2 | 3 | 4.5 s |
| 13 | Native | `pass` | 47.8 s | $0.110 | 330,943 | 20 | 19 | 0 | n/a |
| 16 | rc.5 | `pass` | 21.5 s | $0.051 | 94,074 | 6 | 0 | 4 | 4.4 s |
| 16 | Native | `pass` | 53.9 s | $0.120 | 400,517 | 18 | 17 | 0 | n/a |
| 16 | rc.7 | `pass` | 44.7 s | $0.064 | 102,028 | 7 | 0 | 5 | 8.0 s |
| 9 | Native | `pass` | 34.0 s | $0.076 | 223,316 | 13 | 12 | 0 | n/a |
| 9 | rc.7 | `wrong_answer` | 14.5 s | $0.034 | 76,070 | 6 | 0 | 3 | 5.2 s |
| 9 | rc.5 | `pass` | 17.4 s | $0.043 | 74,307 | 5 | 1 | 3 | 8.9 s |
| 10 | rc.7 | `pass` | 31.7 s | $0.064 | 123,365 | 13 | 0 | 10 | 3.5 s |
| 10 | rc.5 | `wrong_answer` | 18.5 s | $0.037 | 44,177 | 3 | 0 | 2 | 4.6 s |
| 10 | Native | `pass` | 48.0 s | $0.081 | 272,737 | 19 | 18 | 0 | n/a |
| 4 | rc.5 | `wrong_answer` | 20.6 s | $0.035 | 85,722 | 6 | 3 | 2 | 5.6 s |
| 4 | Native | `pass` | 44.0 s | $0.099 | 325,889 | 16 | 15 | 0 | n/a |
| 4 | rc.7 | `pass` | 23.6 s | $0.039 | 79,588 | 6 | 0 | 4 | 14.1 s |
| 12 | Native | `pass` | 42.1 s | $0.084 | 268,168 | 15 | 14 | 0 | n/a |
| 12 | rc.7 | `pass` | 74.0 s | $0.119 | 318,871 | 16 | 1 | 13 | 17.4 s |
| 12 | rc.5 | `pass` | 19.0 s | $0.046 | 65,939 | 5 | 1 | 3 | 20.9 s |
| 3 | rc.7 | `pass` | 26.4 s | $0.059 | 126,053 | 14 | 0 | 12 | 15.3 s |
| 3 | rc.5 | `wrong_answer` | 16.3 s | $0.033 | 57,724 | 4 | 1 | 2 | 9.1 s |
| 3 | Native | `pass` | 31.2 s | $0.070 | 222,174 | 13 | 12 | 0 | n/a |

Rows follow run order. Total input tokens include cache reads and cache writes.
