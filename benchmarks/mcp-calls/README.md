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
| Start until `initialize` is answered | 12.5 / 13.8 | 15.9 / 19.7 |
| `tools/list` | 1.4 / 2.0 | 1.4 / 2.1 |
| First search | 9.0 / 9.5 | 12.8 / 17.2 |
| Second search | 8.7 / 9.1 | 11.8 / 16.3 |
| **Start until the first answer** | 22.9 / 24.1 | 30.6 / 38.8 |

- **The first answer comes after about 30 ms,** also for a large project.
- **The first call is about as fast as the second one.** The index was up to date, and its files were
  in memory. In a separate test the index of Django was three hours old. Then the first search took
  about 290 ms and the second one 8 ms.

### Warm calls

200 calls of each kind on Django, mixed in random order, as median / 95th / 99th percentile. The
last two columns are the median with all data in memory, and the size of one reply.

| Call | Round trip | Handler | In memory | Bytes |
| --- | ---: | ---: | ---: | ---: |
| `search` | 11.4 / 12.5 / 16.6 | 3.7 / 4.5 / 5.3 | 8.8 | 1,372 |
| `context` | 17.9 / 20.2 / 35.0 | 10.2 / 12.1 / 14.4 | 16.3 | 1,255 |
| `read`, 80 lines | 7.5 / 8.3 / 11.8 | 0.3 / 0.3 / 0.4 | 6.0 | 3,191 |
| `callers` | 11.9 / 13.2 / 16.0 | 3.3 / 3.9 / 4.5 | 10.4 | 16,913 |
| `status` | 28.2 / 32.0 / 44.5 | 22.5 / 25.7 / 37.8 | 26.5 | 2,259 |
| `hotspots` (analysis) | 137 / 148 / 152 | 129 / 139 / 144 | 133 | 2,984 |
| `search` for another word | 10.1 / 10.9 / 15.8 | 2.7 / 3.0 / 3.2 | 7.6 | 1,269 |
| ... in one other project | 15.1 / 17.4 / 20.7 | 3.0 / 3.7 / 4.5 | 13.9 | 1,506 |
| ... in two other projects | 22.5 / 25.6 / 37.7 | not reported | 21.6 | 2,603 |
| ... in its own and two others | 32.1 / 37.0 / 46.6 | not reported | 30.3 | 3,900 |

- **About 6 to 9 ms of each call in the server's own project are outside the handler.** That is most of
  the time of `read`, `search` and `callers`. The server starts `git symbolic-ref` three times for each
  call, also on a branch (tokensave-dev/tokensave-cli#1450).
- **`hotspots` takes about ten times as long as a search,** almost all of it in the handler.
- **A search in another project takes about 1.5 times as long, and one in three projects 3 times.** All
  four searches use the same word. The extra time for one other project is outside the handler. For
  several projects the server reports no handler time.
- **Tool descriptions:** `tools/list` has 12 tools in 18,859 bytes. Claude Code does not load all
  of them at the start of a session.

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
