//! Swift HTTP routes, SSE clients, manifest drift, and NSXPC contract extraction.
//!
//! Covers Hummingbird (`Router<BasicRequestContext>`), Vapor, NIOHTTP1,
//! LoopbackHTTP servers, Swift HTTP/SSE clients (`Streams.swift`), route
//! manifest parameter-syntax drift (`:param` vs `{param}`), auth middleware
//! (`ServerAPIKeyMiddleware` + `isExempt`), and `NSXPCConnection` / `@objc`
//! XPC protocol contracts.
//!
//! 𝚅𝚒𝚋𝚎𝚌𝚛𝚊𝚏𝚝𝚎𝚍. with AI Agents by Vetcoders (c)2024-2026 LibraxisAI

use std::collections::{HashMap, HashSet};

use once_cell::sync::Lazy;
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::types::RouteInfo;

/// Whether a route requires authentication or is publicly exempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteAuthScope {
    Protected,
    Public,
    Unknown,
}

/// Syntax used for a path parameter segment.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParamSyntax {
    Colon,
    Brace,
}

/// A parsed Swift HTTP/WebSocket route with middleware and parameter metadata.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwiftRoute {
    pub framework: String,
    pub method: String,
    pub path: String,
    pub raw_path: String,
    pub normalized_path: String,
    pub handler: Option<String>,
    pub file: String,
    pub line: usize,
    pub auth: RouteAuthScope,
    pub is_test: bool,
    pub param_syntax: Option<ParamSyntax>,
}

/// A declared route manifest entry (e.g. `Routing/MLXServerRoute.swift`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwiftManifestRoute {
    pub symbol: String,
    pub raw_path: String,
    pub normalized_path: String,
    pub file: String,
    pub line: usize,
    pub param_syntax: Option<ParamSyntax>,
}

/// Info-level drift between a router route and a manifest route whose
/// normalized slots match (`:response_id` vs `{response_id}`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParamSyntaxDrift {
    pub normalized_path: String,
    pub router_file: String,
    pub router_line: usize,
    pub router_path: String,
    pub manifest_file: String,
    pub manifest_line: usize,
    pub manifest_path: String,
}

/// Swift HTTP or SSE client invocation (`Streams.swift`, `URLSession`, etc.).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwiftHttpClientCall {
    pub file: String,
    pub line: usize,
    pub method: String,
    pub path: String,
    pub normalized_path: String,
    pub is_sse: bool,
    pub is_dynamic: bool,
    pub sse_events: Vec<String>,
    pub caller_symbol: Option<String>,
}

/// Declared `@objc` XPC protocol and its method signatures.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwiftXpcProtocol {
    pub name: String,
    pub file: String,
    pub line: usize,
    pub methods: Vec<SwiftXpcMethod>,
}

/// One method declared on an XPC protocol.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwiftXpcMethod {
    pub name: String,
    pub line: usize,
}

/// Concrete class conforming to an XPC protocol and its implemented methods.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwiftXpcServiceImpl {
    pub class_name: String,
    pub protocols: Vec<String>,
    pub file: String,
    pub line: usize,
    pub methods: Vec<SwiftXpcMethod>,
}

/// Call site invoking a method on an XPC proxy.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwiftXpcCallSite {
    pub protocol_name: Option<String>,
    pub method_name: String,
    pub file: String,
    pub line: usize,
}

/// Complete Swift route, client, manifest, and XPC extraction for one file.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SwiftRouteExtract {
    pub routes: Vec<SwiftRoute>,
    pub manifest_routes: Vec<SwiftManifestRoute>,
    pub client_calls: Vec<SwiftHttpClientCall>,
    pub xpc_protocols: Vec<SwiftXpcProtocol>,
    pub xpc_impls: Vec<SwiftXpcServiceImpl>,
    pub xpc_calls: Vec<SwiftXpcCallSite>,
    pub has_auth_middleware: bool,
    pub exempt_paths: Vec<String>,
}

static RE_HB_ROUTE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r#"\b([A-Za-z_][A-Za-z0-9_]*)\s*\.\s*(get|post|put|delete|patch|head|options|ws|on)\s*\(\s*(.+)"#,
    )
    .expect("valid hummingbird route regex")
});

static RE_ROUTER_INIT: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"\b(?:let|var)\s+([A-Za-z_][A-Za-z0-9_]*)\s*(?::[^=]+)?=\s*(?:Router|HBRouter|Application|RoutesBuilder)\b",
    )
    .expect("valid router init regex")
});

static RE_ROUTER_GROUP: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r#"\b(?:let|var)\s+([A-Za-z_][A-Za-z0-9_]*)\s*=\s*([A-Za-z_][A-Za-z0-9_]*)\s*\.\s*(?:group|grouped)\s*\(\s*([^)]*)\)"#,
    )
    .expect("valid router group regex")
});

static RE_GROUP_CLOSURE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r#"\b([A-Za-z_][A-Za-z0-9_]*)\s*\.\s*(?:group|grouped)\s*\(\s*([^)]*)\)\s*\{\s*([A-Za-z_][A-Za-z0-9_]*)\s+in\b"#,
    )
    .expect("valid group closure regex")
});

static RE_HELPER_FN: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"\bfunc\s+([A-Za-z_][A-Za-z0-9_]*)\s*\(\s*(?:_\s+|[A-Za-z_][A-Za-z0-9_]*\s+)?([A-Za-z_][A-Za-z0-9_]*)\s*:\s*([^)]+)\)",
    )
    .expect("valid helper fn regex")
});

static RE_HELPER_CALL: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"\b([A-Za-z_][A-Za-z0-9_]*)\s*\(\s*(?:[A-Za-z_][A-Za-z0-9_]*\s*:\s*)?([A-Za-z_][A-Za-z0-9_]*)\b")
        .expect("valid helper call regex")
});

static RE_MIDDLEWARE_ADD: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?:\.middlewares\.add|\.middleware\.use|\.add\(middleware:)\s*\(\s*([A-Za-z_][A-Za-z0-9_]*)",
    )
    .expect("valid middleware regex")
});

static RE_EXEMPT_CASE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r#"(?m)(?:isExempt|exemptPaths|publicPaths|case\s+[^:]*)"#)
        .expect("valid exempt marker regex")
});

static RE_STRING_LIT: Lazy<Regex> =
    Lazy::new(|| Regex::new(r#""([^"\\\n]*(?:\\.[^"\\\n]*)*)""#).expect("valid string regex"));

static RE_NIO_CASE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r#"case\s*\(\s*\.\s*(GET|POST|PUT|DELETE|PATCH|HEAD|OPTIONS|get|post|put|delete|patch|head|options)\s*,\s*"([^"]+)"\s*\)"#)
        .expect("valid nio case regex")
});

static RE_LOOPBACK_CASE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r#"(?:case\s+"(/[^"]+)"|path\s*==\s*"(/[^"]+)"|request\.path\s*==\s*"(/[^"]+)")"#)
        .expect("valid loopback case regex")
});

static RE_MANIFEST_CASE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r#"(?:case|static\s+let|let)\s+([A-Za-z_][A-Za-z0-9_]*)\s*=\s*"(/[^"]+)""#)
        .expect("valid manifest route regex")
});

static RE_MANIFEST_INIT: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r#"(?:\.init|\b[A-Za-z_]\w*Route)\s*\(\s*(?:method\s*:\s*)?\.(get|post|put|delete|patch|head|options)\s*,\s*(?:path\s*:\s*)?"(/[^"]+)""#)
        .expect("valid manifest init route regex")
});

static RE_API_REQUEST: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r#"\b(?:[A-Za-z_][A-Za-z0-9_]*\s*\.\s*)?(?:request|stream|sendRequest|fetch)\s*\("#)
        .expect("valid swift client call regex")
});

static RE_SSE_EVENT: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r#"(?:case\s+|event(?:\.type)?\s*==\s*|type\s*==\s*)"([a-z][a-z0-9_.-]*(?:\.[a-z0-9_.-]+)+|fleet_telemetry)""#,
    )
    .expect("valid sse event regex")
});

static RE_XPC_PROTOCOL: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"@objc(?:\([^)]*\))?\s+(?:public\s+|internal\s+)?protocol\s+([A-Za-z_][A-Za-z0-9_]*)",
    )
    .expect("valid xpc protocol regex")
});

static RE_SWIFT_FUNC_DECL: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"\bfunc\s+([A-Za-z_][A-Za-z0-9_]*)\s*\(").expect("valid swift func decl regex")
});

static RE_XPC_CLASS: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"\b(?:final\s+|public\s+|internal\s+)?class\s+([A-Za-z_][A-Za-z0-9_]*)(?:<[^>]*>)?\s*:\s*([^{]+)\{",
    )
    .expect("valid xpc class regex")
});

static RE_XPC_PROXY_BIND: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"\b(?:let|var)\s+([A-Za-z_][A-Za-z0-9_]*)\s*(?::[^=]+)?=.*?(?:remoteObjectProxy|synchronousRemoteObjectProxy)[^\n]*?\bas[!?]?\s+([A-Za-z_][A-Za-z0-9_]*)",
    )
    .expect("valid xpc proxy bind regex")
});

/// Normalize HTTP path strings: always leading `/`, no duplicate `//`, no
/// trailing `/` (except `/`), never empty.
pub fn normalize_route_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "/" {
        return "/".to_string();
    }
    let parts: Vec<&str> = trimmed
        .split('/')
        .map(str::trim)
        .filter(|seg| !seg.is_empty())
        .collect();
    if parts.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", parts.join("/"))
    }
}

/// Join a router prefix and a subpath cleanly (never empty, never `//`).
pub fn join_route_paths(prefix: &str, subpath: &str) -> String {
    let p = prefix.trim();
    let s = subpath.trim();
    if p.is_empty() && s.is_empty() {
        return "/".to_string();
    }
    if p.is_empty() {
        return normalize_route_path(s);
    }
    if s.is_empty() || s == "/" {
        return normalize_route_path(p);
    }
    let joined = format!("{}/{}", p.trim_end_matches('/'), s.trim_start_matches('/'));
    normalize_route_path(&joined)
}

/// Canonicalize `:param` and `{param}` segments into `{slot}` so routes can be
/// paired across Hummingbird (`:response_id`) and manifests (`{response_id}`).
pub fn canonicalize_route_params(path: &str) -> (String, Option<ParamSyntax>) {
    let norm = normalize_route_path(path);
    let mut saw_colon = false;
    let mut saw_brace = false;
    let segments: Vec<String> = norm
        .split('/')
        .skip(1)
        .map(|seg| {
            if let Some(name) = seg.strip_prefix(':') {
                saw_colon = true;
                format!("{{{}}}", name.trim())
            } else if seg.starts_with('{') && seg.ends_with('}') && seg.len() >= 2 {
                saw_brace = true;
                let inner = &seg[1..seg.len() - 1];
                let name = inner.split(':').next().unwrap_or(inner).trim();
                format!("{{{name}}}")
            } else {
                seg.to_string()
            }
        })
        .collect();

    let syntax = if saw_colon {
        Some(ParamSyntax::Colon)
    } else if saw_brace {
        Some(ParamSyntax::Brace)
    } else {
        None
    };

    if segments.is_empty() {
        ("/".to_string(), syntax)
    } else {
        (format!("/{}", segments.join("/")), syntax)
    }
}

/// Compare router routes and manifest routes across files to surface info-level
/// `param_syntax_drift` when normalized paths match but parameter spelling differs.
pub fn detect_param_syntax_drift(extracts: &[SwiftRouteExtract]) -> Vec<ParamSyntaxDrift> {
    let mut manifests_by_norm: HashMap<String, Vec<&SwiftManifestRoute>> = HashMap::new();
    for ex in extracts {
        for m in &ex.manifest_routes {
            manifests_by_norm
                .entry(m.normalized_path.clone())
                .or_default()
                .push(m);
        }
    }

    let mut drifts = Vec::new();
    for ex in extracts {
        for r in &ex.routes {
            let Some(manifests) = manifests_by_norm.get(&r.normalized_path) else {
                continue;
            };
            for m in manifests {
                if r.raw_path != m.raw_path && r.param_syntax != m.param_syntax {
                    drifts.push(ParamSyntaxDrift {
                        normalized_path: r.normalized_path.clone(),
                        router_file: r.file.clone(),
                        router_line: r.line,
                        router_path: r.raw_path.clone(),
                        manifest_file: m.file.clone(),
                        manifest_line: m.line,
                        manifest_path: m.raw_path.clone(),
                    });
                }
            }
        }
    }
    drifts.sort_by(|a, b| {
        a.normalized_path
            .cmp(&b.normalized_path)
            .then_with(|| a.router_file.cmp(&b.router_file))
            .then_with(|| a.router_line.cmp(&b.router_line))
    });
    drifts.dedup();
    drifts
}

/// Extract Swift HTTP routes, manifests, SSE clients, and NSXPC contracts from
/// one Swift source file.
pub fn extract_swift_routes_from_source(content: &str, relative: &str) -> SwiftRouteExtract {
    let mut out = SwiftRouteExtract::default();
    let is_test = is_swift_test_path(relative);

    // Strip line/block comments while preserving line numbers.
    let masked = mask_comments_preserve_lines(content);
    let lines: Vec<&str> = masked.lines().collect();
    let raw_lines: Vec<&str> = content.lines().collect();

    // 1. Middleware and exemptions
    let (has_auth_mw, exempt_paths) = detect_middleware_and_exemptions(&masked, &raw_lines);
    out.has_auth_middleware = has_auth_mw;
    out.exempt_paths = exempt_paths.clone();

    // 2. Router variables, groups, and helper registration functions
    let mut router_prefixes: HashMap<String, String> = HashMap::new();
    let mut router_names: HashSet<String> = ["router", "app", "routes", "api", "v1"]
        .into_iter()
        .map(str::to_string)
        .collect();

    for line in &lines {
        if let Some(caps) = RE_ROUTER_INIT.captures(line)
            && let Some(var) = caps.get(1)
        {
            router_names.insert(var.as_str().to_string());
            router_prefixes
                .entry(var.as_str().to_string())
                .or_insert_with(|| "/".to_string());
        }
        if let Some(caps) = RE_ROUTER_GROUP.captures(line)
            && let (Some(child), Some(parent), Some(args)) = (caps.get(1), caps.get(2), caps.get(3))
        {
            let parent_prefix = router_prefixes
                .get(parent.as_str())
                .map(String::as_str)
                .unwrap_or("");
            let segs = extract_string_literals(args.as_str());
            let sub = segs.join("/");
            let full = join_route_paths(parent_prefix, &sub);
            router_names.insert(child.as_str().to_string());
            router_prefixes.insert(child.as_str().to_string(), full);
        }
        if let Some(caps) = RE_GROUP_CLOSURE.captures(line)
            && let (Some(parent), Some(args), Some(param)) = (caps.get(1), caps.get(2), caps.get(3))
        {
            let parent_prefix = router_prefixes
                .get(parent.as_str())
                .map(String::as_str)
                .unwrap_or("");
            let segs = extract_string_literals(args.as_str());
            let sub = segs.join("/");
            let full = join_route_paths(parent_prefix, &sub);
            router_names.insert(param.as_str().to_string());
            router_prefixes.insert(param.as_str().to_string(), full);
        }
    }

    // Collect helper functions taking a Router/RoutesBuilder parameter and their call-site prefixes.
    let mut helper_param_routers: HashMap<String, (String, String)> = HashMap::new(); // fn_name -> (param_name, call_prefix)
    for line in &lines {
        if let Some(caps) = RE_HELPER_FN.captures(line)
            && let (Some(fn_name), Some(param_name), Some(ty)) =
                (caps.get(1), caps.get(2), caps.get(3))
        {
            let ty_str = ty.as_str();
            if ty_str.contains("Router") || ty_str.contains("RoutesBuilder") {
                router_names.insert(param_name.as_str().to_string());
                helper_param_routers.insert(
                    fn_name.as_str().to_string(),
                    (param_name.as_str().to_string(), String::new()),
                );
            }
        }
    }
    for line in &lines {
        if line.trim_start().starts_with("func ") {
            continue;
        }
        for caps in RE_HELPER_CALL.captures_iter(line) {
            if let (Some(fn_name), Some(arg_var)) = (caps.get(1), caps.get(2))
                && let Some((param_name, _)) = helper_param_routers.get(fn_name.as_str()).cloned()
                && let Some(prefix) = router_prefixes.get(arg_var.as_str()).cloned()
            {
                helper_param_routers.insert(
                    fn_name.as_str().to_string(),
                    (param_name.clone(), prefix.clone()),
                );
                router_prefixes
                    .entry(param_name)
                    .or_insert_with(|| prefix.clone());
            }
        }
    }

    let framework_hint =
        if content.contains("Hummingbird") || content.contains("BasicRequestContext") {
            "hummingbird"
        } else if content.contains("import Vapor") || content.contains("RoutesBuilder") {
            "vapor"
        } else if content.contains("NIOHTTP1") || content.contains("HTTPResponseHead") {
            "niohttp1"
        } else if relative.contains("LoopbackHTTP")
            || relative.contains("NativeMLXBridge")
            || content.contains("NWListener")
            || content.contains("LoopbackHTTP")
        {
            "loopback_http"
        } else {
            "hummingbird"
        };

    // 3. Extract router.get/post/... routes (including multiline calls)
    let mut enclosing_fn: Option<String> = None;
    let mut idx = 0usize;
    while idx < lines.len() {
        let line = lines[idx];
        if let Some(caps) = RE_SWIFT_FUNC_DECL.captures(line)
            && let Some(m) = caps.get(1)
        {
            enclosing_fn = Some(m.as_str().to_string());
        }

        if let Some(caps) = RE_HB_ROUTE.captures(line) {
            let var_name = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            let method_raw = caps.get(2).map(|m| m.as_str()).unwrap_or("");
            if router_names.contains(var_name) || is_http_router_var(var_name) {
                let call_chunk = collect_call_chunk(&raw_lines, idx, 8);
                if let Some((method, raw_subpath, handler)) =
                    parse_swift_router_call(method_raw, &call_chunk)
                {
                    let prefix = router_prefixes
                        .get(var_name)
                        .map(String::as_str)
                        .unwrap_or("");
                    let full_raw = join_route_paths(prefix, &raw_subpath);
                    let (normalized_path, param_syntax) = canonicalize_route_params(&full_raw);
                    let auth = classify_route_auth(&normalized_path, has_auth_mw, &exempt_paths);
                    let handler_name = handler.or_else(|| enclosing_fn.clone());
                    out.routes.push(SwiftRoute {
                        framework: if method == "WEBSOCKET" && framework_hint == "hummingbird" {
                            "hummingbird".to_string()
                        } else {
                            framework_hint.to_string()
                        },
                        method,
                        path: full_raw.clone(),
                        raw_path: full_raw,
                        normalized_path,
                        handler: handler_name,
                        file: relative.to_string(),
                        line: idx + 1,
                        auth,
                        is_test,
                        param_syntax,
                    });
                }
            }
        }

        // NIOHTTP1 `case (.GET, "/path")`
        if let Some(caps) = RE_NIO_CASE.captures(raw_lines[idx])
            && let (Some(m), Some(p)) = (caps.get(1), caps.get(2))
        {
            let full_raw = normalize_route_path(p.as_str());
            let (normalized_path, param_syntax) = canonicalize_route_params(&full_raw);
            let auth = classify_route_auth(&normalized_path, has_auth_mw, &exempt_paths);
            out.routes.push(SwiftRoute {
                framework: "niohttp1".to_string(),
                method: m.as_str().to_ascii_uppercase(),
                path: full_raw.clone(),
                raw_path: full_raw,
                normalized_path,
                handler: enclosing_fn.clone(),
                file: relative.to_string(),
                line: idx + 1,
                auth,
                is_test,
                param_syntax,
            });
        }

        // LoopbackHTTP route branches (`case "/v1/models":` / `path == "/v1/images/generations"`)
        if (framework_hint == "loopback_http"
            || content.contains("127.0.0.1")
            || content.contains("NWListener")
            || content.contains("HTTPServer"))
            && let Some(caps) = RE_LOOPBACK_CASE.captures(raw_lines[idx])
            && let Some(p) = caps.get(1).or_else(|| caps.get(2)).or_else(|| caps.get(3))
        {
            let raw_p = p.as_str();
            if raw_p.starts_with('/') {
                let full_raw = normalize_route_path(raw_p);
                let (normalized_path, param_syntax) = canonicalize_route_params(&full_raw);
                let method = infer_method_near_line(&raw_lines, idx);
                let auth = classify_route_auth(&normalized_path, has_auth_mw, &exempt_paths);
                if !out
                    .routes
                    .iter()
                    .any(|r| r.line == idx + 1 && r.path == full_raw)
                {
                    out.routes.push(SwiftRoute {
                        framework: "loopback_http".to_string(),
                        method,
                        path: full_raw.clone(),
                        raw_path: full_raw,
                        normalized_path,
                        handler: enclosing_fn.clone(),
                        file: relative.to_string(),
                        line: idx + 1,
                        auth,
                        is_test,
                        param_syntax,
                    });
                }
            }
        }

        idx += 1;
    }

    // 4. Route manifests (`MLXServerRoute.swift` etc.)
    if relative.contains("Route") || content.contains("Route") {
        for (line_idx, raw_line) in raw_lines.iter().enumerate() {
            if let Some(caps) = RE_MANIFEST_CASE.captures(raw_line)
                && let (Some(sym), Some(path_m)) = (caps.get(1), caps.get(2))
            {
                let raw_path = normalize_route_path(path_m.as_str());
                let (normalized_path, param_syntax) = canonicalize_route_params(&raw_path);
                out.manifest_routes.push(SwiftManifestRoute {
                    symbol: sym.as_str().to_string(),
                    raw_path,
                    normalized_path,
                    file: relative.to_string(),
                    line: line_idx + 1,
                    param_syntax,
                });
            } else if let Some(caps) = RE_MANIFEST_INIT.captures(raw_line)
                && let (Some(method_m), Some(path_m)) = (caps.get(1), caps.get(2))
            {
                let raw_path = normalize_route_path(path_m.as_str());
                let (normalized_path, param_syntax) = canonicalize_route_params(&raw_path);
                out.manifest_routes.push(SwiftManifestRoute {
                    symbol: format!("manifest:{}", method_m.as_str().to_ascii_uppercase()),
                    raw_path,
                    normalized_path,
                    file: relative.to_string(),
                    line: line_idx + 1,
                    param_syntax,
                });
            }
        }
    }

    // 5. Swift HTTP & SSE clients (`Streams.swift`, `URLSession`, `api.request`)
    out.client_calls = extract_swift_client_calls(&raw_lines, relative);

    // 6. NSXPC protocols, implementations, and proxy calls
    extract_swift_xpc(&raw_lines, &lines, relative, &mut out);

    out
}

/// Convert extracted Swift routes into [`RouteInfo`] entries stored on
/// `FileAnalysis::routes`.
pub fn to_route_infos(extract: &SwiftRouteExtract) -> Vec<RouteInfo> {
    extract
        .routes
        .iter()
        .map(|r| RouteInfo {
            framework: r.framework.clone(),
            method: r.method.clone(),
            path: Some(r.path.clone()),
            name: r.handler.clone(),
            line: r.line,
        })
        .collect()
}

fn is_swift_test_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.contains("/tests/")
        || lower.starts_with("tests/")
        || lower.ends_with("tests.swift")
        || lower.ends_with("test.swift")
}

fn is_http_router_var(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("router") || lower == "app" || lower == "routes" || lower.ends_with("group")
}

fn detect_middleware_and_exemptions(masked: &str, raw_lines: &[&str]) -> (bool, Vec<String>) {
    let has_auth_mw = RE_MIDDLEWARE_ADD.is_match(masked)
        || masked.contains("ServerAPIKeyMiddleware")
        || masked.contains("APIKeyMiddleware")
        || masked.contains("BearerAuthMiddleware");

    let mut exempt = Vec::new();
    let mut in_exempt_window = 0usize;
    for line in raw_lines {
        if RE_EXEMPT_CASE.is_match(line)
            || line.contains("isExempt")
            || line.contains("exemptPaths")
            || line.contains("publicPaths")
        {
            in_exempt_window = 12;
        }
        if in_exempt_window > 0 {
            for lit in extract_string_literals(line) {
                if lit.starts_with('/') {
                    let norm = normalize_route_path(&lit);
                    if !exempt.contains(&norm) {
                        exempt.push(norm);
                    }
                }
            }
            in_exempt_window -= 1;
        }
    }
    (has_auth_mw, exempt)
}

fn classify_route_auth(
    normalized_path: &str,
    has_auth_mw: bool,
    exempt_paths: &[String],
) -> RouteAuthScope {
    if !has_auth_mw {
        return RouteAuthScope::Unknown;
    }
    if exempt_paths.iter().any(|p| p == normalized_path) {
        RouteAuthScope::Public
    } else {
        RouteAuthScope::Protected
    }
}

fn collect_call_chunk(lines: &[&str], start: usize, max_lines: usize) -> String {
    let mut chunk = String::new();
    let mut paren_depth: i32 = 0;
    let mut saw_open = false;
    for line in lines.iter().skip(start).take(max_lines) {
        if !chunk.is_empty() {
            chunk.push(' ');
        }
        chunk.push_str(line.trim());
        for ch in line.chars() {
            if ch == '(' {
                paren_depth += 1;
                saw_open = true;
            } else if ch == ')' {
                paren_depth -= 1;
            }
        }
        if saw_open && paren_depth <= 0 {
            break;
        }
    }
    chunk
}

fn parse_swift_router_call(
    method_raw: &str,
    call_chunk: &str,
) -> Option<(String, String, Option<String>)> {
    let open = call_chunk.find('(')?;
    let args_plus = &call_chunk[open + 1..];
    let mut paren_depth = 1i32;
    let mut end_idx = args_plus.len();
    for (i, ch) in args_plus.char_indices() {
        match ch {
            '(' => paren_depth += 1,
            ')' => {
                paren_depth -= 1;
                if paren_depth == 0 {
                    end_idx = i;
                    break;
                }
            }
            _ => {}
        }
    }
    let args_str = &args_plus[..end_idx];
    let mut path_segments = Vec::new();
    let mut explicit_method: Option<String> = None;
    let mut handler: Option<String> = None;

    for part in split_top_level_commas(args_str) {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        if !p.starts_with('"')
            && !p.starts_with('\'')
            && let Some((label, val)) = p.split_once(':')
            && !label.trim().is_empty()
            && label
                .trim()
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            let lbl = label.trim();
            let v = val.trim();
            match lbl {
                "use" | "handler" => {
                    let h = v.trim_start_matches("Self.").trim_start_matches("self.");
                    if !h.is_empty() && !h.starts_with('{') {
                        handler = Some(h.to_string());
                    }
                }
                "method" => {
                    let m = v.trim_start_matches('.').to_ascii_uppercase();
                    if !m.is_empty() {
                        explicit_method = Some(m);
                    }
                }
                _ => {}
            }
        } else {
            let lits = extract_string_literals(p);
            if !lits.is_empty() {
                path_segments.extend(lits);
            }
        }
    }

    if path_segments.is_empty() {
        return None;
    }

    let method = if method_raw.eq_ignore_ascii_case("ws") {
        "WEBSOCKET".to_string()
    } else if method_raw.eq_ignore_ascii_case("on") {
        explicit_method.unwrap_or_else(|| "GET".to_string())
    } else {
        method_raw.to_ascii_uppercase()
    };

    let raw_path = if path_segments.len() == 1 {
        normalize_route_path(&path_segments[0])
    } else {
        normalize_route_path(&path_segments.join("/"))
    };

    Some((method, raw_path, handler))
}

fn infer_method_near_line(lines: &[&str], idx: usize) -> String {
    let start = idx.saturating_sub(2);
    let end = (idx + 3).min(lines.len());
    let window = lines[start..end].join(" ");
    for m in ["POST", "PUT", "DELETE", "PATCH", "GET"] {
        if window.contains(m) || window.contains(&format!(".{}", m.to_ascii_lowercase())) {
            return m.to_string();
        }
    }
    "GET".to_string()
}

fn extract_swift_client_calls(lines: &[&str], relative: &str) -> Vec<SwiftHttpClientCall> {
    let mut calls = Vec::new();
    let mut enclosing_fn: Option<String> = None;

    // Collect file-wide SSE demux event literals (`case "response.output_text.delta":`, etc.)
    let all_sse_events: Vec<String> = {
        let mut evs = Vec::new();
        for line in lines {
            for caps in RE_SSE_EVENT.captures_iter(line) {
                if let Some(m) = caps.get(1) {
                    let name = m.as_str().to_string();
                    if !evs.contains(&name) {
                        evs.push(name);
                    }
                }
            }
        }
        evs
    };

    for (idx, line) in lines.iter().enumerate() {
        if let Some(caps) = RE_SWIFT_FUNC_DECL.captures(line)
            && let Some(m) = caps.get(1)
        {
            enclosing_fn = Some(m.as_str().to_string());
        }

        if RE_API_REQUEST.is_match(line) {
            let chunk = collect_call_chunk(lines, idx, 10);
            if chunk.contains("path:") || chunk.contains("url:") || chunk.contains("http") {
                let is_sse = chunk.contains("text/event-stream")
                    || chunk.contains("EventSource")
                    || chunk.contains("stream(")
                    || relative.contains("Stream");
                let method = extract_named_arg_string(&chunk, "method")
                    .unwrap_or_else(|| "GET".to_string())
                    .to_ascii_uppercase();

                let raw_path_arg = extract_named_arg_raw(&chunk, "path")
                    .or_else(|| extract_named_arg_raw(&chunk, "url"))
                    .or_else(|| first_string_arg(&chunk));

                if let Some(raw_arg) = raw_path_arg {
                    let is_dynamic = raw_arg.contains("\\(")
                        || (!raw_arg.starts_with('"') && !raw_arg.contains('"'));
                    let path_val = if is_dynamic {
                        raw_arg.clone()
                    } else {
                        extract_string_literals(&raw_arg)
                            .into_iter()
                            .next()
                            .map(|p| strip_url_origin(&p))
                            .unwrap_or(raw_arg)
                    };
                    let normalized = if is_dynamic {
                        path_val.clone()
                    } else {
                        canonicalize_route_params(&path_val).0
                    };
                    let sse_events = if is_sse {
                        all_sse_events.clone()
                    } else {
                        Vec::new()
                    };
                    calls.push(SwiftHttpClientCall {
                        file: relative.to_string(),
                        line: idx + 1,
                        method,
                        path: path_val,
                        normalized_path: normalized,
                        is_sse,
                        is_dynamic,
                        sse_events,
                        caller_symbol: enclosing_fn.clone(),
                    });
                }
            }
        }
    }
    calls
}

fn extract_swift_xpc(
    raw_lines: &[&str],
    masked_lines: &[&str],
    relative: &str,
    out: &mut SwiftRouteExtract,
) {
    // Pass 1: protocols & implementing classes by brace depth
    let mut i = 0usize;
    while i < masked_lines.len() {
        let line = masked_lines[i];
        if let Some(caps) = RE_XPC_PROTOCOL.captures(line)
            && let Some(proto_m) = caps.get(1)
        {
            let proto_name = proto_m.as_str().to_string();
            let block_end = find_brace_block_end(masked_lines, i);
            let mut methods = Vec::new();
            for (j, body_line) in masked_lines
                .iter()
                .enumerate()
                .take(block_end + 1)
                .skip(i + 1)
            {
                if let Some(mcaps) = RE_SWIFT_FUNC_DECL.captures(body_line)
                    && let Some(m) = mcaps.get(1)
                {
                    methods.push(SwiftXpcMethod {
                        name: m.as_str().to_string(),
                        line: j + 1,
                    });
                }
            }
            if proto_name.contains("XPC")
                || raw_lines
                    .iter()
                    .any(|l| l.contains("NSXPC") || l.contains(&proto_name))
            {
                out.xpc_protocols.push(SwiftXpcProtocol {
                    name: proto_name,
                    file: relative.to_string(),
                    line: i + 1,
                    methods,
                });
            }
            i = block_end + 1;
            continue;
        }

        if let Some(caps) = RE_XPC_CLASS.captures(line)
            && let (Some(cls), Some(bases)) = (caps.get(1), caps.get(2))
        {
            let protocols: Vec<String> = bases
                .as_str()
                .split(',')
                .map(|b| b.trim().split('<').next().unwrap_or("").trim().to_string())
                .filter(|b| b.contains("XPC") || b.contains("NSXPCListenerDelegate"))
                .collect();
            if !protocols.is_empty() {
                let block_end = find_brace_block_end(masked_lines, i);
                let mut methods = Vec::new();
                for (j, body_line) in masked_lines
                    .iter()
                    .enumerate()
                    .take(block_end + 1)
                    .skip(i + 1)
                {
                    if let Some(mcaps) = RE_SWIFT_FUNC_DECL.captures(body_line)
                        && let Some(m) = mcaps.get(1)
                    {
                        methods.push(SwiftXpcMethod {
                            name: m.as_str().to_string(),
                            line: j + 1,
                        });
                    }
                }
                out.xpc_impls.push(SwiftXpcServiceImpl {
                    class_name: cls.as_str().to_string(),
                    protocols,
                    file: relative.to_string(),
                    line: i + 1,
                    methods,
                });
            }
        }
        i += 1;
    }

    // Pass 2: proxy calls (`proxy.method(...)` where proxy was bound via `as? ...XPCProtocol`)
    let mut proxy_vars: HashMap<String, String> = HashMap::new();
    for (idx, line) in raw_lines.iter().enumerate() {
        if let Some(caps) = RE_XPC_PROXY_BIND.captures(line)
            && let (Some(var), Some(proto)) = (caps.get(1), caps.get(2))
        {
            proxy_vars.insert(var.as_str().to_string(), proto.as_str().to_string());
        }
        for (var, proto) in &proxy_vars {
            let prefix = format!("{var}.");
            if let Some(pos) = line.find(&prefix) {
                let rest = &line[pos + prefix.len()..];
                let method_name: String = rest
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect();
                if !method_name.is_empty()
                    && rest[method_name.len()..].trim_start().starts_with('(')
                {
                    out.xpc_calls.push(SwiftXpcCallSite {
                        protocol_name: Some(proto.clone()),
                        method_name,
                        file: relative.to_string(),
                        line: idx + 1,
                    });
                }
            }
        }
    }
}

fn find_brace_block_end(lines: &[&str], start: usize) -> usize {
    let mut depth = 0i32;
    let mut saw_open = false;
    for (idx, line) in lines.iter().enumerate().skip(start) {
        for ch in line.chars() {
            if ch == '{' {
                depth += 1;
                saw_open = true;
            } else if ch == '}' {
                depth -= 1;
            }
        }
        if saw_open && depth <= 0 {
            return idx;
        }
    }
    lines.len().saturating_sub(1)
}

fn extract_named_arg_raw(chunk: &str, label: &str) -> Option<String> {
    let needle = format!("{label}:");
    let pos = chunk.find(&needle)?;
    let rest = chunk[pos + needle.len()..].trim_start();
    let end = split_top_level_commas(rest)
        .into_iter()
        .next()
        .map(|s| s.len())
        .unwrap_or(rest.len());
    let val = rest[..end].trim().trim_end_matches(')').trim();
    (!val.is_empty()).then(|| val.to_string())
}

fn extract_named_arg_string(chunk: &str, label: &str) -> Option<String> {
    let raw = extract_named_arg_raw(chunk, label)?;
    extract_string_literals(&raw).into_iter().next()
}

fn first_string_arg(chunk: &str) -> Option<String> {
    let open = chunk.find('(')?;
    extract_string_literals(&chunk[open + 1..])
        .into_iter()
        .next()
}

fn strip_url_origin(raw: &str) -> String {
    if let Some(pos) = raw.find("://") {
        let after = &raw[pos + 3..];
        if let Some(slash) = after.find('/') {
            return normalize_route_path(&after[slash..]);
        }
        return "/".to_string();
    }
    normalize_route_path(raw)
}

fn extract_string_literals(text: &str) -> Vec<String> {
    RE_STRING_LIT
        .captures_iter(text)
        .filter_map(|c| c.get(1).map(|m| m.as_str().to_string()))
        .collect()
}

fn split_top_level_commas(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut in_str = false;
    let mut escape = false;
    let mut start = 0usize;
    for (i, ch) in s.char_indices() {
        if escape {
            escape = false;
            continue;
        }
        if in_str {
            if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_str = false;
            }
            continue;
        }
        match ch {
            '"' => in_str = true,
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth = (depth - 1).max(0),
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

fn mask_comments_preserve_lines(content: &str) -> String {
    let mut out = String::with_capacity(content.len());
    let bytes = content.as_bytes();
    let mut i = 0usize;
    let mut block_depth = 0usize;
    let mut in_str = false;
    let mut escape = false;

    while i < bytes.len() {
        if block_depth > 0 {
            if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                block_depth += 1;
                out.push_str("  ");
                i += 2;
                continue;
            }
            if i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                block_depth -= 1;
                out.push_str("  ");
                i += 2;
                continue;
            }
            out.push(if bytes[i] == b'\n' { '\n' } else { ' ' });
            i += 1;
            continue;
        }

        if in_str {
            let ch = content[i..].chars().next().unwrap_or(' ');
            out.push(ch);
            if escape {
                escape = false;
            } else if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_str = false;
            }
            i += ch.len_utf8();
            continue;
        }

        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            while i < bytes.len() && bytes[i] != b'\n' {
                out.push(' ');
                i += 1;
            }
            continue;
        }
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            block_depth = 1;
            out.push_str("  ");
            i += 2;
            continue;
        }

        let ch = content[i..].chars().next().unwrap_or(' ');
        if ch == '"' {
            in_str = true;
        }
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}
