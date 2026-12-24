# Isolation of the agent pilot

What an agent, or code that it wrote, could reach outside its own trial, how that is now blocked,
and which published runs it affects (Refs #104). Audited on 2026-12-24.

**No record shows that an agent used a leak. For most runs, the records cannot rule it out
either.** Of the 52 published record files, 44 come from runs in which a leak was possible.
[`RESULTS.md`](RESULTS.md#reach-outside-the-trial) lists them all.

## Leaks found

Each one was reproduced before it was fixed, with a script in place of the agent and no model.

| What was in reach | Who could reach it | Runs | Now |
|---|---|---|---|
| Held-out tests, in a directory next to the checkout | Every arm, with `Read`, `Grep` and `Glob` | Before 2026-12-23 | Refused by Claude Code since #79, and by the sandbox |
| Task definitions with the expected answers, in a clone of this repository and in the runner itself | Every arm, with the same tools | Before 2026-12-23 | The same |
| Any TokenSave project on the machine, through the `graph_root` parameter | TokenSave arms | All of them | Refused by the sandbox |
| Result files, homes, checkouts and indexes of other sessions | Whoever could leave the checkout | As above | Refused by the sandbox |
| Path of the runner's source repository, in `.git/FETCH_HEAD` | Every arm | All | Removed. The checkout holds one commit and no reflog |
| The runner's environment with the login token, and all files of the operator | Code in a patch, while the grader runs it | All tasks that run the agent's code | Refused by the sandbox |
| Files that an earlier patch left in the grader, if Git ignores them | Code in a patch | All tasks graded with Cargo | Removed before each grading |

Not a leak:

- **History:** a trial never held the upstream fix. Its repository has one commit and borrows no
  objects from another one.
- **Pinned revisions:** none holds the names of its held-out tests or its expected answers.
- **Environment:** a session never got the operator's variables, apart from `PATH`, the Rust
  toolchain's directory, its own login and, on 2026-12-20, the real `HOME`.

`graph_root` was tested with 8.0.0-rc.5 to rc.8. Every version returned source code from another
project. An agent must know the absolute path, and nothing in a trial gives it. `tokensave_read`
refuses paths outside a project, so the held-out tests, which are not indexed, stayed out of reach
this way.

## Protection

Every session and every grader that runs an agent's code is confined with
[Landlock](https://docs.kernel.org/userspace-api/landlock.html). The kernel refuses every file
except:

- the system directories, without `/tmp`, `/home`, `/run` and `/dev/shm`,
- the session's own checkout and home,
- the Claude Code program, and the TokenSave program in the arms that have it,
- for graders, the Rust toolchain and the downloaded crates, but not Cargo's credentials.

This includes every process that a session starts, such as the TokenSave server. When a session
ends, the runner kills what is left of it.

Before any call that costs money, the runner:

1. searches the pinned revision for held-out test names and expected answers,
2. tries to read the held-out tests, the source repository, another home, its own program and its
   own environment from inside the sandbox, and stops if one of them opens.

The manifest records this as `sandbox` and `sandbox_blocks`. Without Linux 6.2 and Landlock,
`agent run` stops. `--allow-unsandboxed` runs anyway, and the manifest then says `none`.

## Negative controls

`src/agent_bench/leak_controls.rs` replaces Claude Code with a script that looks for the solution.
The controls marked "both ways" run with and without the sandbox in the same test. The script must
fail with it and succeed without it, so a control that no longer notices a leak fails too.

| Control | Shown to fail without the protection |
|---|---|
| An agent copies the solution from the held-out tests, through the whole pilot | Both ways: `check_failed` with the sandbox, `pass` without |
| A session tries ten foreign files, a directory listing, a link and a write | Both ways |
| Code in a patch reads a foreign file and the runner's environment | Both ways |
| A real TokenSave server is asked about another project | Both ways. Needs `TOKENSAVE_BIN`, runs in CI |
| A checkout holds one commit and no path of the runner | Failed before the fix |
| A revision that holds the held-out tests is refused | Failed before the fix |
| A patch leaves a file for the next grading | Failed before the fix |
| A session leaves a process running | Fails if the runner does not kill the process group |

One more test downloads every pinned revision, searches it and builds the real graders in the
sandbox. It takes too long for CI:

```sh
cargo test --lib -- --ignored pinned_tasks_hold_no_answers
```

## Published runs

**Held-out tests in reach: 18 files, no complete read found.** Claude Code returns a file with
numbered lines, so a complete read of the held-out tests has a known size. The size rule was
checked against source files that the agents did read, with Claude Code 2.1.353 and 2.1.354. No
`Read` result has that size, also not that of an earlier version of those tests. `RESULTS.md` shows
the check for 15 files. The other three belong to a removed task and were checked by hand. This
cannot find a partial read, a search or a listing.

Two more observations on the feature task `helix-short-hex`:

- **Haiku:** 29 of the 30 failed patches failed the same held-out test. An agent that had read the
  tests would probably have passed it.
- **Sonnet:** all 40 patches passed, so the outcomes say nothing about a leak.

**Expected answers in reach: 16 files with other tasks, before 2026-12-23.** The answers were in
files of the operator, not next to the checkout. There is no known size to look for.

**Only other TokenSave projects in reach: 10 files, since 2026-12-23.** The agents in the TokenSave
arms would have had to guess a path. A wrong path returns an error, and every failed TokenSave
call in these runs was to `tokensave_read`.

**No known leak: 8 files,** the instruction runs of 2026-12-24. They have no TokenSave server.

### What this means for the results

- Treat every result marked "not verified" as provisional. No measurement was changed or removed.
- **Before 2026-12-23,** both arms had the same access to files. A leak could have raised the
  passes of both.
- **`graph_root` exists only in the TokenSave arms.** If an agent used it, it helped only them.

### Runs to repeat

**None of these was started. Each one costs money.** The commands use the current release, so the
results replace the old ones and must not be pooled with them. "At most" is the limit that the
runner enforces, with the setup check. "Earlier" is the estimated cost of the published trials of
these arms.

First, the main runs with the held-out tests in reach, at most $70.20 (earlier $20.61):

| Replaces | At most | Earlier |
|---|---:|---:|
| `2026-12-20-undecided-calls-16` | $14.85 | $9.25 |
| `2026-12-22-helix-short-hex-20` | $18.45 | $6.63 |
| `2026-12-22-helix-short-hex-sonnet-20` | $36.90 | $4.73 |

```sh
tokensave-bench agent run --task undecided-calls --arms baseline,tokensave_guided \
  --repetitions 16 --total-budget-cents 1485 --tokensave /path/to/tokensave --out undecided.jsonl
tokensave-bench agent run --task helix-short-hex --arms baseline,tokensave_guided \
  --repetitions 20 --total-budget-cents 1845 --tokensave /path/to/tokensave --out hex.jsonl
tokensave-bench agent run --task helix-short-hex --arms baseline,tokensave_guided \
  --model sonnet-5-6 --repetitions 20 --trial-budget-cents 90 --total-budget-cents 3690 \
  --tokensave /path/to/tokensave --out hex-sonnet.jsonl
```

Then the latest main run of each search task, at most $83.64 (earlier $21.90):

| Replaces | At most | Earlier |
|---|---:|---:|
| `2026-12-24-release-rc8`, `source-reader-callers` | $9.02 | $4.52 |
| `2026-12-24-release-rc8`, `helix-home-path-callers` | $9.02 | $2.61 |
| `2026-12-22-helix-home-path-callers-sonnet-20` | $28.70 | $2.20 |
| `2026-12-22-helix-field-impact-20` | $18.45 | $7.19 |
| `2026-12-22-ripgrep-loop-error-impact-20` | $18.45 | $5.38 |

```sh
tokensave-bench agent run --task source-reader-callers --arms baseline,tokensave_guided \
  --repetitions 20 --total-budget-cents 902 --tokensave /path/to/tokensave --out core.jsonl
tokensave-bench agent run --task helix-home-path-callers --arms baseline,tokensave_guided \
  --repetitions 20 --total-budget-cents 902 --tokensave /path/to/tokensave --out helix.jsonl
tokensave-bench agent run --task helix-home-path-callers --arms baseline,tokensave_guided \
  --model sonnet-5-6 --repetitions 20 --trial-budget-cents 70 --total-budget-cents 2870 \
  --tokensave /path/to/tokensave --out helix-sonnet.jsonl
tokensave-bench agent run --task helix-field-impact --arms baseline,tokensave_guided \
  --repetitions 20 --trial-budget-cents 45 --total-budget-cents 1845 \
  --tokensave /path/to/tokensave --out impact.jsonl
tokensave-bench agent run --task ripgrep-loop-error-impact --arms baseline,tokensave_guided \
  --repetitions 20 --total-budget-cents 1845 --tokensave /path/to/tokensave --out loop.jsonl
```

The remaining affected runs need no repeat: calibrations and pilots support no conclusion of their
own, later runs replaced the earlier caller searches, and the skill was never opened.

## What is left

- **Names:** a process that knows a path can still see that the file exists, and command lines of
  other processes are visible. Contents and listings are not.
- **Network:** a session can open connections, because it needs the model. The agent has no tool
  that does.
- **Training data:** the repositories are public, so a model may know the fixes.
- **Same grader:** patches of one run share the build directory of the grader, and a patch could
  print text that looks like a test result. Neither gives an agent any information.
- **Claude Code in the sandbox:** it was started only with `--version`, because sessions cost
  money. If a session cannot work there, the setup check stops the run after one call.
- **Other systems:** without Landlock, only Claude Code's own rules keep an agent in its checkout.
