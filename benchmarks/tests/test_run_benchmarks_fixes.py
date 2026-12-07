"""Regression tests for methodological fixes in benchmarks/run_benchmarks.py."""
import importlib.util
import os
from pathlib import Path
import tempfile
import unittest
from unittest import mock

SPEC = importlib.util.spec_from_file_location(
    "run_benchmarks",
    Path(__file__).resolve().parents[1] / "run_benchmarks.py",
)
bench = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(bench)


class RunBenchmarksMethodologicalTests(unittest.TestCase):
    def test_skip_clone_raises_when_missing(self):
        with tempfile.TemporaryDirectory() as tmp:
            with mock.patch.dict(os.environ, {"TOKENSAVE_BENCH_REPOS_DIR": tmp}):
                with self.assertRaises(FileNotFoundError):
                    bench.clone_repo("fastapi", "https://example.invalid/repo", True)

    def test_pinned_repos_have_explicit_refs(self):
        for name, (url, ref, _commit) in bench.PINNED_REPOS.items():
            self.assertTrue(url.startswith("https://"), name)
            self.assertTrue(ref, f"{name} must have a pinned ref")

    def test_isolated_env_disables_telemetry_and_redirects_home(self):
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp) / "iso"
            env = bench.isolated_tokensave_env(home, cpu_usage="balanced")
            self.assertEqual(env["HOME"], str(home))
            self.assertEqual(env["TOKENSAVE_TELEMETRY"], "off")
            self.assertEqual(env["TOKENSAVE_UPDATE_CHECK"], "off")
            self.assertEqual(env["DO_NOT_TRACK"], "1")
            self.assertTrue((home / ".tokensave" / "config.toml").is_file())

    def test_mcp_error_detection_catches_jsonrpc_and_tool_errors(self):
        self.assertTrue(bench.TokensaveMcp.is_error({"error": {"code": -1, "message": "boom"}}))
        self.assertTrue(bench.TokensaveMcp.is_error({"result": {"isError": True}}))
        self.assertFalse(bench.TokensaveMcp.is_error({"result": {"content": []}}))


if __name__ == "__main__":
    unittest.main()
