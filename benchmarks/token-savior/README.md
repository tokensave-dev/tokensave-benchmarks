# TokenSave and Token-Savior

`tokensave-bench token-savior` runs both tools as external MCP servers on pinned
FastAPI and CPython checkouts. It requires Linux.

Token-Savior 1.0.0 does not start with version 2 of the Python `mcp` package, so
pin version 1.

```sh
python3 -m venv target/token-savior-venv
target/token-savior-venv/bin/pip install 'token-savior[mcp]==1.0.0' 'mcp>=1.25,<2'

cargo run --release --locked --bin tokensave-bench -- token-savior \
  --external-bin /path/to/tokensave --build-metadata build.json \
  --token-savior-bin target/token-savior-venv/bin/token-savior \
  --repos fastapi --output target/token-savior-comparison
```

`build.json` describes the TokenSave CLI with `build_features`, `db_backend`,
`extraction_mode`, `lock_sha256` and `rustc`. Omit either binary to run one tool.
`--sources` reads local clones named `fastapi` and `cpython` instead of
fetching the pinned commits.

## Method

- Every trial uses a new clone and home directory. The tools alternate which one
  runs first. OS file caches stay warm.
- The runner samples up to 10 functions that are defined exactly once in the
  Python source and that another function or class refers to. `--seed` fixes the
  sample.
- One unmeasured query precedes the timed ones. An answer counts only if it is
  about the sampled function in its own file. Token-Savior reports errors as normal
  text, so the runner checks for them. Excluded answers are listed under `errors`.
- An impact answer must list dependents, and the code of every direct dependent
  must use or import the function. `src/python_refs.rs` finds the references in the
  syntax tree and follows imports, so comments, strings and unrelated names such
  as `json.load` do not count. TokenSave's timed answer mixes direct and transitive
  dependents, so an untimed query at depth 1 supplies the direct ones. The timed
  answer must list them too, up to its row limit.
- A function is not sampled if any use of its name is uncertain, for example
  because a module imports it and then assigns the name again.
- Query times compare the same work. They cover only the pairs of trial and
  function that both tools answered correctly (`n` in the report). The report
  counts the correct answers of each tool separately.
- Cold indexing covers process start to a finished index. Token-Savior's warm
  reindex is a second full rebuild. TokenSave's is a sync with no changes.
- Peak memory is the sampled RSS of the whole process tree for both tools.

`comparison-results.json` has every trial and the medians.
`comparison-report.md` has the summary. A failed trial exits 1.

The [archived comparison](../../historical/token-savior/) called Token-Savior
in-process, sampled symbols from its index and measured memory differently.
Do not compare its values with results from this runner.
