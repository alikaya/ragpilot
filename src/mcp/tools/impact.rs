use std::collections::HashSet;

use serde_json::json;

use super::McpContext;
use crate::mcp::protocol::{McpRequest, McpResponse};
use crate::parser::{CallRef, Symbol};

pub fn tool_definitions() -> Vec<serde_json::Value> {
    vec![json!({
        "name": "impact_analyze",
        "description": "What a change to these symbols or files would affect, transitively (call graph + imports). Use before refactoring.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "symbols": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Symbol names to analyze"
                },
                "paths": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "File paths to analyze"
                }
            }
        }
    })]
}

/// A symbol reached by walking incoming call edges from the changed set.
struct AffectedSym {
    name:     String,
    path:     String,
    line:     usize,
    distance: usize,
    via:      String,
    via_id:   String,
}

pub async fn analyze(req: &McpRequest, args: &serde_json::Value, ctx: &McpContext) -> McpResponse {
    let symbol_names: Vec<String> = args.get("symbols")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect())
        .unwrap_or_default();

    let paths: Vec<String> = args.get("paths")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect())
        .unwrap_or_default();

    if symbol_names.is_empty() && paths.is_empty() {
        return McpResponse::tool_error(req.id.clone(), "Provide at least one 'symbol' or 'path'".into());
    }

    // ── Seed set: the symbols considered "changed" ─────────────────────────
    // Explicit symbols are resolved; for paths, every symbol defined in the
    // file is a seed (changing the file may change any of them).
    let mut seeds: Vec<Symbol> = Vec::new();
    let mut unresolved: Vec<String> = Vec::new();
    for sym_name in &symbol_names {
        match ctx.symbol_graph.resolve(sym_name).await {
            Ok(matches) if !matches.is_empty() => seeds.extend(matches),
            _ => unresolved.push(sym_name.clone()),
        }
    }
    for path in &paths {
        if let Ok(syms) = ctx.symbol_graph.symbols_in_file(path).await {
            seeds.extend(syms);
        }
    }
    // Dedupe seeds by id.
    {
        let mut seen = HashSet::new();
        seeds.retain(|s| seen.insert(s.id.clone()));
    }

    let mut all_changed: Vec<String> = paths.clone();
    for s in &seeds {
        if !all_changed.contains(&s.path) {
            all_changed.push(s.path.clone());
        }
    }

    // ── Transitive caller walk (the same edges nav_call_graph uses) ────────
    // Only calls that resolve to the symbol itself are followed: one wrong
    // edge on a common name would pull in half the project two hops later.
    // Calls that merely might reach a seed are reported, not walked.
    let max_hops  = ctx.config.symbol_graph.max_depth.clamp(1, 5);
    let max_nodes = ctx.config.symbol_graph.max_nodes.max(1);

    let mut visited: HashSet<String> = seeds.iter().map(|s| s.id.clone()).collect();
    let mut affected: Vec<AffectedSym> = Vec::new();
    let mut unresolved_callers: Vec<(&Symbol, Vec<CallRef>)> = Vec::new();
    let mut frontier: Vec<Symbol> = seeds.clone();
    let mut truncated = false;

    'walk: for hop in 1..=max_hops {
        let mut next: Vec<Symbol> = Vec::new();
        for callee in &frontier {
            let Ok(callers) = ctx.symbol_graph.callers(callee).await else { continue };
            if hop == 1 && !callers.possible.is_empty() {
                if let Some(seed) = seeds.iter().find(|s| s.id == callee.id) {
                    unresolved_callers.push((seed, callers.possible));
                }
            }
            for call in callers.certain {
                if !visited.insert(call.caller_id.clone()) {
                    continue;
                }
                let (path, name) = call.split_caller();
                affected.push(AffectedSym {
                    name:     name.to_string(),
                    path:     path.to_string(),
                    line:     call.call_line,
                    distance: hop,
                    via:      callee.name.clone(),
                    via_id:   callee.id.clone(),
                });
                if let Ok(Some(sym)) = ctx.symbol_graph.symbol(&call.caller_id).await {
                    next.push(sym);
                }
                if affected.len() >= max_nodes {
                    truncated = true;
                    break 'walk;
                }
            }
        }
        frontier = next;
    }

    // ── File-level impact: caller files + import-graph dependents ──────────
    let mut affected_files: HashSet<String> = affected
        .iter()
        .map(|a| a.path.clone())
        .filter(|p| !all_changed.contains(p))
        .collect();
    if let Ok(import_affected) = ctx.impact_index.get_affected_transitive(&all_changed, max_hops).await {
        for f in import_affected {
            if !all_changed.contains(&f) {
                affected_files.insert(f);
            }
        }
    }
    let mut affected_files: Vec<String> = affected_files.into_iter().collect();
    affected_files.sort();

    // ── Breaking signals: per changed symbol, its real direct callers ──────
    let mut breaking_signals: Vec<String> = Vec::new();
    for seed in &seeds {
        let direct: Vec<&AffectedSym> = affected
            .iter()
            .filter(|a| a.distance == 1 && a.via_id == seed.id)
            .collect();
        if direct.is_empty() {
            continue;
        }
        let files: HashSet<&str> = direct.iter().map(|a| a.path.as_str()).collect();
        let mut names: Vec<String> = direct.iter().map(|a| a.name.clone()).collect();
        names.sort();
        names.dedup();
        let sample = names.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
        let more = if names.len() > 3 { format!(", +{} more", names.len() - 3) } else { String::new() };
        breaking_signals.push(format!(
            "Changing '{}' ({}, {}) impacts {} direct caller(s) in {} file(s): {}{}",
            seed.name, seed.kind, seed.path, direct.len(), files.len(), sample, more
        ));
    }
    for name in &unresolved {
        breaking_signals.push(format!(
            "Symbol '{}' was not found in the symbol graph — impact for it is unknown (re-run rag_ensure_index or check the name)",
            name
        ));
    }
    for (seed, calls) in &unresolved_callers {
        let files: HashSet<&str> = calls.iter().map(|c| c.split_caller().0).collect();
        breaking_signals.push(format!(
            "{} more call(s) to a '{}' in {} file(s) could not be resolved and may reach {} — not followed; nav_symbol_resolve lists them",
            calls.len(), seed.name, files.len(), seed.path
        ));
    }
    for name in &symbol_names {
        let paths: Vec<&str> = seeds.iter().filter(|s| s.name.eq_ignore_ascii_case(name)).map(|s| s.path.as_str()).collect();
        if paths.len() > 1 {
            breaking_signals.push(format!(
                "Note: '{}' has {} definitions and all of them were analyzed; pass 'paths' to narrow it down", name, paths.len()
            ));
        }
    }

    let affected_symbols: Vec<serde_json::Value> = affected
        .iter()
        .map(|a| json!({
            "symbol":    a.name,
            "path":      a.path,
            "call_line": a.line,
            "distance":  a.distance,
            "via":       a.via,
        }))
        .collect();

    let output = json!({
        "changed_paths":     all_changed,
        "affected_files":    affected_files,
        "affected_symbols":  affected_symbols,
        "breaking_signals":  breaking_signals,
        "truncated":         truncated,
    });

    McpResponse::tool_text(req.id.clone(), serde_json::to_string_pretty(&output).unwrap_or_default())
}
