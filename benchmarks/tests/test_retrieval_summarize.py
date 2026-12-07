"""Tests for retrieval summarization, determinism reporting, and website export."""
import importlib.util
import json
from pathlib import Path
import tempfile
import unittest

SPEC = importlib.util.spec_from_file_location(
    "retrieval_summarize",
    Path(__file__).resolve().parents[1] / "retrieval" / "summarize.py",
)
mod = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(mod)


class RetrievalSummarizeTests(unittest.TestCase):
    def test_summarize_and_website_export_schema(self):
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp)
            (out / "run-info.txt").write_text(
                "\n".join(
                    [
                        "date: 2026-12-07T00:00:00Z",
                        "binary: tokensave-bench 0.1.0 sha256 deadbeef",
                        "host: Linux x86_64, 8 CPUs",
                        "runs: 2",
                        "profiles: cpu_usage=balanced memory_usage=balanced",
                        "ripgrep run=1 ref=16.0.0 commit=669cb4c755db20b26c3af3d923c042ae224c7496 files=231 init_s=2.0",
                        "ripgrep run=2 ref=16.0.0 commit=669cb4c755db20b26c3af3d923c042ae224c7496 files=231 init_s=2.2",
                        "done",
                    ]
                )
                + "\n",
                encoding="utf-8",
            )
            sample = {
                "results": [
                    {
                        "task": "How is configuration loaded at startup?",
                        "baseline_tokens": 1000,
                        "context_tokens": 100,
                        "savings_pct": 90.0,
                        "files_referenced": 2,
                        "nodes_returned": 5,
                    }
                ],
                "aggregate": {
                    "queries": 1,
                    "total_baseline_tokens": 1000,
                    "total_context_tokens": 100,
                    "mean_savings_pct": 90.0,
                },
            }
            for run in (1, 2):
                (out / f"ripgrep-run{run}.json").write_text(
                    json.dumps(sample), encoding="utf-8"
                )

            summary, website = mod.summarize_dir(out)
            self.assertEqual(summary["runs"], 2)
            self.assertTrue(summary["repos"][0]["deterministic_tokens"])
            self.assertEqual(summary["repos"][0]["empty_queries_median"], 0)
            self.assertEqual(summary["repos"][0]["weighted_savings_pct"], 90.0)

            self.assertEqual(website["schema"], "tokensave-website-benchmarks/1")
            self.assertEqual(website["meta"]["cpu_usage"], "balanced")
            self.assertEqual(website["repos"][0]["id"], "ripgrep")
            self.assertEqual(website["repos"][0]["name"], "ripgrep")
            self.assertEqual(website["repos"][0]["results"][0]["without"], 1000)
            self.assertEqual(website["repos"][0]["results"][0]["with"], 100)


if __name__ == "__main__":
    unittest.main()
