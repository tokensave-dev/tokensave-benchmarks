# Hooks of the Claude Code plugin

The Claude Code plugin in [tokensave-plugins](https://github.com/tokensave-dev/tokensave-plugins)
starts `tokensave` before every Grep, Glob, Bash and Agent call, after each prompt and at the end of each answer. This
benchmark checks what these hooks answer and how long they take. It uses no model and costs nothing.

## Results

Plugin `68d761919efe` with TokenSave 8.0.0-rc.8, 100 calls per case after 3 warm-up calls. Median
and 95th percentile in milliseconds, in an indexed project:

| Hook | Answer | Django | Tokio |
| --- | --- | ---: | ---: |
| Grep for a symbol | advice to use `tokensave_search` | 5.8 / 9.0 | 5.7 / 7.0 |
| `rg` for a symbol in Bash | advice to use `tokensave_search` | 5.9 / 9.1 | 5.8 / 7.7 |
| Glob for all source files | refused, names `tokensave_files` | 4.5 / 5.8 | 4.6 / 6.0 |
| `find` for all source files in Bash | refused, names `tokensave_files` | 4.7 / 5.9 | 4.7 / 6.3 |
| Start of an Explore agent | refused, names `tokensave_context` | 4.5 / 6.9 | 4.4 / 5.4 |
| 7 other tool calls | no answer | 4.5–5.6 / 5.7–7.6 | 4.4–5.5 / 5.7–7.5 |
| After a prompt | no answer | 11.9 / 16.9 | 16.9 / 22.4 |
| After an answer, no stored sessions | no answer | 5.6 / 9.6 | 5.5 / 6.8 |
| *Only starting `tokensave`* | | 3.8 / 6.1 | 3.8 / 5.1 |

- **Every answer was the expected one,** and no call failed. Without an index, no hook said
  anything.
- **A hook before a tool call takes about 4 to 6 ms.** Most of that is the start of the program.
- **Advice and refusals add 122 to 420 bytes** to the conversation.

### The first `Stop` hook reads all stored sessions

After each answer, the `Stop` hook reads new Claude Code sessions to count tokens. The first time it
reads every stored session. With 300 generated sessions that hold 60,000 answers (@MB@ MB) and no
earlier data:

| | Time |
| --- | ---: |
| First call, three separate histories | 7.2 s, 7.5 s and 20.8 s |
| Later calls, after one new answer (100 calls) | 15.6 ms median, 17.6 ms 95th percentile |

The plugin stops this hook after 30 seconds, so a longer history could reach the limit. What happens
then was not tested. The runner counts such a call as failed.

The time probably depends on the number of answers more than on the size: each one is stored
separately. Real sessions have fewer answers per megabyte. The files were on an SSD (ext4) but had
just been written, so they came from memory. A real first call may have to read them from the disk.

## What is checked

[`suite.json`](suite.json) has the cases. The commands come from the plugin's own `hooks.json`, and
the runner sends the event fields that the hooks use. Most expected answers are documented in the
[agent integration guide](https://github.com/tokensave-dev/tokensave-cli/blob/main/docs/guide/AGENT-INTEGRATIONS.md)
of the CLI or the wiki of `tokensave-mcp`. That a search for file names gets no advice is taken from
the source code.

- Each project is measured with an index and without one, in an isolated home directory.
- The cases run in random order, together with a plain start of the program.
- For the first `Stop` hook, the reported cost must match 60,000 answers.
- The run fails if an answer is wrong, a call fails or a limit is exceeded: 50 ms for tool calls and
  500 ms for the other hooks (both 95th percentile), and 1,600 bytes of advice. These limits were set
  after a first look at a few calls (9 to 22 ms) and before the measurement. They leave room for slower machines.
- CI checks only the answers, in Tokio. Its times are not compared, because hosted machines vary.

## Limits

- One laptop (Intel Core i5-8350U, Linux). Other programs were running: the load average was 2.6 at
  the start and at the end.
- Claude Code itself is not started, so its own time for a hook is not included.
- The sessions are generated. Real ones have larger and more varied lines.
- The plugins for other agents are not measured.

## Running it

The runner downloads the plugin and the projects at the commits in `suite.json`:

```bash
./target/release/tokensave-bench plugin-hooks \
  --external-bin tokensave --features full --db-backend patched \
  --extraction-mode subprocess --lockfile Cargo.lock --rustc-version 1.100.1 \
  --output target/plugin-hooks.json
```

`--sources DIR` uses local clones instead. With `--baseline FILE` the run also fails when an answer differs from an earlier report.
