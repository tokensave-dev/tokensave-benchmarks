# MCP probe matrix

`tokensave-bench mcp-probe` indexes pinned repositories in disposable clones,
starts `tokensave serve` over stdio, and calls the read-only tools with five
queries each. The log and the rendered matrix show errors, timeouts, empty
results and slow calls per tool and repository.

## Layout

| File | Purpose |
| --- | --- |
| `repos.toml` | Local clones, pinned commits and the probe sets that apply |
| `probes.json` | Probe inputs per language, compiled into the runner |
| `build_matrix.py` | Renders recorded logs as a Markdown table |

## Quick run

Fetch the tag named in `repos.toml` for the repository you want to probe. The
runner clones from the local repository, so the commit must be reachable from a
branch or tag there. Fetching the bare SHA is not enough.

```sh
git init target/probe-repos/scipy
git -C target/probe-repos/scipy fetch --depth 1 https://github.com/scipy/scipy.git \
  tag v1.16.0

cargo run --locked --bin tokensave-bench -- mcp-probe \
  --external-bin /path/to/tokensave --config scripts/mcp_probe/repos.toml \
  --repos scipy --output target/mcp-probe \
  --features full --db-backend patched --extraction-mode subprocess \
  --lockfile /path/to/the/binary/Cargo.lock --rustc-version 1.100.1

python3 scripts/mcp_probe/build_matrix.py --log target/mcp-probe/probes.tsv
```

The build options describe the external binary and are recorded in
`manifest.json`. The output directory also receives one `<repo>.stderr` per
repository and `probes.tsv`, with the columns `repo`, `tool`, `query_json`,
`status` and `detail`. The status is `OK`, `EMPTY`, `ERROR`, `TIMEOUT`, `BAD` or
`SLOW`. Tool errors are results and leave the exit code at 0. A repository that
cannot be cloned, indexed or started exits 1.

## Timeouts

A timed-out call closes its server, and the next call starts a new one. Pass
`--fresh-per-tool` to give every tool its own server and skip a tool's
remaining queries after a timeout. Merge that log over the first one with
`build_matrix.py --isolated`. `--tools` limits a run to the named tools.

## Adding a repository or language

Append a `[[repos]]` entry with an exact `rev`. For a new language, add an
object to `probes.json` that maps each tool to five argument objects, then list
its key in `languages`. Placeholders such as `__discovered_ids_0__` are replaced
with node IDs, qualified names, names and files found in the index.
