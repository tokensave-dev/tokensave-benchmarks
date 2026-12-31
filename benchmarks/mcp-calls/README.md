# MCP startup and single calls

How long does it take until a new TokenSave server gives its first answer, and how long does each
kind of call take after that? One client sends real tool calls and checks every answer. The
benchmark uses no model and costs nothing. For many clients at the same time, see
[MCP servers under load](../mcp-load/).

## Results

TokenSave 8.0.0-rc.8. **Every answer had the expected names and stayed
the same,** and no call failed. All times are in milliseconds.

### Startup

30 new servers for each project, as median / 95th percentile. The small project has one file, and the
large one is Django with 3,531 files.

| | Small | Large |
| --- | ---: | ---: |
| Start until `initialize` is answered | 12.5 / 14.1 | 16.0 / 18.3 |
| `tools/list` | 1.4 / 1.9 | 1.5 / 2.0 |
| First search | 8.9 / 14.6 | 12.7 / 16.0 |
| Second search | 8.8 / 9.7 | 11.8 / 14.1 |
| **Start until the first answer** | 22.9 / 28.4 | 30.3 / 34.6 |

- **With an up-to-date index, the first answer comes after about 30 ms,** also for a large project.
  An older index takes longer, see below.
- **The first call is about as fast as the second one.**

### Warm calls

200 calls of each kind on Django, mixed in random order, as median / 95th / 99th percentile. The
last two columns are the median of a separate run with all data on a memory disk, and the size of one
reply.

| Call | Round trip | Handler | Memory disk | Bytes |
| --- | ---: | ---: | ---: | ---: |
| `search` | 11.5 / 15.6 / 21.1 | 3.7 / 5.1 / 5.5 | 8.8 | 1,372 |
| `context` | 17.9 / 22.9 / 35.3 | 10.2 / 13.6 / 16.3 | 16.3 | 1,255 |
| `read`, 80 lines | 7.5 / 8.1 / 23.4 | 0.3 / 0.4 / 1.1 | 6.0 | 3,191 |
| `callers` | 11.8 / 15.1 / 20.3 | 3.3 / 4.5 / 6.2 | 10.5 | 16,913 |
| `status` | 28.1 / 32.5 / 37.3 | 22.4 / 26.6 / 30.1 | 26.6 | 2,259 |
| `hotspots` (analysis) | 137 / 150 / 162 | 129 / 140 / 150 | 134 | 2,984 |
| `search` for another word | 10.2 / 11.3 / 22.4 | 2.7 / 3.0 / 5.5 | 7.6 | 1,269 |
| ... in one other project | 14.9 / 18.5 / 20.8 | 3.0 / 3.9 / 4.9 | 13.8 | 1,506 |
| ... in two other projects | 22.1 / 26.6 / 29.8 | not reported | 21.7 | 2,603 |
| ... in its own and two others | 32.0 / 36.1 / 44.4 | not reported | 30.2 | 3,900 |

- **About 6 to 9 ms of each call in the server's own project are outside the handler.** That is most of
  the time of `read`, `search` and `callers`. For `read`, `search`, `callers` and `context`, a trace
  showed that the server starts `git symbolic-ref` three times for each call, also on a branch
  (tokensave-dev/tokensave-cli#1450).
- **`hotspots` takes about 12 times as long as a search,** almost all of it in the handler.
- **A search in another project takes about 1.5 times as long, and one in three projects 3 times.** All
  four searches use the same word, but the projects differ in size. The extra time for one other
  project is outside the handler. For several projects the server reports no handler time.
- **Single calls can take much longer.** In each run, one or two of 2,000 calls took 0.2 to 0.4
  seconds. That would fit the server's regular check for changed files, but it was not looked into.
- **Tool descriptions:** `tools/list` has 12 tools in 18,859 bytes.

## What is checked

[`suite.json`](suite.json) has the projects and the calls.

- Each answer must have known names or numbers, and must be the same as the first answer to that call.
  Only `status` may change, because its counts have no fixed order. This does not prove that an answer
  is complete.
- A search in several projects must have an answer from each of them.
- A wrong answer or a failed call is a problem. It is never a timing sample, and it fails the run.
- The handler time is what the server reports. The rest of the round trip is everything else,
  including the pipes and the runner.
- Small and large projects start in random order.
- CI runs a short version and checks only the answers.

## Limits

- One laptop (Intel Core i5-8350U, Linux) in normal use. Windows and macOS are not measured.
- **The index was up to date.** With a Django index that was three hours old, a first search took about
  290 ms and the second one 8 ms. That was a single test by hand, and its data is not published.
- A start right after a restart of the computer is not measured. It would read the files from disk.
- One question for each kind of call. Other questions can take longer.
- Sizes are bytes and not tokens. Some answers have full paths, so their size depends on the folder.

## Running it

```bash
./target/release/tokensave-bench mcp-calls \
  --external-bin tokensave --features full --db-backend patched \
  --extraction-mode subprocess --lockfile Cargo.lock --rustc-version 1.100.1 \
  --output target/mcp-calls.json
```

`TMPDIR` decides where the data is. The run on a memory disk used a folder in `/dev/shm`.
