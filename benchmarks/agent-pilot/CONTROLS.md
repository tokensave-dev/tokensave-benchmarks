# Agent pilot controls

What the agent pilot keeps the same between the arms, how that is checked, and what it cannot
control. Audited on 2026-12-23 against the runner and all 34 record files published by then.
[`ISOLATION.md`](ISOLATION.md) adds the audit of 2026-12-24: what agents could reach outside their
trial, and which runs that affects.

The test `published_records_follow_the_controls` repeats the checks marked **test** on every
published record file, so it also covers later runs.

## Controlled

| Control | How | Evidence |
|---|---|---|
| Model | The runner passes a pinned model ID and stops if a session reports another | **test**: every trial reports the requested model |
| Claude Code version | One resolved program per run, with updates disabled | **test**: every session matches the manifest since 2026-12-21. Earlier sessions did not record it |
| Prompt | One prompt per task, identified by its SHA-256 | One prompt hash per record file |
| Repository | Every trial checks out the same snapshot commit, without upstream history or agent instructions | The runner verifies the commit |
| TokenSave only in its arms | Strict MCP configuration | **test**: no Baseline session saw a TokenSave tool, and every other session was connected |
| Built-in tools | The same list and permissions in every arm of a task | **test**, for records with `native_tools` |
| Limits | The same turn, time and cost limits in every arm | Passed from one configuration. The manifest records them |
| Fresh session | New home, configuration and checkout for each trial. No memory, instructions, skills or hooks | The preflight must report no instructions. **test**: it passed in every run |
| Reach | Since 2026-12-24, a sandbox hides everything outside the trial from the session, its TokenSave server and graded code. Each grading starts from new copies | The runner checks it before the first paid call. **Negative controls** in `leak_controls.rs` and `escape_controls.rs` |
| Order | Repetitions are shuffled with a seed, and the arms rotate | **test**: each arm takes each position equally often, or within one |
| Index | Built from nothing before every TokenSave trial, outside the agent's time | **test**: exactly the TokenSave trials have an index time |

## Overhead that is measured

- **Tool schemas and server instructions:** `tokensave_footprint` in the manifest, since
  2026-12-21.
- **Rules text:** its size and SHA-256 in the manifest.
- **What reached the model:** the input tokens of the first model call, since 2026-12-21. The
  difference between the arms is the fixed cost of TokenSave on every call.
- **Indexing:** the time of each index build. Its memory and processor use are not measured.

## Gaps fixed on 2026-12-23

- **File access:** agents could use `Read`, `Grep`, `Glob`, `Edit` and `Write` outside their
  checkout. For tasks graded with Cargo, the held-out tests were in another temporary directory
  at that time. The records hold no paths, so they cannot show whether a trial opened them. The
  prompts do not mention that directory, and both arms had the same access. Agents can now use
  these tools only in the checkout. This was checked with Claude Code 2.1.354 and a local
  stand-in for the API: reads, searches and writes outside were refused, also through a symbolic
  link, and the same calls inside worked.
  `tokensave_read` also refuses other paths. **This left a gap:** the other TokenSave tools accept
  a `graph_root` and then answer about any indexed project. The sandbox closes it since 2026-12-24
  ([`ISOLATION.md`](ISOLATION.md)). The literal mode of `tokensave_search` follows a
  symbolic link out of the project, but agents have no tool that creates one.
- **Program identity:** the manifest had only version numbers. The earlier runs all report
  TokenSave `8.0.0-rc.6`, although some used different builds. Their reports name the build.
  The manifest now has the SHA-256 of both programs.
- **Prompt cache:** the state of the provider's cache at the start of a session was not recorded.
  Each model call now has its `cache_read_tokens`.
- **Loaded skills and plugins:** sessions now list them, and the preflight fails if a skill is
  loaded. Skills were already disabled.

Runs from before and after the file access change use different permissions, so do not pool them.

## Not controlled

- **Sampling:** Claude Code offers no seed. The seed sets only the order of the trials.
  Repetitions are matched by position in time, not by the model's randomness.
- **Prompt cache:** the provider keeps it between sessions, and a trial can start with parts of
  an earlier one's prompt cached. It cannot be cleared. The rotation spreads this over the arms.
- **Warm index:** every trial starts with a new index. No run measures a reused one.
- **Service load:** agent time includes network and provider delays.
- **Home directory in the runs of 2026-12-20:** Claude Code used the operator's real home.
  Settings and memory were disabled, and the preflight reported no instructions.
- **Billed cost:** all costs are Claude Code's estimates.
