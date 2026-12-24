//! Static (per-repo) query catalog used by the Criterion bench.
//!
//! Queries are sampled deterministically (sorted by node ID) from the indexed
//! graph so calls receive valid IDs and qualified names.

use serde_json::{json, Value};
use tokensave_core::tokensave::TokenSave;
use tokensave_core::types::NodeKind;

#[derive(Clone)]
pub enum QueryKind {
    Read,
    Write {
        scratch_path: String,
        init_content: String,
    },
}

#[derive(Clone)]
pub struct Query {
    pub label: &'static str,
    pub tool: &'static str,
    pub args: Value,
    pub kind: QueryKind,
}

impl Query {
    fn read(label: &'static str, tool: &'static str, args: Value) -> Self {
        Self {
            label,
            tool,
            args,
            kind: QueryKind::Read,
        }
    }

    fn write(
        label: &'static str,
        tool: &'static str,
        args: Value,
        scratch_path: String,
        init_content: String,
    ) -> Self {
        Self {
            label,
            tool,
            args,
            kind: QueryKind::Write {
                scratch_path,
                init_content,
            },
        }
    }
}

pub struct ToolGroup {
    pub tool: &'static str,
    pub queries: Vec<Query>,
}

pub struct QueryContext {
    pub function_ids: Vec<String>,
    pub struct_ids: Vec<String>,
    pub any_ids: Vec<String>,
    pub function_qnames: Vec<String>,
    pub dir_prefixes: Vec<String>,
}

impl QueryContext {
    fn pick(slice: &[String], i: usize) -> Option<String> {
        if slice.is_empty() {
            None
        } else {
            Some(slice[i % slice.len()].clone())
        }
    }
}

pub async fn build_context(cg: &TokenSave) -> QueryContext {
    let mut all = cg.get_all_nodes().await.unwrap_or_default();
    // Deterministic ordering independent of DB iteration order.
    all.sort_by(|a, b| a.id.cmp(&b.id));

    let mut function_ids = Vec::new();
    let mut struct_ids = Vec::new();
    let mut function_qnames = Vec::new();
    let mut any_ids = Vec::new();

    for n in &all {
        any_ids.push(n.id.clone());
        match n.kind {
            NodeKind::Function | NodeKind::Method => {
                function_ids.push(n.id.clone());
                if !n.qualified_name.is_empty() && function_qnames.len() < 64 {
                    function_qnames.push(n.qualified_name.clone());
                }
            }
            NodeKind::Struct | NodeKind::Class => {
                struct_ids.push(n.id.clone());
            }
            _ => {}
        }
    }

    function_ids.truncate(64);
    struct_ids.truncate(64);
    any_ids.truncate(64);

    let files = cg.get_all_files().await.unwrap_or_default();
    let mut dir_prefixes: Vec<String> = files
        .iter()
        .filter_map(|f| f.path.split('/').next().map(str::to_string))
        .collect();
    dir_prefixes.sort();
    dir_prefixes.dedup();
    dir_prefixes.truncate(5);

    QueryContext {
        function_ids,
        struct_ids,
        any_ids,
        function_qnames,
        dir_prefixes,
    }
}

fn five<F: FnMut(usize) -> Query>(mut f: F) -> Vec<Query> {
    (0..5).map(&mut f).collect()
}

fn dir(ctx: &QueryContext, i: usize) -> String {
    if ctx.dir_prefixes.is_empty() {
        "src".to_string()
    } else {
        ctx.dir_prefixes[i % ctx.dir_prefixes.len()].clone()
    }
}

pub const SCRATCH_DIR: &str = ".tokensave-bench-scratch";

fn scratch(name: &str) -> String {
    format!("{SCRATCH_DIR}/{name}")
}

pub fn build_queries(ctx: &QueryContext) -> Vec<ToolGroup> {
    let search_terms = ["main", "init", "parse", "error", "config"];
    let context_tasks = [
        "How is configuration loaded at startup?",
        "Where are command-line arguments parsed?",
        "How are errors defined and propagated?",
        "How is logging configured?",
        "How are tests organized?",
    ];
    let kinds_for_largest = [
        json!(["function"]),
        json!(["method"]),
        json!(["struct"]),
        json!(["class"]),
        json!(["module"]),
    ];
    let file_globs = ["**/*.rs", "**/*.c", "**/*.py", "**/*.js", "**/*.ts"];
    let rank_kinds = ["calls", "uses", "contains", "extends", "implements"];

    let mut groups: Vec<ToolGroup> = Vec::new();

    groups.push(ToolGroup {
        tool: "tokensave_search",
        queries: five(|i| {
            Query::read(
                "term",
                "tokensave_search",
                json!({ "query": search_terms[i], "limit": 20 }),
            )
        }),
    });

    groups.push(ToolGroup {
        tool: "tokensave_context",
        queries: five(|i| {
            Query::read(
                "task",
                "tokensave_context",
                json!({ "task": context_tasks[i], "max_nodes": 20 }),
            )
        }),
    });

    if !ctx.function_ids.is_empty() {
        groups.push(ToolGroup {
            tool: "tokensave_callers",
            queries: five(|i| {
                Query::read(
                    "by_id",
                    "tokensave_callers",
                    json!({ "node_id": QueryContext::pick(&ctx.function_ids, i).unwrap_or_default(), "max_depth": 3 }),
                )
            }),
        });

        groups.push(ToolGroup {
            tool: "tokensave_callees",
            queries: five(|i| {
                Query::read(
                    "by_id",
                    "tokensave_callees",
                    json!({ "node_id": QueryContext::pick(&ctx.function_ids, i).unwrap_or_default(), "max_depth": 3 }),
                )
            }),
        });

        groups.push(ToolGroup {
            tool: "tokensave_signature",
            queries: five(|i| {
                Query::read(
                    "by_id",
                    "tokensave_signature",
                    json!({ "id": QueryContext::pick(&ctx.function_ids, i).unwrap_or_default() }),
                )
            }),
        });

        groups.push(ToolGroup {
            tool: "tokensave_impact",
            queries: five(|i| {
                Query::read(
                    "by_id",
                    "tokensave_impact",
                    json!({ "node_id": QueryContext::pick(&ctx.function_ids, i).unwrap_or_default(), "max_depth": 2 }),
                )
            }),
        });

        groups.push(ToolGroup {
            tool: "tokensave_body",
            queries: five(|i| {
                Query::read(
                    "by_id",
                    "tokensave_body",
                    json!({ "id": QueryContext::pick(&ctx.function_ids, i).unwrap_or_default() }),
                )
            }),
        });
    }

    if !ctx.any_ids.is_empty() {
        groups.push(ToolGroup {
            tool: "tokensave_node",
            queries: five(|i| {
                Query::read(
                    "by_id",
                    "tokensave_node",
                    json!({ "id": QueryContext::pick(&ctx.any_ids, i).unwrap_or_default() }),
                )
            }),
        });
    }

    if !ctx.function_qnames.is_empty() {
        groups.push(ToolGroup {
            tool: "tokensave_by_qualified_name",
            queries: five(|i| {
                Query::read(
                    "qname",
                    "tokensave_by_qualified_name",
                    json!({ "qualified_name": QueryContext::pick(&ctx.function_qnames, i).unwrap_or_default() }),
                )
            }),
        });
    }

    groups.push(ToolGroup {
        tool: "tokensave_files",
        queries: five(|i| {
            Query::read(
                "glob",
                "tokensave_files",
                json!({ "pattern": file_globs[i] }),
            )
        }),
    });

    groups.push(ToolGroup {
        tool: "tokensave_complexity",
        queries: {
            let mut v = Vec::with_capacity(5);
            v.push(Query::read("all", "tokensave_complexity", json!({ "limit": 20 })));
            for i in 0..4 {
                v.push(Query::read(
                    "scoped",
                    "tokensave_complexity",
                    json!({ "path": dir(ctx, i), "limit": 20 }),
                ));
            }
            v
        },
    });

    groups.push(ToolGroup {
        tool: "tokensave_doc_coverage",
        queries: {
            let mut v = vec![Query::read("all", "tokensave_doc_coverage", json!({}))];
            for i in 0..4 {
                v.push(Query::read(
                    "scoped",
                    "tokensave_doc_coverage",
                    json!({ "path": dir(ctx, i) }),
                ));
            }
            v
        },
    });

    groups.push(ToolGroup {
        tool: "tokensave_largest",
        queries: five(|i| {
            Query::read(
                "by_kind",
                "tokensave_largest",
                json!({ "kinds": kinds_for_largest[i].clone(), "limit": 20 }),
            )
        }),
    });

    groups.push(ToolGroup {
        tool: "tokensave_hotspots",
        queries: five(|i| {
            Query::read(
                "limit",
                "tokensave_hotspots",
                json!({ "limit": 10 + (i as u32) * 10 }),
            )
        }),
    });

    groups.push(ToolGroup {
        tool: "tokensave_god_class",
        queries: five(|i| {
            Query::read(
                "threshold",
                "tokensave_god_class",
                json!({ "min_methods": 5 + (i as u32) * 5 }),
            )
        }),
    });

    groups.push(ToolGroup {
        tool: "tokensave_module_api",
        queries: five(|i| {
            Query::read(
                "scoped",
                "tokensave_module_api",
                json!({ "path": dir(ctx, i) }),
            )
        }),
    });

    if !ctx.struct_ids.is_empty() {
        groups.push(ToolGroup {
            tool: "tokensave_derives",
            queries: five(|i| {
                Query::read(
                    "by_id",
                    "tokensave_derives",
                    json!({ "id": QueryContext::pick(&ctx.struct_ids, i).unwrap_or_default() }),
                )
            }),
        });
    }

    groups.push(ToolGroup {
        tool: "tokensave_dead_code",
        queries: five(|i| {
            Query::read(
                "scoped",
                "tokensave_dead_code",
                json!({ "path": dir(ctx, i) }),
            )
        }),
    });

    groups.push(ToolGroup {
        tool: "tokensave_rank",
        queries: five(|i| {
            Query::read(
                "by_kind",
                "tokensave_rank",
                json!({ "edge_kind": rank_kinds[i], "limit": 20 }),
            )
        }),
    });

    groups.push(ToolGroup {
        tool: "tokensave_coupling",
        queries: five(|i| {
            Query::read(
                "scoped",
                "tokensave_coupling",
                json!({ "path": dir(ctx, i), "limit": 20 }),
            )
        }),
    });

    groups.push(ToolGroup {
        tool: "tokensave_circular",
        queries: five(|i| {
            Query::read(
                "depth",
                "tokensave_circular",
                json!({ "max_depth": 4 + (i as u32) * 2 }),
            )
        }),
    });

    groups.push(ToolGroup {
        tool: "tokensave_str_replace",
        queries: five(|i| {
            let path = scratch(&format!("str_replace_{i}.txt"));
            let body = "ALPHA\nBETA\nGAMMA\nDELTA\n".repeat(1 + i * 4);
            let content = format!("{body}TARGET_{i}\nTAIL\n");
            Query::write(
                "vary_size",
                "tokensave_str_replace",
                json!({
                    "path": path,
                    "old_str": format!("TARGET_{i}"),
                    "new_str": format!("REPLACED_{i}"),
                }),
                path.clone(),
                content,
            )
        }),
    });

    groups.push(ToolGroup {
        tool: "tokensave_multi_str_replace",
        queries: five(|i| {
            let path = scratch(&format!("multi_{i}.txt"));
            let n = i + 1;
            let mut content = String::new();
            let mut replacements = Vec::with_capacity(n);
            for k in 0..n {
                content.push_str(&format!("MARK_{k}\nfiller line {k}\n"));
                replacements.push([format!("MARK_{k}"), format!("DONE_{k}")]);
            }
            Query::write(
                "n_repls",
                "tokensave_multi_str_replace",
                json!({ "path": path, "replacements": replacements }),
                path.clone(),
                content,
            )
        }),
    });

    groups.push(ToolGroup {
        tool: "tokensave_insert_at",
        queries: five(|i| {
            let path = scratch(&format!("insert_{i}.txt"));
            let lines: Vec<String> = (0..5).map(|k| format!("LINE_{k}")).collect();
            let content = format!("{}\n", lines.join("\n"));
            Query::write(
                "by_anchor",
                "tokensave_insert_at",
                json!({
                    "path": path,
                    "anchor": format!("LINE_{i}"),
                    "content": "// inserted by bench\n",
                    "before": false,
                }),
                path.clone(),
                content,
            )
        }),
    });

    if ast_grep_on_path() {
        groups.push(ToolGroup {
            tool: "tokensave_ast_grep_rewrite",
            queries: five(|i| {
                let path = scratch(&format!("ast_grep_{i}.rs"));
                let content = format!("pub fn bench_target_{i}() {{\n    let _ = {i};\n}}\n");
                Query::write(
                    "rename_fn",
                    "tokensave_ast_grep_rewrite",
                    json!({
                        "path": path,
                        "pattern": format!("fn bench_target_{i}() {{ $$$BODY }}"),
                        "rewrite": format!("fn bench_renamed_{i}() {{ $$$BODY }}"),
                    }),
                    path.clone(),
                    content,
                )
            }),
        });
    }

    groups
}

fn ast_grep_on_path() -> bool {
    use std::sync::OnceLock;
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        std::process::Command::new("ast-grep")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
    })
}
