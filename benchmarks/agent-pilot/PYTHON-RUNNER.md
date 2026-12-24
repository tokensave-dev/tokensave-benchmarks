# The former Python agent benchmark

`tokensave-bench agent` replaced `scripts/agent-bench/agent_bench.py`. The runs of November and
December 6, 2026 in [`historical/agent-bench/`](../../historical/agent-bench/) used the Python
version when it was still in `tokensave-cli`. Two commits hold the tasks, arms and instructions:

- [`tokensave-cli@1d190c8`](https://github.com/tokensave-dev/tokensave-cli/tree/1d190c85196a89fbab1cbdea0dd489e6371ab725/scripts/agent-bench)
  is closer to the historical runs.
- [`tokensave-benchmarks@cfbefa4`](https://github.com/tokensave-dev/tokensave-benchmarks/tree/cfbefa4332038b65a9d9663624dac9f7f5499df1/scripts/agent-bench)
  is the last version here. It has other defaults, a limit per run, a patch task, and a changed
  report. Links to `scripts/agent-bench` in the historical pages mean this folder.

The records name the commits `251a0550` and `38c867ad` as their harness, but these do not hold every
task of the runs. So the published numbers cannot be reproduced exactly. Each version's README
describes how to prepare and start a run. Runs call a paid model.

## What replaces it

| Python version | Now |
| --- | --- |
| Arms `baseline`, `tokensave` and `tokensave-guided` | the same arms in `agent run` |
| Seeded order, limits per trial and per run, isolation check before the first trial | `agent run` |
| Cost, tokens, tool calls, response sizes, repeated native calls | the trial records of `agent run` |
| Time split into startup, model, tools and end | `agent trajectories`, also for the older runs |
| Held-out test for a patch | the patch tasks of `agent run` |

`trajectories.json` also has the time after the final result. The time split and the counts have a
test with a fixed event stream. The expected values come from the Python version.

## What was not ported

- **The 11 small tasks and the patch task for the Python report.** Ten of them ask questions about
  one old CLI commit and check for expected words in the answer.
- **The three Caveman arms.** The evaluation in tokensave-dev/tokensave-cli#797 was closed as not
  planned.
- **TokenSave's profiler data in each trial.** The median share of TokenSave calls is at most 1.5% in
  every arm of the `agent run` comparisons, and 17.6% in the most extreme trial
  ([details](TRAJECTORIES.md#where-the-time-goes)). In the first historical run it was 6 to 8%.
  `mcp-calls`, `mcp-load` and `profile-overhead` measure the server directly.
- **Near repeats, and repeated TokenSave calls.** The records hold no arguments, so near repeats
  cannot be counted later. The historical reports counted them and found few.
- **Options:** `--effort`, `--keep-raw`, `--warmup`, and tasks and arms from JSON files. Raw traces
  hold prompts and source code.
- **Report fields:** the verdict on the bottleneck of each task, the calls of subagents, the summed
  wait and highest number of parallel calls, and the API time that the agent reports.
- **Reports for the old records.** The published reports remain in `historical/`.

Results of the two versions must not be compared directly. The tasks, the grading, the turn limits,
the login and the version of Claude Code differ.
