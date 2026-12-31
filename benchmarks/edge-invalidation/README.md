# Query plans for removing stale edges

When a file changes, TokenSave removes the call edges that its resolver had written for the affected call
sites. A bad query plan makes this step hundreds of times slower. This benchmark compares ways to write
that `DELETE` and checks that each one leaves exactly the same edges.

It comes from the reviews of tokensave-dev/tokensave-core#78, tokensave-dev/tokensave-core#89 and
tokensave-dev/tokensave-core#95 (Refs #18). The production SQL, the migrations and their tests stay in Core.

## Run

From this folder, with Rust and a C compiler:

```bash
cargo run --locked --release -- --threads 1              # full run
cargo run --locked --release -- --threads 1 --quick      # a quarter of the size, 500 ms limit
cargo test --locked --release
```

- `--cap-ms` sets the time limit of one `DELETE` (10,000 ms), `--scale` the size of the graphs. Put them
  after `--quick` if you use both.
- `--threads` sets how many graphs are measured at the same time. Use 1 for times, because more threads
  share the processor.
- The report is Markdown on standard output. Exit code 2 means that a statement left different edges.
  Exit code 0 does not rule out rows that are `inconclusive`.

## Result

**The index on `(source, kind, line)` makes Core's statement fast and steady.** Every statement that
finished left the same edges as the old one. Statement and indexes are those of Core at `65d2658`:

| Graph, without `ANALYZE`, current indexes | One reference at a time | Core today | Core today, but with the indexes before v20 |
| --- | ---: | ---: | ---: |
| Many callers, 20 popular names | 2,460 ms | 273 ms | 338 ms |
| Many callers, each name used twice | 534 ms | 396 ms | 595 ms |
| One caller, 5,000 different names | 34 ms | 21 ms | **8,097 ms** |
| One caller, 10 popular names | 1,177 ms | 20 ms | **7,871 ms** |

- **After `ANALYZE`** the picture is the same: Core's statement takes 19 to 387 ms with the current indexes.
- **The versions that look up the name first depend on the data.** The one merged first (`b63e87b`) takes more than 3
  seconds if names are popular, also with the current indexes.
- **Do not remove the index.** Without it, one caller with many calls makes the statement almost 400 times slower.

Measured on one laptop (Intel Core i5-8350U, Linux 7.0, rustc 1.100.1). Times above 250 ms are single
runs. `Cargo.lock` has the SHA-256 `21e19fc8479b17aae58c4ecb9cdc7f8f4f5e120f6b0cf86d48c2593a451a36a9`. Compare the columns, not the times with
other machines. [The full report](results/2026-12-24.md) has a time limit of 10 seconds. In an
[earlier run with 2 seconds](results/2026-12-24-cap-2s.md), the old statement did not finish in 6 of the 16
rows, so those rows could not be checked. That is why the limit was raised. The second graph was
faster in that run (257 instead of 396 ms for Core today). The load of the computer was not recorded.

## What it measures

- **Graphs:** many callers with 20 popular names, many callers with each name used twice, one caller with
  5,000 calls to different names, and the same caller with 10 popular names.
- **Statements:** seven earlier or alternative ones, and the one in Core today.
- **Indexes:** those before and after schema version 20, which replaced `(source, kind)` by
  `(source, kind, line)`. Both are measured with and without `ANALYZE`. For migrated databases and
  databases without `idx_edges_unique`, only the plans are shown.
- **Correct result:** the IDs of all remaining edges must equal those after the old statement, which removes
  one reference at a time. If that one runs into the time limit, the row says `inconclusive`.
- **Time limit:** a slower statement is stopped and shown as `> 10000 ms ⏱`, never as a time.
- **Repetitions:** the median of three runs, or one run if it takes more than 250 ms.

## Why it is a separate program

It calls SQLite directly, to stop slow statements and to copy databases in memory. The other
[database benchmarks](../../benches/db_workloads) use the engine and measure what it really runs. Here, old
statements and old indexes are compared, which the engine no longer has.

`libsql-ffi` is pinned to 0.10.0, the version in Core. It builds SQLite 3.47.0 with `ENABLE_STAT4`, which
changes plans after `ANALYZE`. The patched and the published libSQL use the same SQLite.

## When Core changes

The statement and the indexes are copies from the Core commit in `CORE_COMMIT`. If
`RESOLVED_EDGES_FOR_KEYS` in `src/db/queries/edges.rs` or an index on `edges` changes there, update
`Variant::Core`, `IndexState` and `CORE_COMMIT` in [`src/main.rs`](src/main.rs).

## Limits

- Only SQLite is measured, without the engine around it. The statement for one reference at a time runs in
  one transaction here, so its real cost is higher.
- The tables are reduced: no triggers, no foreign keys, and SQLite's default cache. In Core, a trigger runs
  another `DELETE` for every removed call edge. So real times are higher than these.
- The indexes "before v20" include the later index for direct edges, which Core's statement needs.
- The graphs are generated. No edge in them is both direct and resolved, so the statement of Core that
  handles those edges is not measured.
