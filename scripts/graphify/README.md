# TokenSave and Graphify

`tokensave-bench` has two commands that run TokenSave next to a prepared
[Graphify](https://github.com/Graphify-Labs/graphify) installation. They use
synthetic repositories in a disposable directory with their own home. They install
nothing, call no model and register no hooks.

## Setup

```sh
git clone https://github.com/Graphify-Labs/graphify.git target/graphify
git -C target/graphify checkout --detach 0a8cd4e1e342235fe53e881fb5d591bf0460071f
python3 -m venv target/graphify-venv
target/graphify-venv/bin/pip install --editable target/graphify
```

`build.json` describes the TokenSave CLI with `build_features`, `db_backend`,
`extraction_mode`, `lock_sha256` and `rustc`. Both reports must have a new path.

## Export compatibility

```sh
cargo run --release --locked --bin tokensave-bench -- graphify-compat \
  --external-bin /path/to/tokensave --build-metadata build.json \
  --graphify-python target/graphify-venv/bin/python \
  --graphify-source target/graphify --output target/graphify-compat.json
```

The command requires the exact Graphify commit without tracked changes, imported
from that checkout. It records the installed dependency versions, because
Graphify's own ranges do not pin them. It then checks that:

- `graphify-export` meets the producer contract, with source locations, valid
  endpoints and provenance, and without source text.
- Graphify's validator, NetworkX, `explain`, `query`, `path` and HTML export
  accept the file.
- Repeated exports (`--runs`, 5 by default) are byte-identical.
- An existing output, an exceeded budget and a stale index are refused.
- A sync replaces the export, and two worktrees with conflicting uncommitted
  changes stay separate.

Each step has 60 seconds and 1 MiB of output per stream. The HTML page is not
opened. The snapshot hash is specific to the temporary directory.

## Coexistence

```sh
cargo run --release --locked --bin tokensave-bench -- graphify-coexistence \
  --external-bin /path/to/tokensave --build-metadata build.json \
  --graphify target/graphify-venv/bin/graphify \
  --output target/graphify-coexistence.json
```

It indexes one repository with both tools and records wall time, CPU time and peak
RSS for each step, including edits, a file rename, a deletion and a worktree.
`--benchmark-repo` adds a copy of the tracked `.rs` and `.py` files of a local
repository, up to 5,000 files and 64 MiB. It requires GNU `/usr/bin/time`.

## Limits

Any failed step or check exits 2 and writes no report. On Linux, a timeout or an
interruption also kills the step's process group.

The results show compatibility on small fixtures. Timings include process startup
and say nothing about retrieval quality, throughput or production readiness.
Earlier results and the evaluation are in
[`historical/graphify/`](../../historical/graphify/).
