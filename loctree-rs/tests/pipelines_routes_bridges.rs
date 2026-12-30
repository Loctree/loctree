//! Pipeline detection, route matching and cross-language calls.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use assert_cmd::Command;
use serde_json::Value;
use tempfile::TempDir;

use loctree::analyzer::c_family_syntax::analyze_c_family_file;
use loctree::analyzer::pipelines::{
    BridgeKind, BrokenReason, PipelineVerdict, build_sealed_pipelines_with_reader,
    collect_unified_routes,
};
use loctree::analyzer::swift::analyze_swift_file;
use loctree::analyzer::swift_routes::{
    RouteAuthScope, detect_param_syntax_drift, extract_swift_routes_from_source,
};
use loctree::analyzer::zig::analyze_zig_file;
use loctree::ast_query::{is_zig_language_alias, is_zig_path};

fn loct(root: &Path, cache: &Path) -> Command {
    let mut cmd = Command::cargo_bin("loct").expect("loct binary");
    cmd.current_dir(root)
        .env("LOCT_CACHE_DIR", cache)
        .env("LOCT_OPEN_BROWSER", "0")
        .env("NO_COLOR", "1")
        .env(loctree::snapshot::LOCT_ALLOW_NON_GIT_ROOT_ENV, "1");
    cmd
}

fn write(root: &Path, rel: &str, content: &str) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn run_ok(root: &Path, cache: &Path, args: &[&str]) -> std::process::Output {
    let out = loct(root, cache).args(args).output().expect("run loct");
    assert!(
        out.status.success(),
        "loct {} failed:\nstdout:\n{}\nstderr:\n{}",
        args.join(" "),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

#[test]
fn tauri_anti_fp_clipdo_signpath_and_logger_emit() {
    let tmp = TempDir::new().unwrap();
    let cache = TempDir::new().unwrap();
    let root = tmp.path();

    // Non-Tauri repo (`ClipDo`-style): no `@tauri-apps/` dep, local `invoke` in .mjs, `logger.emit`
    write(
        root,
        "package.json",
        r#"{"name":"clipdo","dependencies":{"react":"^18.0.0"}}"#,
    );
    write(
        root,
        "scripts/signpath-stages.mjs",
        r#"
function invoke(stage, opts) {
    return `${stage}:${opts?.mode ?? "dry"}`;
}
export function runStages() {
    return invoke("notarize_stage", { mode: "local" });
}
"#,
    );
    write(
        root,
        "src/telemetry.ts",
        r#"
const logger = { emit: (name: string, data: unknown) => ({ name, data }) };
export function trackBoot() {
    logger.emit("boot_complete", { ok: true });
}
"#,
    );

    let out = run_ok(root, cache.path(), &["pipelines", "--json"]);
    let json: Value = serde_json::from_slice(&out.stdout).expect("pipelines json");
    assert_eq!(
        json["tauriStack"].as_bool(),
        Some(false),
        "non-Tauri repo must report tauriStack == false"
    );
    let commands_total = json["commands"]["stats"]["total"].as_u64().unwrap_or(0);
    assert_eq!(
        commands_total, 0,
        "local function invoke() in signpath-stages.mjs must not produce Tauri command FPs: {json}"
    );
    let ghost = json["events"]["stats"]["ghostCount"].as_u64().unwrap_or(0);
    assert_eq!(
        ghost, 0,
        "logger.emit must not produce Tauri ghost events: {json}"
    );

    // `loct commands` and `loct events` also obey the two-level anti-FP gate
    let cmds_out = run_ok(root, cache.path(), &["commands", "--json"]);
    let cmds_json: Value = serde_json::from_slice(&cmds_out.stdout).unwrap();
    assert_eq!(
        cmds_json.as_array().map(|a| a.len()),
        Some(0),
        "non-Tauri repo commands --json must be empty: {cmds_json}"
    );

    let ev_out = run_ok(root, cache.path(), &["events", "--json"]);
    let ev_json: Value = serde_json::from_slice(&ev_out.stdout).unwrap();
    assert_eq!(
        ev_json["events"].as_array().map(|a| a.len()).unwrap_or(0),
        0
    );
}

#[test]
fn tauri_invoke_arg_validation_and_python_convergence_cli() {
    let tmp = TempDir::new().unwrap();
    let cache = TempDir::new().unwrap();
    let root = tmp.path();

    write(
        root,
        "package.json",
        r#"{"name":"demo-next","dependencies":{"@tauri-apps/api":"^2.0.0"}}"#,
    );
    write(
        root,
        "src-tauri/Cargo.toml",
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n[dependencies]\ntauri = \"2\"\n",
    );
    write(
        root,
        "src-tauri/src/vault.rs",
        r#"
#[tauri::command]
pub fn save_note(note_id: String, body_text: String) -> Result<(), String> {
    let _ = (note_id, body_text);
    Ok(())
}

#[tauri::command(rename_all = "snake_case")]
pub fn delete_audio(audio_id: String, hard_delete: Option<bool>) -> Result<(), String> {
    let _ = (audio_id, hard_delete);
    Ok(())
}
"#,
    );
    write(
        root,
        "src/notes.ts",
        r#"
import { invoke } from "@tauri-apps/api/core";

export async function persistNote(noteId: string, bodyText: string) {
    return invoke("save_note", { noteId, bodyText });
}

export async function removeAudio(audioId: string) {
    // Mismatch: passes `audioUuid` instead of required `audio_id` / `audioId`
    return invoke("delete_audio", { audioUuid: audioId });
}
"#,
    );
    write(
        root,
        "py/server.py",
        r#"
from fastapi import FastAPI
app = FastAPI()

@app.post("/v1/notes")
def save_note_http():
    return {"ok": True}
"#,
    );
    write(
        root,
        "py/worker_client.py",
        r#"
import httpx
def push_note():
    return httpx.post("http://127.0.0.1:8088/v1/notes")
"#,
    );
    write(
        root,
        "nginx/api.conf",
        r#"
server {
    listen 80;
    location /v1/notes {
        proxy_pass http://127.0.0.1:8088/v1/notes;
    }
}
"#,
    );

    let out = run_ok(root, cache.path(), &["pipelines", "--json"]);
    let json: Value = serde_json::from_slice(&out.stdout).expect("pipelines json");
    assert_eq!(json["tauriStack"].as_bool(), Some(true));

    let sealed = json["sealedPipelines"].as_array().expect("sealedPipelines");
    let save_closed = sealed.iter().any(|p| {
        p["name"].as_str() == Some("tauri:save_note") && p["verdict"].as_str() == Some("CLOSED")
    });
    assert!(
        save_closed,
        "camelCase noteId/bodyText must seal snake_case save_note as CLOSED: {sealed:?}"
    );

    let delete_open = sealed.iter().any(|p| {
        p["name"].as_str() == Some("tauri:delete_audio")
            && p["verdict"].as_str() == Some("OPEN")
            && matches!(
                p["broken_hop"]["reason"].as_str(),
                Some("arg_key_mismatch" | "missing_required_arg")
            )
    });
    assert!(
        delete_open,
        "delete_audio missing required arg `audio_id` must flip CLOSED -> OPEN: {sealed:?}"
    );

    // Convergence: >=2 distinct entrypoints (HTTP client + Nginx proxy) reaching `save_note_http`
    let convs = json["convergences"].as_array().expect("convergences");
    assert!(
        convs.iter().any(|c| {
            c["target_symbol"].as_str() == Some("save_note_http")
                && c["entries"].as_array().is_some_and(|e| e.len() >= 2)
        }),
        "expected convergent target save_note_http: {convs:?}"
    );

    // Text rendering must stay strictly < 32 KB
    let txt = run_ok(root, cache.path(), &["pipelines"]);
    assert!(
        txt.stdout.len() < 32 * 1024,
        "pipelines text exceeded 32KB: {}",
        txt.stdout.len()
    );
}

#[test]
fn swift_hummingbird_loopback_sse_manifest_drift_and_xpc() {
    let server_swift = r#"
import Hummingbird

struct ServerAPIKeyMiddleware {
    static func isExempt(_ request: Request) -> Bool {
        let path = request.uri.path
        return path == "/health" || path == "/v1/health"
    }
}

func buildRouter() -> Router<BasicRequestContext> {
    let router = Router()
    router.middlewares.add(ServerAPIKeyMiddleware())
    router.get("/health", use: healthHandler)
    router.get("/v1/responses/:response_id") { _, _ in
        return "ok"
    }
    let v1 = router.group("/v1")
    v1.post("/chat/completions", use: chatHandler)
    return router
}
"#;
    let manifest_swift = r#"
public struct MLXServerRoute {
    public static let manifest: [MLXServerRoute] = [
        .init(.get, "/health"),
        .init(.get, "/v1/responses/{response_id}"),
    ]
}
"#;
    let client_swift = r#"
import Foundation

func streamResponses() async {
    let _ = api.request(method: "POST", path: "/v1/chat/completions")
    switch event.type {
    case "response.output_text.delta":
        break
    default:
        break
    }
}
"#;
    let loopback_and_xpc_swift = r#"
import Foundation

@objc protocol HelperXPCProtocol {
    func transcribeChunk()
    func missingImplMethod()
}

final class HelperXPCService: NSObject, HelperXPCProtocol {
    func transcribeChunk() {}
}

func handleLoopback(_ method: String, _ path: String) {
    switch (method, path) {
    case (.GET, "/loopback/ping"):
        break
    default:
        break
    }
}
"#;

    let ex_server =
        extract_swift_routes_from_source(server_swift, "HTTP/MLXServerApplication.swift");
    let ex_manifest =
        extract_swift_routes_from_source(manifest_swift, "Routing/MLXServerRoute.swift");
    let ex_client = extract_swift_routes_from_source(client_swift, "Client/Streams.swift");
    let ex_loop = extract_swift_routes_from_source(loopback_and_xpc_swift, "XPC/Helper.swift");

    // Hummingbird routes: use:, trailing closure, group, auth scope
    assert!(
        ex_server.routes.iter().any(|r| {
            r.framework == "hummingbird"
                && r.method == "GET"
                && r.path == "/health"
                && r.auth == RouteAuthScope::Public
        }),
        "expected Public /health route: {:?}",
        ex_server.routes
    );
    assert!(
        ex_server.routes.iter().any(|r| {
            r.framework == "hummingbird"
                && r.method == "GET"
                && r.path == "/v1/responses/:response_id"
                && r.normalized_path == "/v1/responses/{response_id}"
                && r.auth == RouteAuthScope::Protected
        }),
        "expected Protected /v1/responses/:response_id: {:?}",
        ex_server.routes
    );
    assert!(
        ex_server.routes.iter().any(|r| {
            r.method == "POST"
                && r.path == "/v1/chat/completions"
                && r.auth == RouteAuthScope::Protected
        }),
        "expected group-prefixed Protected POST /v1/chat/completions: {:?}",
        ex_server.routes
    );

    // Param syntax drift (`:response_id` vs `{response_id}`)
    let drifts = detect_param_syntax_drift(&[ex_server, ex_manifest]);
    assert!(
        drifts.iter().any(|d| {
            d.normalized_path == "/v1/responses/{response_id}"
                && d.router_path == "/v1/responses/:response_id"
                && d.manifest_path == "/v1/responses/{response_id}"
        }),
        "expected param_syntax_drift between :response_id and {{response_id}}: {drifts:?}"
    );

    // Swift SSE client
    assert!(
        ex_client
            .client_calls
            .iter()
            .any(|c| c.path == "/v1/chat/completions"
                && c.sse_events
                    .iter()
                    .any(|e| e == "response.output_text.delta")),
        "expected Swift SSE client call: {:?}",
        ex_client.client_calls
    );

    // LoopbackHTTP + XPC protocol/impl
    assert!(
        ex_loop.routes.iter().any(|r| r.path == "/loopback/ping"),
        "expected loopback route: {:?}",
        ex_loop.routes
    );
    assert!(
        ex_loop
            .xpc_protocols
            .iter()
            .any(|p| p.name == "HelperXPCProtocol" && p.methods.len() == 2)
    );

    // Sealed pipelines over these Swift files: XPC closed + open, HTTP closed
    let mut files = Vec::new();
    let mut contents = HashMap::new();
    for (p, src) in [
        ("HTTP/MLXServerApplication.swift", server_swift),
        ("Client/Streams.swift", client_swift),
        ("XPC/Helper.swift", loopback_and_xpc_swift),
    ] {
        files.push(analyze_swift_file(src, p.to_string()));
        contents.insert(p.to_string(), src.to_string());
    }
    let read = |p: &str| contents.get(p).cloned();
    let report = build_sealed_pipelines_with_reader(&files, &[PathBuf::from(".")], &read);
    assert!(report.pipelines.iter().any(|p| {
        p.name == "xpc:HelperXPCProtocol::transcribeChunk" && p.verdict == PipelineVerdict::Closed
    }));
    assert!(report.pipelines.iter().any(|p| {
        p.name == "xpc:HelperXPCProtocol::missingImplMethod" && p.verdict == PipelineVerdict::Open
    }));
}

#[test]
fn fastapi_ws_two_level_prefix_basehttp_and_test_exclusion() {
    let tmp = TempDir::new().unwrap();
    let cache = TempDir::new().unwrap();
    let root = tmp.path();

    write(
        root,
        "app/main.py",
        r#"
from fastapi import FastAPI
from app.routers import items

app = FastAPI()
app.include_router(items.router, prefix="/api/v1")
"#,
    );
    write(
        root,
        "app/routers/items.py",
        r#"
from fastapi import APIRouter

router = APIRouter(prefix="/items")

@router.post("")
async def create_item():
    return {"ok": True}

@router.websocket("/ws")
async def stream_items(ws):
    await ws.accept()
"#,
    );
    write(
        root,
        "app/health_srv.py",
        r#"
from http.server import BaseHTTPRequestHandler

class HealthHandler(BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
"#,
    );
    write(
        root,
        "tests/test_routes.py",
        r#"
from fastapi import FastAPI
test_app = FastAPI()

@test_app.get("/_test_only")
def test_only():
    return {}
"#,
    );

    // Default `loct routes --json` excludes `[test]` routes
    let out = run_ok(root, cache.path(), &["routes", "--json"]);
    let json: Value = serde_json::from_slice(&out.stdout).expect("routes json");
    let routes = json["routes"].as_array().expect("routes array");
    let paths: Vec<&str> = routes.iter().filter_map(|r| r["path"].as_str()).collect();
    assert!(
        paths.contains(&"/api/v1/items"),
        "expected 2-level APIRouter(prefix) + empty decorator path joined cleanly: {paths:?}"
    );
    assert!(
        paths.contains(&"/api/v1/items/ws"),
        "expected @router.websocket route joined with prefix: {paths:?}"
    );
    assert!(
        routes
            .iter()
            .any(|r| r["framework"].as_str() == Some("stdlib_http")
                && r["method"].as_str() == Some("GET")),
        "expected BaseHTTPRequestHandler do_GET route: {routes:?}"
    );
    assert!(
        !paths.contains(&"/_test_only"),
        "test route must be excluded by default: {paths:?}"
    );
    assert!(
        json["summary"]["hidden_test_routes"].as_u64().unwrap_or(0) >= 1,
        "hidden_test_routes count should be >= 1"
    );

    // `--include-ignored` reveals the `[test]` route
    let out_inc = run_ok(
        root,
        cache.path(),
        &["routes", "--include-ignored", "--json"],
    );
    let json_inc: Value = serde_json::from_slice(&out_inc.stdout).unwrap();
    let paths_inc: Vec<&str> = json_inc["routes"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|r| r["path"].as_str())
        .collect();
    assert!(paths_inc.contains(&"/_test_only"));

    let _ = collect_unified_routes;
}

#[test]
fn proxy_external_boundary_vs_multi_root_pipelines() {
    let tmp = TempDir::new().unwrap();
    let cache = TempDir::new().unwrap();
    let root_a = tmp.path().join("edge-proxy");
    let root_b = tmp.path().join("backend-api");

    write(
        &root_a,
        "nginx/gateway.conf",
        r#"
server {
    listen 80;
    location /v1/models {
        proxy_pass http://127.0.0.1:8088/v1/models;
    }
}
"#,
    );
    write(
        &root_a,
        "services.yaml",
        r#"
services:
  mlx-server:
    host: 127.0.0.1
    port: 8088
    external: true
"#,
    );
    write(
        &root_b,
        "server.py",
        r#"
from fastapi import FastAPI
app = FastAPI()

@app.get("/v1/models")
def list_models():
    return []
"#,
    );

    // Single-root on edge-proxy: declared external service => EXTERNAL_BOUNDARY
    let single = run_ok(&root_a, cache.path(), &["pipelines", "--json"]);
    let single_json: Value = serde_json::from_slice(&single.stdout).unwrap();
    assert!(
        single_json["sealedPipelines"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["verdict"].as_str() == Some("EXTERNAL_BOUNDARY")),
        "single-root proxy to declared service should be EXTERNAL_BOUNDARY: {single_json}"
    );

    // Multi-root `--roots edge-proxy,backend-api`: matches backend route => CLOSED
    let roots_arg = format!("{},{}", root_a.display(), root_b.display());
    let multi = run_ok(
        &root_a,
        cache.path(),
        &["pipelines", "--roots", &roots_arg, "--json"],
    );
    let multi_json: Value = serde_json::from_slice(&multi.stdout).unwrap();
    assert!(
        multi_json["sealedPipelines"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["verdict"].as_str() == Some("CLOSED")),
        "multi-root --roots with matching backend route must seal as CLOSED: {multi_json}"
    );
}

#[test]
fn uniffi_transparent_bridge_closed_vs_open_and_zero_dead_parrot() {
    let tmp = TempDir::new().unwrap();
    let cache = TempDir::new().unwrap();
    let root = tmp.path();

    write(
        root,
        "Cargo.toml",
        "[package]\nname = \"x9bridge\"\nversion = \"0.1.0\"\n",
    );
    write(
        root,
        "bridge/src/config.rs",
        r#"
#[derive(uniffi::Enum)]
pub enum CsMode {
    Fast,
    Full,
}

#[derive(uniffi::Record)]
pub struct CsReceipt {
    pub status: String,
}

#[derive(uniffi::Object)]
pub struct CsEngine {}

#[uniffi::export]
impl CsEngine {
    #[uniffi::constructor]
    pub fn new() -> Self {
        Self {}
    }

    pub fn verify_state(&self) -> bool {
        true
    }
}

#[uniffi::export(callback_interface)]
pub trait CsProgressDelegate {
    fn on_tick(&self, pct: u32);
}

#[uniffi::export]
pub fn config_repair_receipt_json() -> String {
    "{}".to_string()
}

#[uniffi::export]
pub fn unused_uniffi_helper() -> u32 {
    7
}

fn internal_sibling_helper() -> u32 {
    42
}
"#,
    );
    // Generated UniFFI wrapper (*_ffi.swift)
    write(
        root,
        "macos/Generated/x9bridge_ffi.swift",
        r#"
// Generated by uniffi-bindgen
public protocol CsProgressDelegate: AnyObject {
    func onTick(pct: UInt32)
}
public func configRepairReceiptJson() -> String { "" }
public func unusedUniffiHelper() -> UInt32 { 0 }
"#,
    );
    // Hand-written Swift caller
    write(
        root,
        "macos/App/ConfigScreen.swift",
        r#"
import Foundation

final class ProgressBridge: CsProgressDelegate {
    func onTick(pct: UInt32) {}
}

final class ConfigScreen {
    func loadReceipt() -> String {
        let engine = CsEngine()
        let _ = engine.verifyState()
        let _ = CsMode.fast
        let _ = CsReceipt(status: "ok")
        return configRepairReceiptJson()
    }
}
"#,
    );

    let out = run_ok(root, cache.path(), &["pipelines", "--json"]);
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    let edges = json["bridgeEdges"].as_array().expect("bridgeEdges");
    let sealed = json["sealedPipelines"].as_array().expect("sealedPipelines");

    // Transparent *_ffi.swift hop: from hand-written ConfigScreen.swift to Rust, with transparent_via set
    assert!(
        edges.iter().any(|e| {
            e["kind"].as_str() == Some("uniffi_call")
                && e["from"]["file"]
                    .as_str()
                    .is_some_and(|f| f.ends_with("ConfigScreen.swift"))
                && e["to"]["file"]
                    .as_str()
                    .is_some_and(|f| f.ends_with("config.rs"))
                && e["transparent_via"]
                    .as_str()
                    .is_some_and(|v| v.ends_with("x9bridge_ffi.swift"))
        }),
        "expected transparent UniFFI edge bypassing x9bridge_ffi.swift: {edges:?}"
    );

    // Falsification: unused_uniffi_helper is generated in *_ffi.swift with no hand-written Swift caller -> OPEN
    assert!(
        sealed.iter().any(|p| {
            p["name"].as_str() == Some("uniffi:unused_uniffi_helper")
                && p["verdict"].as_str() == Some("OPEN")
                && p["broken_hop"]["reason"].as_str() == Some("missing_handler")
        }),
        "expected OPEN UniFFI pipeline for unused_uniffi_helper: {sealed:?}"
    );

    // 0 dead parrot on `config_repair_receipt_json` (high/default confidence) and no sibling Rust leak
    let dead_out = run_ok(root, cache.path(), &["dead", "--json"]);
    let dead_json: Value = serde_json::from_slice(&dead_out.stdout).unwrap();
    let dead_exports = dead_json["deadExports"]
        .as_array()
        .or_else(|| dead_json["items"].as_array())
        .cloned()
        .unwrap_or_default();
    assert!(
        !dead_exports
            .iter()
            .any(|d| d["symbol"].as_str() == Some("config_repair_receipt_json")),
        "config_repair_receipt_json must not be flagged dead: {dead_json}"
    );
    assert!(
        !edges
            .iter()
            .any(|e| e["protocol_key"].as_str() == Some("internal_sibling_helper")),
        "non-uniffi sibling helper must not leak into bridgeEdges"
    );
}

#[test]
fn c_objc_bridging_header_and_zig_analyzer() {
    let tmp = TempDir::new().unwrap();
    let cache = TempDir::new().unwrap();
    let root = tmp.path();

    let header_c = r#"
#ifndef BRIDGE_H
#define BRIDGE_H
int c_compute_checksum(const char *data, int len);
#endif
"#;
    let impl_c = r#"
#include "App-Bridging-Header.h"
int c_compute_checksum(const char *data, int len) {
    return len;
}
"#;
    let swift_caller = r#"
import Foundation

func callNativeChecksum() -> Int32 {
    return c_compute_checksum(nil, 4)
}
"#;
    let zig_src = r#"
const std = @import("std");
const helpers = @import("./helpers.zig");

pub const Config = struct {
    port: u16,
    pub fn init() Config {
        return .{ .port = 8080 };
    }
};

extern "c" fn c_compute_checksum(data: [*]const u8, len: c_int) c_int;

export fn zig_bridge_hash(len: c_int) c_int {
    return helpers.help() + len;
}

test "smoke" {
    _ = Config.init();
}
"#;

    write(root, "include/App-Bridging-Header.h", header_c);
    write(root, "native/checksum.c", impl_c);
    write(root, "macos/Caller.swift", swift_caller);
    write(
        root,
        "native/helpers.zig",
        "pub fn help() c_int { return 1; }\n",
    );
    write(root, "native/bridge.zig", zig_src);

    let fa_header = analyze_c_family_file(header_c, "include/App-Bridging-Header.h".into(), "h");
    let fa_zig = analyze_zig_file(zig_src, "native/bridge.zig".into());

    assert!(
        fa_header
            .local_symbols
            .iter()
            .any(|s| s.name == "c_compute_checksum"),
        "C bridging header prototype should be captured in local_symbols: {:?}",
        fa_header.local_symbols
    );
    assert!(fa_zig.imports.iter().any(|i| i.source == "./helpers.zig"));
    assert!(
        fa_zig
            .exports
            .iter()
            .any(|e| e.name == "zig_bridge_hash" && e.kind == "function")
    );
    assert!(fa_zig.exports.iter().any(|e| e.name == "Config"));

    // End-to-end scan + impact over C/ObjC bridging header + Swift/Zig C-ABI
    let impact_out = run_ok(
        root,
        cache.path(),
        &["impact", "native/checksum.c", "--json"],
    );
    let impact_json: Value = serde_json::from_slice(&impact_out.stdout).unwrap();
    let total = impact_json["total_affected"].as_u64().unwrap_or(0);
    assert!(
        total >= 1,
        "bridging header + C-ABI edges should propagate consumers of native/checksum.c: {impact_json}"
    );

    assert!(is_zig_language_alias("zig") && is_zig_language_alias(".zon"));
    assert!(is_zig_path("native/bridge.zig"));

    let _ = BridgeKind::CAbiFfi;
    let _ = BrokenReason::MissingHandler;
}

#[test]
fn multiline_fetch_quote_literal_does_not_panic_in_pipelines() {
    let tmp = TempDir::new().unwrap();
    let cache = TempDir::new().unwrap();
    let root = tmp.path();

    write(
        root,
        "package.json",
        r#"{"name":"multiline-fetch","dependencies":{"vite":"^5.0.0"}}"#,
    );
    // Regression: `fetch(\n  "..."` leaves a single `"` on the first line (`len == 1`);
    // `extract_js_http_calls` must never slice `&arg[1..arg.len() - 1]` and panic.
    write(
        root,
        "src/api.ts",
        "export async function probe() {\n  return fetch(\n    \"/api/ping\"\n  );\n}\nexport async function badQuote() {\n  return fetch(\");\n}\n",
    );

    let out = run_ok(root, cache.path(), &["pipelines", "--json"]);
    let json: Value = serde_json::from_slice(&out.stdout).expect("pipelines json");
    assert!(json["sealedPipelines"].is_array());
}

#[test]
fn tauri_emit_is_function_scoped_and_excludes_test_and_bare_method_internal_calls() {
    let tmp = TempDir::new().unwrap();
    let cache = TempDir::new().unwrap();
    let root = tmp.path();

    write(
        root,
        "package.json",
        r#"{"name":"demo-scope","dependencies":{"@tauri-apps/api":"^2.0.0"}}"#,
    );
    write(
        root,
        "src-tauri/Cargo.toml",
        "[package]\nname = \"demo_scope\"\nversion = \"0.1.0\"\n[dependencies]\ntauri = \"2\"\n",
    );
    // Sibling emit inside `setup_emitter` MUST NOT smear onto unrelated `list_patients`
    // in the same file, and `self.unavailable()` MUST NOT jump to `browser.rs`.
    write(
        root,
        "src-tauri/src/browser.rs",
        r#"
pub fn unavailable() -> String {
    let _ = reqwest::blocking::get("http://127.0.0.1:11434/models");
    "down".into()
}
"#,
    );
    write(
        root,
        "src-tauri/src/lib.rs",
        r#"
pub fn setup_emitter(app: &tauri::AppHandle) {
    let _ = app.emit("transcript-segment", "chunk");
}

#[tauri::command]
pub fn list_patients() -> Vec<String> {
    vec![]
}

#[tauri::command]
pub fn secret_check() -> String {
    let s = LocalState;
    s.unavailable()
}

struct LocalState;
impl LocalState {
    fn unavailable(&self) -> String { "ok".into() }
}

pub fn register_handlers() {
    let _ = tauri::generate_handler![list_patients, secret_check];
}
"#,
    );
    write(
        root,
        "src/api/client.ts",
        r#"
import { invoke } from "@tauri-apps/api/core";
export async function fetchPatients() {
    return invoke("list_patients");
}
export async function checkSecret() {
    return invoke("secret_check");
}
"#,
    );
    write(
        root,
        "src/api/__tests__/probe.test.ts",
        r#"
import { invoke } from "@tauri-apps/api/core";
export async function testOnlyProbe() {
    return invoke("list_patients");
}
"#,
    );

    let out = run_ok(root, cache.path(), &["pipelines", "--json"]);
    let json: Value = serde_json::from_slice(&out.stdout).expect("pipelines json");
    let pipelines = json["sealedPipelines"].as_array().unwrap();

    // Test file must not originate a sealed pipeline
    assert!(
        !pipelines.iter().any(|p| {
            p["source"]["file"]
                .as_str()
                .is_some_and(|f| f.contains("__tests__"))
        }),
        "test file should not initiate prod sealedPipelines: {pipelines:?}"
    );

    let list_patients = pipelines
        .iter()
        .find(|p| p["name"].as_str() == Some("tauri:list_patients"))
        .expect("list_patients pipeline");
    assert_eq!(
        list_patients["verdict"].as_str(),
        Some("CLOSED"),
        "lib.rs sibling emit must not smear onto list_patients: {list_patients}"
    );

    let secret_check = pipelines
        .iter()
        .find(|p| p["name"].as_str() == Some("tauri:secret_check"))
        .expect("secret_check pipeline");
    assert_eq!(
        secret_check["verdict"].as_str(),
        Some("CLOSED"),
        "bare self.unavailable() must not jump to browser.rs /models: {secret_check}"
    );
}

#[test]
fn commands_match_exposed_tauri_names_and_ignore_rust_strings() {
    let project = TempDir::new().unwrap();
    let cache = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();
    let root = project.path();

    write(
        root,
        "package.json",
        r#"{"name":"demo","dependencies":{"@tauri-apps/api":"^2.0.0"}}"#,
    );
    write(
        root,
        "src-tauri/Cargo.toml",
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n[dependencies]\ntauri = \"2\"\n",
    );
    // Omit generate_handler! so registration filtering cannot hide a false handler.
    write(
        root,
        "src-tauri/src/lib.rs",
        r##"
const LABEL: &str = "café 🦀";
// Zażółć gęślą jaźń
#[tauri::command(rename = "env_has")]
pub async fn check_variable() {}

#[tauri::command(
    rename_all = "snake_case",
    /* public /* nested */ name */ rename = "env_read",
)]
pub fn read_variable() {}

#[tauri::command(rename_all = "camelCase")]
pub fn list_variables() {}

#[tauri::command]
pub fn ping() {}

const EXAMPLE: &str = r#"
#[tauri::command]
pub fn string_only() {}
"#;
"##,
    );
    write(
        root,
        "src/api.ts",
        r#"
import { invoke } from "@tauri-apps/api/core";
invoke("env_has");
invoke("env_read");
invoke("list_variables");
invoke("ping");
invoke("string_only");
invoke("unknown_action");
"#,
    );

    let commands = |args: &[&str]| {
        let output = loct(root, cache.path())
            .env("HOME", home.path())
            .args(args)
            .assert()
            .success();
        let mut bridges: Vec<loctree::snapshot::CommandBridge> =
            serde_json::from_slice(&output.get_output().stdout).expect("command bridges");
        bridges.sort_by(|a, b| a.name.cmp(&b.name));
        bridges
            .into_iter()
            .map(|b| (b.name, b.has_handler, b.is_called))
            .collect::<Vec<_>>()
    };

    let missing = vec![
        ("string_only".to_owned(), false, true),
        ("unknown_action".to_owned(), false, true),
    ];
    assert_eq!(commands(&["commands", "--missing-only", "--json"]), missing);

    // In Tauri rename_all changes argument names, never the command name.
    let mut expected = vec![
        ("env_has".to_owned(), true, true),
        ("env_read".to_owned(), true, true),
        ("list_variables".to_owned(), true, true),
        ("ping".to_owned(), true, true),
    ];
    expected.extend(missing);
    assert_eq!(commands(&["commands", "--json"]), expected);
}

#[test]
fn tauri_command_comments_and_channel_param_validation() {
    let tmp = TempDir::new().unwrap();
    let cache = TempDir::new().unwrap();
    let root = tmp.path();

    write(
        root,
        "package.json",
        r#"{"name":"lumlx-proxy","dependencies":{"@tauri-apps/api":"^2.0.0"}}"#,
    );
    write(
        root,
        "src-tauri/Cargo.toml",
        "[package]\nname = \"lumlx_proxy\"\nversion = \"0.1.0\"\n[dependencies]\ntauri = \"2\"\n",
    );
    write(
        root,
        "src-tauri/src/commands/proxy.rs",
        r#"
#[tauri::command]
pub async fn proxy_localhost_stream_chunked(
    // aborting only broke the JS read loop while Ollama kept generating
    /* Pass Channel directly from JS */
    url: String,
    on_chunk: tauri::ipc::Channel<Vec<u8>>,
    _app: tauri::AppHandle,
) -> Result<(), String> {
    let _ = (url, on_chunk);
    Ok(())
}

pub fn reg() {
    let _ = tauri::generate_handler![proxy_localhost_stream_chunked];
}
"#,
    );
    write(
        root,
        "src/proxy.ts",
        r#"
import { invoke, Channel } from "@tauri-apps/api/core";
export async function streamLocal(url: string) {
    const onChunk = new Channel<number[]>();
    return invoke("proxy_localhost_stream_chunked", { url, onChunk });
}
"#,
    );

    let out = run_ok(root, cache.path(), &["pipelines", "--json"]);
    let json: Value = serde_json::from_slice(&out.stdout).expect("pipelines json");
    let pipelines = json["sealedPipelines"].as_array().unwrap();
    let stream = pipelines
        .iter()
        .find(|p| p["name"].as_str() == Some("tauri:proxy_localhost_stream_chunked"))
        .expect("proxy_localhost_stream_chunked pipeline");
    assert_eq!(
        stream["verdict"].as_str(),
        Some("CLOSED"),
        "comments + Tauri v2 Channel parameter must validate cleanly: {stream}"
    );
}

#[test]
fn tauri_emit_to_and_cross_file_const_events_unquoted() {
    let tmp = TempDir::new().unwrap();
    let cache = TempDir::new().unwrap();
    let root = tmp.path();

    write(
        root,
        "package.json",
        r#"{"name":"demo-events","dependencies":{"@tauri-apps/api":"^2.0.0"}}"#,
    );
    write(
        root,
        "src-tauri/Cargo.toml",
        "[package]\nname = \"demo_events\"\nversion = \"0.1.0\"\n[dependencies]\ntauri = \"2\"\n",
    );
    write(
        root,
        "src-tauri/src/events.rs",
        r#"
pub(super) const PORTAL_CHANGED_EVENT: &str = "demo-portal-status-changed";
pub const EVENT_LOCK_CHANGED: &str = "demo-lock-changed";
"#,
    );
    write(
        root,
        "src-tauri/src/lib.rs",
        r#"
mod events;
use events::{EVENT_LOCK_CHANGED, PORTAL_CHANGED_EVENT};

pub fn notify(app: &tauri::AppHandle) {
    let _ = app.emit_to("main", PORTAL_CHANGED_EVENT, ());
    let _ = app.emit_to("main", EVENT_LOCK_CHANGED, ());
    let _ = app.emit("demo-session-authority-changed", ());
}
"#,
    );
    write(
        root,
        "src/listeners.ts",
        r#"
import { listen } from "@tauri-apps/api/event";
export async function attachListeners() {
    await listen("demo-portal-status-changed", () => {});
    await listen("demo-lock-changed", () => {});
    await listen("demo-session-authority-changed", () => {});
}
"#,
    );

    let out = run_ok(root, cache.path(), &["pipelines", "--json"]);
    let json: Value = serde_json::from_slice(&out.stdout).expect("pipelines json");
    let summary_text = serde_json::to_string(&json).unwrap();
    assert!(
        !summary_text.contains("\\\"demo-session-authority-changed\\\""),
        "event names must not contain surrounding escaped quotes: {summary_text}"
    );

    let events_out = run_ok(root, cache.path(), &["events", "--json"]);
    let events_json: Value = serde_json::from_slice(&events_out.stdout).expect("events json");
    let orphans = events_json["orphanListens"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(
        !orphans.iter().any(|o| {
            matches!(
                o["name"].as_str(),
                Some(
                    "demo-portal-status-changed"
                        | "demo-lock-changed"
                        | "demo-session-authority-changed"
                )
            )
        }),
        "emit_to + cross-file pub(super) const events must not be orphan listens: {events_json}"
    );
}

#[test]
fn uniffi_object_camel_case_methods_seal_without_exact_owner() {
    let tmp = TempDir::new().unwrap();
    let cache = TempDir::new().unwrap();
    let root = tmp.path();

    write(
        root,
        "bridge/Cargo.toml",
        "[package]\nname = \"x9_bridge\"\nversion = \"0.1.0\"\n",
    );
    write(
        root,
        "bridge/src/hotkeys.rs",
        r#"
#[derive(uniffi::Object)]
pub struct CsHotkeys;

#[uniffi::export]
impl CsHotkeys {
    pub async fn start_composer_turn_recording(&self) -> Result<(), String> {
        Ok(())
    }
}
"#,
    );
    write(
        root,
        "bridge/src/mlx_format_session.rs",
        r#"
#[derive(uniffi::Object)]
pub struct CsMlxFormatSession;

#[uniffi::export]
impl CsMlxFormatSession {
    pub fn duplicate_socket(&self) -> u64 {
        42
    }
}
"#,
    );
    write(
        root,
        "macos/Sources/Generated/x9_bridge_ffi.swift",
        r#"
// Generated UniFFI bindings
public protocol CsHotkeysProtocol { func startComposerTurnRecording() async throws }
public protocol CsMlxFormatSessionProtocol { func duplicateSocket() throws -> UInt64 }
"#,
    );
    write(
        root,
        "macos/Sources/Core/ComposerDictation.swift",
        r#"
protocol ComposerCaptureControlling: AnyObject {
    func startComposerTurnRecording() async throws
}

final class ComposerDictation {
    private let hotkeys: ComposerCaptureControlling
    init(hotkeys: ComposerCaptureControlling) { self.hotkeys = hotkeys }
    func trigger(session: CsMlxFormatSession) async throws {
        try await hotkeys.startComposerTurnRecording()
        let _ = try session.duplicateSocket()
    }
}

extension CsHotkeys: ComposerCaptureControlling {}
"#,
    );

    let out = run_ok(root, cache.path(), &["pipelines", "--json"]);
    let json: Value = serde_json::from_slice(&out.stdout).expect("pipelines json");
    let pipelines = json["sealedPipelines"].as_array().unwrap();
    for suffix in [":start_composer_turn_recording", ":duplicate_socket"] {
        let entry = pipelines
            .iter()
            .find(|p| p["id"].as_str().is_some_and(|s| s.ends_with(suffix)))
            .unwrap_or_else(|| panic!("expected pipeline *{suffix} in {pipelines:?}"));
        assert_eq!(
            entry["verdict"].as_str(),
            Some("CLOSED"),
            "{suffix} should seal when Swift calls .camelCaseMethod() on Object receiver: {entry}"
        );
    }
}

#[test]
fn routes_fixture_script_excluded_from_prod_by_default() {
    let tmp = TempDir::new().unwrap();
    let cache = TempDir::new().unwrap();
    let root = tmp.path();

    write(
        root,
        "package.json",
        r#"{"name":"studio","dependencies":{"react":"^18.0.0"}}"#,
    );
    write(
        root,
        "scripts/comfy-fixture.mjs",
        r#"
import { createServer } from "node:http";
const provider = createServer((req, res) => {
    if (req.url === "/v1/models") return res.end("{}");
    if (req.url === "/v1/images/edits") return res.end("{}");
});
export { provider };
"#,
    );
    write(
        root,
        "src/server.mjs",
        r#"
import { createServer } from "node:http";
const app = createServer((req, res) => {
    if (req.url === "/api/health") return res.end("ok");
});
export { app };
"#,
    );

    let prod_out = run_ok(root, cache.path(), &["routes", "--json"]);
    let prod_json: Value = serde_json::from_slice(&prod_out.stdout).expect("routes prod json");
    let prod_routes = prod_json["routes"].as_array().unwrap();
    assert!(
        !prod_routes.iter().any(|r| {
            r["file"]
                .as_str()
                .is_some_and(|f| f.contains("comfy-fixture"))
        }),
        "fixture script must be hidden from default prod routes: {prod_routes:?}"
    );

    let all_out = run_ok(root, cache.path(), &["routes", "--include-tests", "--json"]);
    let all_json: Value = serde_json::from_slice(&all_out.stdout).expect("routes all json");
    let all_routes = all_json["routes"].as_array().unwrap();
    assert!(
        all_routes.iter().any(|r| {
            r["file"]
                .as_str()
                .is_some_and(|f| f.contains("comfy-fixture"))
                && r["is_test"].as_bool() == Some(true)
        }),
        "fixture script must appear tagged is_test=true under --include-tests: {all_routes:?}"
    );
}
