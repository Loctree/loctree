//! Cross-process, proxy, queue, IPC bus, and multi-language bridge graph.
//!
//! Extracts proxy (`Nginx` / `Caddy`), service-map (`services.yaml` /
//! `port-map.json`), subprocess NDJSON RPC, JSONL event bus, Node HTTP /
//! fetch/httpx/axios/reqwest clients, Redis Streams / ARQ queues, UniFFI
//! transparent bridges, Swift XPC, C-ABI FFI, and Tauri arg-key-validated
//! pipelines into a unified [`BridgeEdge`] + [`SealedPipeline`] verdict graph.
//!
//! 𝚅𝚒𝚋𝚎𝚌𝚛𝚊𝚏𝚝𝚎𝚍. with AI Agents by Vetcoders (c)2024-2026 LibraxisAI

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use heck::{ToLowerCamelCase, ToSnakeCase};
use once_cell::sync::Lazy;
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::analyzer::for_ai::has_tauri_stack;
use crate::analyzer::py::{extract_api_router_prefixes, extract_include_router_mounts};
use crate::analyzer::swift::swift_routes::{
    ParamSyntaxDrift, RouteAuthScope, SwiftRouteExtract, canonicalize_route_params,
    detect_param_syntax_drift, extract_swift_routes_from_source, join_route_paths,
    normalize_route_path,
};
use crate::types::{CommandRef, FileAnalysis};

/// Kind of cross-language or cross-process bridge edge.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BridgeKind {
    TauriInvoke,
    TauriEvent,
    UniffiCall,
    XpcCall,
    HttpClientCall,
    SseStream,
    WebSocketRoute,
    ProxyPass,
    NdjsonRpc,
    JsonlBus,
    QueueTask,
    CAbiFfi,
    InternalCall,
}

/// Resolution confidence/status of a bridge edge target.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolutionState {
    Static,
    Dynamic,
    External,
    Missing,
}

/// One endpoint of a cross-boundary [`BridgeEdge`].
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct BridgeEndpoint {
    pub root_id: String,
    pub file: String,
    pub line: usize,
    pub symbol: String,
}

/// Directed cross-language / cross-process edge exported to Band 5 (`deep impact`)
/// and consumed by [`build_sealed_pipelines`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgeEdge {
    pub kind: BridgeKind,
    pub from: BridgeEndpoint,
    pub to: Option<BridgeEndpoint>,
    pub protocol_key: String,
    pub method: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transparent_via: Option<String>,
    pub resolution: ResolutionState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub broken_reason: Option<BrokenReason>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub external_service: Option<String>,
    #[serde(default)]
    pub is_test: bool,
}

/// Final sealed verdict for an E2E application pipeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum PipelineVerdict {
    #[serde(rename = "CLOSED")]
    Closed,
    #[serde(rename = "OPEN")]
    Open,
    #[serde(rename = "EXTERNAL_BOUNDARY")]
    ExternalBoundary,
    #[serde(rename = "DYNAMIC")]
    Dynamic,
}

/// Which side of a broken hop failed verification.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrokenSide {
    Caller,
    Handler,
}

/// Closed set of structural failure reasons on an `OPEN` pipeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrokenReason {
    MissingHandler,
    MissingListener,
    PathMismatch,
    ParamSyntaxDrift,
    ArgKeyMismatch,
    MissingRequiredArg,
    MethodMismatch,
    MissingPeerRoute,
}

/// Exact source location of the broken hop when a pipeline verdict is `OPEN`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrokenHop {
    pub file: String,
    pub line: usize,
    pub side: BrokenSide,
    pub reason: BrokenReason,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Single hop in a sealed pipeline witness chain.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PipelineHop {
    pub kind: BridgeKind,
    pub file: String,
    pub line: usize,
    pub symbol: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_line: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_symbol: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transparent_via: Option<String>,
    pub protocol_key: String,
}

/// One traced E2E pipeline from entry point to backend and optional return leg.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SealedPipeline {
    pub id: String,
    pub name: String,
    pub verdict: PipelineVerdict,
    pub hops: Vec<PipelineHop>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub broken_hop: Option<BrokenHop>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub external_service: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

/// Multiple entry points (e.g. Tauri command + Axum HTTP route) converging on
/// one shared backend endpoint or resource.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConvergenceGroup {
    pub target_file: String,
    pub target_symbol: String,
    pub target_line: usize,
    pub entries: Vec<String>,
}

/// Unified route record enriched with `[test]`, auth scope, and composed path.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnifiedRoute {
    pub framework: String,
    pub method: String,
    pub path: String,
    pub raw_path: String,
    pub normalized_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handler: Option<String>,
    pub file: String,
    pub line: usize,
    pub auth: RouteAuthScope,
    pub is_test: bool,
}

/// Output of [`build_sealed_pipelines`] and [`extract_bridge_edges`].
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SealedPipelineReport {
    pub tauri_stack: bool,
    pub pipelines: Vec<SealedPipeline>,
    pub bridge_edges: Vec<BridgeEdge>,
    pub convergences: Vec<ConvergenceGroup>,
    pub param_syntax_drifts: Vec<ParamSyntaxDrift>,
    pub closed_count: usize,
    pub open_count: usize,
    pub external_boundary_count: usize,
    pub dynamic_count: usize,
}

/// Declared external service entry parsed from `services.yaml` / `port-map.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeclaredService {
    pub name: String,
    pub port: Option<u16>,
    pub host: Option<String>,
    pub external: bool,
    pub source_file: String,
}

/// Parsed Nginx or Caddy reverse-proxy rule.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProxyRule {
    pub proxy_kind: String,
    pub file: String,
    pub line: usize,
    pub listen_port: Option<u16>,
    pub location: String,
    pub upstream_host: String,
    pub upstream_port: Option<u16>,
    pub upstream_path: String,
}

static RE_NGINX_LISTEN: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\blisten\s+(?:[0-9.*:\[\]]+:)?(\d{2,5})\b").expect("nginx listen"));
static RE_NGINX_LOCATION: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"\blocation\s+(?:=\s*|~\*?\s*|\^~\s*)?([^\s{]+)\s*\{").expect("nginx location")
});
static RE_NGINX_PROXY_PASS: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"\b(?:proxy_pass|grpc_pass)\s+(?:https?|grpc)://([^/;:\s]+)(?::(\d{2,5}))?([^;\s]*)",
    )
    .expect("nginx proxy_pass")
});
static RE_NGINX_UPSTREAM: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\bupstream\s+([A-Za-z0-9_.-]+)\s*\{").expect("nginx upstream"));
static RE_NGINX_SERVER: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"\bserver\s+([^/;:\s]+)(?::(\d{2,5}))?").expect("nginx upstream server")
});
static RE_CADDY_REVERSE_PROXY: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"\breverse_proxy\s+(?:(/[^\s{]+|@[A-Za-z0-9_.-]+)\s+)?(?:https?://)?([^\s{]+)")
        .expect("caddy reverse_proxy")
});
static RE_CADDY_MATCHER_PATH: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"^\s*(@[A-Za-z0-9_.-]+)\s+path\s+(/[^\s{]+)").expect("caddy matcher path")
});
static RE_CADDY_PATH: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"\b(?:handle_path|handle|route)\s+(/[^\s{]*)").expect("caddy route path")
});
static RE_NODE_SERVER_ROUTE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r#"(?:req\.url\s*===?\s*['"](/[^'"]*)['"]|pathname\s*===?\s*['"](/[^'"]*)['"]|\.(get|post|put|delete|patch)\s*\(\s*['"](/[^'"]*)['"])"#,
    )
    .expect("node server route")
});
static RE_HTTP_CLIENT_JS: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r#"\b(?:fetch|axios\.(?:get|post|put|delete|patch)|axios|httpx\.(?:get|post|put|delete|patch)|requests\.(?:get|post|put|delete|patch))\s*\(\s*([^,)\n]+)"#,
    )
    .expect("http client call")
});
static RE_RUST_HTTP_CALL: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r#"\.(get|post|put|delete|patch)\s*\(\s*(?:format!\s*\(\s*"([^"]+)"|"([^"]+)"|([A-Za-z_][A-Za-z0-9_.]*))"#,
    )
    .expect("rust reqwest call")
});
static RE_PY_HTTP_CALL: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r#"\b(?:httpx|requests|client|session|self\.client)\s*\.\s*(get|post|put|delete|patch)\s*\(\s*(?:f?["']([^"']+)["']|([A-Za-z_][A-Za-z0-9_.]*))"#,
    )
    .expect("py http call")
});
static RE_REDIS_XADD: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r#"\bxadd\s*\(\s*(?:["']([^"']+)["']|([A-Z0-9_]+))"#).expect("redis xadd")
});
static RE_REDIS_XREAD: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r#"\bxread(?:group)?\s*\([^)]*(?:["']([^"']+)["']|([A-Z0-9_]+))"#)
        .expect("redis xread")
});
static RE_ARQ_ENQUEUE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r#"\benqueue_job\s*\(\s*["']([A-Za-z_][A-Za-z0-9_]*)["']"#).expect("arq enqueue")
});
static RE_ARQ_WORKER_FNS: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\bfunctions\s*=\s*\[([^\]]+)\]").expect("arq worker fns"));
static RE_NDJSON_METHOD_STR: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r#"(?:"method"\s*:\s*"([A-Za-z0-9_.-]+)"|method\s*==\s*"([A-Za-z0-9_.-]+)"|case\s+"([A-Za-z0-9_.-]+)"\s*:)"#)
        .expect("ndjson method")
});
static RE_RUST_COMMAND_NEW: Lazy<Regex> =
    Lazy::new(|| Regex::new(r#"Command::new\(\s*"([^"]+)"\s*\)"#).expect("rust Command::new"));
static RE_JSONL_FILE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r#"["']([^"']*\.jsonl)["']"#).expect("jsonl path"));
static RE_C_EXTERN_FN: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r#"(?m)^\s*(?:#\[no_mangle\]\s*(?:pub\s+)?unsafe\s+extern\s+"C"\s+fn|(?:#\[no_mangle\]\s*)?(?:pub\s+)?extern\s+"C"\s+fn)\s+([A-Za-z_][A-Za-z0-9_]*)"#,
    )
    .expect("rust extern C fn")
});
static RE_SWIFT_SILGEN: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r#"@_(?:silgen_name|cdecl)\s*\(\s*"([^"]+)"\s*\)"#).expect("swift silgen/cdecl")
});
static RE_SWIFT_FUNC: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\bfunc\s+([A-Za-z_][A-Za-z0-9_]*)\s*\(").expect("swift func"));
static RE_PORT_IN_STR: Lazy<Regex> =
    Lazy::new(|| Regex::new(r":(\d{2,5})\b").expect("port in string"));
static RE_RUST_FN_CALL: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"\b([a-z_][a-z0-9_]*(?:::[a-z_][a-z0-9_]*)+|[a-z_][a-z0-9_]*)\s*\(")
        .expect("rust fn call")
});
static RE_RUST_FN_DEF: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?m)^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn\s+([a-z_][a-z0-9_]*)\s*\(")
        .expect("rust fn def")
});

/// True when a file path is a test or fixture file whose routes/pipelines
/// should be tagged `[test]` and omitted by default unless `--include-tests`.
pub fn is_test_route_file(path: &str) -> bool {
    if crate::analyzer::classify::is_test_file(path) {
        return true;
    }
    let normalized = path.replace('\\', "/").to_ascii_lowercase();
    let filename = normalized.rsplit('/').next().unwrap_or(normalized.as_str());
    filename.contains("-fixture.")
        || filename.contains("_fixture.")
        || filename.starts_with("fixture.")
        || filename.starts_with("fixture-")
        || filename.starts_with("fixture_")
}

/// Read configured `[peers] roots = [...]` from `.loctree/config.toml` under
/// `root`, resolving relative paths against `root`.
pub fn load_configured_peer_roots(root: &Path) -> Vec<PathBuf> {
    let cfg_path = root.join(".loctree").join("config.toml");
    let Ok(raw) = std::fs::read_to_string(&cfg_path) else {
        return Vec::new();
    };
    let Ok(val) = toml::from_str::<toml::Value>(&raw) else {
        return Vec::new();
    };
    let Some(peers) = val
        .get("peers")
        .and_then(|p| p.get("roots"))
        .and_then(|r| r.as_array())
    else {
        return Vec::new();
    };
    peers
        .iter()
        .filter_map(|v| v.as_str())
        .map(|s| {
            let p = Path::new(s);
            if p.is_absolute() {
                p.to_path_buf()
            } else {
                root.join(p)
            }
        })
        .collect()
}

/// Parse Nginx `.conf` and Caddy `Caddyfile*` / `*.caddy` reverse-proxy rules.
pub fn parse_proxy_rules(file: &str, content: &str) -> Vec<ProxyRule> {
    let lower = file.to_ascii_lowercase();
    let base = lower.rsplit('/').next().unwrap_or(&lower);
    if base.starts_with("caddyfile") || lower.ends_with(".caddy") {
        return parse_caddy_rules(file, content);
    }
    if lower.ends_with(".conf") {
        return parse_nginx_rules(file, content);
    }
    Vec::new()
}

fn parse_nginx_rules(file: &str, content: &str) -> Vec<ProxyRule> {
    let mut upstreams: HashMap<String, (String, Option<u16>)> = HashMap::new();
    let mut current_upstream: Option<String> = None;
    let mut upstream_depth = 0i32;

    for line in content.lines() {
        let trimmed = line.split('#').next().unwrap_or("").trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(caps) = RE_NGINX_UPSTREAM.captures(trimmed) {
            current_upstream = caps.get(1).map(|m| m.as_str().to_string());
            upstream_depth = 1;
            continue;
        }
        if let Some(ref name) = current_upstream {
            if trimmed.contains('{') {
                upstream_depth += 1;
            }
            if let Some(caps) = RE_NGINX_SERVER.captures(trimmed)
                && let Some(host) = caps.get(1)
            {
                let port = caps.get(2).and_then(|m| m.as_str().parse::<u16>().ok());
                upstreams.insert(name.clone(), (host.as_str().to_string(), port));
            }
            if trimmed.contains('}') {
                upstream_depth -= 1;
                if upstream_depth <= 0 {
                    current_upstream = None;
                }
            }
        }
    }

    let mut rules = Vec::new();
    let mut listen_port: Option<u16> = None;
    let mut current_location: Option<String> = None;
    let mut location_depth = 0i32;

    for (idx, line) in content.lines().enumerate() {
        let trimmed = line.split('#').next().unwrap_or("").trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(caps) = RE_NGINX_LISTEN.captures(trimmed)
            && let Some(p) = caps.get(1)
        {
            listen_port = p.as_str().parse::<u16>().ok();
        }
        if let Some(caps) = RE_NGINX_LOCATION.captures(trimmed)
            && let Some(loc) = caps.get(1)
        {
            current_location = Some(normalize_route_path(loc.as_str()));
            location_depth = 1;
        } else if current_location.is_some() && trimmed.contains('{') {
            location_depth += 1;
        }

        if let Some(caps) = RE_NGINX_PROXY_PASS.captures(trimmed) {
            let raw_host = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            let raw_port = caps.get(2).and_then(|m| m.as_str().parse::<u16>().ok());
            let raw_path = caps.get(3).map(|m| m.as_str()).unwrap_or("");
            let (upstream_host, upstream_port) = if raw_port.is_none()
                && let Some((h, p)) = upstreams.get(raw_host)
            {
                (h.clone(), *p)
            } else {
                (raw_host.to_string(), raw_port)
            };
            rules.push(ProxyRule {
                proxy_kind: "nginx".to_string(),
                file: file.to_string(),
                line: idx + 1,
                listen_port,
                location: current_location.clone().unwrap_or_else(|| "/".to_string()),
                upstream_host,
                upstream_port,
                upstream_path: if raw_path.is_empty() {
                    "/".to_string()
                } else {
                    normalize_route_path(raw_path)
                },
            });
        }

        if current_location.is_some() && trimmed.contains('}') {
            location_depth -= 1;
            if location_depth <= 0 {
                current_location = None;
            }
        }
    }
    rules
}

fn parse_caddy_rules(file: &str, content: &str) -> Vec<ProxyRule> {
    let mut rules = Vec::new();
    let mut current_port: Option<u16> = None;
    let mut current_path: Option<String> = None;
    let mut block_depth = 0i32;
    let mut matchers: HashMap<String, String> = HashMap::new();

    for (idx, line) in content.lines().enumerate() {
        let trimmed = line.split('#').next().unwrap_or("").trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(caps) = RE_CADDY_MATCHER_PATH.captures(trimmed)
            && let (Some(matcher), Some(path)) = (caps.get(1), caps.get(2))
        {
            matchers.insert(
                matcher.as_str().to_string(),
                normalize_route_path(path.as_str().trim_end_matches('*')),
            );
        }
        if block_depth == 0 && trimmed.ends_with('{') {
            if let Some(caps) = RE_PORT_IN_STR.captures(trimmed)
                && let Some(p) = caps.get(1)
            {
                current_port = p.as_str().parse::<u16>().ok();
            }
            block_depth += 1;
            continue;
        }
        if let Some(caps) = RE_CADDY_PATH.captures(trimmed)
            && let Some(p) = caps.get(1)
        {
            current_path = Some(normalize_route_path(p.as_str().trim_end_matches('*')));
        }
        if let Some(caps) = RE_CADDY_REVERSE_PROXY.captures(trimmed)
            && let Some(target) = caps.get(2)
        {
            let inline_loc = caps.get(1).map(|m| {
                let raw = m.as_str();
                matchers
                    .get(raw)
                    .cloned()
                    .unwrap_or_else(|| normalize_route_path(raw.trim_end_matches('*')))
            });
            let target_str = target.as_str();
            let (host, port) = if let Some(rest) = target_str.strip_prefix(':') {
                ("localhost".to_string(), rest.parse::<u16>().ok())
            } else if let Some((h, p)) = target_str.split_once(':') {
                (h.to_string(), p.parse::<u16>().ok())
            } else {
                (target_str.to_string(), None)
            };
            rules.push(ProxyRule {
                proxy_kind: "caddy".to_string(),
                file: file.to_string(),
                line: idx + 1,
                listen_port: current_port,
                location: inline_loc
                    .or_else(|| current_path.clone())
                    .unwrap_or_else(|| "/".to_string()),
                upstream_host: host,
                upstream_port: port,
                upstream_path: "/".to_string(),
            });
        }
        for ch in trimmed.chars() {
            if ch == '{' {
                block_depth += 1;
            } else if ch == '}' {
                block_depth = (block_depth - 1).max(0);
                if block_depth <= 1 {
                    current_path = None;
                }
                if block_depth == 0 {
                    current_port = None;
                }
            }
        }
    }
    rules
}

/// Parse declared services and port mappings from `services.yaml`,
/// `services.yml`, `port-map.json`, or `docker-compose*.yml`.
pub fn parse_declared_services(file: &str, content: &str) -> Vec<DeclaredService> {
    let lower = file.to_ascii_lowercase();
    let base = lower.rsplit('/').next().unwrap_or(&lower);
    if base == "port-map.json" {
        return parse_port_map_json(file, content);
    }
    if matches!(base, "services.yaml" | "services.yml") || base.starts_with("docker-compose") {
        return parse_services_yaml(file, content);
    }
    Vec::new()
}

fn parse_port_map_json(file: &str, content: &str) -> Vec<DeclaredService> {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(content) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let map = val
        .get("services")
        .and_then(|s| s.as_object())
        .or_else(|| val.as_object());
    let Some(obj) = map else {
        return out;
    };
    for (name, entry) in obj {
        if matches!(name.as_str(), "version" | "schema" | "meta") {
            continue;
        }
        if let Some(port) = entry.as_u64().and_then(|p| u16::try_from(p).ok()) {
            out.push(DeclaredService {
                name: name.clone(),
                port: Some(port),
                host: None,
                external: false,
                source_file: file.to_string(),
            });
        } else if let Some(sub) = entry.as_object() {
            let port = sub
                .get("port")
                .and_then(|p| p.as_u64())
                .and_then(|p| u16::try_from(p).ok());
            let host = sub.get("host").and_then(|h| h.as_str()).map(str::to_string);
            let external = sub
                .get("external")
                .and_then(|b| b.as_bool())
                .unwrap_or_else(|| sub.contains_key("repo") || sub.contains_key("external_repo"));
            out.push(DeclaredService {
                name: name.clone(),
                port,
                host,
                external,
                source_file: file.to_string(),
            });
        }
    }
    out
}

fn parse_services_yaml(file: &str, content: &str) -> Vec<DeclaredService> {
    let Ok(val) = serde_yaml::from_str::<serde_yaml::Value>(content) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let root_map = val
        .get("services")
        .and_then(|s| s.as_mapping())
        .or_else(|| val.as_mapping());
    let Some(map) = root_map else {
        return out;
    };
    for (k, v) in map {
        let Some(name) = k.as_str() else {
            continue;
        };
        let Some(entry) = v.as_mapping() else {
            continue;
        };
        let port = entry
            .get("port")
            .and_then(|p| p.as_u64())
            .and_then(|p| u16::try_from(p).ok())
            .or_else(|| {
                entry
                    .get("ports")
                    .and_then(|p| p.as_sequence())
                    .and_then(|seq| seq.first())
                    .and_then(|item| {
                        item.as_u64()
                            .and_then(|n| u16::try_from(n).ok())
                            .or_else(|| {
                                item.as_str().and_then(|s| {
                                    s.split(':').next().and_then(|p| p.parse::<u16>().ok())
                                })
                            })
                    })
            });
        let host = entry
            .get("host")
            .and_then(|h| h.as_str())
            .map(str::to_string);
        let external = entry
            .get("external")
            .and_then(|b| b.as_bool())
            .unwrap_or_else(|| {
                entry.contains_key("repo")
                    || entry.contains_key("external_repo")
                    || entry
                        .get("kind")
                        .and_then(|k| k.as_str())
                        .is_some_and(|k| k == "external")
                    || entry
                        .get("managed")
                        .and_then(|m| m.as_bool())
                        .is_some_and(|m| !m)
            });
        out.push(DeclaredService {
            name: name.to_string(),
            port,
            host,
            external,
            source_file: file.to_string(),
        });
    }
    out
}

/// Compose 2-level FastAPI router prefixes (`app.include_router(router, prefix=...)`
/// + `APIRouter(prefix=...)`) and include Swift / Node / stdlib HTTP routes.
pub fn collect_unified_routes(
    files: &[FileAnalysis],
    read: &dyn Fn(&str) -> Option<String>,
) -> (Vec<UnifiedRoute>, Vec<ParamSyntaxDrift>) {
    // Pass 1: gather cross-file FastAPI `include_router` mounts and `APIRouter` prefixes.
    let mut py_sources: HashMap<String, String> = HashMap::new();
    let mut mount_prefixes_by_file: HashMap<String, Vec<String>> = HashMap::new();
    let mut swift_extracts: Vec<SwiftRouteExtract> = Vec::new();

    for file in files {
        if file.path.ends_with(".py")
            && let Some(src) = read(&file.path)
        {
            py_sources.insert(file.path.clone(), src);
        } else if file.path.ends_with(".swift")
            && let Some(src) = read(&file.path)
        {
            swift_extracts.push(extract_swift_routes_from_source(&src, &file.path));
        }
    }

    // Resolve `include_router(target, prefix="/api")` onto imported Python files.
    for file in files.iter().filter(|f| f.path.ends_with(".py")) {
        let Some(src) = py_sources.get(&file.path) else {
            continue;
        };
        let mounts = extract_include_router_mounts(src);
        if mounts.is_empty() {
            continue;
        }
        // Build symbol -> resolved file map from imports in this file.
        let mut sym_to_file: HashMap<String, String> = HashMap::new();
        for imp in &file.imports {
            let mod_tail = imp.source.rsplit('.').next().unwrap_or(&imp.source);
            let mod_rel = imp.source.trim_start_matches('.').replace('.', "/");
            if let Some(resolved) = &imp.resolved_path {
                sym_to_file.insert(mod_tail.to_string(), resolved.clone());
                for sym in &imp.symbols {
                    let local = sym.alias.as_deref().unwrap_or(&sym.name);
                    let submodule_candidate = format!("{mod_rel}/{}.py", sym.name);
                    let target = if py_sources.contains_key(&submodule_candidate) {
                        submodule_candidate
                    } else {
                        resolved.clone()
                    };
                    sym_to_file.insert(local.to_string(), target);
                }
            } else {
                let direct_mod = format!("{mod_rel}.py");
                if py_sources.contains_key(&direct_mod) {
                    sym_to_file.insert(mod_tail.to_string(), direct_mod.clone());
                }
                for sym in &imp.symbols {
                    let local = sym.alias.as_deref().unwrap_or(&sym.name);
                    let sub = format!("{mod_rel}/{}.py", sym.name);
                    if py_sources.contains_key(&sub) {
                        sym_to_file.insert(local.to_string(), sub);
                    } else if py_sources.contains_key(&direct_mod) {
                        sym_to_file.insert(local.to_string(), direct_mod.clone());
                    }
                }
            }
        }
        for (target_expr, prefix) in mounts {
            if prefix.is_empty() {
                continue;
            }
            let root_ident = target_expr.split('.').next().unwrap_or(&target_expr).trim();
            if let Some(target_file) = sym_to_file.get(root_ident) {
                let entry = mount_prefixes_by_file
                    .entry(target_file.clone())
                    .or_default();
                if !entry.contains(&prefix) {
                    entry.push(prefix);
                }
            }
        }
    }

    let mut unified = Vec::new();
    let repo_swift_auth = swift_extracts
        .iter()
        .any(|ex| ex.has_auth_middleware && ex.routes.iter().all(|r| !r.is_test));
    let repo_swift_exempt: Vec<String> = swift_extracts
        .iter()
        .flat_map(|ex| ex.exempt_paths.iter().cloned())
        .collect();
    let mut swift_by_key: HashMap<
        (String, usize, String),
        &crate::analyzer::swift::swift_routes::SwiftRoute,
    > = HashMap::new();
    for ex in &swift_extracts {
        for r in &ex.routes {
            swift_by_key.insert((r.file.clone(), r.line, r.method.clone()), r);
        }
    }

    for file in files {
        let is_test = file.is_test || is_test_route_file(&file.path);
        let extra_prefixes = mount_prefixes_by_file.get(&file.path);

        for r in &file.routes {
            let Some(raw_p) = r.path.as_deref() else {
                continue;
            };
            if let Some(sr) = swift_by_key.get(&(file.path.clone(), r.line, r.method.clone())) {
                let effective_auth = if sr.auth == RouteAuthScope::Unknown && repo_swift_auth {
                    if repo_swift_exempt.iter().any(|p| p == &sr.normalized_path) {
                        RouteAuthScope::Public
                    } else {
                        RouteAuthScope::Protected
                    }
                } else {
                    sr.auth
                };
                unified.push(UnifiedRoute {
                    framework: sr.framework.clone(),
                    method: sr.method.clone(),
                    path: sr.path.clone(),
                    raw_path: sr.raw_path.clone(),
                    normalized_path: sr.normalized_path.clone(),
                    handler: sr.handler.clone(),
                    file: sr.file.clone(),
                    line: sr.line,
                    auth: effective_auth,
                    is_test: is_test || sr.is_test,
                });
                continue;
            }

            let base_path = if raw_p.trim().is_empty() {
                "/".to_string()
            } else {
                normalize_route_path(raw_p)
            };

            let composed_paths: Vec<String> = if let Some(prefixes) = extra_prefixes
                && r.framework == "fastapi"
            {
                prefixes
                    .iter()
                    .map(|p| join_route_paths(p, &base_path))
                    .collect()
            } else {
                vec![base_path]
            };

            for full_path in composed_paths {
                let (normalized_path, _) = canonicalize_route_params(&full_path);
                unified.push(UnifiedRoute {
                    framework: r.framework.clone(),
                    method: r.method.clone(),
                    path: full_path.clone(),
                    raw_path: full_path,
                    normalized_path,
                    handler: r.name.clone(),
                    file: file.path.clone(),
                    line: r.line,
                    auth: RouteAuthScope::Unknown,
                    is_test,
                });
            }
        }

        // Also detect Node `http.createServer` / Nitro routes from JS/TS/MJS files.
        if matches!(
            file.path.rsplit('.').next().unwrap_or(""),
            "js" | "mjs" | "cjs" | "ts" | "mts"
        ) && let Some(src) = read(&file.path)
        {
            for nr in extract_node_server_routes(&file.path, &src, is_test) {
                if !unified
                    .iter()
                    .any(|u| u.file == nr.file && u.line == nr.line && u.path == nr.path)
                {
                    unified.push(nr);
                }
            }
        }
    }

    // Ensure every APIRouter(prefix=...) route in py_sources with `@router.post("")`
    // is never empty and never contains `//`.
    for route in &mut unified {
        if route.path.is_empty() {
            route.path = "/".to_string();
        }
        while route.path.contains("//") {
            route.path = route.path.replace("//", "/");
        }
        let _ = extract_api_router_prefixes;
    }

    unified.sort_by(|a, b| {
        a.framework
            .cmp(&b.framework)
            .then_with(|| a.path.cmp(&b.path))
            .then_with(|| a.method.cmp(&b.method))
            .then_with(|| a.file.cmp(&b.file))
            .then_with(|| a.line.cmp(&b.line))
    });
    unified.dedup();

    let drifts = detect_param_syntax_drift(&swift_extracts);
    (unified, drifts)
}

/// Extract simple Node `http.createServer` and Nitro routes.
pub fn extract_node_server_routes(file: &str, content: &str, is_test: bool) -> Vec<UnifiedRoute> {
    let mut routes = Vec::new();
    let lower = file.replace('\\', "/").to_ascii_lowercase();

    // Nitro file-based server routes: `server/api/foo.post.ts` / `server/routes/...`
    if (lower.contains("/server/api/") || lower.starts_with("server/api/"))
        && content.contains("defineEventHandler")
    {
        let rel = lower
            .split("/server/api/")
            .nth(1)
            .or_else(|| lower.strip_prefix("server/api/"))
            .unwrap_or("");
        let stem = rel.rsplit_once('.').map(|(s, _)| s).unwrap_or(rel);
        let (path_part, method) = if let Some((p, m)) = stem.rsplit_once('.')
            && matches!(m, "get" | "post" | "put" | "delete" | "patch")
        {
            (p, m.to_ascii_uppercase())
        } else {
            (stem, "ALL".to_string())
        };
        let path = normalize_route_path(&format!("/api/{path_part}"));
        let (normalized_path, _) = canonicalize_route_params(&path);
        routes.push(UnifiedRoute {
            framework: "nitro".to_string(),
            method,
            path: path.clone(),
            raw_path: path,
            normalized_path,
            handler: Some("defineEventHandler".to_string()),
            file: file.to_string(),
            line: 1,
            auth: RouteAuthScope::Unknown,
            is_test,
        });
    }

    let has_node_http = content.contains("createServer");
    if !has_node_http {
        return routes;
    }
    let framework = "node_http";

    for (idx, line) in content.lines().enumerate() {
        let trimmed = line.split("//").next().unwrap_or("");
        for caps in RE_NODE_SERVER_ROUTE.captures_iter(trimmed) {
            if let Some(p) = caps.get(1).or_else(|| caps.get(2)) {
                let path = normalize_route_path(p.as_str());
                let method = if trimmed.contains("POST") || trimmed.contains("'POST'") {
                    "POST"
                } else if trimmed.contains("PUT") {
                    "PUT"
                } else if trimmed.contains("DELETE") {
                    "DELETE"
                } else {
                    "GET"
                };
                let (normalized_path, _) = canonicalize_route_params(&path);
                routes.push(UnifiedRoute {
                    framework: framework.to_string(),
                    method: method.to_string(),
                    path: path.clone(),
                    raw_path: path,
                    normalized_path,
                    handler: None,
                    file: file.to_string(),
                    line: idx + 1,
                    auth: RouteAuthScope::Unknown,
                    is_test,
                });
            } else if let (Some(m), Some(p)) = (caps.get(3), caps.get(4)) {
                let path = normalize_route_path(p.as_str());
                let (normalized_path, _) = canonicalize_route_params(&path);
                routes.push(UnifiedRoute {
                    framework: framework.to_string(),
                    method: m.as_str().to_ascii_uppercase(),
                    path: path.clone(),
                    raw_path: path,
                    normalized_path,
                    handler: None,
                    file: file.to_string(),
                    line: idx + 1,
                    auth: RouteAuthScope::Unknown,
                    is_test,
                });
            }
        }
    }
    routes
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvokeArgValidation {
    pub command: String,
    pub call_file: String,
    pub call_line: usize,
    pub handler_file: String,
    pub handler_line: usize,
    pub reason: BrokenReason,
    pub detail: String,
}

#[derive(Clone, Debug)]
struct ParsedRustParam {
    name: String,
    is_optional: bool,
}

/// Validate JS/TS `invoke('cmd', { keys })` argument keys against Rust
/// `#[tauri::command] fn cmd(params)` respecting `rename_all` (Tauri v2
/// defaults to camelCase unless `rename_all = "snake_case"`).
pub fn validate_invoke_args(
    call_file: &str,
    call: &CommandRef,
    handler_file: &str,
    handler: &CommandRef,
) -> Result<(), Option<InvokeArgValidation>> {
    let Some(raw_call_payload) = call.payload.as_deref() else {
        return Ok(());
    };
    if raw_call_payload == "dynamic" {
        return Err(None);
    }
    let Some(keys_list) = raw_call_payload.strip_prefix("keys:") else {
        return Ok(());
    };
    let js_keys: Vec<&str> = if keys_list.is_empty() {
        Vec::new()
    } else {
        keys_list
            .split(',')
            .map(str::trim)
            .filter(|k| !k.is_empty())
            .collect()
    };

    let rust_params_raw = handler.payload.as_deref().unwrap_or("");
    let rust_params = parse_rust_command_params(rust_params_raw);
    let rename_snake = handler
        .generic_type
        .as_deref()
        .is_some_and(|g| g.contains("rename_all=snake_case"));

    let expected: Vec<(String, bool)> = rust_params
        .into_iter()
        .map(|p| {
            let expected_key = if rename_snake {
                p.name.to_snake_case()
            } else {
                p.name.to_lower_camel_case()
            };
            (expected_key, p.is_optional)
        })
        .collect();

    for js_key in &js_keys {
        if !expected.iter().any(|(exp, _)| exp == js_key) {
            let expected_names: Vec<&str> = expected.iter().map(|(e, _)| e.as_str()).collect();
            return Err(Some(InvokeArgValidation {
                command: call.name.clone(),
                call_file: call_file.to_string(),
                call_line: call.line,
                handler_file: handler_file.to_string(),
                handler_line: handler.line,
                reason: BrokenReason::ArgKeyMismatch,
                detail: format!(
                    "invoke('{}') passes key '{}' not matching handler params [{}]",
                    call.name,
                    js_key,
                    expected_names.join(", ")
                ),
            }));
        }
    }

    for (exp_key, is_opt) in &expected {
        if !*is_opt && !js_keys.iter().any(|k| k == exp_key) {
            return Err(Some(InvokeArgValidation {
                command: call.name.clone(),
                call_file: call_file.to_string(),
                call_line: call.line,
                handler_file: handler_file.to_string(),
                handler_line: handler.line,
                reason: BrokenReason::MissingRequiredArg,
                detail: format!(
                    "invoke('{}') missing required argument '{}'",
                    call.name, exp_key
                ),
            }));
        }
    }

    Ok(())
}

fn strip_rust_comments(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let chars: Vec<char> = raw.chars().collect();
    let mut i = 0;
    let mut in_str = false;
    let mut esc = false;
    while i < chars.len() {
        let ch = chars[i];
        if in_str {
            out.push(ch);
            if esc {
                esc = false;
            } else if ch == '\\' {
                esc = true;
            } else if ch == '"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        if ch == '"' {
            in_str = true;
            out.push(ch);
            i += 1;
            continue;
        }
        if ch == '/' && i + 1 < chars.len() && chars[i + 1] == '/' {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if ch == '/' && i + 1 < chars.len() && chars[i + 1] == '*' {
            i += 2;
            while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i = (i + 2).min(chars.len());
            out.push(' ');
            continue;
        }
        out.push(ch);
        i += 1;
    }
    out
}

fn parse_rust_command_params(raw: &str) -> Vec<ParsedRustParam> {
    let cleaned = strip_rust_comments(raw);
    let mut out = Vec::new();
    for part in split_rust_top_level(&cleaned) {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some((lhs, rhs)) = trimmed.split_once(':') else {
            continue;
        };
        let ty = rhs.trim();
        if is_tauri_injected_param_type(ty) {
            continue;
        }
        let name = lhs
            .trim()
            .trim_start_matches("mut ")
            .trim_start_matches('_')
            .trim()
            .to_string();
        if name.is_empty() {
            continue;
        }
        let is_optional = ty.starts_with("Option<") || ty.starts_with("Option <");
        out.push(ParsedRustParam { name, is_optional });
    }
    out
}

fn is_tauri_injected_param_type(ty: &str) -> bool {
    let clean = ty.trim_start_matches('&').trim();
    clean.starts_with("State<")
        || clean.starts_with("tauri::State<")
        || clean.starts_with("Window")
        || clean.starts_with("tauri::Window")
        || clean.starts_with("WebviewWindow")
        || clean.starts_with("tauri::WebviewWindow")
        || clean.starts_with("AppHandle")
        || clean.starts_with("tauri::AppHandle")
        || clean.starts_with("Request<")
        || clean.starts_with("tauri::ipc::Request")
}

fn split_rust_top_level(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut start = 0usize;
    for (i, ch) in s.char_indices() {
        match ch {
            '<' | '(' | '[' | '{' => depth += 1,
            '>' | ')' | ']' | '}' => depth = (depth - 1).max(0),
            ',' if depth == 0 => {
                out.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    if start < s.len() {
        out.push(&s[start..]);
    }
    out
}

/// Extract all cross-language & cross-process [`BridgeEdge`]s across `roots`
/// using disk reads for config/source files.
pub fn extract_bridge_edges(analyses: &[FileAnalysis], roots: &[PathBuf]) -> Vec<BridgeEdge> {
    let root_refs = roots.to_vec();
    let read = |rel: &str| -> Option<String> {
        for r in &root_refs {
            let p = r.join(rel);
            if p.is_file()
                && let Ok(text) = std::fs::read_to_string(&p)
            {
                return Some(text);
            }
        }
        let direct = Path::new(rel);
        if direct.is_file() {
            return std::fs::read_to_string(direct).ok();
        }
        None
    };
    extract_bridge_edges_with_reader(analyses, roots, &read)
}

/// Pure, testable bridge-edge extractor driven by an explicit file-reader
/// callback (never requires a live build or network).
pub fn extract_bridge_edges_with_reader(
    analyses: &[FileAnalysis],
    roots: &[PathBuf],
    read: &dyn Fn(&str) -> Option<String>,
) -> Vec<BridgeEdge> {
    build_sealed_pipelines_with_reader(analyses, roots, read).bridge_edges
}

/// Convert Band 4 [`BridgeEdge`]s into Band 5 [`crate::impact::CrossBoundaryEdge`]s
/// so `deep_impact`, `analyze_impact_with_edges`, and `detect_subsystem_twins`
/// traverse UniFFI, XPC, Tauri, HTTP, SSE, proxy, and C-ABI boundaries end-to-end.
pub fn bridge_edges_to_cross_boundary(
    edges: &[BridgeEdge],
) -> Vec<crate::impact::CrossBoundaryEdge> {
    let mut out = Vec::new();
    for edge in edges {
        let kind = match edge.kind {
            BridgeKind::TauriInvoke => "tauri_invoke",
            BridgeKind::TauriEvent => "tauri_event",
            BridgeKind::UniffiCall => "uniffi_call",
            BridgeKind::XpcCall => "xpc_call",
            BridgeKind::HttpClientCall => "http_client_call",
            BridgeKind::SseStream => "sse_stream",
            BridgeKind::WebSocketRoute => "web_socket_route",
            BridgeKind::ProxyPass => "proxy_pass",
            BridgeKind::NdjsonRpc => "ndjson_rpc",
            BridgeKind::JsonlBus => "jsonl_bus",
            BridgeKind::QueueTask => "queue_task",
            BridgeKind::CAbiFfi => "c_abi_ffi",
            BridgeKind::InternalCall => "internal_call",
        };
        let (to_file, to_symbol, external_boundary) = if let Some(to_ep) = &edge.to {
            (to_ep.file.clone(), to_ep.symbol.clone(), false)
        } else if edge.resolution == ResolutionState::External {
            (
                edge.external_service
                    .clone()
                    .unwrap_or_else(|| "external".to_string()),
                edge.protocol_key.clone(),
                true,
            )
        } else {
            continue;
        };
        // Only preserve `from_symbol` when it names an actual caller symbol;
        // for UniFFI/Tauri/HTTP/proxy call sites `from.symbol` carries the
        // target/route label, so `None` lets `deep_impact` resolve the
        // enclosing caller function at `from_line`.
        let from_symbol = match edge.kind {
            BridgeKind::XpcCall | BridgeKind::CAbiFfi | BridgeKind::InternalCall
                if !edge.from.symbol.is_empty()
                    && !edge.from.symbol.contains(' ')
                    && !edge.from.symbol.contains('/') =>
            {
                Some(edge.from.symbol.clone())
            }
            _ => None,
        };
        out.push(crate::impact::CrossBoundaryEdge {
            kind: kind.to_string(),
            label: edge.protocol_key.clone(),
            from_file: edge.from.file.clone(),
            from_symbol,
            from_line: (edge.from.line > 0).then_some(edge.from.line),
            to_file,
            to_symbol,
            transparent_via: edge.transparent_via.clone(),
            external_boundary,
        });
    }
    out.sort();
    out.dedup();
    out
}

/// Extract Band 4 cross-boundary edges for a loaded [`crate::snapshot::Snapshot`]
/// and convert them into Band 5 [`crate::impact::CrossBoundaryEdge`]s.
pub fn cross_boundary_edges_for_snapshot(
    snapshot: &crate::snapshot::Snapshot,
    roots: &[PathBuf],
) -> Vec<crate::impact::CrossBoundaryEdge> {
    let mut all_roots: Vec<PathBuf> = if roots.is_empty() {
        snapshot.metadata.roots.iter().map(PathBuf::from).collect()
    } else {
        roots.to_vec()
    };
    if all_roots.is_empty() {
        all_roots.push(PathBuf::from("."));
    }
    if let Some(primary) = all_roots.first().cloned() {
        for peer in load_configured_peer_roots(&primary) {
            if !all_roots.iter().any(|r| r == &peer) {
                all_roots.push(peer);
            }
        }
    }
    let edges = extract_bridge_edges(&snapshot.files, &all_roots);
    bridge_edges_to_cross_boundary(&edges)
}

/// Build both the full [`BridgeEdge`] set and the sealed E2E
/// [`SealedPipelineReport`] across one or more roots.
pub fn build_sealed_pipelines(
    analyses: &[FileAnalysis],
    roots: &[PathBuf],
) -> SealedPipelineReport {
    let mut all_roots = roots.to_vec();
    if let Some(primary) = roots.first() {
        for peer in load_configured_peer_roots(primary) {
            if !all_roots.iter().any(|r| r == &peer) {
                all_roots.push(peer);
            }
        }
    }
    let read = |rel: &str| -> Option<String> {
        for r in &all_roots {
            let p = r.join(rel);
            if p.is_file()
                && let Ok(text) = std::fs::read_to_string(&p)
            {
                return Some(text);
            }
        }
        let direct = Path::new(rel);
        if direct.is_file() {
            return std::fs::read_to_string(direct).ok();
        }
        None
    };
    build_sealed_pipelines_with_reader(analyses, &all_roots, &read)
}

/// Deterministic, reader-injected E2E pipeline & bridge builder.
pub fn build_sealed_pipelines_with_reader(
    analyses: &[FileAnalysis],
    roots: &[PathBuf],
    read: &dyn Fn(&str) -> Option<String>,
) -> SealedPipelineReport {
    let multi_root = roots.len() > 1;
    let default_root_id = roots
        .first()
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "root".to_string());

    let tauri_present = has_tauri_stack(analyses);

    // 1. Collect all source texts once and route inventory
    let mut sources: HashMap<String, String> = HashMap::new();
    for f in analyses {
        if let Some(text) = read(&f.path) {
            sources.insert(f.path.clone(), text);
        }
    }
    // Also read non-FileAnalysis tracked proxy/service files from disk if present under roots.
    for root in roots {
        collect_infra_files_from_disk(root, &mut sources);
    }

    let read_cached = |rel: &str| sources.get(rel).cloned().or_else(|| read(rel));
    let (unified_routes, param_syntax_drifts) = collect_unified_routes(analyses, &read_cached);

    // 2. Collect proxy rules & declared external services
    let mut proxy_rules = Vec::new();
    let mut declared_services = Vec::new();
    for (path, text) in &sources {
        proxy_rules.extend(parse_proxy_rules(path, text));
        declared_services.extend(parse_declared_services(path, text));
    }

    let mut edges: Vec<BridgeEdge> = Vec::new();
    let mut pipelines: Vec<SealedPipeline> = Vec::new();

    let mut ctx = BridgeBuildContext {
        analyses,
        sources: &sources,
        unified_routes: &unified_routes,
        declared_services: &declared_services,
        multi_root,
        default_root_id: &default_root_id,
        edges: &mut edges,
        pipelines: &mut pipelines,
    };

    // 3. Tauri command + arg-key validation + Rust call-depth + event roundtrips
    if tauri_present {
        build_tauri_bridges_and_pipelines(&mut ctx);
    }

    // 4. Swift + Python + Node HTTP/SSE client -> server / proxy / external boundary
    build_http_and_proxy_bridges(&proxy_rules, &mut ctx);

    // 5. Swift NSXPCConnection contracts
    build_xpc_bridges(&sources, &default_root_id, &mut edges, &mut pipelines);

    // 6. Transparent UniFFI Rust <-> Swift bridges
    build_uniffi_bridges(
        analyses,
        &read_cached,
        &default_root_id,
        &mut edges,
        &mut pipelines,
    );

    // 7. Subprocess NDJSON RPC + JSONL Event Bus
    build_ndjson_and_jsonl_bridges(&sources, &default_root_id, &mut edges, &mut pipelines);

    // 8. Redis Streams & ARQ task queues
    build_queue_bridges(&sources, &default_root_id, &mut edges, &mut pipelines);

    // 9. C-ABI FFI edges (Rust extern "C", Zig export/extern fn, Swift @_silgen_name/@_cdecl, C/ObjC)
    build_c_abi_edges(analyses, &sources, &default_root_id, &mut edges);

    // 10. Multi-entry convergence detection (e.g. Tauri + Axum -> server.py:/unload)
    let convergences = detect_convergences(&pipelines);

    // Sort deterministically
    edges.sort_by(|a, b| {
        a.from
            .root_id
            .cmp(&b.from.root_id)
            .then_with(|| a.from.file.cmp(&b.from.file))
            .then_with(|| a.from.line.cmp(&b.from.line))
            .then_with(|| a.kind.cmp(&b.kind))
            .then_with(|| a.protocol_key.cmp(&b.protocol_key))
    });
    edges.dedup();

    pipelines.sort_by(|a, b| a.id.cmp(&b.id));

    let closed_count = pipelines
        .iter()
        .filter(|p| p.verdict == PipelineVerdict::Closed)
        .count();
    let open_count = pipelines
        .iter()
        .filter(|p| p.verdict == PipelineVerdict::Open)
        .count();
    let external_boundary_count = pipelines
        .iter()
        .filter(|p| p.verdict == PipelineVerdict::ExternalBoundary)
        .count();
    let dynamic_count = pipelines
        .iter()
        .filter(|p| p.verdict == PipelineVerdict::Dynamic)
        .count();

    SealedPipelineReport {
        tauri_stack: tauri_present,
        pipelines,
        bridge_edges: edges,
        convergences,
        param_syntax_drifts,
        closed_count,
        open_count,
        external_boundary_count,
        dynamic_count,
    }
}

fn collect_infra_files_from_disk(root: &Path, sources: &mut HashMap<String, String>) {
    let candidates = [
        "services.yaml",
        "services.yml",
        "port-map.json",
        "Caddyfile",
        "ops/Caddyfile",
        "docker-compose.yml",
        "docker-compose.yaml",
    ];
    for rel in candidates {
        let p = root.join(rel);
        if p.is_file()
            && !sources.contains_key(rel)
            && let Ok(text) = std::fs::read_to_string(&p)
        {
            sources.insert(rel.to_string(), text);
        }
    }
    // Check nginx/*.conf or ops/*.conf up to depth 3 cleanly
    for sub in ["nginx", "ops", "deploy", "infra", "config"] {
        let dir = root.join(sub);
        if dir.is_dir()
            && let Ok(rd) = std::fs::read_dir(&dir)
        {
            for entry in rd.flatten() {
                let p = entry.path();
                if p.is_file() {
                    let fname = entry.file_name().to_string_lossy().to_string();
                    let lower = fname.to_ascii_lowercase();
                    if lower.ends_with(".conf")
                        || lower.ends_with(".caddy")
                        || lower.starts_with("caddyfile")
                        || lower == "services.yaml"
                        || lower == "port-map.json"
                    {
                        let rel = format!("{sub}/{fname}");
                        if !sources.contains_key(&rel)
                            && let Ok(text) = std::fs::read_to_string(&p)
                        {
                            sources.insert(rel, text);
                        }
                    }
                }
            }
        }
    }
}

fn root_id_for_file(file: &str, default_root_id: &str) -> String {
    file.split('/')
        .next()
        .filter(|seg| !seg.is_empty() && file.contains('/'))
        .map(str::to_string)
        .unwrap_or_else(|| default_root_id.to_string())
}

struct BridgeBuildContext<'a> {
    analyses: &'a [FileAnalysis],
    sources: &'a HashMap<String, String>,
    unified_routes: &'a [UnifiedRoute],
    declared_services: &'a [DeclaredService],
    multi_root: bool,
    default_root_id: &'a str,
    edges: &'a mut Vec<BridgeEdge>,
    pipelines: &'a mut Vec<SealedPipeline>,
}

fn build_tauri_bridges_and_pipelines(ctx: &mut BridgeBuildContext<'_>) {
    let BridgeBuildContext {
        analyses,
        sources,
        unified_routes,
        declared_services,
        multi_root,
        default_root_id,
        edges,
        pipelines,
    } = ctx;
    let analyses = *analyses;
    let sources = *sources;
    let unified_routes = *unified_routes;
    let declared_services = *declared_services;
    let multi_root = *multi_root;
    let default_root_id = *default_root_id;
    // Index Rust handlers by normalized command key
    let mut handlers_by_key: HashMap<String, Vec<(&FileAnalysis, &CommandRef)>> = HashMap::new();
    for file in analyses {
        for h in &file.command_handlers {
            let key = h.name.to_snake_case();
            handlers_by_key.entry(key).or_default().push((file, h));
            if let Some(exposed) = &h.exposed_name {
                let exp_key = exposed.to_snake_case();
                if exp_key != h.name.to_snake_case() {
                    handlers_by_key.entry(exp_key).or_default().push((file, h));
                }
            }
        }
    }

    // Cross-file Rust event constants (`const` / `pub(super) const`).
    let mut global_rust_consts: HashMap<String, String> = HashMap::new();
    for fa in analyses.iter().filter(|f| f.path.ends_with(".rs")) {
        for (k, v) in &fa.event_consts {
            global_rust_consts
                .entry(k.clone())
                .or_insert_with(|| v.clone());
        }
    }

    // Rust import graph per file so cross-file `internal_call` hops require an
    // explicit import or qualified module path — never jumping on a bare
    // method name like `unavailable()` or `send()`.
    let mut rust_resolved_imports: HashMap<&str, HashSet<&str>> = HashMap::new();
    let mut rust_imported_symbols: HashMap<&str, HashSet<(&str, &str)>> = HashMap::new();
    let mut rust_mod_paths: HashMap<&str, Vec<&str>> = HashMap::new();
    for file in analyses.iter().filter(|f| f.path.ends_with(".rs")) {
        if file.is_test || is_test_route_file(&file.path) {
            continue;
        }
        let resolved_set = rust_resolved_imports.entry(file.path.as_str()).or_default();
        let sym_set = rust_imported_symbols.entry(file.path.as_str()).or_default();
        let mut raw_mods = Vec::new();
        for imp in &file.imports {
            if let Some(resolved) = imp.resolved_path.as_deref() {
                resolved_set.insert(resolved);
                for sym in &imp.symbols {
                    sym_set.insert((resolved, sym.name.as_str()));
                    if let Some(alias) = sym.alias.as_deref() {
                        sym_set.insert((resolved, alias));
                    }
                }
            }
            if !imp.source.is_empty() {
                raw_mods.push(imp.source.as_str());
            }
        }
        rust_mod_paths.insert(file.path.as_str(), raw_mods);
    }

    // Index non-test Rust functions across crates (`fn_name -> (file, line)`) so thin
    // command wrappers (`media_cmds.rs -> mlx_queue.rs -> mlx.rs`) can be followed.
    let mut rust_fn_defs: HashMap<String, Vec<(String, usize)>> = HashMap::new();
    for file in analyses.iter().filter(|f| f.path.ends_with(".rs")) {
        if file.is_test || is_test_route_file(&file.path) {
            continue;
        }
        if let Some(src) = sources.get(&file.path) {
            for caps in RE_RUST_FN_DEF.captures_iter(src) {
                if let Some(m) = caps.get(1) {
                    let line = src[..m.start()].bytes().filter(|b| *b == b'\n').count() + 1;
                    rust_fn_defs
                        .entry(m.as_str().to_string())
                        .or_default()
                        .push((file.path.clone(), line));
                }
            }
        }
    }

    // Index frontend listeners for event return legs (`emit('mlx-image-progress')` -> `listen(...)`)
    let mut fe_listeners_by_event: HashMap<String, Vec<(&str, usize)>> = HashMap::new();
    for file in analyses {
        for ev in &file.event_listens {
            if !file.path.ends_with(".rs") {
                fe_listeners_by_event
                    .entry(ev.name.clone())
                    .or_default()
                    .push((&file.path, ev.line));
            }
        }
    }

    // Index files importing confirmed command wrappers (`useCreate.ts` -> `mlx-image.ts`)
    let mut importers_by_target: HashMap<String, Vec<String>> = HashMap::new();
    for file in analyses {
        if file.is_test || is_test_route_file(&file.path) {
            continue;
        }
        for imp in &file.imports {
            if let Some(resolved) = &imp.resolved_path {
                importers_by_target
                    .entry(resolved.clone())
                    .or_default()
                    .push(file.path.clone());
            }
        }
    }

    for file in analyses {
        let caller_is_test = file.is_test || is_test_route_file(&file.path);
        for call in &file.command_calls {
            // Level 2 per-file guard: unconfirmed calls without Tauri import are NOT Tauri IPC!
            if call.unconfirmed_import || call.plugin_name.is_some() {
                continue;
            }
            let key = call.name.to_snake_case();
            let from_ep = BridgeEndpoint {
                root_id: root_id_for_file(&file.path, default_root_id),
                file: file.path.clone(),
                line: call.line,
                symbol: format!("invoke:{}", call.name),
            };

            let Some(handlers) = handlers_by_key.get(&key) else {
                edges.push(BridgeEdge {
                    kind: BridgeKind::TauriInvoke,
                    from: from_ep,
                    to: None,
                    protocol_key: call.name.clone(),
                    method: None,
                    transparent_via: None,
                    resolution: ResolutionState::Missing,
                    broken_reason: Some(BrokenReason::MissingHandler),
                    external_service: None,
                    is_test: caller_is_test,
                });
                if !caller_is_test {
                    pipelines.push(SealedPipeline {
                        id: format!("tauri:{}:{}:{}", file.path, call.line, call.name),
                        name: format!("tauri:{}", call.name),
                        verdict: PipelineVerdict::Open,
                        hops: vec![PipelineHop {
                            kind: BridgeKind::TauriInvoke,
                            file: file.path.clone(),
                            line: call.line,
                            symbol: call.name.clone(),
                            target_file: None,
                            target_line: None,
                            target_symbol: None,
                            transparent_via: None,
                            protocol_key: call.name.clone(),
                        }],
                        broken_hop: Some(BrokenHop {
                            file: file.path.clone(),
                            line: call.line,
                            side: BrokenSide::Caller,
                            reason: BrokenReason::MissingHandler,
                            detail: Some(format!("no #[tauri::command] found for '{}'", call.name)),
                        }),
                        external_service: None,
                        notes: Vec::new(),
                    });
                }
                continue;
            };

            for (handler_file, handler) in handlers {
                let to_ep = BridgeEndpoint {
                    root_id: root_id_for_file(&handler_file.path, default_root_id),
                    file: handler_file.path.clone(),
                    line: handler.line,
                    symbol: handler.name.clone(),
                };

                let arg_check = validate_invoke_args(&file.path, call, &handler_file.path, handler);
                let mut hops = Vec::new();
                if let Some(callers) = importers_by_target.get(&file.path)
                    && let Some(ui_caller) = callers.first()
                {
                    hops.push(PipelineHop {
                        kind: BridgeKind::InternalCall,
                        file: ui_caller.clone(),
                        line: 1,
                        symbol: ui_caller
                            .rsplit('/')
                            .next()
                            .unwrap_or(ui_caller)
                            .to_string(),
                        target_file: Some(file.path.clone()),
                        target_line: Some(call.line),
                        target_symbol: Some(call.name.clone()),
                        transparent_via: None,
                        protocol_key: call.name.clone(),
                    });
                }

                hops.push(PipelineHop {
                    kind: BridgeKind::TauriInvoke,
                    file: file.path.clone(),
                    line: call.line,
                    symbol: format!("invoke({})", call.name),
                    target_file: Some(handler_file.path.clone()),
                    target_line: Some(handler.line),
                    target_symbol: Some(handler.name.clone()),
                    transparent_via: None,
                    protocol_key: call.name.clone(),
                });

                let mut broken_hop = None;
                let mut verdict = PipelineVerdict::Closed;
                let mut ext_service = None;

                match arg_check {
                    Ok(()) => {}
                    Err(Some(err)) => {
                        verdict = PipelineVerdict::Open;
                        broken_hop = Some(BrokenHop {
                            file: err.call_file,
                            line: err.call_line,
                            side: BrokenSide::Caller,
                            reason: err.reason,
                            detail: Some(err.detail),
                        });
                    }
                    Err(None) => {
                        verdict = PipelineVerdict::Dynamic;
                    }
                }

                edges.push(BridgeEdge {
                    kind: BridgeKind::TauriInvoke,
                    from: from_ep.clone(),
                    to: Some(to_ep),
                    protocol_key: call.name.clone(),
                    method: None,
                    transparent_via: None,
                    resolution: if verdict == PipelineVerdict::Dynamic {
                        ResolutionState::Dynamic
                    } else {
                        ResolutionState::Static
                    },
                    broken_reason: broken_hop.as_ref().map(|b| b.reason),
                    external_service: None,
                    is_test: caller_is_test,
                });
                if caller_is_test {
                    continue;
                }

                // Walk Rust backend chain from handler (`media_cmds.rs` -> `mlx_queue.rs` -> `mlx.rs` -> HTTP / `server.py`)
                // Track exact visited `(file, start_line, end_line)` spans so file-level
                // sibling `emit()` calls (e.g. `lib.rs:60` audio callback) never bleed onto
                // unrelated commands in the same file, and require import / module
                // qualification so bare method names like `.unavailable()` never jump
                // blindly across unrelated crates.
                const MAX_RUST_CHAIN_FNS: usize = 12;
                const MAX_PIPELINE_HOPS: usize = 16;
                let mut visited_fns: HashSet<(String, String)> = HashSet::new();
                visited_fns.insert((handler_file.path.clone(), handler.name.clone()));
                let mut visited_fn_spans: Vec<(String, usize, usize)> = Vec::new();
                if let Some(src) = sources.get(&handler_file.path)
                    && let Some((s, e, _)) = extract_rust_fn_span(src, &handler.name)
                {
                    visited_fn_spans.push((handler_file.path.clone(), s, e));
                } else {
                    visited_fn_spans.push((handler_file.path.clone(), handler.line, handler.line));
                }
                let mut frontier = vec![(
                    handler_file.path.clone(),
                    handler.name.clone(),
                    handler.line,
                )];
                let mut rust_chain_files = vec![handler_file.path.clone()];
                let mut seen_chain_files: HashSet<String> = HashSet::new();
                seen_chain_files.insert(handler_file.path.clone());

                for _depth in 0..4 {
                    if visited_fns.len() >= MAX_RUST_CHAIN_FNS || hops.len() >= MAX_PIPELINE_HOPS {
                        break;
                    }
                    let mut next_frontier = Vec::new();
                    for (cur_file, cur_fn, _) in &frontier {
                        let Some(src) = sources.get(cur_file) else {
                            continue;
                        };
                        let Some((_, _, body)) = extract_rust_fn_span(src, cur_fn) else {
                            continue;
                        };
                        let cur_imports = rust_resolved_imports.get(cur_file.as_str());
                        let cur_syms = rust_imported_symbols.get(cur_file.as_str());
                        let cur_raw_mods = rust_mod_paths.get(cur_file.as_str());
                        for caps in RE_RUST_FN_CALL.captures_iter(body) {
                            if visited_fns.len() >= MAX_RUST_CHAIN_FNS
                                || hops.len() >= MAX_PIPELINE_HOPS
                            {
                                break;
                            }
                            let Some(m) = caps.get(1) else { continue };
                            // Receiver method calls (`self.unavailable()`, `client.send()`) are
                            // NOT free/module function calls across files.
                            if body[..m.start()].trim_end().ends_with('.') {
                                continue;
                            }
                            let raw_call = m.as_str();
                            let is_qualified = raw_call.contains("::");
                            let qualifier_seg =
                                is_qualified.then(|| raw_call.rsplit("::").nth(1)).flatten();
                            let callee = raw_call.rsplit("::").next().unwrap_or(raw_call);
                            if callee == cur_fn {
                                continue;
                            }
                            if let Some(targets) = rust_fn_defs.get(callee) {
                                for (tf, tl) in targets {
                                    let same_file = tf == cur_file;
                                    let imported_file =
                                        cur_imports.is_some_and(|set| set.contains(tf.as_str()));
                                    let imported_sym = cur_syms
                                        .is_some_and(|set| set.contains(&(tf.as_str(), callee)));
                                    let mod_stem_match = qualifier_seg.is_some_and(|q| {
                                        tf_matches_module_qualifier(tf, q)
                                            || cur_raw_mods.is_some_and(|mods| {
                                                mods.iter().any(|src_mod| {
                                                    src_mod.contains(q)
                                                        && tf_matches_module_qualifier(tf, q)
                                                })
                                            })
                                    });
                                    let allowed = if is_qualified {
                                        same_file || imported_file || mod_stem_match
                                    } else {
                                        same_file || imported_sym || imported_file
                                    };
                                    if !allowed {
                                        continue;
                                    }
                                    if !visited_fns.insert((tf.clone(), callee.to_string())) {
                                        continue;
                                    }
                                    if let Some(target_src) = sources.get(tf)
                                        && let Some((s, e, _)) =
                                            extract_rust_fn_span(target_src, callee)
                                    {
                                        visited_fn_spans.push((tf.clone(), s, e));
                                    } else {
                                        visited_fn_spans.push((tf.clone(), *tl, *tl));
                                    }
                                    if !same_file {
                                        let dup = hops.iter().any(|h| {
                                            h.kind == BridgeKind::InternalCall
                                                && h.file == *cur_file
                                                && h.target_file.as_deref() == Some(tf.as_str())
                                                && h.target_symbol.as_deref() == Some(callee)
                                        });
                                        if !dup && hops.len() < MAX_PIPELINE_HOPS {
                                            hops.push(PipelineHop {
                                                kind: BridgeKind::InternalCall,
                                                file: cur_file.clone(),
                                                line: *tl,
                                                symbol: cur_fn.clone(),
                                                target_file: Some(tf.clone()),
                                                target_line: Some(*tl),
                                                target_symbol: Some(callee.to_string()),
                                                transparent_via: None,
                                                protocol_key: callee.to_string(),
                                            });
                                        }
                                        if seen_chain_files.insert(tf.clone()) {
                                            rust_chain_files.push(tf.clone());
                                        }
                                    }
                                    next_frontier.push((tf.clone(), callee.to_string(), *tl));
                                    if visited_fns.len() >= MAX_RUST_CHAIN_FNS
                                        || hops.len() >= MAX_PIPELINE_HOPS
                                    {
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    if next_frontier.is_empty() {
                        break;
                    }
                    frontier = next_frontier;
                }

                // Check if any visited Rust function body in the chain makes an HTTP call
                for (rf, s, e) in &visited_fn_spans {
                    if let Some(src) = sources.get(rf) {
                        for (http_line, http_method, http_path, is_dyn) in
                            extract_rust_http_calls(src)
                        {
                            if http_line < *s || http_line > *e {
                                continue;
                            }
                            if is_dyn {
                                if verdict == PipelineVerdict::Closed {
                                    verdict = PipelineVerdict::Dynamic;
                                }
                                continue;
                            }
                            let (norm_p, _) = canonicalize_route_params(&http_path);
                            if let Some(route) = unified_routes.iter().find(|r| {
                                r.normalized_path == norm_p
                                    && (r.method == http_method || r.method == "ALL")
                            }) {
                                if hops.len() < MAX_PIPELINE_HOPS {
                                    hops.push(PipelineHop {
                                        kind: BridgeKind::HttpClientCall,
                                        file: rf.clone(),
                                        line: http_line,
                                        symbol: format!("{http_method} {http_path}"),
                                        target_file: Some(route.file.clone()),
                                        target_line: Some(route.line),
                                        target_symbol: route.handler.clone(),
                                        transparent_via: None,
                                        protocol_key: format!("{http_method}:{norm_p}"),
                                    });
                                }
                            } else if !multi_root
                                && let Some(ext) =
                                    find_declared_external_for_path(&http_path, declared_services)
                            {
                                if verdict == PipelineVerdict::Closed {
                                    verdict = PipelineVerdict::ExternalBoundary;
                                    ext_service = Some(ext);
                                }
                            } else if verdict == PipelineVerdict::Closed {
                                verdict = PipelineVerdict::Open;
                                broken_hop = Some(BrokenHop {
                                    file: rf.clone(),
                                    line: http_line,
                                    side: BrokenSide::Caller,
                                    reason: BrokenReason::PathMismatch,
                                    detail: Some(format!(
                                        "no backend route matches {} {}",
                                        http_method, http_path
                                    )),
                                });
                            }
                        }
                    }
                }

                // Return leg: only Rust `emit(...)` calls inside visited function bodies
                // in this command's call chain (never file-level sibling emits).
                for rf in &rust_chain_files {
                    if let Some(r_analysis) = analyses.iter().find(|a| &a.path == rf) {
                        for ev in &r_analysis.event_emits {
                            let in_visited_fn = visited_fn_spans.iter().any(|(sf, start, end)| {
                                sf == rf && ev.line >= *start && ev.line <= *end
                            });
                            if !in_visited_fn {
                                continue;
                            }
                            let resolved_name = if ev.kind == "emit_const_ref"
                                || ev.kind == "emit_ident"
                            {
                                let tail = ev.name.rsplit("::").next().unwrap_or(ev.name.as_str());
                                match global_rust_consts
                                    .get(&ev.name)
                                    .or_else(|| global_rust_consts.get(tail))
                                {
                                    Some(val) => val.clone(),
                                    None if ev.kind == "emit_const_ref"
                                        && !ev.name.contains("::") =>
                                    {
                                        continue;
                                    }
                                    None => ev.name.clone(),
                                }
                            } else {
                                ev.name.clone()
                            };
                            if let Some(listeners) = fe_listeners_by_event.get(&resolved_name)
                                && let Some((lf, ll)) = listeners.first()
                            {
                                if hops.len() < MAX_PIPELINE_HOPS {
                                    hops.push(PipelineHop {
                                        kind: BridgeKind::TauriEvent,
                                        file: rf.clone(),
                                        line: ev.line,
                                        symbol: format!("emit({resolved_name})"),
                                        target_file: Some((*lf).to_string()),
                                        target_line: Some(*ll),
                                        target_symbol: Some(format!("listen({resolved_name})")),
                                        transparent_via: None,
                                        protocol_key: resolved_name,
                                    });
                                }
                            } else if verdict == PipelineVerdict::Closed && !ev.is_dynamic {
                                verdict = PipelineVerdict::Open;
                                broken_hop = Some(BrokenHop {
                                    file: rf.clone(),
                                    line: ev.line,
                                    side: BrokenSide::Caller,
                                    reason: BrokenReason::MissingListener,
                                    detail: Some(format!(
                                        "event '{}' emitted with no frontend listener",
                                        resolved_name
                                    )),
                                });
                            }
                        }
                    }
                }

                pipelines.push(SealedPipeline {
                    id: format!("tauri:{}:{}:{}", file.path, call.line, call.name),
                    name: format!("tauri:{}", call.name),
                    verdict,
                    hops,
                    broken_hop,
                    external_service: ext_service,
                    notes: Vec::new(),
                });
            }
        }
    }
}

fn build_http_and_proxy_bridges(proxy_rules: &[ProxyRule], ctx: &mut BridgeBuildContext<'_>) {
    let BridgeBuildContext {
        analyses,
        sources,
        unified_routes,
        declared_services,
        multi_root,
        default_root_id,
        edges,
        pipelines,
    } = ctx;
    let analyses = *analyses;
    let sources = *sources;
    let unified_routes = *unified_routes;
    let declared_services = *declared_services;
    let multi_root = *multi_root;
    let default_root_id = *default_root_id;
    // A. Proxy rules (`nginx` / `caddy`) -> backend service or EXTERNAL_BOUNDARY
    for rule in proxy_rules {
        let matched_service = declared_services.iter().find(|svc| {
            svc.port.is_some_and(|p| Some(p) == rule.upstream_port)
                || svc.name == rule.upstream_host
                || svc.host.as_deref() == Some(rule.upstream_host.as_str())
        });
        let matched_route = unified_routes.iter().find(|r| {
            r.normalized_path == rule.upstream_path || r.normalized_path.starts_with(&rule.location)
        });

        let from_ep = BridgeEndpoint {
            root_id: root_id_for_file(&rule.file, default_root_id),
            file: rule.file.clone(),
            line: rule.line,
            symbol: format!("{} {}", rule.proxy_kind, rule.location),
        };

        let (to_ep, resolution, verdict, ext_name, broken_hop) = if let Some(route) = matched_route
        {
            (
                Some(BridgeEndpoint {
                    root_id: root_id_for_file(&route.file, default_root_id),
                    file: route.file.clone(),
                    line: route.line,
                    symbol: route.handler.clone().unwrap_or_else(|| route.path.clone()),
                }),
                ResolutionState::Static,
                PipelineVerdict::Closed,
                None,
                None,
            )
        } else if let Some(svc) = matched_service {
            if svc.external {
                let svc_label = match svc.port {
                    Some(p) => format!("{}:{p}", svc.name),
                    None => svc.name.clone(),
                };
                (
                    None,
                    ResolutionState::External,
                    PipelineVerdict::ExternalBoundary,
                    Some(svc_label),
                    None,
                )
            } else if multi_root {
                (
                    None,
                    ResolutionState::Missing,
                    PipelineVerdict::Open,
                    None,
                    Some(BrokenHop {
                        file: rule.file.clone(),
                        line: rule.line,
                        side: BrokenSide::Caller,
                        reason: BrokenReason::MissingPeerRoute,
                        detail: Some(format!(
                            "peer route '{}' on upstream {}:{} not found in loaded roots",
                            rule.location,
                            rule.upstream_host,
                            rule.upstream_port.unwrap_or(0)
                        )),
                    }),
                )
            } else {
                // Declared internal service in single-root without matching route
                (
                    None,
                    ResolutionState::External,
                    PipelineVerdict::ExternalBoundary,
                    Some(svc.name.clone()),
                    None,
                )
            }
        } else {
            (
                None,
                ResolutionState::Missing,
                PipelineVerdict::Open,
                None,
                Some(BrokenHop {
                    file: rule.file.clone(),
                    line: rule.line,
                    side: BrokenSide::Caller,
                    reason: BrokenReason::MissingPeerRoute,
                    detail: Some(format!(
                        "undeclared proxy upstream '{}:{}' for '{}'",
                        rule.upstream_host,
                        rule.upstream_port.unwrap_or(0),
                        rule.location
                    )),
                }),
            )
        };

        edges.push(BridgeEdge {
            kind: BridgeKind::ProxyPass,
            from: from_ep,
            to: to_ep.clone(),
            protocol_key: rule.location.clone(),
            method: None,
            transparent_via: None,
            resolution,
            broken_reason: broken_hop.as_ref().map(|b| b.reason),
            external_service: ext_name.clone(),
            is_test: false,
        });

        pipelines.push(SealedPipeline {
            id: format!("proxy:{}:{}:{}", rule.file, rule.line, rule.location),
            name: format!("{} {}", rule.proxy_kind, rule.location),
            verdict,
            hops: vec![PipelineHop {
                kind: BridgeKind::ProxyPass,
                file: rule.file.clone(),
                line: rule.line,
                symbol: format!(
                    "{} -> {}:{}",
                    rule.location,
                    rule.upstream_host,
                    rule.upstream_port.unwrap_or(0)
                ),
                target_file: to_ep.as_ref().map(|t| t.file.clone()),
                target_line: to_ep.as_ref().map(|t| t.line),
                target_symbol: to_ep.as_ref().map(|t| t.symbol.clone()),
                transparent_via: None,
                protocol_key: rule.location.clone(),
            }],
            broken_hop,
            external_service: ext_name,
            notes: Vec::new(),
        });
    }

    // B. Swift HTTP / SSE client calls (`Streams.swift`, etc.)
    for file in analyses.iter().filter(|f| f.path.ends_with(".swift")) {
        let Some(src) = sources.get(&file.path) else {
            continue;
        };
        let extract = extract_swift_routes_from_source(src, &file.path);
        for client in extract.client_calls {
            let kind = if client.is_sse {
                BridgeKind::SseStream
            } else {
                BridgeKind::HttpClientCall
            };
            let from_ep = BridgeEndpoint {
                root_id: root_id_for_file(&client.file, default_root_id),
                file: client.file.clone(),
                line: client.line,
                symbol: client
                    .caller_symbol
                    .clone()
                    .unwrap_or_else(|| format!("{} {}", client.method, client.path)),
            };

            if client.is_dynamic {
                edges.push(BridgeEdge {
                    kind,
                    from: from_ep,
                    to: None,
                    protocol_key: client.path.clone(),
                    method: Some(client.method.clone()),
                    transparent_via: None,
                    resolution: ResolutionState::Dynamic,
                    broken_reason: None,
                    external_service: None,
                    is_test: file.is_test,
                });
                pipelines.push(SealedPipeline {
                    id: format!("swift-http:{}:{}:{}", client.file, client.line, client.path),
                    name: format!("{} {}", client.method, client.path),
                    verdict: PipelineVerdict::Dynamic,
                    hops: vec![PipelineHop {
                        kind,
                        file: client.file.clone(),
                        line: client.line,
                        symbol: client.path.clone(),
                        target_file: None,
                        target_line: None,
                        target_symbol: None,
                        transparent_via: None,
                        protocol_key: client.path.clone(),
                    }],
                    broken_hop: None,
                    external_service: None,
                    notes: client.sse_events,
                });
                continue;
            }

            let matched = unified_routes.iter().find(|r| {
                r.normalized_path == client.normalized_path
                    && (r.method == client.method || r.method == "ALL")
            });
            let (to_ep, resolution, verdict, ext_name, broken_hop) = if let Some(route) = matched {
                (
                    Some(BridgeEndpoint {
                        root_id: root_id_for_file(&route.file, default_root_id),
                        file: route.file.clone(),
                        line: route.line,
                        symbol: route.handler.clone().unwrap_or_else(|| route.path.clone()),
                    }),
                    ResolutionState::Static,
                    PipelineVerdict::Closed,
                    None,
                    None,
                )
            } else if !multi_root
                && let Some(ext) = find_declared_external_for_path(&client.path, declared_services)
            {
                (
                    None,
                    ResolutionState::External,
                    PipelineVerdict::ExternalBoundary,
                    Some(ext),
                    None,
                )
            } else {
                (
                    None,
                    ResolutionState::Missing,
                    PipelineVerdict::Open,
                    None,
                    Some(BrokenHop {
                        file: client.file.clone(),
                        line: client.line,
                        side: BrokenSide::Caller,
                        reason: BrokenReason::MissingPeerRoute,
                        detail: Some(format!(
                            "no route handles {} {}",
                            client.method, client.path
                        )),
                    }),
                )
            };

            edges.push(BridgeEdge {
                kind,
                from: from_ep,
                to: to_ep.clone(),
                protocol_key: client.normalized_path.clone(),
                method: Some(client.method.clone()),
                transparent_via: None,
                resolution,
                broken_reason: broken_hop.as_ref().map(|b| b.reason),
                external_service: ext_name.clone(),
                is_test: file.is_test,
            });
            pipelines.push(SealedPipeline {
                id: format!(
                    "swift-http:{}:{}:{}",
                    client.file, client.line, client.normalized_path
                ),
                name: format!("{} {}", client.method, client.path),
                verdict,
                hops: vec![PipelineHop {
                    kind,
                    file: client.file.clone(),
                    line: client.line,
                    symbol: format!("{} {}", client.method, client.path),
                    target_file: to_ep.as_ref().map(|t| t.file.clone()),
                    target_line: to_ep.as_ref().map(|t| t.line),
                    target_symbol: to_ep.as_ref().map(|t| t.symbol.clone()),
                    transparent_via: None,
                    protocol_key: client.normalized_path.clone(),
                }],
                broken_hop,
                external_service: ext_name,
                notes: client.sse_events,
            });
        }
    }

    // C. JS/TS, Python, and non-Tauri Rust HTTP client calls (`fetch`, `httpx`, `axios`, `reqwest`)
    for file in analyses {
        let Some(src) = sources.get(&file.path) else {
            continue;
        };
        let is_js = matches!(
            file.path.rsplit('.').next().unwrap_or(""),
            "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs"
        );
        let is_py = file.path.ends_with(".py");
        let is_rs = file.path.ends_with(".rs");
        let mut client_sites: Vec<(usize, String, String, bool)> = Vec::new();
        if is_js {
            client_sites.extend(extract_js_http_calls(src));
        } else if is_py {
            client_sites.extend(extract_py_http_calls(src));
        } else if is_rs {
            // Standalone Rust HTTP handlers (e.g. Axum `local_api.rs` -> `server.py:/unload`)
            client_sites.extend(extract_rust_http_calls(src));
        }

        for (line, method, raw_path, is_dyn) in client_sites {
            let from_ep = BridgeEndpoint {
                root_id: root_id_for_file(&file.path, default_root_id),
                file: file.path.clone(),
                line,
                symbol: format!("{method} {raw_path}"),
            };
            let caller_is_test = file.is_test || is_test_route_file(&file.path);
            if is_dyn {
                edges.push(BridgeEdge {
                    kind: BridgeKind::HttpClientCall,
                    from: from_ep,
                    to: None,
                    protocol_key: raw_path.clone(),
                    method: Some(method.clone()),
                    transparent_via: None,
                    resolution: ResolutionState::Dynamic,
                    broken_reason: None,
                    external_service: None,
                    is_test: caller_is_test,
                });
                if !caller_is_test {
                    pipelines.push(SealedPipeline {
                        id: format!("http:{}:{}:{}", file.path, line, raw_path),
                        name: format!("{method} {raw_path}"),
                        verdict: PipelineVerdict::Dynamic,
                        hops: vec![PipelineHop {
                            kind: BridgeKind::HttpClientCall,
                            file: file.path.clone(),
                            line,
                            symbol: format!("{method} {raw_path}"),
                            target_file: None,
                            target_line: None,
                            target_symbol: None,
                            transparent_via: None,
                            protocol_key: raw_path,
                        }],
                        broken_hop: None,
                        external_service: None,
                        notes: Vec::new(),
                    });
                }
                continue;
            }
            let (norm_p, _) = canonicalize_route_params(&raw_path);
            let matched = unified_routes
                .iter()
                .find(|r| r.normalized_path == norm_p && (r.method == method || r.method == "ALL"));
            if let Some(route) = matched {
                let to_ep = BridgeEndpoint {
                    root_id: root_id_for_file(&route.file, default_root_id),
                    file: route.file.clone(),
                    line: route.line,
                    symbol: route.handler.clone().unwrap_or_else(|| route.path.clone()),
                };
                edges.push(BridgeEdge {
                    kind: BridgeKind::HttpClientCall,
                    from: from_ep,
                    to: Some(to_ep.clone()),
                    protocol_key: norm_p.clone(),
                    method: Some(method.clone()),
                    transparent_via: None,
                    resolution: ResolutionState::Static,
                    broken_reason: None,
                    external_service: None,
                    is_test: caller_is_test,
                });
                // Avoid duplicating standalone pipeline if already covered by Tauri chain
                if !caller_is_test && (!is_rs || !tauri_present_for_file(file)) {
                    pipelines.push(SealedPipeline {
                        id: format!("http:{}:{}:{}", file.path, line, norm_p),
                        name: format!("{method} {raw_path}"),
                        verdict: PipelineVerdict::Closed,
                        hops: vec![PipelineHop {
                            kind: BridgeKind::HttpClientCall,
                            file: file.path.clone(),
                            line,
                            symbol: format!("{method} {raw_path}"),
                            target_file: Some(route.file.clone()),
                            target_line: Some(route.line),
                            target_symbol: route.handler.clone(),
                            transparent_via: None,
                            protocol_key: norm_p,
                        }],
                        broken_hop: None,
                        external_service: None,
                        notes: Vec::new(),
                    });
                }
            } else if !multi_root
                && let Some(ext) = find_declared_external_for_path(&raw_path, declared_services)
            {
                edges.push(BridgeEdge {
                    kind: BridgeKind::HttpClientCall,
                    from: from_ep,
                    to: None,
                    protocol_key: norm_p.clone(),
                    method: Some(method.clone()),
                    transparent_via: None,
                    resolution: ResolutionState::External,
                    broken_reason: None,
                    external_service: Some(ext.clone()),
                    is_test: caller_is_test,
                });
                if !caller_is_test {
                    pipelines.push(SealedPipeline {
                        id: format!("http:{}:{}:{}", file.path, line, norm_p),
                        name: format!("{method} {raw_path}"),
                        verdict: PipelineVerdict::ExternalBoundary,
                        hops: vec![PipelineHop {
                            kind: BridgeKind::HttpClientCall,
                            file: file.path.clone(),
                            line,
                            symbol: format!("{method} {raw_path}"),
                            target_file: None,
                            target_line: None,
                            target_symbol: None,
                            transparent_via: None,
                            protocol_key: norm_p,
                        }],
                        broken_hop: None,
                        external_service: Some(ext),
                        notes: Vec::new(),
                    });
                }
            }
        }
    }
}

fn tauri_present_for_file(file: &FileAnalysis) -> bool {
    !file.command_handlers.is_empty()
}

fn find_declared_external_for_path(
    raw_path: &str,
    declared_services: &[DeclaredService],
) -> Option<String> {
    if let Some(caps) = RE_PORT_IN_STR.captures(raw_path)
        && let Some(port) = caps.get(1).and_then(|m| m.as_str().parse::<u16>().ok())
        && let Some(svc) = declared_services.iter().find(|s| s.port == Some(port))
    {
        return Some(format!("{}:{port}", svc.name));
    }
    declared_services
        .iter()
        .find(|s| s.external)
        .map(|s| match s.port {
            Some(p) => format!("{}:{p}", s.name),
            None => s.name.clone(),
        })
}

fn build_xpc_bridges(
    sources: &HashMap<String, String>,
    default_root_id: &str,
    edges: &mut Vec<BridgeEdge>,
    pipelines: &mut Vec<SealedPipeline>,
) {
    let mut extracts = Vec::new();
    for (path, src) in sources {
        if path.ends_with(".swift") && (src.contains("XPC") || src.contains("NSXPC")) {
            extracts.push(extract_swift_routes_from_source(src, path));
        }
    }

    for proto in extracts.iter().flat_map(|e| e.xpc_protocols.iter()) {
        let impls: Vec<_> = extracts
            .iter()
            .flat_map(|e| e.xpc_impls.iter())
            .filter(|imp| imp.protocols.iter().any(|p| p == &proto.name))
            .collect();

        for method in &proto.methods {
            let mut matched_impl = None;
            for imp in &impls {
                if let Some(m) = imp.methods.iter().find(|m| m.name == method.name) {
                    matched_impl = Some((imp, m));
                    break;
                }
            }
            let from_ep = BridgeEndpoint {
                root_id: root_id_for_file(&proto.file, default_root_id),
                file: proto.file.clone(),
                line: method.line,
                symbol: format!("{}::{}", proto.name, method.name),
            };
            if let Some((imp, m)) = matched_impl {
                let to_ep = BridgeEndpoint {
                    root_id: root_id_for_file(&imp.file, default_root_id),
                    file: imp.file.clone(),
                    line: m.line,
                    symbol: format!("{}::{}", imp.class_name, m.name),
                };
                edges.push(BridgeEdge {
                    kind: BridgeKind::XpcCall,
                    from: from_ep,
                    to: Some(to_ep),
                    protocol_key: format!("{}::{}", proto.name, method.name),
                    method: None,
                    transparent_via: None,
                    resolution: ResolutionState::Static,
                    broken_reason: None,
                    external_service: None,
                    is_test: false,
                });
                pipelines.push(SealedPipeline {
                    id: format!("xpc:{}:{}", proto.name, method.name),
                    name: format!("xpc:{}::{}", proto.name, method.name),
                    verdict: PipelineVerdict::Closed,
                    hops: vec![PipelineHop {
                        kind: BridgeKind::XpcCall,
                        file: proto.file.clone(),
                        line: method.line,
                        symbol: format!("{}::{}", proto.name, method.name),
                        target_file: Some(imp.file.clone()),
                        target_line: Some(m.line),
                        target_symbol: Some(format!("{}::{}", imp.class_name, m.name)),
                        transparent_via: None,
                        protocol_key: format!("{}::{}", proto.name, method.name),
                    }],
                    broken_hop: None,
                    external_service: None,
                    notes: Vec::new(),
                });
            } else {
                edges.push(BridgeEdge {
                    kind: BridgeKind::XpcCall,
                    from: from_ep,
                    to: None,
                    protocol_key: format!("{}::{}", proto.name, method.name),
                    method: None,
                    transparent_via: None,
                    resolution: ResolutionState::Missing,
                    broken_reason: Some(BrokenReason::MissingHandler),
                    external_service: None,
                    is_test: false,
                });
                pipelines.push(SealedPipeline {
                    id: format!("xpc:{}:{}", proto.name, method.name),
                    name: format!("xpc:{}::{}", proto.name, method.name),
                    verdict: PipelineVerdict::Open,
                    hops: vec![PipelineHop {
                        kind: BridgeKind::XpcCall,
                        file: proto.file.clone(),
                        line: method.line,
                        symbol: format!("{}::{}", proto.name, method.name),
                        target_file: None,
                        target_line: None,
                        target_symbol: None,
                        transparent_via: None,
                        protocol_key: format!("{}::{}", proto.name, method.name),
                    }],
                    broken_hop: Some(BrokenHop {
                        file: proto.file.clone(),
                        line: method.line,
                        side: BrokenSide::Handler,
                        reason: BrokenReason::MissingHandler,
                        detail: Some(format!(
                            "XPC protocol method '{}::{}' has no implementing service method",
                            proto.name, method.name
                        )),
                    }),
                    external_service: None,
                    notes: Vec::new(),
                });
            }
        }
    }
}

fn build_uniffi_bridges(
    analyses: &[FileAnalysis],
    read: &dyn Fn(&str) -> Option<String>,
    default_root_id: &str,
    edges: &mut Vec<BridgeEdge>,
    pipelines: &mut Vec<SealedPipeline>,
) {
    let generated_ffi_file: Option<String> = analyses
        .iter()
        .find(|f| f.path.ends_with(".swift") && (f.is_generated || f.path.ends_with("_ffi.swift")))
        .map(|f| f.path.clone());

    let links = crate::analyzer::swift::link_uniffi_exports(analyses, read);
    let mut linked_rust_keys: HashSet<(String, String, usize)> = HashSet::new();

    for link in links {
        linked_rust_keys.insert((
            link.rust_file.clone(),
            link.rust_symbol.clone(),
            link.rust_line,
        ));
        let via = generated_ffi_file.clone();
        let from_ep = BridgeEndpoint {
            root_id: root_id_for_file(&link.swift_file, default_root_id),
            file: link.swift_file.clone(),
            line: link.swift_line,
            symbol: link.swift_name.clone(),
        };
        let to_ep = BridgeEndpoint {
            root_id: root_id_for_file(&link.rust_file, default_root_id),
            file: link.rust_file.clone(),
            line: link.rust_line,
            symbol: link.rust_symbol.clone(),
        };
        edges.push(BridgeEdge {
            kind: BridgeKind::UniffiCall,
            from: from_ep,
            to: Some(to_ep),
            protocol_key: link.rust_symbol.clone(),
            method: None,
            transparent_via: via.clone(),
            resolution: ResolutionState::Static,
            broken_reason: None,
            external_service: None,
            is_test: is_test_route_file(&link.swift_file),
        });
        pipelines.push(SealedPipeline {
            id: format!(
                "uniffi:{}:{}:{}",
                link.swift_file, link.swift_line, link.rust_symbol
            ),
            name: format!("uniffi:{} -> {}", link.swift_name, link.rust_symbol),
            verdict: PipelineVerdict::Closed,
            hops: vec![PipelineHop {
                kind: BridgeKind::UniffiCall,
                file: link.swift_file.clone(),
                line: link.swift_line,
                symbol: link.swift_name,
                target_file: Some(link.rust_file),
                target_line: Some(link.rust_line),
                target_symbol: Some(link.rust_symbol.clone()),
                transparent_via: via,
                protocol_key: link.rust_symbol,
            }],
            broken_hop: None,
            external_service: None,
            notes: Vec::new(),
        });
    }

    // Check for hand-written Swift call sites whose expected UniFFI name looks broken
    // when a `*_ffi.swift` bridge defines a function whose hand-written call site was renamed.
    if let Some(ffi_path) = &generated_ffi_file
        && let Some(ffi_src) = read(ffi_path)
    {
        let ffi_funcs: HashSet<String> = RE_SWIFT_FUNC
            .captures_iter(&ffi_src)
            .filter_map(|c| c.get(1).map(|m| m.as_str().to_string()))
            .filter(|name| !name.starts_with("uniffi") && !name.starts_with("ffi_"))
            .collect();
        for f in analyses.iter().filter(|a| a.path.ends_with(".rs")) {
            let Some(src) = read(&f.path) else { continue };
            if !src.contains("uniffi::export") {
                continue;
            }
            for exp in &f.exports {
                let line = exp.line.unwrap_or(1);
                if linked_rust_keys.contains(&(f.path.clone(), exp.name.clone(), line)) {
                    continue;
                }
                let camel = exp.name.to_lower_camel_case();
                if ffi_funcs.contains(&camel) && exp.kind == "function" {
                    // Defined in Rust + generated in *_ffi.swift, but no hand-written Swift caller!
                    pipelines.push(SealedPipeline {
                        id: format!("uniffi-open:{}:{}:{}", f.path, line, exp.name),
                        name: format!("uniffi:{}", exp.name),
                        verdict: PipelineVerdict::Open,
                        hops: vec![PipelineHop {
                            kind: BridgeKind::UniffiCall,
                            file: f.path.clone(),
                            line,
                            symbol: exp.name.clone(),
                            target_file: None,
                            target_line: None,
                            target_symbol: None,
                            transparent_via: Some(ffi_path.clone()),
                            protocol_key: exp.name.clone(),
                        }],
                        broken_hop: Some(BrokenHop {
                            file: f.path.clone(),
                            line,
                            side: BrokenSide::Handler,
                            reason: BrokenReason::MissingHandler,
                            detail: Some(format!(
                                "UniFFI export '{}' (Swift '{}') has no hand-written Swift caller",
                                exp.name, camel
                            )),
                        }),
                        external_service: None,
                        notes: Vec::new(),
                    });
                }
            }
        }
    }
}

fn build_ndjson_and_jsonl_bridges(
    sources: &HashMap<String, String>,
    default_root_id: &str,
    edges: &mut Vec<BridgeEdge>,
    pipelines: &mut Vec<SealedPipeline>,
) {
    // 1. Subprocess NDJSON RPC (Rust Command::new + method string <-> Helper handler)
    let mut rpc_callers: Vec<(String, usize, String, String)> = Vec::new(); // (file, line, bin, method)
    let mut rpc_handlers: HashMap<String, (String, usize)> = HashMap::new(); // method -> (file, line)

    for (path, src) in sources {
        let is_helper_code = path.contains("helper")
            || src.contains("readLine(")
            || src.contains("sys.stdin")
            || src.contains("stdin.lines()");
        let spawned_bin = RE_RUST_COMMAND_NEW
            .captures(src)
            .and_then(|c| c.get(1).map(|m| m.as_str().to_string()));

        for (idx, line) in src.lines().enumerate() {
            for caps in RE_NDJSON_METHOD_STR.captures_iter(line) {
                let method = caps
                    .get(1)
                    .or_else(|| caps.get(2))
                    .or_else(|| caps.get(3))
                    .map(|m| m.as_str().to_string())
                    .unwrap_or_default();
                if method.is_empty() {
                    continue;
                }
                if path.ends_with(".rs")
                    && (spawned_bin.is_some() || src.contains("ndjson") || src.contains("Stdin"))
                {
                    rpc_callers.push((
                        path.clone(),
                        idx + 1,
                        spawned_bin
                            .clone()
                            .unwrap_or_else(|| "subprocess".to_string()),
                        method,
                    ));
                } else if is_helper_code {
                    rpc_handlers.insert(method, (path.clone(), idx + 1));
                }
            }
        }
    }

    for (caller_file, caller_line, bin_name, method) in rpc_callers {
        let from_ep = BridgeEndpoint {
            root_id: root_id_for_file(&caller_file, default_root_id),
            file: caller_file.clone(),
            line: caller_line,
            symbol: format!("{bin_name}:{method}"),
        };
        if let Some((hf, hl)) = rpc_handlers.get(&method) {
            let to_ep = BridgeEndpoint {
                root_id: root_id_for_file(hf, default_root_id),
                file: hf.clone(),
                line: *hl,
                symbol: method.clone(),
            };
            edges.push(BridgeEdge {
                kind: BridgeKind::NdjsonRpc,
                from: from_ep,
                to: Some(to_ep),
                protocol_key: method.clone(),
                method: Some(method.clone()),
                transparent_via: None,
                resolution: ResolutionState::Static,
                broken_reason: None,
                external_service: None,
                is_test: is_test_route_file(&caller_file),
            });
            pipelines.push(SealedPipeline {
                id: format!("ndjson:{caller_file}:{caller_line}:{method}"),
                name: format!("ndjson:{bin_name}:{method}"),
                verdict: PipelineVerdict::Closed,
                hops: vec![PipelineHop {
                    kind: BridgeKind::NdjsonRpc,
                    file: caller_file,
                    line: caller_line,
                    symbol: format!("{bin_name}::{method}"),
                    target_file: Some(hf.clone()),
                    target_line: Some(*hl),
                    target_symbol: Some(method.clone()),
                    transparent_via: None,
                    protocol_key: method,
                }],
                broken_hop: None,
                external_service: None,
                notes: Vec::new(),
            });
        } else {
            edges.push(BridgeEdge {
                kind: BridgeKind::NdjsonRpc,
                from: from_ep,
                to: None,
                protocol_key: method.clone(),
                method: Some(method.clone()),
                transparent_via: None,
                resolution: ResolutionState::Missing,
                broken_reason: Some(BrokenReason::MissingHandler),
                external_service: None,
                is_test: is_test_route_file(&caller_file),
            });
            pipelines.push(SealedPipeline {
                id: format!("ndjson:{caller_file}:{caller_line}:{method}"),
                name: format!("ndjson:{bin_name}:{method}"),
                verdict: PipelineVerdict::Open,
                hops: vec![PipelineHop {
                    kind: BridgeKind::NdjsonRpc,
                    file: caller_file.clone(),
                    line: caller_line,
                    symbol: format!("{bin_name}::{method}"),
                    target_file: None,
                    target_line: None,
                    target_symbol: None,
                    transparent_via: None,
                    protocol_key: method.clone(),
                }],
                broken_hop: Some(BrokenHop {
                    file: caller_file,
                    line: caller_line,
                    side: BrokenSide::Caller,
                    reason: BrokenReason::MissingHandler,
                    detail: Some(format!(
                        "NDJSON RPC method '{}' has no helper handler",
                        method
                    )),
                }),
                external_service: None,
                notes: Vec::new(),
            });
        }
    }

    // 2. JSONL Event Bus (`transcript_bus.rs` <-> `bus-demux.py` <-> `OverlayState.swift`)
    let mut jsonl_writers: Vec<(String, usize, String)> = Vec::new();
    let mut jsonl_demux: Vec<(String, usize, String)> = Vec::new();
    let mut jsonl_readers: Vec<(String, usize, String)> = Vec::new();

    for (path, src) in sources {
        let has_jsonl_ref = src.contains(".jsonl") || path.contains("bus");
        if !has_jsonl_ref {
            continue;
        }
        let bus_key = RE_JSONL_FILE
            .captures(src)
            .and_then(|c| {
                c.get(1)
                    .map(|m| m.as_str().rsplit('/').next().unwrap_or("").to_string())
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "events.jsonl".to_string());
        let first_line = src
            .lines()
            .position(|l| {
                l.contains(".jsonl") || l.contains("writeln!") || l.contains("JSONDecoder")
            })
            .map(|i| i + 1)
            .unwrap_or(1);
        if path.ends_with(".rs")
            && (src.contains("append(") || src.contains("writeln!") || src.contains("to_writer"))
        {
            jsonl_writers.push((path.clone(), first_line, bus_key));
        } else if path.ends_with(".py") {
            jsonl_demux.push((path.clone(), first_line, bus_key));
        } else if path.ends_with(".swift")
            && (src.contains("JSONDecoder") || src.contains("FileHandle") || src.contains("jsonl"))
        {
            jsonl_readers.push((path.clone(), first_line, bus_key));
        }
    }

    for (wf, wl, key) in &jsonl_writers {
        let mut hops = Vec::new();
        let mut prev_file = wf.clone();
        let mut prev_line = *wl;
        if let Some((df, dl, _)) = jsonl_demux
            .iter()
            .find(|(_, _, k)| k == key)
            .or_else(|| jsonl_demux.first())
        {
            edges.push(BridgeEdge {
                kind: BridgeKind::JsonlBus,
                from: BridgeEndpoint {
                    root_id: root_id_for_file(&prev_file, default_root_id),
                    file: prev_file.clone(),
                    line: prev_line,
                    symbol: key.clone(),
                },
                to: Some(BridgeEndpoint {
                    root_id: root_id_for_file(df, default_root_id),
                    file: df.clone(),
                    line: *dl,
                    symbol: key.clone(),
                }),
                protocol_key: key.clone(),
                method: None,
                transparent_via: None,
                resolution: ResolutionState::Static,
                broken_reason: None,
                external_service: None,
                is_test: false,
            });
            hops.push(PipelineHop {
                kind: BridgeKind::JsonlBus,
                file: prev_file,
                line: prev_line,
                symbol: key.clone(),
                target_file: Some(df.clone()),
                target_line: Some(*dl),
                target_symbol: Some(key.clone()),
                transparent_via: None,
                protocol_key: key.clone(),
            });
            prev_file = df.clone();
            prev_line = *dl;
        }
        if let Some((rf, rl, _)) = jsonl_readers
            .iter()
            .find(|(_, _, k)| k == key)
            .or_else(|| jsonl_readers.first())
        {
            edges.push(BridgeEdge {
                kind: BridgeKind::JsonlBus,
                from: BridgeEndpoint {
                    root_id: root_id_for_file(&prev_file, default_root_id),
                    file: prev_file.clone(),
                    line: prev_line,
                    symbol: key.clone(),
                },
                to: Some(BridgeEndpoint {
                    root_id: root_id_for_file(rf, default_root_id),
                    file: rf.clone(),
                    line: *rl,
                    symbol: key.clone(),
                }),
                protocol_key: key.clone(),
                method: None,
                transparent_via: None,
                resolution: ResolutionState::Static,
                broken_reason: None,
                external_service: None,
                is_test: false,
            });
            hops.push(PipelineHop {
                kind: BridgeKind::JsonlBus,
                file: prev_file,
                line: prev_line,
                symbol: key.clone(),
                target_file: Some(rf.clone()),
                target_line: Some(*rl),
                target_symbol: Some(key.clone()),
                transparent_via: None,
                protocol_key: key.clone(),
            });
        }
        if !hops.is_empty() {
            let has_reader = hops.iter().any(|h| {
                h.target_file
                    .as_deref()
                    .is_some_and(|f| f.ends_with(".swift"))
            });
            pipelines.push(SealedPipeline {
                id: format!("jsonl:{wf}:{key}"),
                name: format!("jsonl:{key}"),
                verdict: if has_reader {
                    PipelineVerdict::Closed
                } else {
                    PipelineVerdict::Open
                },
                hops,
                broken_hop: (!has_reader).then(|| BrokenHop {
                    file: wf.clone(),
                    line: *wl,
                    side: BrokenSide::Caller,
                    reason: BrokenReason::MissingListener,
                    detail: Some(format!("JSONL bus '{key}' has no UI/consumer reader")),
                }),
                external_service: None,
                notes: Vec::new(),
            });
        }
    }
}

fn build_queue_bridges(
    sources: &HashMap<String, String>,
    default_root_id: &str,
    edges: &mut Vec<BridgeEdge>,
    pipelines: &mut Vec<SealedPipeline>,
) {
    // Resolve local string constants per file for stream keys (`STREAM_NAME = "stt:audio"`)
    let mut file_consts: HashMap<String, HashMap<String, String>> = HashMap::new();
    static RE_CONST_STR: Lazy<Regex> =
        Lazy::new(|| Regex::new(r#"(?m)^([A-Z][A-Z0-9_]*)\s*=\s*["']([^"']+)["']"#).unwrap());
    for (path, src) in sources.iter().filter(|(p, _)| p.ends_with(".py")) {
        let mut map = HashMap::new();
        for caps in RE_CONST_STR.captures_iter(src) {
            if let (Some(k), Some(v)) = (caps.get(1), caps.get(2)) {
                map.insert(k.as_str().to_string(), v.as_str().to_string());
            }
        }
        if !map.is_empty() {
            file_consts.insert(path.clone(), map);
        }
    }

    // 1. Redis Streams (`xadd` -> `xread`/`xreadgroup`)
    let mut producers: Vec<(String, usize, String)> = Vec::new();
    let mut consumers: HashMap<String, (String, usize)> = HashMap::new();

    for (path, src) in sources.iter().filter(|(p, _)| p.ends_with(".py")) {
        let consts = file_consts.get(path);
        for (idx, line) in src.lines().enumerate() {
            if let Some(caps) = RE_REDIS_XADD.captures(line) {
                let stream = caps.get(1).map(|m| m.as_str().to_string()).or_else(|| {
                    caps.get(2)
                        .and_then(|m| consts.and_then(|c| c.get(m.as_str()).cloned()))
                });
                if let Some(s) = stream {
                    producers.push((path.clone(), idx + 1, s));
                }
            }
            if let Some(caps) = RE_REDIS_XREAD.captures(line) {
                let stream = caps.get(1).map(|m| m.as_str().to_string()).or_else(|| {
                    caps.get(2)
                        .and_then(|m| consts.and_then(|c| c.get(m.as_str()).cloned()))
                });
                if let Some(s) = stream {
                    consumers.insert(s, (path.clone(), idx + 1));
                }
            }
        }
    }

    for (pf, pl, stream) in producers {
        let from_ep = BridgeEndpoint {
            root_id: root_id_for_file(&pf, default_root_id),
            file: pf.clone(),
            line: pl,
            symbol: format!("xadd:{stream}"),
        };
        if let Some((cf, cl)) = consumers.get(&stream) {
            let to_ep = BridgeEndpoint {
                root_id: root_id_for_file(cf, default_root_id),
                file: cf.clone(),
                line: *cl,
                symbol: format!("xread:{stream}"),
            };
            edges.push(BridgeEdge {
                kind: BridgeKind::QueueTask,
                from: from_ep,
                to: Some(to_ep),
                protocol_key: stream.clone(),
                method: Some("redis_stream".to_string()),
                transparent_via: None,
                resolution: ResolutionState::Static,
                broken_reason: None,
                external_service: None,
                is_test: is_test_route_file(&pf),
            });
            pipelines.push(SealedPipeline {
                id: format!("redis-stream:{pf}:{pl}:{stream}"),
                name: format!("redis-stream:{stream}"),
                verdict: PipelineVerdict::Closed,
                hops: vec![PipelineHop {
                    kind: BridgeKind::QueueTask,
                    file: pf,
                    line: pl,
                    symbol: format!("xadd({stream})"),
                    target_file: Some(cf.clone()),
                    target_line: Some(*cl),
                    target_symbol: Some(format!("xread({stream})")),
                    transparent_via: None,
                    protocol_key: stream,
                }],
                broken_hop: None,
                external_service: None,
                notes: Vec::new(),
            });
        } else {
            edges.push(BridgeEdge {
                kind: BridgeKind::QueueTask,
                from: from_ep,
                to: None,
                protocol_key: stream.clone(),
                method: Some("redis_stream".to_string()),
                transparent_via: None,
                resolution: ResolutionState::Missing,
                broken_reason: Some(BrokenReason::MissingHandler),
                external_service: None,
                is_test: is_test_route_file(&pf),
            });
            pipelines.push(SealedPipeline {
                id: format!("redis-stream:{pf}:{pl}:{stream}"),
                name: format!("redis-stream:{stream}"),
                verdict: PipelineVerdict::Open,
                hops: vec![PipelineHop {
                    kind: BridgeKind::QueueTask,
                    file: pf.clone(),
                    line: pl,
                    symbol: format!("xadd({stream})"),
                    target_file: None,
                    target_line: None,
                    target_symbol: None,
                    transparent_via: None,
                    protocol_key: stream.clone(),
                }],
                broken_hop: Some(BrokenHop {
                    file: pf,
                    line: pl,
                    side: BrokenSide::Caller,
                    reason: BrokenReason::MissingHandler,
                    detail: Some(format!("Redis stream '{stream}' has no consumer")),
                }),
                external_service: None,
                notes: Vec::new(),
            });
        }
    }

    // 2. ARQ tasks (`enqueue_job("task")` -> `WorkerSettings.functions = [task]`)
    let mut arq_workers: HashMap<String, (String, usize)> = HashMap::new();
    for (path, src) in sources.iter().filter(|(p, _)| p.ends_with(".py")) {
        if let Some(caps) = RE_ARQ_WORKER_FNS.captures(src)
            && let Some(list) = caps.get(1)
        {
            let line = src[..list.start()].bytes().filter(|b| *b == b'\n').count() + 1;
            for item in list.as_str().split(',') {
                let task = item.trim();
                if !task.is_empty() {
                    arq_workers.insert(task.to_string(), (path.clone(), line));
                }
            }
        }
    }

    for (path, src) in sources.iter().filter(|(p, _)| p.ends_with(".py")) {
        for (idx, line) in src.lines().enumerate() {
            if let Some(caps) = RE_ARQ_ENQUEUE.captures(line)
                && let Some(m) = caps.get(1)
            {
                let task = m.as_str().to_string();
                let from_ep = BridgeEndpoint {
                    root_id: root_id_for_file(path, default_root_id),
                    file: path.clone(),
                    line: idx + 1,
                    symbol: format!("enqueue_job:{task}"),
                };
                if let Some((wf, wl)) = arq_workers.get(&task) {
                    let to_ep = BridgeEndpoint {
                        root_id: root_id_for_file(wf, default_root_id),
                        file: wf.clone(),
                        line: *wl,
                        symbol: task.clone(),
                    };
                    edges.push(BridgeEdge {
                        kind: BridgeKind::QueueTask,
                        from: from_ep,
                        to: Some(to_ep),
                        protocol_key: task.clone(),
                        method: Some("arq".to_string()),
                        transparent_via: None,
                        resolution: ResolutionState::Static,
                        broken_reason: None,
                        external_service: None,
                        is_test: is_test_route_file(path),
                    });
                    pipelines.push(SealedPipeline {
                        id: format!("arq:{path}:{}:{task}", idx + 1),
                        name: format!("arq:{task}"),
                        verdict: PipelineVerdict::Closed,
                        hops: vec![PipelineHop {
                            kind: BridgeKind::QueueTask,
                            file: path.clone(),
                            line: idx + 1,
                            symbol: format!("enqueue_job({task})"),
                            target_file: Some(wf.clone()),
                            target_line: Some(*wl),
                            target_symbol: Some(task),
                            transparent_via: None,
                            protocol_key: m.as_str().to_string(),
                        }],
                        broken_hop: None,
                        external_service: None,
                        notes: Vec::new(),
                    });
                } else {
                    edges.push(BridgeEdge {
                        kind: BridgeKind::QueueTask,
                        from: from_ep,
                        to: None,
                        protocol_key: task.clone(),
                        method: Some("arq".to_string()),
                        transparent_via: None,
                        resolution: ResolutionState::Missing,
                        broken_reason: Some(BrokenReason::MissingHandler),
                        external_service: None,
                        is_test: is_test_route_file(path),
                    });
                    pipelines.push(SealedPipeline {
                        id: format!("arq:{path}:{}:{task}", idx + 1),
                        name: format!("arq:{task}"),
                        verdict: PipelineVerdict::Open,
                        hops: vec![PipelineHop {
                            kind: BridgeKind::QueueTask,
                            file: path.clone(),
                            line: idx + 1,
                            symbol: format!("enqueue_job({task})"),
                            target_file: None,
                            target_line: None,
                            target_symbol: None,
                            transparent_via: None,
                            protocol_key: task.clone(),
                        }],
                        broken_hop: Some(BrokenHop {
                            file: path.clone(),
                            line: idx + 1,
                            side: BrokenSide::Caller,
                            reason: BrokenReason::MissingHandler,
                            detail: Some(format!(
                                "ARQ task '{}' not registered in WorkerSettings",
                                task
                            )),
                        }),
                        external_service: None,
                        notes: Vec::new(),
                    });
                }
            }
        }
    }
}

fn build_c_abi_edges(
    analyses: &[FileAnalysis],
    sources: &HashMap<String, String>,
    default_root_id: &str,
    edges: &mut Vec<BridgeEdge>,
) {
    // Exported C-ABI symbols: Rust `#[no_mangle] extern "C" fn`, Zig `export fn`, C/ObjC definitions
    let mut exports: HashMap<String, (String, usize)> = HashMap::new();
    for file in analyses {
        if file.path.ends_with(".rs")
            && let Some(src) = sources.get(&file.path)
        {
            for caps in RE_C_EXTERN_FN.captures_iter(src) {
                if let Some(m) = caps.get(1) {
                    let line = src[..m.start()].bytes().filter(|b| *b == b'\n').count() + 1;
                    exports.insert(m.as_str().to_string(), (file.path.clone(), line));
                }
            }
        } else if file.path.ends_with(".zig") {
            for exp in &file.exports {
                if exp.kind == "export_fn" || exp.kind == "function" {
                    exports.insert(exp.name.clone(), (file.path.clone(), exp.line.unwrap_or(1)));
                }
            }
        } else if matches!(
            file.path.rsplit('.').next().unwrap_or(""),
            "c" | "cc" | "cpp" | "m" | "mm"
        ) {
            for sym in &file.local_symbols {
                if sym.kind == "func" || sym.kind == "function" {
                    exports.insert(sym.name.clone(), (file.path.clone(), sym.line.unwrap_or(1)));
                }
            }
        }
    }

    // Extern declarations / callers: Zig `extern fn`, C/ObjC bridging headers, Swift `@_silgen_name`
    for file in analyses {
        if file.path.ends_with(".zig") {
            for sym in &file.local_symbols {
                if sym.kind == "extern_fn"
                    && let Some((tf, tl)) = exports.get(&sym.name)
                    && tf != &file.path
                {
                    edges.push(BridgeEdge {
                        kind: BridgeKind::CAbiFfi,
                        from: BridgeEndpoint {
                            root_id: root_id_for_file(&file.path, default_root_id),
                            file: file.path.clone(),
                            line: sym.line.unwrap_or(1),
                            symbol: sym.name.clone(),
                        },
                        to: Some(BridgeEndpoint {
                            root_id: root_id_for_file(tf, default_root_id),
                            file: tf.clone(),
                            line: *tl,
                            symbol: sym.name.clone(),
                        }),
                        protocol_key: sym.name.clone(),
                        method: Some("c_abi".to_string()),
                        transparent_via: None,
                        resolution: ResolutionState::Static,
                        broken_reason: None,
                        external_service: None,
                        is_test: file.is_test,
                    });
                }
            }
        } else if file.path.ends_with(".swift")
            && let Some(src) = sources.get(&file.path)
        {
            for caps in RE_SWIFT_SILGEN.captures_iter(src) {
                if let Some(m) = caps.get(1) {
                    let sym = m.as_str();
                    if let Some((tf, tl)) = exports.get(sym) {
                        let line = src[..m.start()].bytes().filter(|b| *b == b'\n').count() + 1;
                        edges.push(BridgeEdge {
                            kind: BridgeKind::CAbiFfi,
                            from: BridgeEndpoint {
                                root_id: root_id_for_file(&file.path, default_root_id),
                                file: file.path.clone(),
                                line,
                                symbol: sym.to_string(),
                            },
                            to: Some(BridgeEndpoint {
                                root_id: root_id_for_file(tf, default_root_id),
                                file: tf.clone(),
                                line: *tl,
                                symbol: sym.to_string(),
                            }),
                            protocol_key: sym.to_string(),
                            method: Some("c_abi".to_string()),
                            transparent_via: None,
                            resolution: ResolutionState::Static,
                            broken_reason: None,
                            external_service: None,
                            is_test: file.is_test,
                        });
                    }
                }
            }
            // Bridging header C/ObjC functions used in Swift
            for hdr in analyses
                .iter()
                .filter(|a| a.path.ends_with("-Bridging-Header.h") || a.path.ends_with(".h"))
            {
                for inc in &hdr.imports {
                    if let Some(resolved_h) = &inc.resolved_path
                        && let Some(hdr_file) = analyses.iter().find(|a| &a.path == resolved_h)
                    {
                        for sym in &hdr_file.local_symbols {
                            if file.symbol_usage_names.contains(&sym.name)
                                && let Some((tf, tl)) = exports.get(&sym.name)
                            {
                                edges.push(BridgeEdge {
                                    kind: BridgeKind::CAbiFfi,
                                    from: BridgeEndpoint {
                                        root_id: root_id_for_file(&file.path, default_root_id),
                                        file: file.path.clone(),
                                        line: 1,
                                        symbol: sym.name.clone(),
                                    },
                                    to: Some(BridgeEndpoint {
                                        root_id: root_id_for_file(tf, default_root_id),
                                        file: tf.clone(),
                                        line: *tl,
                                        symbol: sym.name.clone(),
                                    }),
                                    protocol_key: sym.name.clone(),
                                    method: Some("bridging_header".to_string()),
                                    transparent_via: Some(hdr.path.clone()),
                                    resolution: ResolutionState::Static,
                                    broken_reason: None,
                                    external_service: None,
                                    is_test: file.is_test,
                                });
                            }
                        }
                    }
                }
            }
        }
    }

    // C/C++ files referencing `extern` / exported Zig symbols (`extern int add(...)`)
    for (path, src) in sources {
        if !matches!(
            path.rsplit('.').next().unwrap_or(""),
            "c" | "cc" | "cpp" | "h" | "hpp"
        ) {
            continue;
        }
        for (idx, line) in src.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.starts_with("extern ")
                && let Some(open_paren) = trimmed.find('(')
            {
                let before = trimmed[..open_paren].trim();
                let fn_name = before
                    .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                    .rfind(|s| !s.is_empty())
                    .unwrap_or("");
                if !fn_name.is_empty()
                    && let Some((tf, tl)) = exports.get(fn_name)
                    && tf != path
                {
                    edges.push(BridgeEdge {
                        kind: BridgeKind::CAbiFfi,
                        from: BridgeEndpoint {
                            root_id: root_id_for_file(path, default_root_id),
                            file: path.clone(),
                            line: idx + 1,
                            symbol: fn_name.to_string(),
                        },
                        to: Some(BridgeEndpoint {
                            root_id: root_id_for_file(tf, default_root_id),
                            file: tf.clone(),
                            line: *tl,
                            symbol: fn_name.to_string(),
                        }),
                        protocol_key: fn_name.to_string(),
                        method: Some("c_abi".to_string()),
                        transparent_via: None,
                        resolution: ResolutionState::Static,
                        broken_reason: None,
                        external_service: None,
                        is_test: false,
                    });
                }
            }
        }
    }
}

fn detect_convergences(pipelines: &[SealedPipeline]) -> Vec<ConvergenceGroup> {
    let mut by_target: BTreeMap<(String, String, usize), BTreeSet<String>> = BTreeMap::new();
    for p in pipelines {
        for hop in &p.hops {
            if let (Some(tf), Some(ts)) = (&hop.target_file, &hop.target_symbol)
                && matches!(hop.kind, BridgeKind::HttpClientCall | BridgeKind::ProxyPass)
            {
                by_target
                    .entry((tf.clone(), ts.clone(), hop.target_line.unwrap_or(1)))
                    .or_default()
                    .insert(p.name.clone());
            }
        }
    }
    by_target
        .into_iter()
        .filter(|(_, entries)| entries.len() > 1)
        .map(
            |((target_file, target_symbol, target_line), entries)| ConvergenceGroup {
                target_file,
                target_symbol,
                target_line,
                entries: entries.into_iter().collect(),
            },
        )
        .collect()
}

fn tf_matches_module_qualifier(tf: &str, qualifier: &str) -> bool {
    let norm = tf.replace('\\', "/");
    let stem = norm.rsplit('/').next().unwrap_or(&norm);
    if stem == format!("{qualifier}.rs") {
        return true;
    }
    stem == "mod.rs"
        && norm
            .rsplit('/')
            .nth(1)
            .is_some_and(|parent| parent == qualifier)
}

fn extract_rust_fn_span<'a>(src: &'a str, fn_name: &str) -> Option<(usize, usize, &'a str)> {
    let needle = format!("fn {fn_name}");
    let mut offset = 0usize;
    let pos = loop {
        let idx = src[offset..].find(&needle)?;
        let abs = offset + idx;
        let before_ok = abs == 0
            || src[..abs]
                .chars()
                .next_back()
                .is_some_and(|c| !c.is_alphanumeric() && c != '_');
        let after = abs + needle.len();
        let after_ok = src[after..]
            .chars()
            .next()
            .is_some_and(|c| c == '(' || c == '<' || c.is_whitespace());
        if before_ok && after_ok {
            break abs;
        }
        offset = abs + needle.len();
    };
    let rest = &src[pos..];
    let open = rest.find('{')?;
    let mut depth = 0i32;
    let mut end_rel = rest.len();
    for (i, ch) in rest[open..].char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    end_rel = open + i + 1;
                    break;
                }
            }
            _ => {}
        }
    }
    let start_line = src[..pos].bytes().filter(|b| *b == b'\n').count() + 1;
    let end_line = src[..pos + end_rel].bytes().filter(|b| *b == b'\n').count() + 1;
    Some((start_line, end_line, &rest[..end_rel]))
}

fn extract_rust_http_calls(src: &str) -> Vec<(usize, String, String, bool)> {
    let mut calls = Vec::new();
    for (idx, line) in src.lines().enumerate() {
        for caps in RE_RUST_HTTP_CALL.captures_iter(line) {
            let method = caps
                .get(1)
                .map(|m| m.as_str().to_ascii_uppercase())
                .unwrap_or_else(|| "GET".to_string());
            if let Some(fmt) = caps.get(2) {
                let s = fmt.as_str();
                if let Some(slash) = s.find('/') {
                    let path_part = &s[slash..];
                    let is_dyn = path_part.contains('{');
                    calls.push((idx + 1, method, path_part.to_string(), is_dyn));
                } else {
                    calls.push((idx + 1, method, s.to_string(), true));
                }
            } else if let Some(lit) = caps.get(3) {
                let s = lit.as_str();
                if s.contains('/') {
                    let path = if let Some(pos) = s.find("://") {
                        let after = &s[pos + 3..];
                        after
                            .find('/')
                            .map(|i| after[i..].to_string())
                            .unwrap_or_else(|| "/".to_string())
                    } else {
                        s.to_string()
                    };
                    calls.push((idx + 1, method, path, false));
                }
            } else if let Some(var) = caps.get(4) {
                let v = var.as_str();
                if v.contains("url") || v.contains("endpoint") || v.contains("path") {
                    calls.push((idx + 1, method, v.to_string(), true));
                }
            }
        }
    }
    calls
}

fn extract_js_http_calls(src: &str) -> Vec<(usize, String, String, bool)> {
    let mut calls = Vec::new();
    for (idx, line) in src.lines().enumerate() {
        for caps in RE_HTTP_CLIENT_JS.captures_iter(line) {
            let Some(arg) = caps.get(1).map(|m| m.as_str().trim()) else {
                continue;
            };
            let full = caps.get(0).map(|m| m.as_str()).unwrap_or("");
            let method = if line.contains("POST") || full.contains(".post") {
                "POST"
            } else if line.contains("PUT") || full.contains(".put") {
                "PUT"
            } else if line.contains("DELETE") || full.contains(".delete") {
                "DELETE"
            } else if line.contains("PATCH") || full.contains(".patch") {
                "PATCH"
            } else {
                "GET"
            }
            .to_string();

            if let Some(lit) = arg
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .or_else(|| arg.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
            {
                if lit.starts_with('/') || lit.contains("://") {
                    let path = if let Some(pos) = lit.find("://") {
                        let after = &lit[pos + 3..];
                        after
                            .find('/')
                            .map(|i| after[i..].to_string())
                            .unwrap_or_else(|| "/".to_string())
                    } else {
                        lit.to_string()
                    };
                    calls.push((idx + 1, method, path, false));
                }
            } else if !arg.starts_with('{') {
                calls.push((idx + 1, method, arg.to_string(), true));
            }
        }
    }
    calls
}

fn extract_py_http_calls(src: &str) -> Vec<(usize, String, String, bool)> {
    let mut calls = Vec::new();
    for (idx, line) in src.lines().enumerate() {
        for caps in RE_PY_HTTP_CALL.captures_iter(line) {
            let method = caps
                .get(1)
                .map(|m| m.as_str().to_ascii_uppercase())
                .unwrap_or_else(|| "GET".to_string());
            if let Some(lit) = caps.get(2) {
                let s = lit.as_str();
                let is_dyn = s.contains('{');
                let path = if let Some(pos) = s.find("://") {
                    let after = &s[pos + 3..];
                    after
                        .find('/')
                        .map(|i| after[i..].to_string())
                        .unwrap_or_else(|| "/".to_string())
                } else {
                    s.to_string()
                };
                if path.starts_with('/') || is_dyn {
                    calls.push((idx + 1, method, path, is_dyn));
                }
            } else if let Some(var) = caps.get(3) {
                calls.push((idx + 1, method, var.as_str().to_string(), true));
            }
        }
    }
    calls
}
