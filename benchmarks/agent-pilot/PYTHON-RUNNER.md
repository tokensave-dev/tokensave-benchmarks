# The former Python agent benchmark

`tokensave-bench agent` replaced `scripts/agent-bench/agent_bench.py`. The runs of November and
December 6, 2026 in [`historical/agent-bench/`](../../historical/agent-bench/) used the Python
version. Its last state is at commit
[`cfbefa4`](https://github.com/tokensave-dev/tokensave-benchmarks/tree/cfbefa4332038b65a9d9663624dac9f7f5499df1/scripts/agent-bench),
with the tasks, arms, graders and instructions. To run it again:

```sh
git worktree add ../agent-bench-python cfbefa4332038b65a9d9663624dac9f7f5499df1
cd ../agent-bench-python
python3 scripts/agent-bench/agent_bench.py run --work /path/to/private/folder --plan
```

Links to `scripts/agent-bench` in the historical pages also mean that commit.

## What replaces it

| Python version | Now |
| --- | --- |
| Arms `baseline`, `tokensave` and `tokensave-guided` | the same arms in `agent run` |
| Seeded order, limits per trial and per run, isolation check before the first trial | `agent run` |
| Cost, tokens, tool calls, response sizes, repeated native calls | the trial records of `agent run` |
| Time split into startup, model, tools and end | `agent trajectories`, also for the older runs |
| Held-out test for a patch | the patch tasks of `agent run` |

The time split and the counts have a test with a fixed event stream. The expected values come from
the Python version.

## What was not ported

- **The 11 small tasks and the patch task for the Python report.** Ten of them ask questions about
  one old CLI commit and check single words in the answer. The current tasks compare complete lists
  or run tests.
- **The three Caveman arms.** The evaluation in tokensave-dev/tokensave-cli#797 is closed.
- **TokenSave's profiler data in each trial.** TokenSave calls take at most 1.5% of a trial
  ([details](TRAJECTORIES.md#where-the-time-goes)), so splitting them further says little about a
  trial. `mcp-calls`, `mcp-load` and `profile-overhead` measure the server directly.
- **Near repeats, and repeated TokenSave calls.** The records hold no arguments, so near repeats
  cannot be counted later. No published result used them.
- **`--effort` and `--keep-raw`.** No published run of `agent run` needed them. Raw traces hold
  prompts and source code.

Results of the two versions must not be compared directly. The tasks, the grading, the turn limits,
the login and the version of Claude Code differ.