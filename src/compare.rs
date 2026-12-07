//! Baseline comparison and regression detection for CI and release gating.
//!
//! Supports comparing:
//! 1. Two `tokensave-benchmarks/1` retrieval or MCP result JSONs.
//! 2. A current `RetrievalSuiteResult` against a historical December 6, 2026
//!    `summary.json` baseline (by repository id).

use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegressionConfig {
    /// Maximum tolerated increase in context tokens or latency (percent, e.g. 10.0 = +10%).
    pub max_latency_regression_pct: f64,
    /// Maximum tolerated drop in mean savings percentage points (e.g. 1.5 = -1.5 pp).
    pub max_savings_drop_pp: f64,
    /// Fail if empty-context query count increases (prevents hidden quality regressions).
    pub fail_on_empty_query_increase: bool,
}

impl Default for RegressionConfig {
    fn default() -> Self {
        Self {
            max_latency_regression_pct: 15.0,
            max_savings_drop_pp: 1.5,
            fail_on_empty_query_increase: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetricDelta {
    pub metric: String,
    pub baseline: f64,
    pub candidate: f64,
    pub delta: f64,
    pub delta_pct: Option<f64>,
    pub regressed: bool,
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ComparisonReport {
    pub baseline_label: String,
    pub candidate_label: String,
    pub deltas: Vec<MetricDelta>,
    pub disclosures: Vec<String>,
    pub passed: bool,
}

/// Compares a candidate JSON result file against a baseline JSON result file.
pub fn compare_files(
    baseline_path: &Path,
    candidate_path: &Path,
    repo_id: Option<&str>,
    cfg: &RegressionConfig,
) -> std::result::Result<ComparisonReport, String> {
    let base_raw = std::fs::read_to_string(baseline_path)
        .map_err(|e| format!("read baseline {}: {e}", baseline_path.display()))?;
    let cand_raw = std::fs::read_to_string(candidate_path)
        .map_err(|e| format!("read candidate {}: {e}", candidate_path.display()))?;

    let base: Value = serde_json::from_str(&base_raw).map_err(|e| format!("parse baseline: {e}"))?;
    let cand: Value =
        serde_json::from_str(&cand_raw).map_err(|e| format!("parse candidate: {e}"))?;

    let mut deltas = Vec::new();
    let mut disclosures = Vec::new();

    // Case A: Candidate is a tokensave-benchmarks/1 retrieval suite and baseline
    // is the historical Dec 6 summary.json (has top-level "repos" array).
    if base.get("repos").and_then(Value::as_array).is_some()
        && cand.get("manifest").and_then(|m| m.get("suite")).and_then(Value::as_str)
            == Some("retrieval")
    {
        let target_id = repo_id
            .map(str::to_string)
            .or_else(|| cand.get("project_name").and_then(Value::as_str).map(str::to_string))
            .ok_or("cannot determine repository id for comparison")?;
        let base_repo = base["repos"]
            .as_array()
            .and_then(|arr| arr.iter().find(|r| r.get("id").and_then(Value::as_str) == Some(&target_id)))
            .ok_or_else(|| format!("repo '{target_id}' not found in historical baseline"))?;

        disclosures.push(format!(
            "Comparing against historical baseline {} ({}) — different hardware/architecture may affect index time.",
            base.get("binary").and_then(Value::as_str).unwrap_or("unknown"),
            base.get("date").and_then(Value::as_str).unwrap_or("unknown"),
        ));

        let b_sav = base_repo["mean_savings_pct"].as_f64().unwrap_or(0.0);
        let c_sav = cand["median_mean_savings_pct"].as_f64().unwrap_or(0.0);
        deltas.push(MetricDelta {
            metric: format!("{target_id}.mean_savings_pct"),
            baseline: b_sav,
            candidate: c_sav,
            delta: c_sav - b_sav,
            delta_pct: pct_change(b_sav, c_sav),
            regressed: (b_sav - c_sav) > cfg.max_savings_drop_pp,
            note: Some("percentage points; drop > threshold fails".into()),
        });

        let b_with = base_repo["total_with"].as_f64().unwrap_or(0.0);
        let c_with = cand["median_total_with"].as_f64().unwrap_or(0.0);
        let with_pct = pct_change(b_with, c_with);
        deltas.push(MetricDelta {
            metric: format!("{target_id}.total_context_tokens"),
            baseline: b_with,
            candidate: c_with,
            delta: c_with - b_with,
            delta_pct: with_pct,
            regressed: false,
            note: Some("informational; check alongside nodes_returned to avoid silent recall loss".into()),
        });

        let b_idx = base_repo["index_seconds"].as_f64().unwrap_or(0.0);
        let c_idx = cand["median_index_seconds"].as_f64().unwrap_or(0.0);
        let idx_pct = pct_change(b_idx, c_idx);
        deltas.push(MetricDelta {
            metric: format!("{target_id}.index_seconds"),
            baseline: b_idx,
            candidate: c_idx,
            delta: c_idx - b_idx,
            delta_pct: idx_pct,
            regressed: idx_pct.is_some_and(|p| p > cfg.max_latency_regression_pct),
            note: Some("median initial index wall time".into()),
        });

        let passed = deltas.iter().all(|d| !d.regressed);
        return Ok(ComparisonReport {
            baseline_label: format!(
                "{} ({})",
                base.get("binary").and_then(Value::as_str).unwrap_or("baseline"),
                base.get("date").and_then(Value::as_str).unwrap_or("unknown")
            ),
            candidate_label: format!(
                "core {} / mcp {} ({})",
                cand["manifest"]["build"]["core_version"].as_str().unwrap_or("?"),
                cand["manifest"]["build"]["mcp_version"].as_str().unwrap_or("?"),
                cand["manifest"]["execution"]["mode"].as_str().unwrap_or("?")
            ),
            deltas,
            disclosures,
            passed,
        });
    }

    // Case B: Two tokensave-benchmarks/1 results of the same suite.
    let suite = cand["manifest"]["suite"].as_str().unwrap_or("unknown");
    let base_suite = base["manifest"]["suite"].as_str().unwrap_or("unknown");
    if suite != base_suite {
        return Err(format!(
            "cannot compare different suites: baseline={base_suite}, candidate={suite}"
        ));
    }

    if base["manifest"]["build"]["db_backend"] != cand["manifest"]["build"]["db_backend"] {
        disclosures.push(format!(
            "Database backend differs: baseline={} vs candidate={}",
            base["manifest"]["build"]["db_backend"], cand["manifest"]["build"]["db_backend"]
        ));
    }
    if base["manifest"]["execution"]["mode"] != cand["manifest"]["execution"]["mode"] {
        disclosures.push(format!(
            "Execution mode differs: baseline={} vs candidate={}",
            base["manifest"]["execution"]["mode"], cand["manifest"]["execution"]["mode"]
        ));
    }

    match suite {
        "retrieval" => {
            let b_sav = base["median_mean_savings_pct"].as_f64().unwrap_or(0.0);
            let c_sav = cand["median_mean_savings_pct"].as_f64().unwrap_or(0.0);
            deltas.push(MetricDelta {
                metric: "mean_savings_pct".into(),
                baseline: b_sav,
                candidate: c_sav,
                delta: c_sav - b_sav,
                delta_pct: pct_change(b_sav, c_sav),
                regressed: (b_sav - c_sav) > cfg.max_savings_drop_pp,
                note: None,
            });

            let b_idx = base["median_index_seconds"].as_f64().unwrap_or(0.0);
            let c_idx = cand["median_index_seconds"].as_f64().unwrap_or(0.0);
            let idx_pct = pct_change(b_idx, c_idx);
            deltas.push(MetricDelta {
                metric: "index_seconds".into(),
                baseline: b_idx,
                candidate: c_idx,
                delta: c_idx - b_idx,
                delta_pct: idx_pct,
                regressed: idx_pct.is_some_and(|p| p > cfg.max_latency_regression_pct),
                note: None,
            });

            if cfg.fail_on_empty_query_increase {
                let b_empty = base["runs"][0]["report"]["aggregate"]["empty_queries"]
                    .as_f64()
                    .unwrap_or(0.0);
                let c_empty = cand["runs"][0]["report"]["aggregate"]["empty_queries"]
                    .as_f64()
                    .unwrap_or(0.0);
                deltas.push(MetricDelta {
                    metric: "empty_queries".into(),
                    baseline: b_empty,
                    candidate: c_empty,
                    delta: c_empty - b_empty,
                    delta_pct: None,
                    regressed: c_empty > b_empty,
                    note: Some("retrieval quality guard: empty-context query count must not increase".into()),
                });
            }
        }
        "mcp" => {
            for section in ["direct_handler", "mcp_inprocess_roundtrip"] {
                if let (Some(b_arr), Some(c_arr)) = (
                    base.get(section).and_then(Value::as_array),
                    cand.get(section).and_then(Value::as_array),
                ) {
                    for b_item in b_arr {
                        let Some(tool) = b_item.get("tool").and_then(Value::as_str) else {
                            continue;
                        };
                        if let Some(c_item) =
                            c_arr.iter().find(|x| x.get("tool").and_then(Value::as_str) == Some(tool))
                        {
                            let bp = b_item["summary"]["p50_us"].as_f64().unwrap_or(0.0);
                            let cp = c_item["summary"]["p50_us"].as_f64().unwrap_or(0.0);
                            let pct = pct_change(bp, cp);
                            deltas.push(MetricDelta {
                                metric: format!("{section}.{tool}.p50_us"),
                                baseline: bp,
                                candidate: cp,
                                delta: cp - bp,
                                delta_pct: pct,
                                regressed: pct.is_some_and(|p| p > cfg.max_latency_regression_pct),
                                note: None,
                            });
                        }
                    }
                }
            }
        }
        "index" => {
            for field in ["cold_full_index", "warm_noop_sync", "incremental_edit_sync"] {
                let bp = base[field]["p50_us"].as_f64().unwrap_or(0.0);
                let cp = cand[field]["p50_us"].as_f64().unwrap_or(0.0);
                let pct = pct_change(bp, cp);
                deltas.push(MetricDelta {
                    metric: format!("{field}.p50_us"),
                    baseline: bp,
                    candidate: cp,
                    delta: cp - bp,
                    delta_pct: pct,
                    regressed: pct.is_some_and(|p| p > cfg.max_latency_regression_pct),
                    note: None,
                });
            }
        }
        _ => return Err(format!("unsupported suite for comparison: {suite}")),
    }

    let passed = deltas.iter().all(|d| !d.regressed);
    Ok(ComparisonReport {
        baseline_label: baseline_path.display().to_string(),
        candidate_label: candidate_path.display().to_string(),
        deltas,
        disclosures,
        passed,
    })
}

fn pct_change(baseline: f64, candidate: f64) -> Option<f64> {
    if baseline.abs() < f64::EPSILON {
        None
    } else {
        Some(((candidate - baseline) / baseline) * 100.0)
    }
}
