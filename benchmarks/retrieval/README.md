# Retrieval Benchmark: Context per Question, Without vs With TokenSave

Measures how much code an agent has to read to assemble context for everyday
codebase questions using [`../queries/default.toml`](../queries/default.toml).

- **Without TokenSave:** full contents of every file referenced by the context.
- **With TokenSave:** the context payload returned by `tokensave_context` (`max_nodes=20`).

## Historical Baseline (December 6, 2026 — TokenSave 7.19.1)

The immutable December 6, 2026 baseline measured on TokenSave `7.19.1` (CLI
architecture, prior to the 8.0.0 `tokensave-core` / `tokensave-mcp` split) is
preserved unmodified in
[`../../historical/retrieval/2026-12-06-tokensave-7.19.1/`](../../historical/retrieval/2026-12-06-tokensave-7.19.1/).
Do **not** present those historical numbers as measurements of the 8.0.0
architecture; use them as the regression baseline via `tokensave-bench compare`.

## Reproduce

### Option 1: Standalone Rust runner (`tokensave-bench`, native or external CLI)

```bash
# Native (tokensave-core directly, in-process)
tokensave-bench retrieval \
  --project /path/to/repo \
  --name ripgrep \
  --runs 5 \
  --out-json target/retrieval-ripgrep.json \
  --out-md target/retrieval-ripgrep.md \
  --website-out target/website-ripgrep.json

# External production CLI (or TOKENSAVE_BIN)
tokensave-bench retrieval \
  --project /path/to/repo \
  --name ripgrep \
  --runs 5 \
  --external-bin "$(which tokensave)" \
  --out-json target/retrieval-ripgrep-cli.json

# Compare against the December 6, 2026 7.19.1 baseline
tokensave-bench compare \
  --baseline historical/retrieval/2026-12-06-tokensave-7.19.1/summary.json \
  --candidate target/retrieval-ripgrep.json \
  --repo ripgrep
```

### Option 2: All four pinned repositories

```bash
# Works with either `target/release/tokensave-bench` or production `tokensave`
./target/release/tokensave-bench retrieval-repos \
  --external-bin target/release/tokensave-bench --runs 5 \
  --work /tmp/retrieval-work --output /tmp/retrieval-results
python3 benchmarks/retrieval/summarize.py /tmp/retrieval-results --website-out /tmp/retrieval-website.json
```

## Methodological Notes & Fixes

- Pinned commit SHAs are verified on every run (`HEAD == expected_commit`).
- Every run gets a fresh isolated `HOME`, `USERPROFILE`, `XDG_*`, and offline
  `.tokensave/config.toml` with `upload_enabled = false`, telemetry off, and
  update checks disabled.
- Reports both unweighted `mean_savings_pct` and `weighted_savings_pct`, plus
  `empty_queries_median` and `nodes_returned_median` so recall regressions
  cannot hide behind higher token savings.
- Flags non-deterministic token totals across independent index builds.
