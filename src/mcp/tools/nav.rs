use serde_json::json;

use super::McpContext;
use crate::mcp::protocol::{McpRequest, McpResponse};
use crate::parser::{CallRef, Symbol};
use crate::store::symbol_graph::Callers;

pub fn tool_definitions() -> Vec<serde_json::Value> {
    vec![
        json!({
            "name": "nav_symbol_resolve",
            "description": "Where a symbol is defined, with its call graph edges. called_by: calls that resolve to this definition. possible_callers: same name, receiver type unknown — verify before relying on them.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "symbol": { "type": "string", "description": "Symbol name to look up" }
                },
                "required": ["symbol"]
            }
        }),
        json!({
            "name": "nav_call_graph",
            "description": "Return the call graph around a symbol: what it calls and what calls it (called_by is resolved, possible_callers is not).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "symbol": { "type": "string" },
                    "depth":  { "type": "integer", "default": 2 }
                },
                "required": ["symbol"]
            }
        }),
    ]
}

// ─── nav_symbol_resolve ──────────────────────────────────────────────────────

pub async fn symbol_resolve(req: &McpRequest, args: &serde_json::Value, ctx: &McpContext) -> McpResponse {
    let symbol = match args.get("symbol").and_then(|v| v.as_str()) {
        Some(s) => s.to_string(),
        None    => return McpResponse::tool_error(req.id.clone(), "Missing 'symbol'".into()),
    };

    let matches = match ctx.symbol_graph.resolve(&symbol).await {
        Ok(m)  => m,
        Err(e) => return McpResponse::tool_error(req.id.clone(), format!("Symbol resolve error: {e}")),
    };

    if matches.is_empty() {
        return McpResponse::tool_text(
            req.id.clone(),
            format!("Symbol '{}' not found. Run 'ragpilot init' to build the symbol index.", symbol),
        );
    }

    // For each match, also get call edges
    let mut results = Vec::new();
    for sym in &matches {
        let callees = ctx.symbol_graph.callees(&sym.id).await.unwrap_or_default();
        let callers = ctx.symbol_graph.callers(sym).await.unwrap_or_default();

        let mut entry = json!({
            "symbol":     sym.name,
            "kind":       sym.kind,
            "path":       sym.path,
            "start_line": sym.start_line,
            "end_line":   sym.end_line,
            "calls":      callees.iter().map(|c| json!({
                "symbol": c.name, "line": c.line
            })).collect::<Vec<_>>(),
        });
        describe_callers(&mut entry, sym, &callers);
        results.push(entry);
    }

    McpResponse::tool_text(req.id.clone(), serde_json::to_string_pretty(&results).unwrap_or_default())
}

/// Most `possible_callers` listed per symbol. A `get` on an untyped receiver
/// can match hundreds of calls; past this point grep is the better tool.
const MAX_POSSIBLE: usize = 30;

/// Most further call lines listed for one caller.
const MAX_MORE_LINES: usize = 20;

/// Add the incoming calls to a symbol's entry: `called_by` holds calls that
/// resolve to this definition, `possible_callers` those that only might.
fn describe_callers(entry: &mut serde_json::Value, sym: &Symbol, callers: &Callers) {
    if !sym.container.is_empty() {
        entry["class"] = json!(sym.container.rsplit("::").next());
    }
    entry["called_by"] = json!(group_by_caller(&callers.certain));
    let mut possible = group_by_caller(&callers.possible);
    if !possible.is_empty() {
        let omitted = possible.len().saturating_sub(MAX_POSSIBLE);
        possible.truncate(MAX_POSSIBLE);
        entry["possible_callers"] = json!(possible);
        if omitted > 0 {
            entry["possible_callers_omitted"] = json!(omitted);
        }
    }
}

/// One entry per caller; a caller with several call sites carries the others
/// in `more_lines`, so a rename can reach every one of them.
fn group_by_caller(calls: &[CallRef]) -> Vec<serde_json::Value> {
    calls.chunk_by(|a, b| a.caller_id == b.caller_id).map(|group| {
        let (path, symbol) = group[0].split_caller();
        let mut lines: Vec<usize> = group.iter().map(|c| c.call_line).collect();
        lines.dedup();
        let mut entry = json!({ "symbol": symbol, "path": path, "line": lines[0] });
        if lines.len() > 1 {
            entry["more_lines"] = json!(lines[1..].iter().take(MAX_MORE_LINES).collect::<Vec<_>>());
            if lines.len() - 1 > MAX_MORE_LINES {
                entry["more_lines_omitted"] = json!(lines.len() - 1 - MAX_MORE_LINES);
            }
        }
        entry
    }).collect()
}

// ─── nav_call_graph ──────────────────────────────────────────────────────────

pub async fn call_graph(req: &McpRequest, args: &serde_json::Value, ctx: &McpContext) -> McpResponse {
    let symbol = match args.get("symbol").and_then(|v| v.as_str()) {
        Some(s) => s.to_string(),
        None    => return McpResponse::tool_error(req.id.clone(), "Missing 'symbol'".into()),
    };
    let depth = args
        .get("depth")
        .and_then(|v| v.as_u64())
        .unwrap_or(ctx.config.symbol_graph.max_depth as u64) as usize;
    let depth = depth.min(ctx.config.symbol_graph.max_depth);
    let max_nodes = ctx.config.symbol_graph.max_nodes.max(1);

    // Resolve the symbol to get its ID
    let resolved = match ctx.symbol_graph.resolve(&symbol).await {
        Ok(v)  => v,
        Err(e) => return McpResponse::tool_error(req.id.clone(), format!("Resolve error: {e}")),
    };

    if resolved.is_empty() {
        return McpResponse::tool_text(req.id.clone(),
            format!("Symbol '{}' not found in index.", symbol));
    }

    let root_sym = &resolved[0];

    // BFS outgoing calls up to `depth`
    let mut calls_bfs: Vec<serde_json::Value> = Vec::new();
    let mut visited = std::collections::HashSet::new();
    let mut frontier = vec![root_sym.id.clone()];

    let mut truncated = false;
    'walk: for _ in 0..depth {
        let mut next_frontier = Vec::new();
        for sid in &frontier {
            for edge in ctx.symbol_graph.callees(sid).await.unwrap_or_default() {
                // An unresolved callee is listed by name, without a location.
                let key = edge.symbol.as_ref().map_or(&edge.name, |s| &s.id);
                if !visited.insert(key.clone()) {
                    continue;
                }
                if calls_bfs.len() >= max_nodes {
                    truncated = true;
                    break 'walk;
                }
                calls_bfs.push(json!({
                    "symbol": edge.name,
                    "path": edge.symbol.as_ref().map_or("", |s| s.path.as_str()),
                    "line": edge.symbol.as_ref().map_or(0, |s| s.start_line),
                    "call_line": edge.line,
                }));
                next_frontier.extend(edge.symbol.map(|s| s.id));
            }
        }
        frontier = next_frontier;
    }

    let mut result = json!({
        "symbol":    root_sym.name,
        "path":      root_sym.path,
        "kind":      root_sym.kind,
        "calls":     calls_bfs,
        "truncated": truncated,
    });
    // Incoming callers (1 hop)
    let callers = ctx.symbol_graph.callers(root_sym).await.unwrap_or_default();
    describe_callers(&mut result, root_sym, &callers);
    if resolved.len() > 1 {
        result["other_definitions"] = json!(resolved[1..].iter()
            .map(|s| format!("{}:{}", s.path, s.start_line)).collect::<Vec<_>>());
    }

    McpResponse::tool_text(req.id.clone(), serde_json::to_string_pretty(&result).unwrap_or_default())
}
