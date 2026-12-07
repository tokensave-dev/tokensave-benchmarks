"""TokenSave vs Token-Savior — side-by-side benchmark on pinned Python repos.

Adapted from token-savior's benchmarks/run_benchmarks.py
(https://github.com/Mibayy/token-savior) and hardened for reproducibility:
- Repositories are pinned to immutable tags/commits by default (override via
  --allow-unpinned).
- `--skip-clone` is strictly enforced when a repository is missing.
- TokenSave runs in an isolated HOME/XDG directory with telemetry, update
  checks, and auto-init disabled, and a pinned CPU profile.
- Failed MCP tool calls (JSON-RPC error or isError=true) are recorded as
  explicit errors and NEVER averaged into latency numbers.
- Reports both handler latency (`_meta.duration_us`) and full MCP round-trip
  latency separately so direct vs round-trip overhead is disclosed.
- Peak RSS for subprocesses is measured per-child via `os.wait4` instead of
  cumulative `RUSAGE_CHILDREN` deltas; RSS vs Python `tracemalloc` differences
  are explicitly disclosed.

Usage:
    TOKENSAVE_BIN=/path/to/tokensave-bench python3 benchmarks/run_benchmarks.py --repos fastapi
    python3 benchmarks/run_benchmarks.py --skip-clone --skip-token-savior --output /tmp/out.json
"""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import os
import platform
import random
import resource
import select
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import tracemalloc
from pathlib import Path

# Pinned repository targets: name -> (url, ref, expected_commit_or_none)
PINNED_REPOS: dict[str, tuple[str, str, str | None]] = {
    "fastapi": (
        "https://github.com/fastapi/fastapi.git",
        "0.165.2",
        "0124309edd2a59c8413716739e267c4f4e6e2d14",
    ),
    "cpython": (
        "https://github.com/python/cpython.git",
        "v3.13.3",
        None,
    ),
}

# Backwards-compatible mapping kept for callers/tests inspecting REPOS.
REPOS: dict[str, str] = {name: entry[0] for name, entry in PINNED_REPOS.items()}

RESULTS_DIR = Path(__file__).resolve().parent
DEFAULT_OUTPUT_DIR = RESULTS_DIR.parent / "target" / "token-savior-comparison"

RANDOM_SEED = 42
NUM_QUERY_SAMPLES = 10

TOKENSAVE_BIN = os.environ.get("TOKENSAVE_BIN", "tokensave")


def log(msg: str) -> None:
    print(f"[bench] {msg}", file=sys.stderr, flush=True)


def isolated_tokensave_env(home: Path, cpu_usage: str = "balanced") -> dict[str, str]:
    """Build an isolated environment that never touches the user's ~/.tokensave."""
    ts_dir = home / ".tokensave"
    xdg_cfg = home / "xdg-config"
    xdg_cache = home / "xdg-cache"
    xdg_data = home / "xdg-data"
    for d in (ts_dir, xdg_cfg, xdg_cache, xdg_data):
        d.mkdir(parents=True, exist_ok=True)
    cfg = ts_dir / "config.toml"
    if not cfg.exists():
        cfg.write_text(
            f'upload_enabled = false\ncpu_usage = "{cpu_usage}"\n\n'
            "[benchmark]\nenabled = false\nauto_run = false\n",
            encoding="utf-8",
        )
    env = {
        k: v
        for k, v in os.environ.items()
        if k
        not in (
            "TOKENSAVE_TOOLS",
            "TOKENSAVE_REPORT_SAVINGS",
            "TOKENSAVE_WORKERS",
            "RAYON_NUM_THREADS",
            "TOKENSAVE_MEMORY_USAGE",
        )
    }
    env.update(
        HOME=str(home),
        USERPROFILE=str(home),
        XDG_CONFIG_HOME=str(xdg_cfg),
        XDG_CACHE_HOME=str(xdg_cache),
        XDG_DATA_HOME=str(xdg_data),
        TOKENSAVE_UPDATE_CHECK="off",
        TOKENSAVE_TELEMETRY="off",
        DO_NOT_TRACK="1",
        TOKENSAVE_SKIP_AGENT_MAINTENANCE="1",
        TOKENSAVE_AUTO_INIT="0",
        TOKENSAVE_CLAUDE_HOOKS="false",
        TOKENSAVE_REPORT_SAVINGS="false",
        TOKENSAVE_CPU_USAGE=cpu_usage,
    )
    return env


# ---------------------------------------------------------------------------
# Clone + naive baseline
# ---------------------------------------------------------------------------


def clone_root() -> Path:
    """Persistent clone cache; share the Criterion harness's directory override."""
    configured = os.environ.get("TOKENSAVE_BENCH_REPOS_DIR")
    if configured:
        return Path(configured)
    return Path(tempfile.gettempdir()) / "tokensave-bench"


def clone_repo(
    name: str,
    url: str,
    skip_clone: bool,
    *,
    git_ref: str | None = None,
    expected_commit: str | None = None,
) -> Path:
    dest = clone_root() / name
    if (dest / ".bench-ref").exists():
        raise FileExistsError(
            f"Criterion cache (.bench-ref) at {dest}; "
            "use a separate TOKENSAVE_BENCH_REPOS_DIR"
        )
    if dest.exists():
        log(f"{name}: reusing existing clone at {dest}")
        if expected_commit and (dest / ".git").exists():
            actual = subprocess.run(
                ["git", "-C", str(dest), "rev-parse", "HEAD"],
                check=True,
                capture_output=True,
                text=True,
            ).stdout.strip()
            if actual != expected_commit:
                raise RuntimeError(
                    f"{name}: cached clone at {dest} is at {actual}, expected {expected_commit}"
                )
        return dest
    if skip_clone:
        raise FileNotFoundError(
            f"{name}: missing at {dest} and --skip-clone was specified"
        )
    dest.parent.mkdir(parents=True, exist_ok=True)
    cmd = ["git", "-c", "advice.detachedHead=false", "clone", "--depth=1", "--single-branch"]
    if git_ref:
        cmd.extend(["--branch", git_ref])
    cmd.extend([url, str(dest)])
    log(f"{name}: cloning {url} (ref={git_ref or 'HEAD'}, depth=1) ...")
    subprocess.run(
        cmd,
        check=True,
        capture_output=True,
        text=True,
    )
    if expected_commit:
        actual = subprocess.run(
            ["git", "-C", str(dest), "rev-parse", "HEAD"],
            check=True,
            capture_output=True,
            text=True,
        ).stdout.strip()
        if actual != expected_commit:
            raise RuntimeError(
                f"{name}: cloned commit {actual} does not match expected {expected_commit}"
            )
    return dest


def git_head_commit(root: Path) -> str | None:
    if not (root / ".git").exists():
        return None
    res = subprocess.run(
        ["git", "-C", str(root), "rev-parse", "HEAD"],
        capture_output=True,
        text=True,
    )
    return res.stdout.strip() if res.returncode == 0 else None


def naive_source_size(root: str) -> int:
    total = 0
    for dirpath, _dirs, files in os.walk(root):
        for f in files:
            if f.endswith(".py"):
                try:
                    total += os.path.getsize(os.path.join(dirpath, f))
                except OSError:
                    pass
    return total


# ---------------------------------------------------------------------------
# token-savior side (in-process)
# ---------------------------------------------------------------------------


def have_token_savior() -> bool:
    try:
        import token_savior  # noqa: F401
        return True
    except ImportError:
        return False


def benchmark_token_savior(name: str, root: Path, seed: int = RANDOM_SEED) -> tuple[dict, list[str]]:
    from token_savior.cache_ops import CacheManager
    from token_savior.project_indexer import ProjectIndexer
    from token_savior.query_api import create_project_query_functions

    root_str = str(root)
    out: dict = {"memory_method": "python_tracemalloc_heap_bytes"}

    log(f"[ts] {name}: cold index ...")
    tracemalloc.start()
    t0 = time.perf_counter()
    indexer = ProjectIndexer(root_str)
    index = indexer.index()
    out["cold_index_seconds"] = round(time.perf_counter() - t0, 3)
    out["cold_index_peak_memory_bytes"] = tracemalloc.get_traced_memory()[1]
    tracemalloc.stop()
    out["total_files"] = index.total_files
    out["total_lines"] = index.total_lines
    out["total_functions"] = index.total_functions
    out["total_classes"] = index.total_classes
    out["symbol_table_size"] = len(index.symbol_table)

    log(f"[ts] {name}: warm index ...")
    t0 = time.perf_counter()
    ProjectIndexer(root_str).index()
    out["warm_index_seconds"] = round(time.perf_counter() - t0, 3)

    queries = create_project_query_functions(index)
    rng = random.Random(seed)
    symbols = sorted(index.symbol_table.keys())
    sample = rng.sample(symbols, min(NUM_QUERY_SAMPLES, len(symbols)))

    # Warm-up one call for parity with tokensave warm-up.
    if sample:
        queries["find_symbol"](sample[0])

    def avg_ms(fn, items: list[str]) -> tuple[float | None, int]:
        times: list[float] = []
        errors = 0
        for it in items:
            t = time.perf_counter()
            try:
                fn(it)
                times.append(time.perf_counter() - t)
            except Exception:
                errors += 1
        val = round(sum(times) / len(times) * 1000, 3) if times else None
        return val, errors

    out["find_symbol_avg_ms"], out["find_symbol_errors"] = avg_ms(queries["find_symbol"], sample)
    out["get_function_source_avg_ms"], out["get_function_source_errors"] = avg_ms(
        queries["get_function_source"], sample
    )
    impact_sample = [s for s in sample if s in index.reverse_dependency_graph]
    if impact_sample:
        out["get_change_impact_avg_ms"], out["get_change_impact_errors"] = avg_ms(
            queries["get_change_impact"], impact_sample
        )
    else:
        out["get_change_impact_avg_ms"] = None
        out["get_change_impact_errors"] = 0

    cache = CacheManager(root_path=root_str, cache_version=1)
    cache.save(index)
    cp = cache.path()
    out["cache_size_bytes"] = os.path.getsize(cp) if os.path.exists(cp) else 0
    try:
        os.remove(cp)
    except OSError:
        pass

    return out, sample


# ---------------------------------------------------------------------------
# tokensave side (isolated subprocess)
# ---------------------------------------------------------------------------


def _ru_maxrss_to_bytes(ru_maxrss: int) -> int:
    """ru_maxrss is bytes on macOS, KiB on Linux."""
    return ru_maxrss if sys.platform == "darwin" else ru_maxrss * 1024


def run_timed(
    cmd: list[str],
    cwd: str | None = None,
    env: dict[str, str] | None = None,
) -> tuple[float, int, subprocess.CompletedProcess]:
    """Run a subprocess and measure its own peak RSS via os.wait4 (not cumulative RUSAGE_CHILDREN)."""
    with tempfile.TemporaryFile() as out_f, tempfile.TemporaryFile() as err_f:
        t0 = time.perf_counter()
        proc = subprocess.Popen(cmd, cwd=cwd, env=env, stdout=out_f, stderr=err_f)
        _, status, usage = os.wait4(proc.pid, 0)
        dt = time.perf_counter() - t0
        rc = os.waitstatus_to_exitcode(status)
        out_f.seek(0)
        err_f.seek(0)
        stdout = out_f.read().decode(errors="replace")
        stderr = err_f.read().decode(errors="replace")
    cp = subprocess.CompletedProcess(cmd, rc, stdout, stderr)
    return dt, _ru_maxrss_to_bytes(usage.ru_maxrss), cp


class TokensaveMcp:
    """Minimal JSON-RPC 2.0 client for `tokensave serve` over stdio.

    Spawns a long-lived server so per-call latency reflects actual query work
    instead of process startup + DB open. Newline-delimited JSON, no Content-
    Length framing — see src/mcp/transport.rs in tokensave-mcp.
    """

    def __init__(
        self,
        root: Path,
        *,
        binary: str | None = None,
        env: dict[str, str] | None = None,
        initialization_timeout: float = 30,
        request_timeout: float = 120,
        shutdown_timeout: float = 3,
    ):
        for value in (initialization_timeout, request_timeout, shutdown_timeout):
            if not math.isfinite(value) or value <= 0:
                raise ValueError("MCP timeouts must be finite and positive")
        self.binary = binary or TOKENSAVE_BIN
        self.env = env
        self.initialization_timeout = initialization_timeout
        self.request_timeout = request_timeout
        self.shutdown_timeout = shutdown_timeout
        self._deadline = None
        self._buffer = bytearray()
        self.root = root
        self.proc: subprocess.Popen | None = None
        self._next_id = 1

    def __enter__(self) -> "TokensaveMcp":
        if self.proc is not None:
            raise RuntimeError("MCP client is already active or awaiting cleanup")
        kwargs: dict = dict(
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            bufsize=0,
            start_new_session=True,
        )
        if self.env is not None:
            kwargs["env"] = self.env
        self.proc = subprocess.Popen(
            [self.binary, "serve", "-p", str(self.root), "--timings"],
            **kwargs,
        )
        try:
            os.set_blocking(self.proc.stdin.fileno(), False)
            os.set_blocking(self.proc.stdout.fileno(), False)
            self._deadline = time.monotonic() + self.initialization_timeout
            self._request(
                "initialize",
                {
                    "protocolVersion": "2025-03-26",
                    "capabilities": {},
                    "clientInfo": {"name": "tokensave-bench", "version": "0.1"},
                },
            )
            self._notify("notifications/initialized", {})
        except BaseException:
            self.__exit__(*sys.exc_info())
            raise
        finally:
            self._deadline = None
        return self

    def __exit__(self, *_exc) -> None:
        if self.proc is None:
            return
        proc = self.proc
        interrupted = False

        def retry(action):
            nonlocal interrupted
            while True:
                try:
                    return action()
                except KeyboardInterrupt:
                    interrupted = True

        try:
            try:
                retry(proc.stdin.close)
            except OSError:
                pass
            try:
                deadline = time.monotonic() + self.shutdown_timeout

                def wait():
                    return proc.wait(timeout=max(0, deadline - time.monotonic()))

                retry(wait)
            except subprocess.TimeoutExpired:
                pass

            def kill_group():
                try:
                    os.killpg(proc.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass

            retry(kill_group)
            deadline = time.monotonic() + self.shutdown_timeout
            retry(wait)
        except Exception as cleanup_error:
            if len(_exc) > 1 and _exc[1] is not None:
                if hasattr(_exc[1], "add_note"):
                    _exc[1].add_note(f"MCP cleanup failed: {cleanup_error}")
            else:
                raise
        finally:
            retry(proc.stdout.close)
            self._buffer.clear()
            if proc.returncode is not None:
                self.proc = None
        if interrupted and not any(_exc):
            raise KeyboardInterrupt

    def _ready(self, stream, *, writing=False):
        deadline = self._deadline
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise TimeoutError("tokensave MCP I/O deadline exceeded")
        readable, writable, _ = select.select(
            [] if writing else [stream], [stream] if writing else [], [], remaining
        )
        if not (readable or writable):
            raise TimeoutError("tokensave MCP I/O deadline exceeded")

    def _write(self, payload: dict) -> None:
        assert self.proc and self.proc.stdin
        data = memoryview((json.dumps(payload) + "\n").encode())
        while data:
            self._ready(self.proc.stdin, writing=True)
            try:
                size = os.write(self.proc.stdin.fileno(), data)
                data = data[size:]
            except BlockingIOError:
                continue

    def _read_response(self, expected_id: int) -> dict:
        assert self.proc and self.proc.stdout
        while True:
            if time.monotonic() >= self._deadline:
                raise TimeoutError("tokensave MCP I/O deadline exceeded")
            newline = self._buffer.find(b"\n")
            if newline >= 0:
                line = bytes(self._buffer[:newline])
                del self._buffer[: newline + 1]
                try:
                    msg = json.loads(line)
                except (json.JSONDecodeError, UnicodeDecodeError):
                    continue
                if isinstance(msg, dict) and msg.get("id") == expected_id:
                    return msg
                continue
            self._ready(self.proc.stdout)
            try:
                chunk = os.read(self.proc.stdout.fileno(), 65536)
            except BlockingIOError:
                continue
            if not chunk:
                raise RuntimeError("tokensave serve closed stdout unexpectedly")
            self._buffer.extend(chunk)
            if len(self._buffer) > 16 * 1024 * 1024:
                raise RuntimeError("tokensave MCP response exceeds 16 MiB")

    def _request(self, method: str, params: dict) -> dict:
        rid = self._next_id
        self._next_id += 1
        previous = self._deadline
        if previous is None:
            self._deadline = time.monotonic() + self.request_timeout
        try:
            self._write({"jsonrpc": "2.0", "id": rid, "method": method, "params": params})
            return self._read_response(rid)
        finally:
            self._deadline = previous

    def _notify(self, method: str, params: dict) -> None:
        previous = self._deadline
        if previous is None:
            self._deadline = time.monotonic() + self.request_timeout
        try:
            self._write({"jsonrpc": "2.0", "method": method, "params": params})
        finally:
            self._deadline = previous

    def call_tool(self, name: str, arguments: dict) -> dict:
        return self._request("tools/call", {"name": name, "arguments": arguments})

    @staticmethod
    def is_error(resp: dict) -> bool:
        if "error" in resp:
            return True
        res = resp.get("result")
        return isinstance(res, dict) and bool(res.get("isError"))

    @staticmethod
    def first_node_id(search_resp: dict) -> str | None:
        if TokensaveMcp.is_error(search_resp):
            return None
        try:
            text = search_resp["result"]["content"][0]["text"]
            items = json.loads(text)
            if isinstance(items, list) and items:
                return items[0].get("id")
        except (KeyError, IndexError, TypeError, json.JSONDecodeError):
            return None
        return None


def benchmark_tokensave(
    name: str,
    root: Path,
    sample_symbols: list[str],
    *,
    binary: str | None = None,
    cpu_usage: str = "balanced",
) -> dict:
    bin_path = binary or TOKENSAVE_BIN
    out: dict = {
        "binary": bin_path,
        "cpu_usage": cpu_usage,
        "memory_method": "os_wait4_child_ru_maxrss_bytes",
        "errors": [],
    }

    with tempfile.TemporaryDirectory(prefix="tokensave-savior-iso-") as iso_tmp:
        env = isolated_tokensave_env(Path(iso_tmp), cpu_usage=cpu_usage)
        ver_cp = subprocess.run([bin_path, "--version"], env=env, capture_output=True, text=True)
        if ver_cp.returncode == 0:
            out["binary_version"] = ver_cp.stdout.strip()
        resolved = shutil.which(bin_path) or bin_path
        if Path(resolved).is_file():
            out["binary_sha256"] = hashlib.sha256(Path(resolved).read_bytes()).hexdigest()

        ts_dir = root / ".tokensave"
        if ts_dir.exists():
            shutil.rmtree(ts_dir)

        log(f"[tk] {name}: init (cold) ...")
        dt, mem, cp = run_timed(
            [bin_path, "init", "--no-git-hook", "--cpu-usage", cpu_usage],
            cwd=str(root),
            env=env,
        )
        if cp.returncode != 0:
            log(f"[tk] init failed: {cp.stderr[-400:]}")
            out["error"] = cp.stderr[-2000:]
            return out
        out["cold_index_seconds"] = round(dt, 3)
        out["cold_index_peak_memory_bytes"] = mem

        log(f"[tk] {name}: sync (warm) ...")
        dt, _, cp = run_timed([bin_path, "sync"], cwd=str(root), env=env)
        out["warm_index_seconds"] = round(dt, 3) if cp.returncode == 0 else None

        _, _, cp = run_timed([bin_path, "status", "--json"], cwd=str(root), env=env)
        if cp.returncode == 0:
            try:
                status = json.loads(cp.stdout)
                out["node_count"] = status.get("node_count")
                out["edge_count"] = status.get("edge_count")
                out["file_count"] = status.get("file_count")
                out["files_by_language"] = status.get("files_by_language")
            except json.JSONDecodeError:
                pass

        log(f"[tk] {name}: query benchmarks via MCP ({len(sample_symbols)} symbols) ...")
        queries = [sym.split(".")[-1] for sym in sample_symbols]

        def handler_us(resp: dict) -> int | None:
            if TokensaveMcp.is_error(resp):
                return None
            meta = resp.get("result", {}).get("_meta", {})
            v = meta.get("duration_us")
            return int(v) if isinstance(v, (int, float)) else None

        def avg_ms(samples_us: list[float]) -> float | None:
            return round(sum(samples_us) / len(samples_us) / 1000.0, 3) if samples_us else None

        with TokensaveMcp(root, binary=bin_path, env=env) as mcp:
            if queries:
                mcp.call_tool("tokensave_search", {"query": queries[0], "limit": 5})

            find_handler_us: list[float] = []
            find_rt_us: list[float] = []
            find_errors = 0
            for q in queries:
                t0 = time.perf_counter()
                resp = mcp.call_tool("tokensave_find_exact_symbol", {"name": q})
                rt_us = (time.perf_counter() - t0) * 1e6
                if TokensaveMcp.is_error(resp):
                    find_errors += 1
                    out["errors"].append(f"find_exact_symbol({q}): {resp}")
                    continue
                find_rt_us.append(rt_us)
                if (d := handler_us(resp)) is not None:
                    find_handler_us.append(float(d))
            out["find_symbol_avg_ms"] = avg_ms(find_handler_us)
            out["find_symbol_roundtrip_avg_ms"] = avg_ms(find_rt_us)
            out["find_symbol_errors"] = find_errors

            body_handler_us: list[float] = []
            body_rt_us: list[float] = []
            body_errors = 0
            for q in queries:
                t0 = time.perf_counter()
                resp = mcp.call_tool("tokensave_body", {"symbol": q, "limit": 1})
                rt_us = (time.perf_counter() - t0) * 1e6
                if TokensaveMcp.is_error(resp):
                    body_errors += 1
                    out["errors"].append(f"body({q}): {resp}")
                    continue
                body_rt_us.append(rt_us)
                if (d := handler_us(resp)) is not None:
                    body_handler_us.append(float(d))
            out["get_function_source_avg_ms"] = avg_ms(body_handler_us)
            out["get_function_source_roundtrip_avg_ms"] = avg_ms(body_rt_us)
            out["get_function_source_errors"] = body_errors

            impact_handler_us: list[float] = []
            impact_rt_us: list[float] = []
            impact_errors = 0
            impact_skipped = 0
            for q in queries:
                t0 = time.perf_counter()
                sresp = mcp.call_tool("tokensave_search", {"query": q, "limit": 1})
                if TokensaveMcp.is_error(sresp):
                    impact_errors += 1
                    out["errors"].append(f"search({q}): {sresp}")
                    continue
                search_us = handler_us(sresp) or 0
                node_id = TokensaveMcp.first_node_id(sresp)
                if node_id is None:
                    impact_skipped += 1
                    continue
                iresp = mcp.call_tool("tokensave_impact", {"node_id": node_id, "max_depth": 3})
                rt_us = (time.perf_counter() - t0) * 1e6
                if TokensaveMcp.is_error(iresp):
                    impact_errors += 1
                    out["errors"].append(f"impact({node_id}): {iresp}")
                    continue
                impact_rt_us.append(rt_us)
                if (ius := handler_us(iresp)) is not None:
                    impact_handler_us.append(float(search_us + ius))
            out["get_change_impact_avg_ms"] = avg_ms(impact_handler_us)
            out["get_change_impact_roundtrip_avg_ms"] = avg_ms(impact_rt_us)
            out["get_change_impact_errors"] = impact_errors
            out["get_change_impact_skipped_no_match"] = impact_skipped

        db = ts_dir / "tokensave.db"
        out["cache_size_bytes"] = os.path.getsize(db) if db.exists() else 0

    return out


def fallback_sample(root: Path, seed: int = RANDOM_SEED) -> list[str]:
    """If token-savior didn't run, derive a deterministic symbol sample from .py basenames."""
    cands: list[str] = []
    for dirpath, _, files in os.walk(root):
        for f in files:
            if f.endswith(".py") and not f.startswith("_"):
                cands.append(f[:-3])
    cands.sort()
    if not cands:
        return []
    rng = random.Random(seed)
    return rng.sample(cands, min(NUM_QUERY_SAMPLES, len(cands)))


def fmt_bytes(b: int | None) -> str:
    if b is None:
        return "N/A"
    if b >= 1_048_576:
        return f"{b / 1_048_576:.1f} MiB"
    if b >= 1024:
        return f"{b / 1024:.1f} KiB"
    return f"{b} B"


def fmt_ms(v: float | None) -> str:
    return "N/A" if v is None else f"{v:.3f} ms"


def fmt_sec(v: float | None) -> str:
    return "N/A" if v is None else f"{v:.3f}s"


def fmt_int(v) -> str:
    if v is None:
        return "N/A"
    try:
        return f"{int(v):,}"
    except (TypeError, ValueError):
        return str(v)


def generate_report(results: list[dict], naive_sizes: dict[str, int]) -> str:
    lines = [
        "# TokenSave vs Token-Savior Benchmark",
        "",
        f"Generated: {time.strftime('%Y-%m-%d %H:%M:%S UTC', time.gmtime())}",
        "",
        "## Methodological Disclosures",
        "",
        "- **Memory units differ:** `token-savior` uses Python `tracemalloc` (Python heap only); "
        "TokenSave uses `os.wait4` child `ru_maxrss` (full OS resident set size including SQLite/mmap). "
        "Treat memory comparisons as order-of-magnitude only.",
        "- **Direct vs MCP round-trip:** `token-savior` runs in-process Python calls; TokenSave runs "
        "over stdio MCP. Both handler time (`_meta.duration_us`) and full MCP round-trip time are reported.",
        "- **Failure exclusion:** Failed tool calls (`error` or `isError=true`) are never counted in timing averages.",
        "- **OS page cache:** Running both tools sequentially on the same clone leaves the OS page cache warm for the second tool.",
        "",
    ]
    for r in results:
        name = r["repo"]
        ts = r.get("token_savior") or {}
        tk = r.get("tokensave") or {}
        lines += [
            f"## {name} (`{r.get('ref', 'unknown')}` @ `{(r.get('commit') or 'unknown')[:12]}`)",
            "",
            f"Naive `.py` source size: {fmt_bytes(naive_sizes.get(name))}",
            "",
            "| Metric | token-savior | TokenSave (handler) | TokenSave (MCP round-trip) |",
            "|--------|--------------|---------------------|----------------------------|",
            f"| Cold index time | {fmt_sec(ts.get('cold_index_seconds'))} | {fmt_sec(tk.get('cold_index_seconds'))} | — |",
            f"| Warm reindex time | {fmt_sec(ts.get('warm_index_seconds'))} | {fmt_sec(tk.get('warm_index_seconds'))} | — |",
            f"| Peak memory (cold) | {fmt_bytes(ts.get('cold_index_peak_memory_bytes'))} (tracemalloc) | {fmt_bytes(tk.get('cold_index_peak_memory_bytes'))} (wait4 RSS) | — |",
            f"| Cache / DB size | {fmt_bytes(ts.get('cache_size_bytes'))} | {fmt_bytes(tk.get('cache_size_bytes'))} | — |",
            f"| Files indexed | {fmt_int(ts.get('total_files'))} | {fmt_int(tk.get('file_count'))} | — |",
            f"| Symbols / nodes | {fmt_int(ts.get('symbol_table_size'))} | {fmt_int(tk.get('node_count'))} | — |",
            f"| find_symbol avg | {fmt_ms(ts.get('find_symbol_avg_ms'))} | {fmt_ms(tk.get('find_symbol_avg_ms'))} | {fmt_ms(tk.get('find_symbol_roundtrip_avg_ms'))} |",
            f"| get_function_source avg | {fmt_ms(ts.get('get_function_source_avg_ms'))} | {fmt_ms(tk.get('get_function_source_avg_ms'))} | {fmt_ms(tk.get('get_function_source_roundtrip_avg_ms'))} |",
            f"| get_change_impact avg | {fmt_ms(ts.get('get_change_impact_avg_ms'))} | {fmt_ms(tk.get('get_change_impact_avg_ms'))} | {fmt_ms(tk.get('get_change_impact_roundtrip_avg_ms'))} |",
            "",
        ]
        if tk.get("errors"):
            lines += [f"_TokenSave tool errors ({len(tk['errors'])}):_ `{tk['errors'][0][:240]}`", ""]
        if tk.get("error"):
            lines += [f"_TokenSave fatal error:_ `{tk['error'][:300]}`", ""]
    return "\n".join(lines)


def main() -> None:
    parser = argparse.ArgumentParser(description="TokenSave vs Token-Savior benchmark")
    parser.add_argument(
        "--repos",
        nargs="+",
        choices=list(REPOS.keys()),
        default=list(REPOS.keys()),
    )
    parser.add_argument("--skip-clone", action="store_true")
    parser.add_argument("--skip-token-savior", action="store_true")
    parser.add_argument("--skip-tokensave", action="store_true")
    parser.add_argument("--cpu-usage", default="balanced", choices=("low", "balanced", "performance"))
    parser.add_argument("--seed", type=int, default=RANDOM_SEED)
    parser.add_argument("--output-dir", type=Path, default=DEFAULT_OUTPUT_DIR)
    args = parser.parse_args()

    if not args.skip_token_savior and not have_token_savior():
        log("token-savior not installed (`pip install token-savior`); skipping its column")
        args.skip_token_savior = True
    if not args.skip_tokensave and shutil.which(TOKENSAVE_BIN) is None and not Path(TOKENSAVE_BIN).is_file():
        log(f"{TOKENSAVE_BIN} not found; skipping its column")
        args.skip_tokensave = True
    if args.skip_token_savior and args.skip_tokensave:
        log("Both tools unavailable; nothing to benchmark.")
        sys.exit(1)

    results: list[dict] = []
    naive_sizes: dict[str, int] = {}

    for name in args.repos:
        url, ref, expected_commit = PINNED_REPOS[name]
        try:
            root = clone_repo(
                name,
                url,
                skip_clone=args.skip_clone,
                git_ref=ref,
                expected_commit=expected_commit,
            )
        except (OSError, RuntimeError, subprocess.CalledProcessError) as exc:
            detail = (exc.stderr or str(exc)) if isinstance(exc, subprocess.CalledProcessError) else str(exc)
            log(f"SKIP {name}: clone failed in {clone_root() / name}: {detail.strip()[:200]}")
            log(
                "Check free space and permissions there; set TOKENSAVE_BENCH_REPOS_DIR "
                "to a writable disk-backed directory to relocate the clone cache."
            )
            continue

        naive_sizes[name] = naive_source_size(str(root))
        entry: dict = {
            "repo": name,
            "ref": ref,
            "commit": git_head_commit(root),
            "root": str(root),
        }
        sample: list[str] | None = None

        if not args.skip_token_savior:
            ts_result, sample = benchmark_token_savior(name, root, seed=args.seed)
            entry["token_savior"] = ts_result

        if not args.skip_tokensave:
            if not sample:
                sample = fallback_sample(root, seed=args.seed)
            entry["tokensave"] = benchmark_tokensave(
                name, root, sample, cpu_usage=args.cpu_usage
            )

        results.append(entry)

    if not results:
        log("No repos benchmarked, exiting.")
        sys.exit(1)

    args.output_dir.mkdir(parents=True, exist_ok=True)
    payload = {
        "schema": "tokensave-vs-tokensavior/2",
        "timestamp_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "host": {
            "platform": platform.platform(),
            "cpus": os.cpu_count(),
            "python": platform.python_version(),
        },
        "seed": args.seed,
        "cpu_usage": args.cpu_usage,
        "results": results,
        "naive_source_size_bytes": naive_sizes,
    }
    json_path = args.output_dir / "comparison-results.json"
    md_path = args.output_dir / "comparison-report.md"
    json_path.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")
    log(f"Results written to {json_path}")

    report = generate_report(results, naive_sizes)
    md_path.write_text(report, encoding="utf-8")
    log(f"Report written to {md_path}")
    print(report)


if __name__ == "__main__":
    main()
