"""MCP footprint and latency baseline probe (#917). Stdlib only; any OS.

Clones --repo at --rev into a fresh temporary directory and runs the target
binary (`--binary` or `TOKENSAVE_BIN`) with isolated HOME/XDG/registry
directories, telemetry/update checks off, and agent maintenance skipped.

Measures:
* bytes & token counts (`chars/4` + optional `tiktoken`) for `initialize`,
  instructions, and `tools/list` (`core` vs `full`);
* cold start: spawn to `initialize` and first `tools/list` (without & with index);
* `init` wall time and `.tokensave` size;
* full MCP round-trip latency AND handler duration (`_meta.duration_us`) for
  `tokensave_context` (`benchmarks/queries/default.toml`) and `tokensave_search`.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import queue
import shutil
import statistics
import subprocess
import sys
import tempfile
import threading
import time
import tomllib

DEFAULT_SEARCH_QUERIES = ['main', 'init', 'parse', 'error', 'config']


def environment(home, toolset=None, cpu_usage='balanced'):
    ts_dir = home / '.tokensave'
    xdg_cfg = home / 'xdg-config'
    xdg_cache = home / 'xdg-cache'
    xdg_data = home / 'xdg-data'
    for d in (ts_dir, xdg_cfg, xdg_cache, xdg_data):
        d.mkdir(parents=True, exist_ok=True)
    cfg = ts_dir / 'config.toml'
    if not cfg.exists():
        cfg.write_text(
            f'upload_enabled = false\ncpu_usage = "{cpu_usage}"\n\n'
            '[benchmark]\nenabled = false\nauto_run = false\n',
            encoding='utf-8',
        )
    env = {
        key: value
        for key, value in os.environ.items()
        if key
        not in (
            'TOKENSAVE_TOOLS',
            'TOKENSAVE_REPORT_SAVINGS',
            'TOKENSAVE_WORKERS',
            'RAYON_NUM_THREADS',
            'TOKENSAVE_MEMORY_USAGE',
        )
    }
    env.update(
        HOME=str(home),
        USERPROFILE=str(home),
        XDG_CONFIG_HOME=str(xdg_cfg),
        XDG_CACHE_HOME=str(xdg_cache),
        XDG_DATA_HOME=str(xdg_data),
        TOKENSAVE_UPDATE_CHECK='off',
        TOKENSAVE_TELEMETRY='off',
        DO_NOT_TRACK='1',
        TOKENSAVE_SKIP_AGENT_MAINTENANCE='1',
        TOKENSAVE_AUTO_INIT='0',
        TOKENSAVE_CPU_USAGE=cpu_usage,
    )
    if toolset:
        env['TOKENSAVE_TOOLS'] = toolset
    return env


class Server:
    """One `serve` process; responses are matched by id."""

    def __init__(self, binary, project, env):
        self.responses = queue.Queue()
        self.counter = 0
        self.start = time.perf_counter()
        self.process = subprocess.Popen(
            [str(binary), 'serve', '--path', str(project), '--timings'],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            env=env,
        )
        self.reader = threading.Thread(target=self.read, daemon=True)
        self.reader.start()

    def read(self):
        for line in self.process.stdout:
            self.responses.put(line)
        self.responses.put(None)

    def call(self, method, params):
        """Returns (roundtrip ms, handler ms or None, raw result bytes, result)."""
        self.counter += 1
        sent = time.perf_counter()
        request = {'jsonrpc': '2.0', 'id': self.counter, 'method': method, 'params': params}
        self.process.stdin.write((json.dumps(request) + '\n').encode())
        self.process.stdin.flush()
        deadline = time.monotonic() + 300
        while True:
            line = self.responses.get(timeout=max(0.001, deadline - time.monotonic()))
            if line is None:
                raise RuntimeError(f'server exited during {method}')
            response = json.loads(line)
            if response.get('id') != self.counter:
                continue
            if 'error' in response or response.get('result', {}).get('isError'):
                raise RuntimeError(f'{method} failed: {line[:500]!r}')
            result = response['result']
            raw = json.dumps(result, separators=(',', ':'), ensure_ascii=False).encode()
            handler_us = result.get('_meta', {}).get('duration_us')
            handler_ms = handler_us / 1000.0 if isinstance(handler_us, (int, float)) else None
            return (time.perf_counter() - sent) * 1000, handler_ms, raw, result

    def handshake(self):
        _, _, init_raw, init = self.call(
            'initialize',
            {
                'protocolVersion': '2025-06-18',
                'capabilities': {},
                'clientInfo': {'name': 'footprint-probe', 'version': '1'},
            },
        )
        init_ms = (time.perf_counter() - self.start) * 1000
        self.process.stdin.write(b'{"jsonrpc":"2.0","method":"notifications/initialized"}\n')
        self.process.stdin.flush()
        _, _, list_raw, tools = self.call('tools/list', {})
        list_ms = (time.perf_counter() - self.start) * 1000
        return init_ms, list_ms, init_raw, init, list_raw, tools

    def close(self):
        try:
            self.process.stdin.close()
            self.process.wait(timeout=60)
        except (OSError, subprocess.TimeoutExpired):
            self.process.kill()
            self.process.wait()


def tokenizers():
    counters = {'chars/4': lambda text: len(text) // 4}
    try:
        import tiktoken
    except ImportError:
        return counters, None
    for name in ('o200k_base', 'cl100k_base'):
        encoding = tiktoken.get_encoding(name)
        counters[f'tiktoken {name}'] = lambda text, e=encoding: len(e.encode(text))
    return counters, tiktoken.__version__


def summary(values):
    ordered = sorted(values)
    n = len(ordered)
    return {
        'runs': n,
        'median': round(statistics.median(ordered), 2),
        'p95': round(ordered[max(0, round(0.95 * n) - 1)], 2),
        'p95_reliable': n >= 20,
        'min': round(ordered[0], 2),
        'max': round(ordered[-1], 2),
    }


def cold_starts(binary, project, home, runs):
    init, listed = [], []
    for _ in range(runs):
        server = Server(binary, project, environment(home))
        try:
            init_ms, list_ms, *_ = server.handshake()
        finally:
            server.close()
        init.append(init_ms)
        listed.append(list_ms)
    return {'to_initialize_ms': summary(init), 'to_first_tools_list_ms': summary(listed)}


def footprint(binary, project, home, output, counters):
    rows = {}
    for toolset in ('core', 'full'):
        server = Server(binary, project, environment(home, toolset))
        try:
            _, _, init_raw, init, list_raw, tools = server.handshake()
        finally:
            server.close()
        (output / f'initialize-{toolset}.json').write_bytes(init_raw)
        (output / f'tools-list-{toolset}.json').write_bytes(list_raw)
        instructions = init.get('instructions', '')
        texts = {
            'initialize_result': init_raw.decode(),
            'instructions': instructions,
            'tools_list_result': list_raw.decode(),
        }
        row = {
            'tools': len(tools['tools']),
            'bytes': {key: len(text.encode()) for key, text in texts.items()},
            'tokens': {
                name: {key: count(text) for key, text in texts.items()}
                for name, count in counters.items()
            },
        }
        row['bytes']['tools_list_plus_instructions'] = (
            row['bytes']['tools_list_result'] + row['bytes']['instructions']
        )
        rows[toolset] = row
    return rows


def query_latency(binary, project, home, runs, search_queries):
    tasks = tomllib.loads(
        Path(__file__).with_name('queries').joinpath('default.toml').read_text(encoding='utf-8')
    )['query']
    calls = [('tokensave_context', {'task': task['task']}) for task in tasks]
    calls += [('tokensave_search', {'query': name}) for name in search_queries]
    server = Server(binary, project, environment(home))
    rows = []
    try:
        server.handshake()
        for name, arguments in calls:
            server.call('tools/call', {'name': name, 'arguments': arguments})  # warm-up
            rt_times, handler_times, size = [], [], 0
            for _ in range(runs):
                elapsed, h_ms, raw, _ = server.call('tools/call', {'name': name, 'arguments': arguments})
                rt_times.append(elapsed)
                if h_ms is not None:
                    handler_times.append(h_ms)
                size = len(raw)
            row = {
                'tool': name,
                'arguments': arguments,
                'result_bytes': size,
                'roundtrip_latency_ms': summary(rt_times),
            }
            if handler_times:
                row['handler_latency_ms'] = summary(handler_times)
            rows.append(row)
    finally:
        server.close()
    every = [row['roundtrip_latency_ms']['median'] for row in rows]
    return {'queries': rows, 'median_of_medians_ms': round(statistics.median(every), 2)}


def directory_bytes(path):
    return sum(item.stat().st_size for item in path.rglob('*') if item.is_file())


def main():
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument(
        '--binary',
        type=Path,
        default=Path(os.environ['TOKENSAVE_BIN']) if 'TOKENSAVE_BIN' in os.environ else None,
        help='Target binary (defaults to TOKENSAVE_BIN)',
    )
    parser.add_argument('--repo', type=Path, required=True, help='git repository to clone')
    parser.add_argument('--rev', required=True, help='commit or tag to check out (pin it)')
    parser.add_argument('--output-dir', type=Path, required=True)
    parser.add_argument('--runs', type=int, default=10, help='cold starts per state')
    parser.add_argument('--query-runs', type=int, default=5, help='timed runs per query')
    parser.add_argument(
        '--search-queries',
        nargs='+',
        default=DEFAULT_SEARCH_QUERIES,
        help='Search terms to time with tokensave_search',
    )
    args = parser.parse_args()
    if args.binary is None:
        parser.error('--binary is required (or set TOKENSAVE_BIN)')
    binary = args.binary.resolve()
    output = args.output_dir.resolve()
    output.mkdir(parents=True, exist_ok=True)
    counters, tiktoken_version = tokenizers()

    root = Path(tempfile.mkdtemp(prefix='tokensave-footprint-'))
    try:
        project, home = root / 'project', root / 'home'
        home.mkdir()
        subprocess.run(
            ['git', 'clone', '--quiet', '--no-checkout', str(args.repo.resolve()), str(project)],
            check=True,
        )
        subprocess.run(
            ['git', '-C', str(project), 'checkout', '--quiet', '--detach', args.rev],
            check=True,
        )
        commit = subprocess.run(
            ['git', '-C', str(project), 'rev-parse', 'HEAD'],
            check=True,
            capture_output=True,
            text=True,
        ).stdout.strip()
        version = subprocess.run(
            [str(binary), '--version'],
            check=True,
            capture_output=True,
            text=True,
            env=environment(home),
        ).stdout.strip()

        result = {
            'command': [Path(sys.executable).name, *sys.argv],
            'binary_version': version,
            'binary_sha256': hashlib.sha256(binary.read_bytes()).hexdigest(),
            'repository_commit': commit,
            'host': {
                'platform': platform.platform(),
                'machine': platform.machine(),
                'processor': platform.processor(),
                'cpus': os.cpu_count(),
                'python': platform.python_version(),
            },
            'tokenizers': {
                'chars/4': 'tokensave estimate (UTF-8 bytes / 4)',
                'tiktoken': tiktoken_version,
            },
            'disclosures': [
                'OS file caches are not flushed between cold-start spawns.',
                'p95 is flagged p95_reliable=false when runs < 20.',
            ],
            'cold_start_without_index': cold_starts(binary, project, home, args.runs),
        }
        started = time.perf_counter()
        subprocess.run(
            [str(binary), 'init', str(project), '--no-git-hook', '--cpu-usage', 'balanced'],
            check=True,
            env=environment(home),
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        result['init'] = {
            'wall_ms': round((time.perf_counter() - started) * 1000, 1),
            'tokensave_dir_bytes': directory_bytes(project / '.tokensave'),
        }
        result['footprint'] = footprint(binary, project, home, output, counters)
        result['cold_start_with_index'] = cold_starts(binary, project, home, args.runs)
        result['query_latency'] = query_latency(
            binary, project, home, args.query_runs, args.search_queries
        )
    finally:
        shutil.rmtree(root, ignore_errors=True)
    (output / 'results.json').write_text(json.dumps(result, indent=2) + '\n', encoding='utf-8')
    print(json.dumps(result['footprint'], indent=2))


if __name__ == '__main__':
    main()
