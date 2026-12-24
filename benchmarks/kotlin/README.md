# Kotlin corpus benchmark

The corpus pins the two Kotlin repositories selected in
[issue #8](https://github.com/tokensave-dev/tokensave-benchmarks/issues/8). Both are limited to some
directories with `paths` in [`corpus.json`](corpus.json):

- [Kotlin/kotlinx.coroutines](https://github.com/Kotlin/kotlinx.coroutines/tree/8de702c6c9d4767607f43e6228825c60ae1c6841):
  `kotlinx-coroutines-core/`.
- [JetBrains/kotlin](https://github.com/JetBrains/kotlin/tree/59bb47bea381c4e606207b0e132a5f3a748c197e):
  `cones`, `resolve`, `semantics.api` and `tree` under `compiler/fir/`, and `common`, `jvm` and `src`
  under `libraries/stdlib/`.

It uses the same runner as the [ABAP benchmark](../abap/README.md) with the `kotlin` language
profile: coverage counts tracked `*.kt` and `*.kts` files. The expected answers were read from the
pinned sources, not checked with the Kotlin compiler.

## What it checks

- **Extension functions,** where the type of the receiver decides which one is meant, and extensions
  with the same name as a member.
- **Overloads** chosen by a named argument.
- **Imports with another name,** such as `import ...unsafeFlow as flow` in a file whose package also
  has a function `flow`.
- **Companion objects.** The object and its functions must be indexed, and a call must reach the
  companion of the right class.
- **A function with the name of an interface,** such as `Job(...)`.
- **Superclasses and interfaces** of classes and objects.

**Not covered:** calls between Kotlin and Java, `expect` and `actual` declarations, operators and
delegated properties.

## Run it

```bash
cargo run --locked --no-default-features --features lite --bin tokensave-bench -- corpus --language kotlin \
  --external-bin /path/to/tokensave \
  --features full --db-backend patched --extraction-mode subprocess \
  --lockfile /path/to/cli/Cargo.lock --rustc-version "1.100.1" \
  --warmup 1 --repetitions 5 --index-repetitions 3 \
  --baseline benchmarks/kotlin/baseline-8.0.0-rc.8.json \
  --output target/kotlin.json
```

Pass `--sources` with clones named `coroutines` and `kotlin` to run offline. CI checks
kotlinx.coroutines on every pull request and leaves out the Kotlin repository to keep the job short.

## Results for 8.0.0-rc.8

[`results/2026-12-24/8.0.0-rc.8.json`](results/2026-12-24/8.0.0-rc.8.json) is the run with
the published Linux x86-64 build. [`baseline-8.0.0-rc.8.json`](baseline-8.0.0-rc.8.json) records
its misses. Pass it with `--baseline` to fail only on new ones.

| | `coroutines` | `kotlin` |
| --- | --- | --- |
| Kotlin files indexed | 712 of 712 | 1,487 of 1,487 |
| Correct graph links | 4 of 12 | 8 of 12 |
| Correct symbols | 5 of 5 | 5 of 5 |
| Correct MCP answers | 3 of 3 | 3 of 3 |
| Index time, 3 builds | 1.6 to 2.7 s | 8.4 to 8.7 s |
| Peak memory | 77 MiB | 293 to 295 MiB |
| Index size | 35 MiB | 140 MiB |

The cases were chosen to test difficult code, so these shares do not describe Kotlin code in general.

**What goes wrong** (details that are not in the results file were read from separate indexes of the
same sources and of small examples)

- **Import aliases are ignored.** After `import ...unsafeFlow as flow`, `take` calls `unsafeFlow`, but
  is linked to the unrelated function `flow`. When nothing has the name of the alias, there is no
  link. This explains 4 of the 12 wrong answers about links.
- **Named arguments do not choose the overload.** `distinctUntilChanged` is linked to the
  `distinctUntilChangedBy` with one parameter, but passes two. In the Kotlin compiler,
  `toSymbol(session = ...)` has no link.
- **A call to a member from an extension with the same name has no link:** `Job.cancel(message)`
  calls the member `cancel`.
- **The receiver type is often not used.** `coroutineContext.ensureActive()` and
  `lookupTag.toSymbol(...)` have no link.
- **Functions in companion objects.** `ConeRawType.create(...)` has no link. In a small example with
  two classes, `RawType.createRaw()` is linked to the companion of the other class.
- **An implemented interface is recorded as `extends`.** `StartedEagerly` is linked to the interface
  `SharingStarted`, but not as `implements`. The check asks for `implements`, which is what the
  graph uses for C# and Swift. The MCP answer about implementations is counted as correct, because
  it accepts both words.

The two wrong links are the ones to `flow` and to the wrong `distinctUntilChangedBy`. All symbols,
superclasses and MCP answers are correct, and every file was indexed.

**Timings.** The 1-minute load average was 1.9 at the start and 1.6 at the end, with 8 logical CPUs.
In kotlinx.coroutines, `git grep` was faster: 3 ms against 4 to 6 ms. In the Kotlin repository, MCP was
faster: 4 to 5 ms against 25 to 31 ms. The `git grep` answer was smaller for 5 of the 6 queries.
`git grep` was given the exact file and pattern to search.
