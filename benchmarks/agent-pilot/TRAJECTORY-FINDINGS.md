# What the agent pilot trajectories show

Written on 2026-12-23 from the runs published up to 2026-12-22. The figures come from
[`TRAJECTORIES.md`](TRAJECTORIES.md) and [`RESULTS.md`](RESULTS.md), which are generated from the
trial records. Later runs are not included here.

The records hold tool names, order, errors and outcomes. They hold no tool arguments, prompts
or answers. This page describes what agents did. Any reason for it would be a guess. The totals
below add up trials from different tasks to show how often something happened. They do not
compare the arms.

## Tool choices

- **The first search usually decided the rest.** In the nine main runs, 152 of 176 guided trials
  searched with TokenSave first. The other 24 started with a native tool, and only 3 of them used
  TokenSave later.
- **This depended on the task.** In the four caller searches and in `helix-field-impact`, every
  guided trial started with TokenSave. Native first searches occurred in `undecided-calls` (5 of
  16), `helix-short-hex` on Haiku (8 of 20) and `ripgrep-loop-error-impact` (11 of 20).
- **It also differed between the models.** On `helix-short-hex`, all 20 guided Sonnet trials
  started with TokenSave, against 12 of 20 on Haiku.
- **Without the rules text, agents rarely used TokenSave.** In the pilots, 3 of 23 trials with the
  tools alone called it. Those runs are small and use early versions of the setup.

Agents that used TokenSave chose to, so their pass rate against the others is not an effect of
TokenSave.

## When TokenSave replaced native searches

| Main run | Native calls, Baseline | Native calls, Guided | TokenSave calls, Guided | Cost ratio |
|---|---:|---:|---:|---:|
| Caller searches (4 runs) | 6.0 to 28.5 | 0.0 | 3.0 to 10.5 | 0.28 to 0.67 |
| `undecided-calls` | 28.0 | 15.0 | 10.5 | 0.88, no difference shown |
| `helix-field-impact` | 21.5 | 4.5 | 22.5 | 1.00, no difference shown |
| `helix-short-hex`, Haiku | 11.0 | 11.0 | 1.0 | 1.01, no difference shown |
| `helix-short-hex`, Sonnet | 7.0 | 6.0 | 3.0 | 1.10, higher |
| `ripgrep-loop-error-impact` | 17.5 | 12.0 | 7.0 | 1.06, no difference shown |

Calls are medians per trial. TokenSave was cheaper where it replaced nearly all native calls with
fewer calls of its own. In the other tasks it was used in addition to native tools, or replaced
them with about as many calls.

## Redundant searches

- **Exact repeats are rare.** 6 of 3,951 native calls in the main runs repeated an earlier one
  with no edit in between: 4 of 2,893 in Baseline and 2 of 1,058 in Guided.
- **Overlap cannot be measured.** Reading the same lines through two tools, or searching for the
  same thing in other words, needs the arguments, which are not stored.
- **Native calls after a TokenSave result** are the nearest sign of double work. There were 706
  of them in the guided arm. 28 were in the four caller searches, and 678 in the other five runs.
  Edits need a native read first, so part of these are necessary.

## Failure modes

- **TokenSave never called:** 21 of 176 guided trials in the main runs, all on Haiku. 11 of them
  passed.
- **Tool name without its prefix:** two guided pilot trials started with such a call, which always
  fails. One of them did not try TokenSave again. The rules text was corrected in
  [tokensave-cli#1485](https://github.com/tokensave-dev/tokensave-cli/pull/1485). No main run had
  such a call.
- **Incomplete caller lists:** 4 of 80 guided trials in the caller searches failed, all on
  `helix-home-path-callers` with Haiku. Three missed one of seven callers, and one added a wrong
  one. Two of the four did not read any source after `callers`. Of the 40 Haiku trials of this
  task, 9 did not, and 7 of those passed. That is too few failures to blame the missing read.
- **Failed `Grep` calls:** on Haiku, 119 of 838 Baseline `Grep` calls failed in the main runs. On
  Sonnet, none of 108 did. Both arms have such failures, which often come right after the first
  `Glob`. The reason is not recorded.
- **Failed TokenSave calls:** 18 in the main runs, every one a `tokensave_read` call. In 11 of
  them the error has the size of TokenSave's message for unknown parameters, which is 292 bytes
  plus the rejected names. In 6 of those 11 it matches the names `offset, limit` or `file_path,
  offset, limit` exactly. These are the parameters of Claude Code's own `Read` tool. All 11 came
  before the agent had loaded any tool definition with `ToolSearch`. The names are inferred from
  the size, because the records do not hold them.

## What this suggests

These are ideas to test, not measured improvements.

1. Let `tokensave_read` accept `file_path`, `offset` and `limit`, so that a call with the
   parameters of `Read` works the first time.
2. Test a change that makes Haiku start with TokenSave in tasks where it now often starts with
   `Glob`. More use alone is not a benefit: `helix-short-hex` on Sonnet used it every time and
   cost more.
3. Look at tasks with many TokenSave calls. `helix-field-impact` needed a median of 22.5, mostly
   `tokensave_read`.
