# Historical Benchmark Archive

> [!IMPORTANT]
> Every file under `historical/` preserves **original, unmodified measurements**
> migrated from [`tokensave-dev/tokensave-cli`](https://github.com/tokensave-dev/tokensave-cli)
> at source commit `1093b61d` (`master`, pre-8.0.0 / 8.0.0-rc transition).
>
> **Do NOT edit any historical measurement file, and NEVER present historical
> results as measurements of the 8.0.0 (`tokensave-core` / `tokensave-mcp`) architecture.**

## Initial Baseline for 8.0.0 Architecture Evaluation

### Retrieval Benchmark — December 6, 2026 (TokenSave `7.19.1`)

- **Path:** [`retrieval/2026-12-06-tokensave-7.19.1/`](retrieval/2026-12-06-tokensave-7.19.1/)
- **Source commit:** `tokensave-dev/tokensave-cli@1093b61d` (originally committed in `b158dbeb` / `a807d088`)
- **Version:** TokenSave `7.19.1` (`sha256: e3b8343c1ce48755bb9fe24ee54a5bd5bd5f133a4370c7669e79d1231680f2ab`)
- **Host:** Linux `7.0.0-44-generic` `x86_64`, 8 CPUs
- **Configuration:** 5 independent index builds per repository, `cpu_usage=balanced`, `memory_usage=balanced`, `max_nodes=20`, default 10 queries (`benchmarks/queries/default.toml`)
- **Summary (verbatim from `summary.json`):**

| Repository | Ref | Commit | Tracked Files | Without TokenSave | With TokenSave | Mean Saving / Question | Median Index Time |
|---|---|---|---:|---:|---:|---:|---:|
| `tokensave` | `v7.19.1` | `52f8a3c8` | 1,356 | 621,074 | 7,727 | 96.0% | 15.2 s |
| `fastapi` | `0.165.2` | `0124309e` | 3,292 | 835,204 | 9,454 | 98.4% | 22.0 s |
| `ripgrep` | `16.0.0` | `669cb4c7` | 231 | 643,554 | 6,757 | 98.5% | 2.0 s |
| `vue-core` | `v3.5.47` | `4d464dc8` | 704 | 295,723 | 8,832 | 96.4% | 4.2 s |

Compare new 8.0.0 runs against this baseline using:

```bash
tokensave-bench compare \
  --baseline historical/retrieval/2026-12-06-tokensave-7.19.1/summary.json \
  --candidate <new-retrieval-result.json> \
  --repo <tokensave|fastapi|ripgrep|vue-core>
```

---

## Complete Historical Archive Index

| Directory | Suite | Date | TokenSave Version / Source | Notes |
|---|---|---|---|---|
| [`retrieval/2026-12-06-tokensave-7.19.1/`](retrieval/2026-12-06-tokensave-7.19.1/) | Retrieval (4 pinned repos, 5 runs each) | 2026-12-06 | `7.19.1` (`1093b61d`) | **Initial baseline for 8.0.0.** All 20 raw run JSONs + `run-info.txt` + `summary.json`. |
| [`agent-bench/`](agent-bench/) | End-to-end Claude Code agent workflow | 2026-11-10 / 2026-12-06 | `7.19.1` (`1093b61d`) | Haiku pilot + Sonnet 5.5 11-task × 5-rep run (`sonnet-2026-12-06.jsonl`). |
| [`token-savior/`](token-savior/) | TokenSave vs Token-Savior comparison | 2026-05-25 | CLI (`1093b61d`) | Historical FastAPI snapshot (`comparison-results.json`, `comparison-report.md`, `TOKENSAVE-VS-TOKENSAVIOR.md`). Subject to legacy caveats documented in `METHODOLOGY.md`. |
| [`tsbench/`](tsbench/) | `Mibayy/tsbench` 96-task agent run | 2026-05-25 | CLI (`1093b61d`) | Claude Opus 4.7 run (`184/192 = 95.8%`). |
| [`graphify/`](graphify/) | Graphify `0.9.95` / `0.9.97` evaluation | 2026-11–2026-12 | `7.16.0` (`1093b61d`) | Coexistence probe JSONs (`graphify-791-*.json`), fixture results, and evaluation report. |
| [`mcp/footprint/`](mcp/footprint/) | MCP payload footprint & cold start | 2026-11 | `7.17.0` (`cb57475c`) | Windows 11 capture (`initialize-core.json`, `initialize-full.json`, `results.json`). |
| [`mcp/startup/`](mcp/startup/) | MCP startup, idle RSS & Valgrind allocs | 2026-10–2026-11 | CLI (`bbc0920` baseline) | `startup-results.jsonl`, `startup-constrained-results.jsonl`, `startup-allocations.json`, `startup-report.md`. |
| [`profiles/`](profiles/) | CPU/RAM profiles, safeguards & profiler overhead | 2026-10–2026-11 | `7.16.0` / dev builds | `cpu-profile-results.json`, `memory-profile-results.json`, `memory-safeguards-results.json`, `profile-overhead-results/`. Note: CPU/memory profile baselines used dev builds on WSL2. |
| [`resource-management/`](resource-management/) | Clone storage, scratch & MCP cleanup | 2026-11 | CLI (`1093b61d`) | Before/after JSONs for clone storage, scratch cleanup, MCP cleanup, Linux deadlines. |
| [`db-compat/`](db-compat/) | libSQL vs Turso (`0.8.3` / `0.9.0-pre.1`) & FTS | 2026-10–2026-11 | `7.15.0` (`1093b61d`) | Compatibility probes, FTS functional/relevance/perf CSV/JSON/MD reports and methodology docs. |
| [`resolver-precision/`](resolver-precision/) | LSP-oracle rename & reference precision | 2026-11 | CLI (`1093b61d`) | `baseline.json` (Rust `rust-analyzer`, TypeScript `6.0.3`, Python `pyright 1.1.414`) + `RESOLVER-PRECISION-BASELINE.md`. |
