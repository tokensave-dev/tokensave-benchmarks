"""Summarise a retrieval benchmark run directory (see `tokensave-bench retrieval-repos`) into summary.json.

For each repository: median and range over the runs (independent index builds) of the
total tokens without and with TokenSave, and of the mean per-question saving; per question,
the median tokens without and with, plus determinism and quality indicators.
Optionally emits the stable website JSON format (`--website-out`).

Usage:
    python3 benchmarks/retrieval/summarize.py <output-dir> [--website-out retrieval.json]
"""
from __future__ import annotations

import argparse
import json
import statistics
from pathlib import Path

REPO_METADATA = {
    "tokensave": {
        "name": "TokenSave",
        "language": "Rust",
        "url": "https://github.com/tokensave-dev/tokensave-cli",
    },
    "fastapi": {
        "name": "FastAPI",
        "language": "Python",
        "url": "https://github.com/fastapi/fastapi",
    },
    "ripgrep": {
        "name": "ripgrep",
        "language": "Rust",
        "url": "https://github.com/BurntSushi/ripgrep",
    },
    "vue-core": {
        "name": "Vue core",
        "language": "TypeScript",
        "url": "https://github.com/vuejs/core",
    },
}


def summarize_dir(out: Path) -> tuple[dict, dict]:
    lines = (out / "run-info.txt").read_text(encoding="utf-8").splitlines()
    header = dict(
        line.split(": ", 1)
        for line in lines
        if ": " in line and "=" not in line.split(": ", 1)[0]
    )
    runs: dict[str, dict] = {}
    for line in lines:
        if " run=" not in line:
            continue
        name, *fields = line.split()
        f = dict(field.split("=", 1) for field in fields)
        runs.setdefault(
            name,
            {
                "ref": f["ref"],
                "commit": f["commit"],
                "files": int(f["files"]),
                "index_s": [],
                "results": [],
            },
        )
        runs[name]["index_s"].append(float(f["init_s"]))
        runs[name]["results"].append(
            json.loads((out / f"{name}-run{f['run']}.json").read_text(encoding="utf-8"))
        )

    med = statistics.median
    repos = []
    website_repos = []
    for name, r in runs.items():
        totals_without = [x["aggregate"]["total_baseline_tokens"] for x in r["results"]]
        totals_with = [x["aggregate"]["total_context_tokens"] for x in r["results"]]
        savings = [x["aggregate"]["mean_savings_pct"] for x in r["results"]]
        empty_counts = [
            sum(1 for q in x["results"] if q.get("nodes_returned", 0) == 0)
            for x in r["results"]
        ]
        deterministic = (
            min(totals_without) == max(totals_without)
            and min(totals_with) == max(totals_with)
        )
        questions = []
        website_results = []
        for i, q in enumerate(r["results"][0]["results"]):
            without = [x["results"][i]["baseline_tokens"] for x in r["results"]]
            with_ = [x["results"][i]["context_tokens"] for x in r["results"]]
            nodes = [x["results"][i].get("nodes_returned", 0) for x in r["results"]]
            questions.append(
                {
                    "task": q["task"],
                    "without": int(med(without)),
                    "with": int(med(with_)),
                    "without_range": [min(without), max(without)],
                    "with_range": [min(with_), max(with_)],
                    "nodes_returned_median": int(med(nodes)),
                }
            )
            website_results.append(
                {
                    "task": q["task"],
                    "without": int(med(without)),
                    "with": int(med(with_)),
                }
            )

        index_med = round(med(r["index_s"]), 1)
        tot_without_med = int(med(totals_without))
        tot_with_med = int(med(totals_with))
        sav_med = round(med(savings), 1)
        weighted_sav = (
            round((1.0 - tot_with_med / tot_without_med) * 100.0, 1)
            if tot_without_med > 0
            else 0.0
        )

        repos.append(
            {
                "id": name,
                "ref": r["ref"],
                "commit": r["commit"],
                "tracked_files": r["files"],
                "runs": len(r["results"]),
                "index_seconds": index_med,
                "index_seconds_range": [round(min(r["index_s"]), 2), round(max(r["index_s"]), 2)],
                "total_without": tot_without_med,
                "total_without_range": [min(totals_without), max(totals_without)],
                "total_with": tot_with_med,
                "total_with_range": [min(totals_with), max(totals_with)],
                "mean_savings_pct": sav_med,
                "mean_savings_range": [round(min(savings), 1), round(max(savings), 1)],
                "weighted_savings_pct": weighted_sav,
                "empty_queries_median": int(med(empty_counts)),
                "deterministic_tokens": deterministic,
                "questions": questions,
            }
        )

        meta_info = REPO_METADATA.get(
            name, {"name": name, "language": "Unknown", "url": ""}
        )
        website_repos.append(
            {
                "id": name,
                "name": meta_info["name"],
                "language": meta_info["language"],
                "url": meta_info["url"],
                "ref": r["ref"],
                "commit": r["commit"],
                "tracked_files": r["files"],
                "index_seconds": index_med,
                "runs": len(r["results"]),
                "results": website_results,
                "total_without": tot_without_med,
                "total_with": tot_with_med,
                "mean_savings_pct": sav_med,
            }
        )

    binary_header = header.get("binary", "")
    tokensave_ver = binary_header.split()[1] if len(binary_header.split()) >= 2 else binary_header
    profiles = header.get("profiles", "")
    cpu_usage = "balanced"
    for part in profiles.split():
        if part.startswith("cpu_usage="):
            cpu_usage = part.split("=", 1)[1]

    summary = {
        "date": header.get("date", "")[:10],
        "binary": binary_header,
        "host": header.get("host", ""),
        "runs": int(header.get("runs", "1")),
        "profiles": profiles,
        "repos": repos,
    }
    website = {
        "schema": "tokensave-website-benchmarks/1",
        "meta": {
            "date": header.get("date", "")[:10],
            "tokensave": tokensave_ver,
            "host": header.get("host", ""),
            "runs": int(header.get("runs", "1")),
            "cpu_usage": cpu_usage,
            "max_nodes": 20,
            "source": "https://github.com/tokensave-dev/tokensave-benchmarks",
        },
        "repos": website_repos,
    }
    return summary, website


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output_dir", type=Path)
    parser.add_argument(
        "--website-out",
        type=Path,
        help="Optional path to write the stable website JSON format (retrieval.json)",
    )
    args = parser.parse_args()

    summary, website = summarize_dir(args.output_dir)
    (args.output_dir / "summary.json").write_text(
        json.dumps(summary, indent=2) + "\n", encoding="utf-8"
    )
    if args.website_out:
        args.website_out.parent.mkdir(parents=True, exist_ok=True)
        args.website_out.write_text(
            json.dumps(website, indent=2) + "\n", encoding="utf-8"
        )

    print(
        "| Repository | Tag | Without TokenSave (median) | With TokenSave (median) "
        "| Mean saving per question, median (range) | Initial index (median) | Deterministic |"
    )
    print("|---|---|---:|---:|---:|---:|---|")
    for r in summary["repos"]:
        lo, hi = r["mean_savings_range"]
        det = "yes" if r["deterministic_tokens"] else "NO"
        print(
            f"| {r['id']} | `{r['ref']}` | {r['total_without']:,} | {r['total_with']:,} "
            f"| {r['mean_savings_pct']}% ({lo}–{hi}%) | {r['index_seconds']} s | {det} |"
        )


if __name__ == "__main__":
    main()
