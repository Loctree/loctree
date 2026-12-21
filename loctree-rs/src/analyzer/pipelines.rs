use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use globset::GlobSet;
use serde_json::json;

use crate::analyzer::classify::{ArtifactFenceStats, event_is_indexed, event_source_class};
use crate::analyzer::coverage::CommandUsage;
use crate::analyzer::for_ai::has_tauri_stack;
use crate::types::{FileAnalysis, PayloadMap};
use once_cell::sync::Lazy;
use std::env;

#[path = "proxy_bridges.rs"]
pub mod proxy_bridges;

pub use proxy_bridges::{
    BridgeEdge, BridgeEndpoint, BridgeKind, BrokenHop, BrokenReason, BrokenSide, ConvergenceGroup,
    DeclaredService, InvokeArgValidation, PipelineHop, PipelineVerdict, ProxyRule, ResolutionState,
    SealedPipeline, SealedPipelineReport, UnifiedRoute, bridge_edges_to_cross_boundary,
    build_sealed_pipelines, build_sealed_pipelines_with_reader, collect_unified_routes,
    cross_boundary_edges_for_snapshot, extract_bridge_edges, extract_bridge_edges_with_reader,
    is_test_route_file, load_configured_peer_roots, parse_declared_services, parse_proxy_rules,
    validate_invoke_args,
};

fn normalize_event(name: &str) -> String {
    resolve_event_alias(name)
        .chars()
        .map(|c| {
            if c.is_alphanumeric() {
                c.to_ascii_lowercase()
            } else if c == '*' {
                // Keep wildcards for dynamic pattern matching
                '*'
            } else {
                '_'
            }
        })
        .collect::<String>()
}

/// Check if two event patterns match, considering wildcards (*) for dynamic patterns.
/// Examples:
///   - "event" matches "event" (exact)
///   - "event_*" matches "event_123" (pattern)
///   - "event_*" matches "event_*" (same pattern)
fn events_match(pattern1: &str, pattern2: &str) -> bool {
    // Exact match
    if pattern1 == pattern2 {
        return true;
    }

    // Check if either is a dynamic pattern (contains *)
    if !pattern1.contains('*') && !pattern2.contains('*') {
        return false;
    }

    // Convert patterns to regex-like matching
    let p1_parts: Vec<&str> = pattern1.split('*').collect();
    let p2_parts: Vec<&str> = pattern2.split('*').collect();

    // If both have same structure and non-wildcard parts match, they match
    if p1_parts.len() == p2_parts.len() {
        return p1_parts.iter().zip(p2_parts.iter()).all(|(a, b)| a == b);
    }

    false
}

/// Optional event aliasing via env `LOCT_EVENT_ALIASES` (comma or semicolon separated `old=new`).
/// Helps bridge cross-language or naming-drifted events (e.g., rust://foo=tauri://foo).
static EVENT_ALIASES: Lazy<std::collections::HashMap<String, String>> = Lazy::new(|| {
    let mut map = std::collections::HashMap::new();
    if let Ok(raw) = env::var("LOCT_EVENT_ALIASES") {
        for pair in raw.split([',', ';']) {
            let trimmed = pair.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some((from, to)) = trimmed.split_once('=') {
                map.insert(from.trim().to_lowercase(), to.trim().to_string());
            }
        }
    }
    map
});

fn resolve_event_alias(name: &str) -> String {
    let lower = name.to_lowercase();
    if let Some(alias) = EVENT_ALIASES.get(&lower) {
        alias.clone()
    } else {
        name.to_string()
    }
}

fn is_in_scope(path: &str, focus: &Option<GlobSet>, exclude: &Option<GlobSet>) -> bool {
    let pb = std::path::Path::new(path);
    if let Some(ex) = exclude
        && ex.is_match(pb)
    {
        return false;
    }
    if let Some(focus_globs) = focus
        && !focus_globs.is_match(pb)
    {
        return false;
    }
    true
}

pub struct CommandMaps<'a> {
    pub fe_commands: &'a CommandUsage,
    pub be_commands: &'a CommandUsage,
    pub fe_payloads: &'a PayloadMap,
    pub be_payloads: &'a PayloadMap,
}

pub fn build_pipeline_summary(
    analyses: &[FileAnalysis],
    focus: &Option<GlobSet>,
    exclude: &Option<GlobSet>,
    fe_commands: &CommandUsage,
    be_commands: &CommandUsage,
    fe_payloads: &PayloadMap,
    be_payloads: &PayloadMap,
) -> serde_json::Value {
    build_pipeline_summary_with_roots(
        analyses,
        &[],
        focus,
        exclude,
        CommandMaps {
            fe_commands,
            be_commands,
            fe_payloads,
            be_payloads,
        },
    )
}

pub fn build_pipeline_summary_with_roots(
    analyses: &[FileAnalysis],
    roots: &[PathBuf],
    focus: &Option<GlobSet>,
    exclude: &Option<GlobSet>,
    commands: CommandMaps<'_>,
) -> serde_json::Value {
    let fe_commands = commands.fe_commands;
    let be_commands = commands.be_commands;
    let fe_payloads = commands.fe_payloads;
    let be_payloads = commands.be_payloads;
    let tauri_present = has_tauri_stack(analyses);
    let suppress_non_tauri_noise = !tauri_present
        && analyses.iter().any(|f| {
            matches!(
                f.language.as_str(),
                "ts" | "tsx"
                    | "js"
                    | "jsx"
                    | "mjs"
                    | "cjs"
                    | "swift"
                    | "rs"
                    | "rust"
                    | "py"
                    | "python"
            )
        });

    // Cross-crate Rust event constants (`pub const EVT_X: &str = "evt-x"`).
    let mut global_rust_consts: HashMap<String, String> = HashMap::new();
    for fa in analyses.iter().filter(|f| f.path.ends_with(".rs")) {
        for (k, v) in &fa.event_consts {
            global_rust_consts
                .entry(k.clone())
                .or_insert_with(|| v.clone());
        }
    }

    // Confirmed Tauri FE command sites (Level 2 anti-FP guard).
    let mut unconfirmed_sites: HashSet<(&str, usize, &str)> = HashSet::new();
    for fa in analyses {
        for call in &fa.command_calls {
            if call.unconfirmed_import {
                unconfirmed_sites.insert((fa.path.as_str(), call.line, call.name.as_str()));
            }
        }
    }

    #[derive(Clone)]
    struct Site {
        norm: String,
        raw: String,
        path: String,
        line: usize,
        awaited: bool,
        payload: Option<String>,
        dynamic: bool,
        value_kind: String,
        tauri: bool,
    }

    #[derive(Default, Clone)]
    struct EventRecord {
        raw_names: HashSet<String>,
        /// Resolved event names, as opposed to how the source spelled them
        /// (`"evt"` in Rust, `evt` in TS, `EVENT_CONST`).
        spellings: HashSet<String>,
        emitters: Vec<Site>,
        listeners: Vec<Site>,
    }

    let mut events: HashMap<String, EventRecord> = HashMap::new();
    let mut path_emit_map: HashMap<String, Vec<Site>> = HashMap::new();
    let mut spelling_groups: HashMap<String, HashSet<String>> = HashMap::new();

    let mut excluded = ArtifactFenceStats::default();
    if !suppress_non_tauri_noise {
        for analysis in analyses {
            let path = analysis.path.clone();
            if !is_in_scope(&path, focus, exclude) {
                continue;
            }
            for ev in &analysis.event_emits {
                if !event_is_indexed(ev) {
                    continue;
                }
                if let Some(recv) = ev.receiver.as_deref()
                    && !crate::semantic::tauri::event_is_tauri(analysis, ev)
                    && crate::analyzer::ast_js::config::LOGGER_EVENT_RECEIVERS
                        .iter()
                        .any(|l| recv.eq_ignore_ascii_case(l))
                {
                    continue;
                }
                let class = event_source_class(analysis, ev);
                if class.is_artifact() {
                    excluded.record(class);
                    continue;
                }
                let resolved_ev_name = if ev.kind == "emit_const_ref" || ev.kind == "emit_ident" {
                    let tail = ev.name.rsplit("::").next().unwrap_or(ev.name.as_str());
                    match global_rust_consts
                        .get(&ev.name)
                        .or_else(|| global_rust_consts.get(tail))
                    {
                        Some(val) => val.clone(),
                        None if ev.kind == "emit_const_ref" && !ev.name.contains("::") => {
                            // Unresolved bare ALL_CAPS identifier (`PORT`, etc.) is not a literal event
                            continue;
                        }
                        None => ev.name.clone(),
                    }
                } else {
                    ev.name.clone()
                };
                let raw_display = if ev.kind.ends_with("_literal") {
                    resolved_ev_name.clone()
                } else {
                    ev.raw_name
                        .as_deref()
                        .map(|r| {
                            let t = r.trim();
                            t.strip_prefix('"')
                                .and_then(|s| s.strip_suffix('"'))
                                .or_else(|| t.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
                                .unwrap_or(t)
                                .to_string()
                        })
                        .unwrap_or_else(|| resolved_ev_name.clone())
                };
                spelling_groups
                    .entry(normalize_event(&resolved_ev_name))
                    .or_default()
                    .insert(resolved_ev_name.clone());
                // Event identities are exact (apart from explicit user aliases).
                // A punctuation/case near miss may warrant review, never a match.
                let norm = resolve_event_alias(&resolved_ev_name);
                let site = Site {
                    norm: norm.clone(),
                    raw: raw_display.clone(),
                    path: path.clone(),
                    line: ev.line,
                    awaited: ev.awaited,
                    payload: ev.payload.clone(),
                    dynamic: ev.is_dynamic,
                    value_kind: ev.kind.clone(),
                    tauri: crate::semantic::tauri::event_is_tauri(analysis, ev),
                };
                path_emit_map
                    .entry(path.clone())
                    .or_default()
                    .push(site.clone());
                let rec = events.entry(norm).or_default();
                rec.raw_names.insert(raw_display);
                rec.spellings.insert(resolved_ev_name.clone());
                rec.emitters.push(site);
            }
            for ev in &analysis.event_listens {
                if !event_is_indexed(ev) {
                    continue;
                }
                let class = event_source_class(analysis, ev);
                if class.is_artifact() {
                    excluded.record(class);
                    continue;
                }
                let resolved_ev_name = if ev.kind == "listen_const_ref" || ev.kind == "listen_ident"
                {
                    let tail = ev.name.rsplit("::").next().unwrap_or(ev.name.as_str());
                    global_rust_consts
                        .get(&ev.name)
                        .or_else(|| global_rust_consts.get(tail))
                        .cloned()
                        .unwrap_or_else(|| ev.name.clone())
                } else {
                    ev.name.clone()
                };
                let raw_display = if ev.kind.ends_with("_literal") {
                    resolved_ev_name.clone()
                } else {
                    ev.raw_name
                        .as_deref()
                        .map(|r| {
                            let t = r.trim();
                            t.strip_prefix('"')
                                .and_then(|s| s.strip_suffix('"'))
                                .or_else(|| t.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
                                .unwrap_or(t)
                                .to_string()
                        })
                        .unwrap_or_else(|| resolved_ev_name.clone())
                };
                spelling_groups
                    .entry(normalize_event(&resolved_ev_name))
                    .or_default()
                    .insert(resolved_ev_name.clone());
                // Event identities are exact (apart from explicit user aliases).
                // A punctuation/case near miss may warrant review, never a match.
                let norm = resolve_event_alias(&resolved_ev_name);
                let site = Site {
                    norm: norm.clone(),
                    raw: raw_display.clone(),
                    path: path.clone(),
                    line: ev.line,
                    awaited: ev.awaited,
                    payload: ev.payload.clone(),
                    dynamic: ev.is_dynamic,
                    value_kind: ev.kind.clone(),
                    tauri: crate::semantic::tauri::event_is_tauri(analysis, ev),
                };
                let rec = events.entry(norm).or_default();
                rec.raw_names.insert(raw_display);
                rec.spellings.insert(resolved_ev_name.clone());
                rec.listeners.push(site);
            }
        }
    }

    // Post-process: match dynamic patterns with each other
    // If we have "event:*" emits and "event:*" listens, they should match
    let event_keys: Vec<String> = events.keys().cloned().collect();
    let mut matched_patterns: HashMap<String, String> = HashMap::new(); // pattern -> canonical

    for i in 0..event_keys.len() {
        for j in (i + 1)..event_keys.len() {
            let key1 = &event_keys[i];
            let key2 = &event_keys[j];

            if events_match(key1, key2) {
                // Merge these two event patterns
                let canonical = if key1.contains('*') && !key2.contains('*') {
                    key2.clone()
                } else if !key1.contains('*') && key2.contains('*') {
                    key1.clone()
                } else {
                    // Both are patterns or both are static, use the first one
                    key1.clone()
                };

                matched_patterns.insert(key1.clone(), canonical.clone());
                matched_patterns.insert(key2.clone(), canonical);
            }
        }
    }

    // Merge matched event records
    let mut merged_events: HashMap<String, EventRecord> = HashMap::new();
    for (key, mut rec) in events {
        let canonical = matched_patterns.get(&key).unwrap_or(&key).clone();
        let entry = merged_events.entry(canonical).or_default();
        entry.raw_names.extend(rec.raw_names);
        entry.spellings.extend(rec.spellings);
        entry.emitters.append(&mut rec.emitters);
        entry.listeners.append(&mut rec.listeners);
    }

    let mut event_items = Vec::new();
    let mut ghost_emits = Vec::new();
    let mut orphan_listeners = Vec::new();
    let mut risks = Vec::new();
    for (normalized, names) in spelling_groups {
        if names.len() > 1 {
            let mut aliases: Vec<_> = names.into_iter().collect();
            aliases.sort();
            risks.push(
                json!({"type": "name_mismatch", "normalized": normalized, "aliases": aliases}),
            );
        }
    }
    let mut call_payloads: PayloadMap = HashMap::new();
    let mut handler_payloads: PayloadMap = HashMap::new();
    for (name, entries) in fe_payloads {
        call_payloads
            .entry(name.clone())
            .or_default()
            .extend(entries.clone());
    }
    for (name, entries) in be_payloads {
        handler_payloads
            .entry(name.clone())
            .or_default()
            .extend(entries.clone());
    }

    for (norm, rec) in &merged_events {
        let mut emitters = rec.emitters.clone();
        emitters.sort_by(|a, b| a.path.cmp(&b.path).then(a.line.cmp(&b.line)));
        let mut listeners = rec.listeners.clone();
        listeners.sort_by(|a, b| a.path.cmp(&b.path).then(a.line.cmp(&b.line)));

        let has_emit = !emitters.is_empty();
        let has_listen = !listeners.is_empty();
        let status = match (has_emit, has_listen) {
            (true, true) => "ok",
            (true, false) => "ghost",
            (false, true) => "orphan",
            _ => "unknown",
        };

        // A mismatch is two different resolved names meeting under one
        // identity (an explicit user alias). How the source wrote the same
        // name — a quoted Rust literal, a bare TS string, a constant — is not
        // a mismatch: comparing raw spellings flagged every correctly paired
        // Rust↔TS event as a risk.
        let mut aliases: Vec<String> = rec.spellings.iter().cloned().collect();
        aliases.sort();
        if aliases.len() > 1 {
            risks.push(json!({
                "type": "name_mismatch",
                "normalized": norm,
                "aliases": aliases,
            }));
        }

        if status == "ghost" {
            for site in &emitters {
                let mut confidence = if site.tauri && !site.dynamic {
                    "medium"
                } else {
                    "low"
                };
                let mut recommendation = "verify_runtime_consumers";

                let is_literal =
                    site.value_kind.ends_with("_literal") || site.value_kind.ends_with("_const");
                let is_tauri = site.raw.contains("tauri://");
                let is_template = !is_literal && site.raw.contains('`');

                if is_tauri {
                    confidence = "low";
                    recommendation = "check_system_docs";
                } else if site.dynamic || is_template || site.raw.contains("${") {
                    confidence = "low";
                    recommendation = "verify_dynamic_value";
                } else if !is_literal {
                    // Identifier or variable that wasn't resolved to a literal
                    confidence = "low";
                    recommendation = "verify_variable_value";
                }

                ghost_emits.push(json!({
                    "name": site.raw,
                    "path": site.path,
                    "line": site.line,
                    "normalized": norm,
                    "payload": site.payload,
                    "confidence": confidence,
                    "recommendation": recommendation,
                    "action": "REVIEW",
                    "evidence": "no indexed listener found",
                    "transport": if site.tauri { "tauri" } else { "unconfirmed" },
                }));
            }
        }
        if status == "orphan" {
            for site in &listeners {
                if site.raw.starts_with("tauri://") {
                    continue;
                }
                orphan_listeners.push(json!({
                    "name": site.raw,
                    "path": site.path,
                    "line": site.line,
                    "normalized": norm,
                    "awaited": site.awaited,
                    "confidence": "low",
                    "action": "REVIEW",
                    "evidence": "no indexed emitter found",
                    "recommendation": "verify_runtime_emitters",
                }));
            }
        }

        let canonical = aliases.first().cloned().unwrap_or_else(|| norm.clone());
        event_items.push(json!({
            "name": canonical,
            "normalized": norm,
            "aliases": aliases,
            "status": status,
            "emitCount": emitters.len(),
            "listenCount": listeners.len(),
            "emitters": emitters.iter().map(|s| json!({"path": s.path, "line": s.line, "name": s.raw, "payload": s.payload})).collect::<Vec<_>>(),
            "listeners": listeners.iter().map(|s| json!({"path": s.path, "line": s.line, "name": s.raw, "awaited": s.awaited})).collect::<Vec<_>>(),
        }));
    }

    event_items.sort_by(|a, b| {
        let a_name = a["normalized"].as_str().unwrap_or("");
        let b_name = b["normalized"].as_str().unwrap_or("");
        a_name.cmp(b_name)
    });
    ghost_emits.sort_by(|a, b| {
        let a_name = a["name"].as_str().unwrap_or("");
        let b_name = b["name"].as_str().unwrap_or("");
        a_name
            .cmp(b_name)
            .then(
                a["path"]
                    .as_str()
                    .unwrap_or("")
                    .cmp(b["path"].as_str().unwrap_or("")),
            )
            .then(
                a["line"]
                    .as_u64()
                    .unwrap_or(0)
                    .cmp(&b["line"].as_u64().unwrap_or(0)),
            )
    });
    orphan_listeners.sort_by(|a, b| {
        let a_name = a["name"].as_str().unwrap_or("");
        let b_name = b["name"].as_str().unwrap_or("");
        a_name
            .cmp(b_name)
            .then(
                a["path"]
                    .as_str()
                    .unwrap_or("")
                    .cmp(b["path"].as_str().unwrap_or("")),
            )
            .then(
                a["line"]
                    .as_u64()
                    .unwrap_or(0)
                    .cmp(&b["line"].as_u64().unwrap_or(0)),
            )
    });

    // Heuristic race detection: invoke appears before any listener in same file
    // and listeners that are never awaited.
    for analysis in analyses {
        if !is_in_scope(&analysis.path, focus, exclude) {
            continue;
        }
        if analysis.command_calls.is_empty() || analysis.event_listens.is_empty() {
            continue;
        }
        let first_call = analysis
            .command_calls
            .iter()
            .min_by_key(|c| c.line)
            .cloned();
        let first_listen = analysis
            .event_listens
            .iter()
            .min_by_key(|e| e.line)
            .cloned();
        let first_awaited = analysis
            .event_listens
            .iter()
            .filter(|e| e.awaited)
            .min_by_key(|e| e.line)
            .cloned();

        if let (Some(call), Some(listen)) = (first_call.clone(), first_listen.clone())
            && call.line < listen.line
        {
            risks.push(json!({
                "type": "invoke_before_listen",
                "path": analysis.path,
                "line": call.line,
                "command": call.name,
                "details": "invoke is called before any listener is registered; event may be missed"
            }));
        }

        if let Some(listen) = first_listen {
            if !listen.awaited {
                risks.push(json!({
                    "type": "listen_not_awaited",
                    "path": analysis.path,
                    "line": listen.line,
                    "details": "listener registration is not awaited; first events may race"
                }));
            } else if let Some(call) = first_call
                && let Some(aw) = first_awaited
                && call.line < aw.line
            {
                risks.push(json!({
                    "type": "invoke_before_awaited_listen",
                    "path": analysis.path,
                    "line": call.line,
                    "details": "invoke is issued before awaited listener is registered",
                    "command": call.name,
                }));
            }
        }
    }

    // Command chains: where calls/handlers live and what they emit
    let command_names: HashSet<String> = if suppress_non_tauri_noise {
        HashSet::new()
    } else {
        fe_commands
            .keys()
            .chain(be_commands.keys())
            .cloned()
            .collect()
    };
    let mut chains = Vec::new();
    let total_commands = command_names.len();
    for name in &command_names {
        let calls: Vec<_> = fe_commands
            .get(name)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|(p, l, alias)| {
                is_in_scope(p, focus, exclude)
                    && !unconfirmed_sites.contains(&(p.as_str(), *l, alias.as_str()))
            })
            .collect();
        let handlers: Vec<_> = be_commands
            .get(name)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|(p, _, _)| is_in_scope(p, focus, exclude))
            .collect();
        if calls.is_empty() && handlers.is_empty() {
            continue;
        }

        let mut handler_emits = Vec::new();
        for (path, _line, handler_name) in &handlers {
            if let Some(evts) = path_emit_map.get(path) {
                for evt in evts {
                    handler_emits.push(json!({
                        "name": evt.raw,
                        "normalized": evt.norm,
                        "path": path,
                        "line": evt.line,
                        "handler": handler_name,
                        "payload": evt.payload,
                    }));
                }
            }
        }

        let status = if handlers.is_empty() && !calls.is_empty() {
            "missing_handler"
        } else if calls.is_empty() && !handlers.is_empty() {
            "unused_handler"
        } else {
            "ok"
        };

        chains.push(json!({
            "name": name,
            "status": status,
            "callCount": calls.len(),
            "handlerCount": handlers.len(),
            "calls": calls.iter().map(|(p,l,alias)| {
                let payload = call_payloads
                    .get(name)
                    .and_then(|entries| entries.iter().find(|(pp,ll,_)| pp == p && *ll == *l))
                    .and_then(|(_,_,pl)| pl.clone());
                json!({"path": p, "line": l, "alias": alias, "payload": payload})
            }).collect::<Vec<_>>(),
            "handlers": handlers.iter().map(|(p,l,alias)| {
                let payload = handler_payloads
                    .get(name)
                    .and_then(|entries| entries.iter().find(|(pp,ll,_)| pp == p && *ll == *l))
                    .and_then(|(_,_,pl)| pl.clone());
                json!({"path": p, "line": l, "name": alias, "payload": payload})
            }).collect::<Vec<_>>(),
            "handlerEmits": handler_emits,
        }));
    }
    chains.sort_by(|a, b| {
        let a_name = a["name"].as_str().unwrap_or("");
        let b_name = b["name"].as_str().unwrap_or("");
        a_name.cmp(b_name)
    });

    // Rust channels: file-local lexical endpoints. Cross-file names and types
    // never establish transport identity. A channel
    // is the backend's own event bus; a send with no indexed receiver is the
    // Rust twin of a ghost emit.
    #[derive(Default)]
    struct ChannelRecord {
        flavor: String,
        inferred: bool,
        creators: Vec<serde_json::Value>,
        senders: Vec<serde_json::Value>,
        receivers: Vec<serde_json::Value>,
    }
    let mut channel_records: std::collections::BTreeMap<(String, String), ChannelRecord> =
        std::collections::BTreeMap::new();
    let mut unresolved_channel_ops = Vec::new();
    for analysis in analyses {
        if !is_in_scope(&analysis.path, focus, exclude) {
            continue;
        }
        for op in &analysis.channel_ops {
            let site = json!({
                "path": analysis.path,
                "line": op.line,
                "binding": op.binding,
                "method": op.method,
                "payload": op.payload,
                "inferred": op.inferred,
                "flavor": op.flavor,
                "evidence": if op.inferred { "unresolved_endpoint_observation" } else { "lexical_endpoint_observation" },
                "runtime_proven": false,
            });
            if op.inferred || op.name.starts_with("channel:?") {
                let mut unresolved = site;
                unresolved["op"] = json!(op.op);
                unresolved["name"] = json!(op.name);
                unresolved_channel_ops.push(unresolved);
                continue;
            }
            let record = channel_records
                .entry((analysis.path.clone(), op.name.clone()))
                .or_default();
            if record.flavor.is_empty() || record.flavor == "unknown" {
                record.flavor = op.flavor.clone();
            }
            record.inferred |= op.inferred;
            match op.op.as_str() {
                "create" => record.creators.push(site),
                "send" => record.senders.push(site),
                _ => record.receivers.push(site),
            }
        }
    }
    let mut channel_items = Vec::new();
    let (mut ok_count, mut send_only, mut recv_only, mut created_only) =
        (0usize, 0usize, 0usize, 0usize);
    for ((path, name), record) in channel_records {
        let status = if !record.senders.is_empty() && !record.receivers.is_empty() {
            ok_count += 1;
            "observed_both"
        } else if !record.senders.is_empty() {
            send_only += 1;
            "send_only"
        } else if !record.receivers.is_empty() {
            recv_only += 1;
            "recv_only"
        } else {
            created_only += 1;
            "created_only"
        };
        channel_items.push(json!({
            "name": name,
            "path": path,
            "evidence": "lexical_endpoint_observations",
            "runtime_proven": false,
            "flavor": record.flavor,
            "status": status,
            "inferred": record.inferred,
            "creators": record.creators,
            "senders": record.senders,
            "receivers": record.receivers,
        }));
    }
    let channel_stats = json!({
        "channels": channel_items.len(),
        "observedBoth": ok_count,
        "sendOnly": send_only,
        "recvOnly": recv_only,
        "createdOnly": created_only,
        "unresolved": unresolved_channel_ops.len(),
    });

    let stats = json!({
        "emitters": merged_events.values().map(|r| r.emitters.len()).sum::<usize>(),
        "listeners": merged_events.values().map(|r| r.listeners.len()).sum::<usize>(),
        "distinctEmitted": merged_events.values().filter(|r| !r.emitters.is_empty()).count(),
        "distinctListened": merged_events.values().filter(|r| !r.listeners.is_empty()).count(),
        "matched": merged_events.values().filter(|r| !r.emitters.is_empty() && !r.listeners.is_empty()).count(),
        "ghostCount": ghost_emits.len(),
        "orphanCount": orphan_listeners.len(),
    });

    let sealed_report = if roots.is_empty() {
        build_sealed_pipelines_with_reader(analyses, roots, &|_| None)
    } else {
        build_sealed_pipelines(analyses, roots)
    };
    for p in &sealed_report.pipelines {
        if let Some(bh) = &p.broken_hop
            && matches!(
                bh.reason,
                BrokenReason::ArgKeyMismatch | BrokenReason::MissingRequiredArg
            )
        {
            risks.push(json!({
                "type": bh.reason,
                "path": bh.file,
                "line": bh.line,
                "pipeline": p.name,
                "details": bh.detail,
            }));
        }
    }

    json!({
        "events": {
            "items": event_items,
            "ghostEmits": ghost_emits,
            "orphanListeners": orphan_listeners,
            "stats": stats,
            "excluded": excluded,
        },
        "commands": {
            "chains": chains,
            "stats": {
                "total": total_commands,
                "withCalls": if suppress_non_tauri_noise { 0 } else { fe_commands.len() },
                "withHandlers": if suppress_non_tauri_noise { 0 } else { be_commands.len() },
            }
        },
        "channels": {
            "items": channel_items,
            "unresolved": unresolved_channel_ops,
            "stats": channel_stats,
        },
        "risks": risks,
        "tauriStack": tauri_present,
        "sealedPipelines": sealed_report.pipelines,
        "bridgeEdges": sealed_report.bridge_edges,
        "convergences": sealed_report.convergences,
        "paramSyntaxDrifts": sealed_report.param_syntax_drifts,
        "verdictSummary": {
            "closed": sealed_report.closed_count,
            "open": sealed_report.open_count,
            "externalBoundary": sealed_report.external_boundary_count,
            "dynamic": sealed_report.dynamic_count,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{CommandRef, EventRef, FileAnalysis};

    fn mk_event(name: &str, line: usize, kind: &str, awaited: bool) -> EventRef {
        EventRef {
            raw_name: Some(name.to_string()),
            name: name.to_string(),
            line,
            kind: kind.to_string(),
            awaited,
            payload: None,
            is_dynamic: false,
            receiver: None,
        }
    }

    fn mk_channel(name: &str, op: &str, line: usize, binding: &str) -> crate::types::ChannelRef {
        crate::types::ChannelRef {
            name: name.to_string(),
            op: op.to_string(),
            flavor: "mpsc".to_string(),
            binding: Some(binding.to_string()),
            method: None,
            line,
            payload: None,
            inferred: false,
        }
    }

    /// File-local observations never pair by cross-file names or payload types.
    /// A send with no local receiver stays send_only; inferred sites are listed
    /// under unresolved, retaining raw navigation without claiming closure.
    #[test]
    fn channels_do_not_pair_across_files_and_name_send_only() {
        let fe_commands: HashMap<String, Vec<(String, usize, String)>> = HashMap::new();
        let be_commands: HashMap<String, Vec<(String, usize, String)>> = HashMap::new();
        let fe_payloads: HashMap<String, Vec<(String, usize, Option<String>)>> = HashMap::new();
        let be_payloads: HashMap<String, Vec<(String, usize, Option<String>)>> = HashMap::new();

        let mut producer = FileAnalysis::new("src/producer.rs".into());
        producer
            .channel_ops
            .push(mk_channel("channel:take", "create", 3, "take_tx, take_rx"));
        producer
            .channel_ops
            .push(mk_channel("channel:take", "send", 9, "take_tx"));
        producer
            .channel_ops
            .push(mk_channel("channel:ghost", "send", 12, "ghost_tx"));
        producer
            .channel_ops
            .push(mk_channel("channel:?tx", "send", 15, "tx"));
        let mut consumer = FileAnalysis::new("src/consumer.rs".into());
        consumer
            .channel_ops
            .push(mk_channel("channel:take", "recv", 20, "take_rx"));

        let summary = build_pipeline_summary(
            &[producer, consumer],
            &None,
            &None,
            &fe_commands,
            &be_commands,
            &fe_payloads,
            &be_payloads,
        );
        let channels = &summary["channels"];
        assert_eq!(channels["stats"]["channels"], 3, "{channels}");
        assert_eq!(channels["stats"]["observedBoth"], 0);
        assert_eq!(channels["stats"]["sendOnly"], 2);
        assert_eq!(channels["stats"]["unresolved"], 1);
        let items = channels["items"].as_array().expect("items");
        let take = items
            .iter()
            .find(|c| c["name"] == "channel:take" && c["path"] == "src/producer.rs")
            .expect("take channel");
        assert_eq!(take["status"], "send_only");
        assert_eq!(take["senders"][0]["path"], "src/producer.rs");
        assert!(take["receivers"].as_array().expect("receivers").is_empty());
        let ghost = items
            .iter()
            .find(|c| c["name"] == "channel:ghost")
            .expect("ghost channel");
        assert_eq!(ghost["status"], "send_only");
        assert_eq!(channels["unresolved"][0]["name"], "channel:?tx");
    }

    #[test]
    fn detects_ghost_orphan_and_command_chain_status() {
        let mut fe_commands: HashMap<String, Vec<(String, usize, String)>> = HashMap::new();
        fe_commands.insert(
            "unified_ai_chat".into(),
            vec![("src/frontend.ts".into(), 3, "unified_ai_chat".into())],
        );
        fe_commands.insert(
            "missing_cmd".into(),
            vec![("src/frontend.ts".into(), 4, "missing_cmd".into())],
        );

        let mut be_commands: HashMap<String, Vec<(String, usize, String)>> = HashMap::new();
        be_commands.insert(
            "unified_ai_chat".into(),
            vec![("src/backend.rs".into(), 15, "unified_ai_chat".into())],
        );
        be_commands.insert(
            "unused_cmd".into(),
            vec![("src/backend.rs".into(), 20, "unused_cmd".into())],
        );

        let fe_payloads: HashMap<String, Vec<(String, usize, Option<String>)>> = HashMap::new();
        let be_payloads: HashMap<String, Vec<(String, usize, Option<String>)>> = HashMap::new();

        // FE file with matching emit/listen
        let mut fe = FileAnalysis::new("src/frontend.ts".into());
        fe.event_emits
            .push(mk_event("sample://ok", 10, "emit_literal", false));
        fe.event_listens
            .push(mk_event("sample://ok", 5, "listen_literal", true));
        fe.command_calls.push(CommandRef {
            name: "unified_ai_chat".into(),
            exposed_name: None,
            line: 3,
            generic_type: None,
            payload: None,
            plugin_name: None,
            unconfirmed_import: false,
        });

        // BE file emitting ghost event and handling command
        let mut be = FileAnalysis::new("src/backend.rs".into());
        be.event_emits
            .push(mk_event("sample://ghost", 20, "emit_literal", false));
        be.command_handlers.push(CommandRef {
            name: "unified_ai_chat".into(),
            exposed_name: None,
            line: 15,
            generic_type: None,
            payload: None,
            plugin_name: None,
            unconfirmed_import: false,
        });

        // Racy file: invoke before listener and not awaited
        let mut racy = FileAnalysis::new("src/racy.ts".into());
        racy.command_calls.push(CommandRef {
            name: "racy_cmd".into(),
            exposed_name: None,
            line: 1,
            generic_type: None,
            payload: None,
            plugin_name: None,
            unconfirmed_import: false,
        });
        racy.event_listens
            .push(mk_event("sample://racy", 10, "listen_literal", false));

        let analyses = vec![fe, be, racy];
        let summary = build_pipeline_summary(
            &analyses,
            &None,
            &None,
            &fe_commands,
            &be_commands,
            &fe_payloads,
            &be_payloads,
        );

        let events = summary["events"]
            .as_object()
            .expect("events section present");
        let ghost = events["ghostEmits"]
            .as_array()
            .expect("ghostEmits array present");
        assert!(ghost.iter().any(|g| g["name"] == "sample://ghost"));

        let orphans = events["orphanListeners"]
            .as_array()
            .expect("orphanListeners array present");
        assert!(orphans.iter().any(|o| o["name"] == "sample://racy"));

        let chains = summary["commands"]["chains"]
            .as_array()
            .expect("chains array");
        let status_map: HashMap<_, _> = chains
            .iter()
            .map(|c| {
                (
                    c.get("name").and_then(|n| n.as_str()).unwrap_or_default(),
                    c.get("status").and_then(|s| s.as_str()).unwrap_or_default(),
                )
            })
            .collect();
        assert_eq!(status_map.get("unified_ai_chat"), Some(&"ok"));
        assert_eq!(status_map.get("missing_cmd"), Some(&"missing_handler"));
        assert_eq!(status_map.get("unused_cmd"), Some(&"unused_handler"));

        let risks = summary["risks"].as_array().expect("risks array present");
        assert!(risks.iter().any(|r| r["type"] == "invoke_before_listen"));
        assert!(risks.iter().any(|r| r["type"] == "listen_not_awaited"));
    }

    #[test]
    fn detects_name_mismatch_risk() {
        // Test event with multiple aliases should trigger name_mismatch risk
        // Both normalize to "user_created" but have different raw names
        let mut fe = FileAnalysis::new("src/app.ts".into());
        fe.event_emits
            .push(mk_event("user-created", 10, "emit_literal", false));
        fe.event_emits
            .push(mk_event("user_created", 20, "emit_literal", false));
        fe.event_listens
            .push(mk_event("user-created", 5, "listen_literal", false));

        let analyses = vec![fe];
        let fe_commands: HashMap<String, Vec<(String, usize, String)>> = HashMap::new();
        let be_commands: HashMap<String, Vec<(String, usize, String)>> = HashMap::new();
        let fe_payloads: HashMap<String, Vec<(String, usize, Option<String>)>> = HashMap::new();
        let be_payloads: HashMap<String, Vec<(String, usize, Option<String>)>> = HashMap::new();

        let summary = build_pipeline_summary(
            &analyses,
            &None,
            &None,
            &fe_commands,
            &be_commands,
            &fe_payloads,
            &be_payloads,
        );

        let risks = summary["risks"].as_array().expect("risks array");
        assert!(risks.iter().any(|r| r["type"] == "name_mismatch"));
    }

    #[test]
    fn ghost_emit_tauri_url_low_confidence() {
        // Ghost emit with tauri:// should have low confidence
        let mut be = FileAnalysis::new("src/backend.rs".into());
        be.event_emits
            .push(mk_event("tauri://focus", 10, "emit_literal", false));

        let analyses = vec![be];
        let fe_commands: HashMap<String, Vec<(String, usize, String)>> = HashMap::new();
        let be_commands: HashMap<String, Vec<(String, usize, String)>> = HashMap::new();
        let fe_payloads: HashMap<String, Vec<(String, usize, Option<String>)>> = HashMap::new();
        let be_payloads: HashMap<String, Vec<(String, usize, Option<String>)>> = HashMap::new();

        let summary = build_pipeline_summary(
            &analyses,
            &None,
            &None,
            &fe_commands,
            &be_commands,
            &fe_payloads,
            &be_payloads,
        );

        let events = summary["events"].as_object().expect("events section");
        let ghost = events["ghostEmits"].as_array().expect("ghostEmits array");
        let tauri_ghost = ghost.iter().find(|g| g["name"] == "tauri://focus");
        assert!(tauri_ghost.is_some());
        assert_eq!(tauri_ghost.unwrap()["confidence"], "low");
        assert_eq!(tauri_ghost.unwrap()["recommendation"], "check_system_docs");
    }

    #[test]
    fn ghost_emit_template_low_confidence() {
        // Ghost emit with template string should have low confidence
        let mut be = FileAnalysis::new("src/backend.rs".into());
        be.event_emits.push(EventRef {
            raw_name: Some("`user:${id}`".to_string()),
            name: "`user:${id}`".to_string(),
            line: 15,
            kind: "emit_template".to_string(),
            awaited: false,
            payload: None,
            is_dynamic: false,
            receiver: None,
        });

        let analyses = vec![be];
        let fe_commands: HashMap<String, Vec<(String, usize, String)>> = HashMap::new();
        let be_commands: HashMap<String, Vec<(String, usize, String)>> = HashMap::new();
        let fe_payloads: HashMap<String, Vec<(String, usize, Option<String>)>> = HashMap::new();
        let be_payloads: HashMap<String, Vec<(String, usize, Option<String>)>> = HashMap::new();

        let summary = build_pipeline_summary(
            &analyses,
            &None,
            &None,
            &fe_commands,
            &be_commands,
            &fe_payloads,
            &be_payloads,
        );

        let events = summary["events"].as_object().expect("events section");
        let ghost = events["ghostEmits"].as_array().expect("ghostEmits array");
        assert!(!ghost.is_empty());
        let template_ghost = &ghost[0];
        assert_eq!(template_ghost["confidence"], "low");
        assert_eq!(template_ghost["recommendation"], "verify_dynamic_value");
    }

    #[test]
    fn dynamic_event_pattern_matching() {
        // Test that dynamic patterns match each other
        // Rust: format!("ai-stream-token:{}", req_id)
        // TypeScript: `ai-stream-token:${requestId}`
        let mut be = FileAnalysis::new("src/backend.rs".into());
        be.event_emits.push(EventRef {
            raw_name: Some("format!(\"ai-stream-token:{}\")".to_string()),
            name: "ai-stream-token:*".to_string(), // normalized pattern with *
            line: 10,
            kind: "emit_dynamic".to_string(),
            awaited: false,
            payload: None,
            is_dynamic: true,
            receiver: None,
        });

        let mut fe = FileAnalysis::new("src/frontend.ts".into());
        fe.event_listens.push(EventRef {
            raw_name: Some("`ai-stream-token:${...}`".to_string()),
            name: "ai-stream-token:*".to_string(), // normalized pattern with *
            line: 20,
            kind: "listen_dynamic".to_string(),
            awaited: false,
            payload: None,
            is_dynamic: true,
            receiver: None,
        });

        let analyses = vec![be, fe];
        let fe_commands: HashMap<String, Vec<(String, usize, String)>> = HashMap::new();
        let be_commands: HashMap<String, Vec<(String, usize, String)>> = HashMap::new();
        let fe_payloads: HashMap<String, Vec<(String, usize, Option<String>)>> = HashMap::new();
        let be_payloads: HashMap<String, Vec<(String, usize, Option<String>)>> = HashMap::new();

        let summary = build_pipeline_summary(
            &analyses,
            &None,
            &None,
            &fe_commands,
            &be_commands,
            &fe_payloads,
            &be_payloads,
        );

        let events = summary["events"].as_object().expect("events section");
        let items = events["items"].as_array().expect("items array");

        // Should have exactly one merged event (dynamic patterns matched)
        assert_eq!(
            items.len(),
            1,
            "Dynamic patterns should be merged into one event"
        );

        let event = &items[0];
        assert_eq!(
            event["status"], "ok",
            "Dynamic pattern event should be matched (ok status)"
        );
        assert_eq!(event["emitCount"], 1);
        assert_eq!(event["listenCount"], 1);

        // Should not have orphan listeners or ghost emits
        let orphans = events["orphanListeners"]
            .as_array()
            .expect("orphanListeners");
        let ghosts = events["ghostEmits"].as_array().expect("ghostEmits");
        assert_eq!(
            orphans.len(),
            0,
            "Dynamic patterns should not create orphan listeners"
        );
        assert_eq!(
            ghosts.len(),
            0,
            "Dynamic patterns should not create ghost emits"
        );
    }

    #[test]
    fn ghost_emit_identifier_low_confidence() {
        // Ghost emit with identifier (not literal) should have low confidence
        let mut be = FileAnalysis::new("src/backend.rs".into());
        be.event_emits.push(EventRef {
            raw_name: Some("EVENT_NAME".to_string()),
            name: "EVENT_NAME".to_string(),
            line: 20,
            kind: "emit_ident".to_string(),
            awaited: false,
            payload: None,
            is_dynamic: false,
            receiver: None,
        });

        let analyses = vec![be];
        let fe_commands: HashMap<String, Vec<(String, usize, String)>> = HashMap::new();
        let be_commands: HashMap<String, Vec<(String, usize, String)>> = HashMap::new();
        let fe_payloads: HashMap<String, Vec<(String, usize, Option<String>)>> = HashMap::new();
        let be_payloads: HashMap<String, Vec<(String, usize, Option<String>)>> = HashMap::new();

        let summary = build_pipeline_summary(
            &analyses,
            &None,
            &None,
            &fe_commands,
            &be_commands,
            &fe_payloads,
            &be_payloads,
        );

        let events = summary["events"].as_object().expect("events section");
        let ghost = events["ghostEmits"].as_array().expect("ghostEmits array");
        assert!(!ghost.is_empty());
        let ident_ghost = &ghost[0];
        assert_eq!(ident_ghost["confidence"], "low");
        assert_eq!(ident_ghost["recommendation"], "verify_variable_value");
    }

    #[test]
    fn orphan_listener_tauri_url_skipped() {
        // Orphan listeners with tauri:// should be skipped
        let mut fe = FileAnalysis::new("src/app.ts".into());
        fe.event_listens.push(mk_event(
            "tauri://window-created",
            10,
            "listen_literal",
            false,
        ));

        let analyses = vec![fe];
        let fe_commands: HashMap<String, Vec<(String, usize, String)>> = HashMap::new();
        let be_commands: HashMap<String, Vec<(String, usize, String)>> = HashMap::new();
        let fe_payloads: HashMap<String, Vec<(String, usize, Option<String>)>> = HashMap::new();
        let be_payloads: HashMap<String, Vec<(String, usize, Option<String>)>> = HashMap::new();

        let summary = build_pipeline_summary(
            &analyses,
            &None,
            &None,
            &fe_commands,
            &be_commands,
            &fe_payloads,
            &be_payloads,
        );

        let events = summary["events"].as_object().expect("events section");
        let orphans = events["orphanListeners"]
            .as_array()
            .expect("orphanListeners array");
        // tauri:// should not be in orphans
        assert!(
            !orphans
                .iter()
                .any(|o| o["name"] == "tauri://window-created")
        );
    }
    #[test]
    fn d30_gaps_are_review_evidence_and_artifacts_do_not_close_product_gaps() {
        let mut app = FileAnalysis::new("src/events.ts".into());
        app.event_emits
            .push(mk_event("ready", 1, "emit_literal", false));
        app.event_emits
            .push(mk_event("paired", 2, "emit_literal", false));
        app.event_listens
            .push(mk_event("paired", 3, "listen_literal", false));
        app.event_listens
            .push(mk_event("only-listen", 4, "listen_literal", false));
        app.string_literals.push(crate::types::StringLiteral {
            value: "only-listen".into(),
            line: 4,
        });
        let mut vendor = FileAnalysis::new("vendor/bundle.min.js".into());
        vendor
            .event_listens
            .push(mk_event("ready", 1, "listen_literal", false));
        vendor
            .event_emits
            .push(mk_event("vendor-noise", 2, "emit_literal", false));
        let empty = HashMap::new();
        let empty_payloads = HashMap::new();
        let summary = build_pipeline_summary(
            &[app, vendor],
            &None,
            &None,
            &empty,
            &empty,
            &empty_payloads,
            &empty_payloads,
        );
        let events = &summary["events"];
        let ghosts = events["ghostEmits"]
            .as_array()
            .expect("D30 fixture contract");
        assert_eq!(ghosts.len(), 1, "{summary}");
        assert_eq!(ghosts[0]["name"], "ready");
        assert_eq!(ghosts[0]["recommendation"], "verify_runtime_consumers");
        assert_ne!(ghosts[0]["confidence"], "high");
        assert_eq!(ghosts[0]["evidence"], "no indexed listener found");
        assert_eq!(
            events["orphanListeners"]
                .as_array()
                .expect("D30 fixture contract")
                .len(),
            1
        );
        assert!(
            events["items"]
                .as_array()
                .expect("D30 fixture contract")
                .iter()
                .any(|e| e["name"] == "paired" && e["status"] == "ok")
        );
    }

    #[test]
    fn same_event_written_as_rust_literal_ts_string_and_const_is_not_a_mismatch() {
        let mut be = FileAnalysis::new("src-tauri/src/lib.rs".into());
        let mut emit = mk_event("phone-call-saved", 556, "emit_literal", false);
        emit.raw_name = Some("\"phone-call-saved\"".to_string());
        be.event_emits.push(emit);
        let mut const_emit = mk_event("phone-call-saved", 600, "emit_const", false);
        const_emit.raw_name = Some("PHONE_CALL_SAVED".to_string());
        be.event_emits.push(const_emit);
        let mut fe = FileAnalysis::new("src/engine.ts".into());
        fe.event_listens
            .push(mk_event("phone-call-saved", 2654, "listen_literal", false));

        let empty_cmds: HashMap<String, Vec<(String, usize, String)>> = HashMap::new();
        let empty_payloads: HashMap<String, Vec<(String, usize, Option<String>)>> = HashMap::new();
        let summary = build_pipeline_summary(
            &[be, fe],
            &None,
            &None,
            &empty_cmds,
            &empty_cmds,
            &empty_payloads,
            &empty_payloads,
        );

        let risks = summary["risks"].as_array().expect("risks array");
        assert!(
            !risks.iter().any(|r| r["type"] == "name_mismatch"),
            "one event spelled three ways is not a name mismatch: {risks:?}"
        );
    }
}
