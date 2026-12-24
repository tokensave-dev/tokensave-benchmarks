# MCP servers under load

What happens when several agents use TokenSave at the same time, or while the project changes? This
benchmark sends real tool calls to the MCP server and checks every answer. It uses no model and costs
nothing.

## Results

TokenSave 8.0.0-rc.8 on Django (3,531 files), with an equal mix of `search`, `callers`, `context` and
`read` calls. **Every answer was correct in all scenarios,** and no call failed.

### Several clients

A client sends its next call as soon as it has the answer to the last one. There are 1,200 calls for
each row, in three rounds. Round trips are the median, 95th and 99th percentile. The data was in
memory, see below.

**One server for all clients**, like several subagents of one session:

| Clients | Calls per second | Round trip, ms | Handler, ms | Server CPU cores | Memory |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 133 | 6.9 / 14 / 16 | 3.2 | 0.8 | 91 MB |
| 2 | 146 | 13 / 25 / 27 | 3.1 | 0.8 | 92 MB |
| 4 | 145 | 27 / 40 / 48 | 3.1 | 0.8 | 93 MB |
| 8 | 145 | 54 / 80 / 88 | 3.1 | 0.8 | 94 MB |
| 16 | 145 | 109 / 147 / 165 | 3.2 | 0.8 | 94 MB |

**One server for each client**, like several sessions in the same project:

| Clients | Calls per second | Round trip, ms | Handler, ms | Server CPU cores | Memory |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 135 | 6.8 / 14 / 17 | 3.2 | 0.8 | 91 MB |
| 2 | 200 | 8.4 / 22 / 26 | 4.3 | 1.7 | 138 MB |
| 4 | 345 | 9.8 / 27 / 30 | 5.9 | 3.5 | 220 MB |
| 8 | 446 | 14 / 38 / 44 | 8.5 | 6.1 | 422 MB |
| 16 | 449 | 29 / 83 / 99 | 15 | 6.7 | 750 MB |

- **One server does not get faster with more clients.** It answers about 145 calls per second with 2 or
  with 16 clients, and uses less than one CPU core. The other calls wait. The server's source allows
  four reads at the same time, but that does not show in these results.
- **Separate servers do scale,** to about 450 calls per second with 8 clients on this processor with
  four cores and eight threads. Each server needs about 45 to 90 MB.
- **Short calls take much longer than their handler.** Outside the handler, a call by a single client
  takes about 3 ms at the median here, and more with the data on disk. A trace of ten `read` calls
  shows that the server starts `git symbolic-ref` three times for each one
  (tokensave-dev/tokensave-cli#1450).

### With the data on disk

The same measurement with the project, the index and the home directory on an SSD, in calls per
second for each round:

| Clients | One server | One server for each client |
| ---: | ---: | ---: |
| 1 | 112, 54, 52 | 94, 52, 40 |
| 2 | 114, 58, 39 | 184, 104, 95 |
| 4 | 112, 40, 62 | 302, 112, 67 |
| 8 | 111, 107, 37 | 419, 85, 139 |
| 16 | 109, 53, 36 | 438, 140, 138 |

The rounds differ by up to a factor of six, so the table above uses the run in memory. In a separate
test, two servers with the same project were called in turn. Only the one on disk had slow
spells, with medians of up to 77 ms in one second, against 22 ms in memory. Each call writes about
70 KB to disk. Which file causes the slow spells was not looked into.

### Syncs during queries

Another process adds, moves and deletes a file, 10 times each, and runs `tokensave sync` after each
step. Meanwhile four clients query one server. On disk:

| | Round trip |
| --- | ---: |
| Without syncs (400 calls) | 36 / 57 / 75 ms |
| With syncs (3,415 calls) | 41 / 172 / 1,144 ms |

- **The answers stay correct.** 1,604 answers started with a warning that the index is being
  synced, followed by the full answer.
- **After each sync, a search found the file in its new place or not at all,** as expected, in all
  30 checks.
- **About one call in 100 waited for more than a second.** A sync takes 2.4 s.

### A client that reads late

A client sends 200 requests at once and reads nothing for five seconds. All 200 answers arrive and
are correct. The server's memory stays at 91 MB, the same as with a client that reads at once.

### Bursts of changes with the watcher

With `serve --watch`, the time until all changed files are visible, as the median and range of five
bursts. On disk:

| Change | Added | Deleted |
| --- | ---: | ---: |
| 1 file | 4.0 s (2.1 to 4.1) | 3.8 s (3.7 to 3.8) |
| 100 files | 5.5 s (3.7 to 5.6) | 5.4 s (5.3 to 5.6) |
| 1,000 files | 19.9 s (17.6 to 31.8) | 19.3 s (19.1 to 19.6) |
| 100 files in a new folder | 5.8 s (4.1 to 8.0) | 15.7 s (5.4 to 15.8) |

- **All changes became visible.** The watcher waits for two seconds without changes before it starts.
- **With 1,000 files its event queue overflowed** in 4 of 5 bursts. It noticed this and checked the
  whole project, so nothing was lost.
- **Deleting a new folder takes longer than deleting files in an old one.** The cause was not looked
  into.
- The server used up to 530 MB, including its worker processes.

## What is checked

[`suite.json`](suite.json) has the project, the queries and the bursts.

- Each answer must be the same as without load. The only accepted difference is the warning in front
  of the full answer during a sync. The expected answers are checked for a known name, so an empty
  answer cannot pass.
- A wrong answer or a failed call is a problem. It is never a timing sample, and it fails the run.
- The handler time is what the server reports. The rest of the round trip contains the waiting time.
- Both layouts and all numbers of clients run in random order in each round. Before each one, the
  runner times a Git command, to show how fast the machine starts processes.
- CI runs a short version and checks only the answers.

## Limits

- One laptop (Intel Core i5-8350U, Linux) in its balanced power mode, and one project. Other programs
  were running: the load average was about 1 before each run. Windows and macOS are not measured.
- The clients send calls without a pause. Real agents think in between, so they wait less.
- Agents in separate Git worktrees, each with its own index, are not measured.
- Memory is the sum of all server processes and counts shared pages more than once.

## Running it

```bash
./target/release/tokensave-bench mcp-load \
  --external-bin tokensave --features full --db-backend patched \
  --extraction-mode subprocess --lockfile Cargo.lock --rustc-version 1.100.1 \
  --output target/mcp-load.json
```

`TMPDIR` decides where the data is. The run in memory used a folder in `/dev/shm`, with
`--change-rounds 1 --bursts 1`, because only its client numbers are used.
