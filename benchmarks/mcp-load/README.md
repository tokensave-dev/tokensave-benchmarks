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

| Clients | Calls per second | Round trip, ms | Handler, ms | CPU cores | Memory |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 78 | 11 / 23 / 27 | 3.3 | 1.0 | 91 MB |
| 2 | 102 | 19 / 30 / 33 | 3.0 | 1.0 | 92 MB |
| 4 | 103 | 38 / 52 / 61 | 3.0 | 1.0 | 93 MB |
| 8 | 103 | 77 / 104 / 117 | 3.0 | 1.0 | 93 MB |
| 16 | 101 | 156 / 197 / 255 | 3.0 | 1.0 | 93 MB |

**One server for each client**, like several sessions in the same project:

| Clients | Calls per second | Round trip, ms | Handler, ms | CPU cores | Memory |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 93 | 9.7 / 17 / 26 | 3.1 | 1.0 | 91 MB |
| 2 | 148 | 12 / 26 / 28 | 4.4 | 2.0 | 177 MB |
| 4 | 263 | 13 / 31 / 33 | 5.9 | 4.0 | 282 MB |
| 8 | 354 | 19 / 43 / 55 | 8.5 | 7.3 | 633 MB |
| 16 | 355 | 39 / 88 / 102 | 16 | 7.6 | 1246 MB |

- **One server does not get faster with more than two clients.** It answers about 100 calls per
  second with 2 or with 16 clients, and the other calls wait. The server's source allows four reads
  at the same time, but each call locks the project until it ends (`BranchRuntime::lease` in
  `tokensave-core` 0.1.11). So the calls run one after the other.
- **Separate servers do scale,** to about 350 calls per second with 8 clients on this processor with
  four cores and eight threads. Then all threads are busy. Each server needs about 70 to 90 MB.
- **Short calls take much longer than their handler.** Outside the handler, a call by a single client
  takes 6 to 7 ms at the median. A trace of `read`, `search`, `callers` and `context` calls shows that
  the server starts `git symbolic-ref` three times for each one (tokensave-dev/tokensave-cli#1450).

**Compare only values of the same run.** An earlier run on the same day reached about 145 calls per
second with one server and 450 with 8 servers. In between, the project was put on a branch, but in a
direct comparison that costs only about 2%. The laptop itself was probably slower. Both runs show the
same pattern.

### With the data on disk

The same measurement with the project, the index and the home directory on an SSD, in calls per
second for each round:

| Clients | One server | One server for each client |
| ---: | ---: | ---: |
| 1 | 65, 60, 34 | 53, 24, 26 |
| 2 | 75, 30, 29 | 135, 133, 66 |
| 4 | 76, 43, 43 | 241, 92, 88 |
| 8 | 78, 75, 45 | 331, 76, 72 |
| 16 | 77, 75, 45 | 341, 66, 96 |

The rounds of one setup differ by up to a factor of five, so the table above uses the run in memory,
where they differ by at most 20%. In a separate test, two servers with the same project were called in
turn. Only the one on disk had slow spells, with medians of up to 77 ms in one second, against 22 ms
in memory. Each call writes about 70 KB to disk. Which file causes the slow spells was not looked
into.

### Syncs during queries

Another process adds, moves and deletes a file, 10 times each, and runs `tokensave sync` after each
step. Meanwhile four clients query one server. On disk:

| | Round trip |
| --- | ---: |
| Without syncs (400 calls) | 66 / 255 / 277 ms |
| With syncs (2,747 calls) | 54 / 286 / 1,192 ms |

- **The answers stay correct.** 1,262 answers started with a warning that the index is being
  synced, followed by the full answer.
- **After each sync, a search found the file in its new place or not at all,** as expected, in all
  30 checks.
- **About one call in 100 waited for more than a second.** A sync takes 2.4 s.

### A client that reads late

A client sends 2,000 requests at once and reads nothing for five seconds. All answers arrive and are
correct, 32 MB in total. The server's memory stays at 61 MB, the same as with a client that reads at
once. So the server does not collect unread answers without a limit.

### Bursts of changes with the watcher

With `serve --watch`, the time until all changed files are visible, as the median and range of five
bursts. On disk:

| Change | Added | Deleted |
| --- | ---: | ---: |
| 1 file | 3.9 s (3.8 to 3.9) | 3.9 s (3.8 to 3.9) |
| 100 files | 5.1 s (3.5 to 5.5) | 5.4 s (5.2 to 5.6) |
| 1,000 files | 17.9 s (16.9 to 29.1) | 17.1 s (17.0 to 18.0) |
| 100 files in a new folder | 5.4 s (5.4 to 6.3) | 15.7 s (15.5 to 16.3) |

- **All changes became visible.** The watcher waits for two seconds without changes before it starts.
  The time ends when the index has all changed functions, and a search then confirms it. While
  waiting, no tool is called, because a call can start a sync itself.
- **With 1,000 files its event queue overflowed** in all 5 bursts. It noticed this and checked the
  whole project, so nothing was lost.
- **Deleting a new folder takes longer than deleting files in an old one.** The cause was not looked
  into.
- The server used up to 605 MB, including its worker processes.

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
- CPU time contains finished child processes, but memory does not show the short Git processes.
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
