# Several projects in one folder

[tokensave-workspace](https://github.com/tokensave-dev/tokensave-workspace) holds the TokenSave
projects as Git submodules. This benchmark indexes five of them in two ways and compares the
results:

- **shared:** one index in the workspace folder
- **separate:** one index in each project

It uses no model and costs nothing.

## Results

Workspace `5768853da60b` with cli, core, mcp, benchmarks and plugins, TokenSave 8.0.0-rc.8.

### Correctness

| Check | Result |
| --- | --- |
| `tokensave list` finds exactly the indexed projects | yes, in both layouts |
| A submodule without an index gets no answers from the shared index | yes, all 5 |
| A sync changes only its own project's index | yes |
| Both layouts find a function that was just added | yes |
| A search in another project, or in all projects, finds the definition | yes, in all 5 searches |
| A search in all projects says which project each result is from | **no** (tokensave-dev/tokensave-mcp#91) |
| The shared index has every file that the separate ones have | **no**, 166 are missing (tokensave-dev/tokensave-core#137) |
| Links between projects follow their dependencies | **no**, 1,087 of 9,415 do not (tokensave-dev/tokensave-core#136) |

- **Wrong links.** Only the shared index can link code in one project to code in another.
  But 12% of these links go to a project that the source's `Cargo.toml` does not name, for example
  from core to cli. I read 14 random ones, and all were wrong. For example,
  `Vec::with_capacity(...)` in mcp links to a method in benchmarks.
- **Missing files.** Of the 166 files, 163 are vendored code. The other three are tracked source
  files in folders named `build`: `core/build/constants.rs`, `cli/build/constants.rs` and
  `cli/build/provenance.rs`.

### Time

| | Shared | Separate |
| --- | ---: | ---: |
| Index everything (median of 3) | 10.9 s | 11.8 s |
| Size of the indexes | 184 MB | 195 MB |
| Sync without a change | 585 ms / 593 ms | 183 ms / 198 ms |
| Sync after a change in one file of core | 1,673 ms / 1,756 ms | 525 ms / 537 ms |

| Search from the MCP server of cli | Time |
| --- | ---: |
| In cli | 6.0 ms / 6.7 ms |
| In one other project | 5.7 ms / 6.4 ms |
| In all five projects | 42.4 ms / 54.6 ms |

Where a cell has two times, they are the median and the 95th percentile. Syncs have 50 samples of
each kind, and searches have 100 or 150. The separate syncs are those of core alone.

- **A sync of the shared index takes about three times as long as a sync of core alone.** Both the check
  for changes and the update take longer.
- **Building takes about the same time, but not for the same content.** The shared index leaves out the
  163 vendored files, which hold about 15% of the symbols. Its size is smaller for the same reason.
- **A search in five projects takes about seven times as long as in one.**

## What is checked

[`suite.json`](suite.json) has the projects, their dependencies and the searches. The commit of the
workspace pins the commit of each project.

- Each layout has its own checkout and home directory. The projects are real submodules, whose
  `.git` is a file.
- The dependencies were read from each project's `Cargo.toml`. A link counts as impossible if its
  source is in a project that does not depend on the target's. This finds only some of the wrong
  links: one that follows a dependency can be wrong too.
- Every timed sync must report exactly the changed files: none, or one.
- The order of the searches is random. Each search must give the same answer every time.
- A failed command or search stops the run. A wrong answer is written to the report. With
  `--baseline FILE` the run fails when an answer differs from an earlier report. CI does this.
  Times are not compared.

## Limits

- One workspace, mostly Rust, and one laptop (Intel Core i5-8350U, Linux). Other programs were
  running: the load average was 1.7 at the start and 1.4 at the end.
- `lite-treesitters` and `tui` are left out. The first is a single Rust file whose grammars
  are submodules of its own. The second has no source files at this commit.
- The projects in the workspace are older than their `main` branches. Some also depend on older
  releases of each other, so even a link that follows a dependency may not be to the version they use.

## Running it

The runner downloads the workspace and the projects:

```bash
./target/release/tokensave-bench workspace \
  --external-bin tokensave --features full --db-backend patched \
  --extraction-mode subprocess --lockfile Cargo.lock --rustc-version 1.100.1 \
  --output target/workspace.json
```

`--sources DIR` uses local clones named `workspace`, `cli`, `core` and so on.
