# MCP client lifecycle

All `tokensave-bench` commands that start an external MCP server use the client
in `src/stdio_mcp.rs`.

- Initialization, each request and shutdown have their own deadline, which also
  covers blocked writes and partial reads. A timed-out request ends the session.
- A response line may have at most 16 MiB.
- The server leads its own process group. Shutdown closes stdin and waits for the
  server to exit and close stdout. On Linux, any other end of the session kills
  the whole group, including descendants that hold stdout open.
- After a clean exit the group is left alone, so `mcp-startup` can detect
  descendants that survived.

A descendant that leaves the process group is not contained, and killing the
runner itself with SIGKILL skips its cleanup. The server normally exits then,
because its stdin closes.

The tests run real child processes and check that no member of the group stays
alive.

```sh
cargo test --locked --lib stdio_mcp
```

## Earlier Python client

The Python client in `run_benchmarks.py` was measured with
`measure_deadlines.py` and `measure_mcp_cleanup.py`. They were removed with it.
Commit `ba0748e` has the last versions. The recorded results are in
[`historical/resource-management/`](../historical/resource-management/) and
described in [`mcp-cleanup.md`](mcp-cleanup.md).
