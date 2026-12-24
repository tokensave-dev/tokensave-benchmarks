# Three changes, checked from start to end

Examples for [Checking the effect of a change](../../docs/VALIDATING-CHANGES.md), one each in Core,
MCP and the CLI (Refs #47). The expected effects were [posted before the
measurement](https://github.com/tokensave-dev/tokensave-benchmarks/issues/47#issuecomment-8021721431).

| Change | Expected | Result |
| --- | --- | --- |
| **Core** tokensave-dev/tokensave-core#113 | `expand_tilde` in Helix has 6 of 7 callers before and 7 of 7 after | **Confirmed** in 5 of 5 rounds each. Index time within the limit of 10% |
| **MCP** tokensave-dev/tokensave-mcp#63 | A filtered answer at least 80% smaller | **Confirmed:** 93% smaller, and faster |
| **CLI** tokensave-dev/tokensave-cli#1485 | Every tool name in the rules can be called as written | **Partly:** 2 of 7 names are complete, a sentence covers the rest. More use by agents was not shown |

## Core: a call linked to the wrong function

Helix has a function `expand_tilde` and a test with the same name. Before the change, the call in
`expand` was linked to the test.

**Check:** [`core-helix.json`](core-helix.json) with `corpus`. The commits are `2dc21f8` and
`5416323`, both with MCP `4e509ad`.

| Five rounds each | Before | After |
| --- | ---: | ---: |
| Rounds with all seven callers confirmed | 0 | 5 |
| Correct links, of 3 checked | 0 | 3 |
| Index time, median (range) | 3.88 s (3.81–4.00) | 4.00 s (3.86–7.93) |

- **Index time:** within the limit of 10%. The new build was slower in 8 of 10 pairs of rounds, most
  of them on a disturbed machine, so a small slowdown is not ruled out.
- **Two series:** other commands ran on the machine during the first one. Its medians are 4.04 s and
  4.39 s (+9%), and its answers are the same. It is in the results as `core-disturbed-*`. The repeat
  was decided after looking at it, because of the disturbance, and the table shows the repeat. Two
  "after" rounds of the repeat were disturbed too (4.62 s and 7.93 s).
- **Other checks:** the [Rust corpus](../rust/README.md) on Tokio and the Rust library, one run for
  each build, gives the same answers. Many of them are wrong in both, so this shows only that
  nothing changed.
- **The check needed two corrections before the first round.** The answer also lists calls that it
  cannot confirm, marked with `reference_only`. A check for the names alone passed with both builds.
  So try a new check with both builds first: it must fail with the old one.

## MCP: a filter that shrinks the answer

`tokensave_callees` for `makeNext` in Kafka found 12 callers in different files. The change makes
`path_include` select the caller by its file.

**Check:** [`mcp-kafka.json`](mcp-kafka.json) with `corpus`. The commits are `4e509ad` and
`8666ba0`, both with Core `5416323`.

| Five rounds with 20 calls each | Before | After |
| --- | ---: | ---: |
| With the filter: bytes | 13,860 | 931 |
| With the filter: median time | 12.2 ms | 7.8 ms |
| Without a filter: bytes | 13,860 | 13,860 |
| Without a filter: median time | 12.9 ms | 13.0 ms |

- All answers name the expected method `allDone`, also those of the old build, which ignores the
  filter for the caller. In these reports only the size shows the change.
- **A stricter check was added after the measurement:** the filtered answer must not contain another
  caller. In one more run for each build it fails before the change and passes after it
  (`mcp-strict-*`).
- The answer without a filter is identical in both builds, which was compared once by hand.
- The times are medians of the five round medians. With the filter, the ranges do not overlap (12.0
  to 12.4 ms and 7.7 to 8.2 ms).

## CLI: rules that name the tools

`tokensave install --agent claude` writes rules for Claude Code. They named tools as
`tokensave_search`, but Claude Code knows them as `mcp__tokensave__tokensave_search`.

**Check without a model:** the rules that the releases rc.7 and rc.8 install. Only this change
touched them in between, so no separate builds were needed.

| | Before (rc.7) | After (rc.8) |
| --- | ---: | ---: |
| Different tool names | 8 | 7 |
| Complete names | 0 | 2 |
| Bytes | 1,514 | 1,494 |

The other five names follow a sentence that says to add the prefix. The expectation was stricter
than what the change does.

To count the names again, with each release:

```bash
HOME=$(mktemp -d) && export HOME && cd "$HOME"
TOKENSAVE_TELEMETRY=off TOKENSAVE_UPDATE_CHECK=off /path/to/tokensave install --agent claude
wc -c < .claude/rules/tokensave.md
grep -oE '[A-Za-z_]*tokensave_[a-z_]+' .claude/rules/tokensave.md | sort | uniq -c
```

**Check with a model:** an [earlier live
comparison](../agent-pilot/results/2026-12-20-rules-comparison/README.md) with one model, one task
and five trials for each text. Agents used TokenSave in 4 of 5 trials with the old rules and in 5 of
5 with the new ones, which missed the target set before the run. Searches and file reads without
TokenSave went up from 40 to 61. No trial used a short name. So the change is a correction, and more
use is not shown. The comparison used a slightly earlier wording of the new rules and passed them in
the system prompt.

## Limits

- For the CLI, no commits were built and there is no report. The releases stand for before and
  after.
- One laptop (Intel Core i5-8350U, Linux), with one repository for each change.
- The pull requests had reported the effects of the Core and MCP changes before, so these were easy
  to predict.
- The builds use the benchmark runner as the TokenSave binary, with extraction in the same process.

## Builds

| File | SHA-256 starts with | Core | MCP | Reports |
| --- | --- | --- | --- | --- |
| Before the Core change | `3df6da97` | `2dc21f87f4a235e4adc5bb2473eb696a5e8e5b8d` | `4e509adefe6ffe4dad45d9cb108a1a219ae3e6a3` | `core-*before*` |
| After it, and before the MCP change | `0b04b9b5` | `541632341f10b11416fefc2fe32556aab1f0eae7` | `4e509adefe6ffe4dad45d9cb108a1a219ae3e6a3` | `core-*after*`, `mcp-before-*`, `mcp-strict-before` |
| After both | `440e8c6b` | `541632341f10b11416fefc2fe32556aab1f0eae7` | `8666ba0ce98fe4ee08d5dbdbf7e415696216f04a` | `mcp-after-*`, `mcp-strict-after` |

All were built with `--patched`, all features, extraction in the same process and Rust 1.100.1.

[`results/2026-12-24/`](results/2026-12-24/) has all 36 reports.
