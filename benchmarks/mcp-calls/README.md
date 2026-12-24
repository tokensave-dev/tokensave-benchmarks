# MCP startup and single calls

How long does it take until a new TokenSave server gives its first answer, and how long does each
kind of call take after that? One client sends real tool calls and checks every answer. The
benchmark uses no model and costs nothing. For many clients at the same time, see
[MCP servers under load](../mcp-load/).

## Results

TokenSave 8.0.0-rc.8. **Every answer was correct,** and no call failed. All times are in milliseconds.

### Startup

29 new servers for each project, as median / 95th percentile. The small project has one file, and the
large one is Django with 3,531 files.

| | Small | Large |
| --- | ---: | ---: |
| Start until `initialize` is answered | 12.5 / 13.1 | 16.0 / 43.4 |
| `tools/list` | 1.4 / 1.9 | 1.4 / 2.0 |
| First search | 9.0 / 10.2 | 12.7 / 16.3 |
| Second search | 8.7 / 10.1 | 11.9 / 14.4 |
| **Start until the first answer** | 23.0 / 24.2 | 30.2 / 60.5 |

- **The first answer comes after about 30 ms,** also for a large project.
- **The first call is about as fast as the second one.** The index was up to date, and its files were in
  memory. In a separate test the index of Django was three hours old. Then the first search took about
  290 ms and the second one 8 ms.

### Warm calls

200 calls of each kind on Django, mixed in random order, as median / 95th / 99th percentile. The
last two columns are the median with all data in memory, and the size of one reply.

| Call | Round trip | Handler | In memory | Bytes |
| --- | ---: | ---: | ---: | ---: |
| `search` | 11.5 / 12.9 / 16.6 | 3.8 / 4.6 / 5.3 | 8.9 | 1,372 |
| `context` | 17.8 / 20.5 / 26.8 | 10.1 / 12.1 / 13.0 | 16.2 | 1,254 |
| `read`, 80 lines | 7.5 / 8.0 / 8.4 | 0.3 / 0.3 / 0.3 | 6.0 | 3,191 |
| `callers` | 11.9 / 13.0 / 17.0 | 3.3 / 3.7 / 4.0 | 10.4 | 16,913 |
| `status` | 28.1 / 31.2 / 37.6 | 22.4 / 25.1 / 28.2 | 26.7 | 2,259 |
| `hotspots` (analysis) | 136 / 145 / 164 | 128 / 136 / 147 | 133 | 2,984 |
| `search` in one other project | 14.5 / 16.1 / 18.3 | 2.5 / 3.2 / 3.6 | 13.7 | 1,503 |
| `search` in two other projects | 22.1 / 24.0 / 26.7 | not reported | 21.9 | 2,603 |
| `search` in its own and two others | 32.0 / 35.9 / 39.3 | not reported | 30.5 | 3,900 |

- **About 6 to 9 ms of each call on the own project are outside the handler.** That is most of the time
  of `read`, `search` and `callers`. The server starts `git symbolic-ref` three times for each call,
  also on a branch (tokensave-dev/tokensave-cli#1450).
- **`hotspots` takes about ten times as long as a search,** almost all of it in the handler.
- **Another project costs little extra, several cost more.** The searches in several projects use
  another word than the single ones, so do not compare them directly. For these the server reports no
  handler time.
- **Tool descriptions:** `tools/list` has 12 tools in 18,859 bytes. Claude Code does not load all of them
  at the start of a session.

## What is checked

[`suite.json`](suite.json) has the projects and the calls.

- Each answer must have known names, and must be the same as the first answer to that call. Only
  `status` may change, because its counts have no fixed order.
- A wrong answer or a failed call is a problem. It is never a timing sample, and it fails the run.
- The handler time is what the server reports. The rest of the round trip is everything else,
  including the pipes and the runner.
- Small and large projects start in random order.
- CI runs a short version and checks only the answers.

## Limits

- One laptop (Intel Core i5-8350U, Linux) in normal use. Windows and macOS are not measured.
- A start right after a restart of the computer is not measured. It would read the files from disk.
- One question for each kind of call. Other questions can take longer.
- Sizes are bytes and not tokens.

## Running it

```bash
./target/release/tokensave-bench mcp-calls \
  --external-bin tokensave --features full --db-backend patched \
  --extraction-mode subprocess --lockfile Cargo.lock --rustc-version 1.100.1 \
  --output target/mcp-calls.json
```

`TMPDIR` decides where the data is. The run in memory used a folder in `/dev/shm`.
