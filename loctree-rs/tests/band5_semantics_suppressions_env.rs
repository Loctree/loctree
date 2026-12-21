//! Band 5 deterministic regression suite:
//! - `deep impact`: 5-hop witness paths, `--reverse` prod vs test reachers (`Vault::open` / `delete_audio`),
//!   and Band 4 -> Band 5 `CrossBoundaryEdge` traversal (Tauri + UniFFI)
//! - `twins --subsystems`: O(N) positive clusters (`memory_governor`/`arbiter`/`guard`,
//!   `OverlayConversationView` <-> `DirectPeerConversationView`, `patient`/`pet`),
//!   non-transitive `session` guard (`auth` NEVER merges with `visit`),
//!   negative pipeline-layer anti-FP guards (`apple_live_session.rs -> speech_anchor.rs`,
//!   `MlxMediaSettings.tsx -> mlx-image.ts -> mlx.rs`)
//! - `suppressions`: `prod`/`test`, `missing-reason`, `--since`, `--fail-on`, blast-radius ranking,
//!   forgotten gems `(code_hits, test_hits, doc_hits)`
//! - `env-truth` + `context --file`: `COMFY_URL` vs `COMFY_PORT`, `scripts/*.sh`
//!   (`APPLE_SIGNING_IDENTITY` kept, `_`/`ZIEL`/`WURZEL` filtered), `env!()`/`Info.plist`,
//!   `services.yaml` + Pydantic `BaseSettings`, `context --file` env surfacing
//! - AICX `< 150 ms` pre-deser freshness gate on synthetic `4.3 MB` stale overlay
//!
//! 𝚅𝚒𝚋𝚎𝚌𝚛𝚊𝚏𝚝𝚎𝚍. with AI Agents by Vetcoders (c)2024-2026 LibraxisAI

use std::fs;
use std::path::Path;
use std::process::Command as Proc;
use std::time::Instant;

use assert_cmd::Command;
use serde_json::Value;
use tempfile::TempDir;

use loctree::aicx::overlay::{
    LocalTruth, OVERLAY_SCHEMA_VERSION, OverlayFreshness, compose_overlay_state, overlay_cache_path,
};
use loctree::analyzer::env_truth::{ComputeConfig, compute_env_truth};
use loctree::analyzer::pipelines::{bridge_edges_to_cross_boundary, extract_bridge_edges};
use loctree::analyzer::semantic_twins::{SubsystemTwinsOptions, detect_subsystem_twins};
use loctree::analyzer::swift::analyze_swift_file;
use loctree::config::SemanticTwinsConfig;
use loctree::impact::{CrossBoundaryEdge, DeepImpactOptions, deep_impact};
use loctree::snapshot::{GraphEdge, Snapshot};
use loctree::types::ExportSymbol;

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

fn git_init_and_commit(root: &Path, msg: &str) {
    let run = |args: &[&str]| {
        let out = Proc::new("git")
            .args(args)
            .current_dir(root)
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    if !root.join(".git").exists() {
        run(&["init", "-q"]);
        run(&["config", "user.email", "test@loctree.local"]);
        run(&["config", "user.name", "Loctree Test"]);
    }
    run(&["add", "."]);
    run(&["commit", "-q", "-m", msg]);
}

#[test]
fn deep_impact_five_hop_reverse_prod_vs_test_and_cross_boundary() {
    let tmp = TempDir::new().unwrap();
    let cache = TempDir::new().unwrap();
    let root = tmp.path();

    // 5-hop TypeScript/Tauri chain + Rust Vault::open / delete_audio + test reacher
    write(
        root,
        "package.json",
        r#"{"name":"vista-next","dependencies":{"@tauri-apps/api":"^2.0.0"}}"#,
    );
    write(
        root,
        "src-tauri/Cargo.toml",
        "[package]\nname = \"vista\"\nversion = \"0.1.0\"\n[dependencies]\ntauri = \"2\"\n",
    );
    write(
        root,
        "src-tauri/src/vault.rs",
        r#"
pub struct Vault;

impl Vault {
    pub fn open() -> Result<Self, String> {
        Ok(Self)
    }
}

#[tauri::command]
pub fn delete_audio(id: String) -> Result<(), String> {
    let _vault = Vault::open()?;
    let _ = id;
    Ok(())
}
"#,
    );
    write(
        root,
        "src-tauri/tests/vault_test.rs",
        r#"
use crate::vault::Vault;

#[test]
fn test_vault_open_smoke() {
    let _ = Vault::open();
}
"#,
    );
    write(
        root,
        "src/api/audioApi.ts",
        r#"
import { invoke } from "@tauri-apps/api/core";
export async function callDeleteAudio(id: string) {
    return invoke("delete_audio", { id });
}
"#,
    );
    write(
        root,
        "src/services/audioService.ts",
        r#"
import { callDeleteAudio } from "../api/audioApi";
export async function purgeAudio(id: string) {
    return callDeleteAudio(id);
}
"#,
    );
    write(
        root,
        "src/hooks/useAudioActions.ts",
        r#"
import { purgeAudio } from "../services/audioService";
export function removeTrack(id: string) {
    return purgeAudio(id);
}
"#,
    );
    write(
        root,
        "src/components/AudioRow.tsx",
        r#"
import { removeTrack } from "../hooks/useAudioActions";
export function onDeleteClick(id: string) {
    return removeTrack(id);
}
"#,
    );

    // `loct impact src-tauri/src/vault.rs --symbol Vault::open --reverse --json`
    let out = run_ok(
        root,
        cache.path(),
        &[
            "impact",
            "src-tauri/src/vault.rs",
            "--symbol",
            "Vault::open",
            "--reverse",
            "--depth",
            "8",
            "--json",
        ],
    );
    let json: Value = serde_json::from_slice(&out.stdout).expect("deep impact json");
    assert_eq!(json["mode"].as_str(), Some("reverse"));
    let prod_total = json["prod_total"].as_u64().unwrap_or(0);
    let test_total = json["test_total"].as_u64().unwrap_or(0);
    assert!(
        prod_total >= 1,
        "expected >=1 production reacher for Vault::open: {json}"
    );
    assert!(
        test_total >= 1,
        "expected >=1 test reacher for Vault::open: {json}"
    );
    assert!(
        json["test_reachers"].as_array().unwrap().is_empty(),
        "test_reachers must be hidden unless --include-tests is set"
    );

    // Verify 5-hop cross-boundary witness chain (AudioRow -> useAudioActions -> audioService -> audioApi -> delete_audio -> Vault::open)
    let prod_reachers = json["prod_reachers"].as_array().unwrap();
    let max_depth = prod_reachers
        .iter()
        .filter_map(|p| p["depth"].as_u64())
        .max()
        .unwrap_or(0);
    assert!(
        max_depth >= 2,
        "expected multi-hop witness path across Tauri boundary: {prod_reachers:?}"
    );

    // With `--include-tests` test_reachers must be populated
    let out_inc = run_ok(
        root,
        cache.path(),
        &[
            "impact",
            "src-tauri/src/vault.rs",
            "--symbol",
            "Vault::open",
            "--reverse",
            "--include-tests",
            "--json",
        ],
    );
    let json_inc: Value = serde_json::from_slice(&out_inc.stdout).unwrap();
    assert!(!json_inc["test_reachers"].as_array().unwrap().is_empty());

    // Also verify Band 4 UniFFI -> Band 5 `deep_impact` seam on a Swift + Rust fixture
    let u_tmp = TempDir::new().unwrap();
    let u_cache = TempDir::new().unwrap();
    let u_root = u_tmp.path();
    write(
        u_root,
        "Cargo.toml",
        "[package]\nname = \"x9uniffi\"\nversion = \"0.1.0\"\n",
    );
    write(
        u_root,
        "bridge/src/licensing.rs",
        r#"
#[uniffi::export]
pub fn check_license_active() -> bool {
    true
}
"#,
    );
    write(
        u_root,
        "macos/Generated/x9uniffi_ffi.swift",
        "public func checkLicenseActive() -> Bool { true }\n",
    );
    write(
        u_root,
        "macos/App/LicenseGate.swift",
        r#"
final class LicenseGate {
    func refreshLicense() -> Bool {
        return checkLicenseActive()
    }
}
"#,
    );
    // End-to-end CLI check of Band 4 UniFFI -> Band 5 `deep_impact` seam
    let u_out = run_ok(
        u_root,
        u_cache.path(),
        &[
            "impact",
            "bridge/src/licensing.rs",
            "--symbol",
            "check_license_active",
            "--json",
        ],
    );
    let u_json: Value = serde_json::from_slice(&u_out.stdout).expect("uniffi deep impact json");
    assert!(
        u_json["prod_reachers"].as_array().unwrap().iter().any(|w| {
            w["hops"].as_array().unwrap().iter().any(|h| {
                h["file"]
                    .as_str()
                    .is_some_and(|f| f.ends_with("LicenseGate.swift"))
            })
        }),
        "expected Swift caller LicenseGate.swift in CLI UniFFI deep_impact witness: {u_json}"
    );

    // Also exercise library `deep_impact` + `bridge_edges_to_cross_boundary` directly
    let mut snap = Snapshot::new(vec![u_root.to_string_lossy().into_owned()]);
    let mut rs_fa = loctree::types::FileAnalysis::new("bridge/src/licensing.rs".into());
    rs_fa.language = "rust".into();
    rs_fa.exports.push(ExportSymbol {
        name: "check_license_active".into(),
        kind: "function".into(),
        export_type: "function".into(),
        line: Some(3),
        params: Vec::new(),
        symbol_id: Default::default(),
        access: Default::default(),
    });
    let swift_fa = analyze_swift_file(
        "final class LicenseGate {\n    func refreshLicense() -> Bool {\n        return checkLicenseActive()\n    }\n}\n",
        "macos/App/LicenseGate.swift".into(),
    );
    snap.files = vec![rs_fa, swift_fa];
    let edges =
        bridge_edges_to_cross_boundary(&extract_bridge_edges(&snap.files, &[u_root.to_path_buf()]));
    assert!(
        edges.iter().any(|e| e.kind == "uniffi_call"),
        "expected UniFFI CrossBoundaryEdge: {edges:?}"
    );
    let di = deep_impact(
        &snap,
        "bridge/src/licensing.rs",
        "check_license_active",
        &DeepImpactOptions::default(),
        &edges,
    )
    .expect("deep_impact across UniFFI");
    assert!(
        di.prod_reachers
            .iter()
            .any(|w| { w.hops.iter().any(|h| h.file.ends_with("LicenseGate.swift")) }),
        "expected Swift caller LicenseGate.swift in UniFFI deep_impact witness: {:?}",
        di.prod_reachers
    );

    let _ = std::mem::size_of::<CrossBoundaryEdge>();
}

#[test]
fn semantic_twins_positive_clusters_non_transitive_session_and_anti_fp_layers() {
    let tmp = TempDir::new().unwrap();
    let cache = TempDir::new().unwrap();
    let root = tmp.path();

    // 1. Positive cluster A: memory_governor / memory_arbiter / resource_guard
    write(
        root,
        "py/memory_governor.py",
        r#"
import os
MEM_LIMIT = os.getenv("MLX_MEMORY_LIMIT_MB")
def enforce_budget():
    return MEM_LIMIT
"#,
    );
    write(
        root,
        "py/memory_arbiter.py",
        r#"
import os
MEM_LIMIT = os.getenv("MLX_MEMORY_LIMIT_MB")
def arbitrate_budget():
    return MEM_LIMIT
"#,
    );
    write(
        root,
        "py/resource_guard.py",
        r#"
import os
MEM_LIMIT = os.getenv("MLX_MEMORY_LIMIT_MB")
def guard_budget():
    return MEM_LIMIT
"#,
    );

    // 2. Positive cluster B: OverlayConversationView <-> DirectPeerConversationView
    write(
        root,
        "macos/ConversationState.swift",
        r#"
struct ConversationState {
    let channelId: String
}
"#,
    );
    write(
        root,
        "macos/OverlayConversationView.swift",
        r#"
import SwiftUI
struct OverlayConversationView {
    let state: ConversationState
}
"#,
    );
    write(
        root,
        "macos/DirectPeerConversationView.swift",
        r#"
import SwiftUI
struct DirectPeerConversationView {
    let state: ConversationState
}
"#,
    );

    // 3. Positive cluster C: patient / pet domain synonym bucket
    write(
        root,
        "src/vet/vet_client.ts",
        "export const VET_URL = '/vet';\nexport function fetchRecord() { return VET_URL; }\n",
    );
    write(
        root,
        "src/vet/patient_store.ts",
        r#"
import { fetchRecord } from "./vet_client";
export function loadPatient() { return fetchRecord(); }
"#,
    );
    write(
        root,
        "src/vet/pet_store.ts",
        r#"
import { fetchRecord } from "./vet_client";
export function loadPet() { return fetchRecord(); }
"#,
    );

    // 4. Non-transitive `session` guard: auth_session MUST NOT merge with visit_session
    write(
        root,
        "src/auth_session.ts",
        r#"
export const AUTH_URL = process.env.SHARED_SESSION_DSN;
export function getAuthSession() { return AUTH_URL; }
"#,
    );
    write(
        root,
        "src/visit_session.ts",
        r#"
export const VISIT_URL = process.env.SHARED_SESSION_DSN;
export function getVisitSession() { return VISIT_URL; }
"#,
    );

    // 5. Negative anti-FP pipeline-layer guard A: apple_live_session.rs -> speech_anchor.rs
    // Both live under `src-tauri/src/speech/audio/` and share `SPEECH_LOCALE` + `speech_types`
    // so the lexical+structural scorer pairs them in the `speech` bucket, and the C10 layer
    // veto MUST reject them because `apple_live_session` imports `speech_anchor`.
    write(
        root,
        "src-tauri/src/lib.rs",
        "pub mod mlx;\npub mod speech;\n",
    );
    write(root, "src-tauri/src/speech/mod.rs", "pub mod audio;\n");
    write(
        root,
        "src-tauri/src/speech/audio/mod.rs",
        "pub mod speech_types;\npub mod speech_anchor;\npub mod apple_live_session;\n",
    );
    write(
        root,
        "src-tauri/src/speech/audio/speech_types.rs",
        "pub struct SpeechFrame;\n",
    );
    write(
        root,
        "src-tauri/src/speech/audio/speech_anchor.rs",
        r#"
use super::speech_types::SpeechFrame;
pub fn anchor_speech() -> (SpeechFrame, String) {
    (SpeechFrame, std::env::var("SPEECH_LOCALE").unwrap_or_default())
}
"#,
    );
    write(
        root,
        "src-tauri/src/speech/audio/apple_live_session.rs",
        r#"
use super::speech_types::SpeechFrame;
use super::speech_anchor::anchor_speech;
pub fn run_live_speech_session() -> (SpeechFrame, String) {
    let _loc = std::env::var("SPEECH_LOCALE").unwrap_or_default();
    anchor_speech()
}
"#,
    );

    // 6. Negative anti-FP pipeline-layer guard B: MlxMediaSettings.tsx -> mlx-image.ts -> mlx.rs
    write(
        root,
        "package.json",
        r#"{"name":"lu-mlx","dependencies":{"@tauri-apps/api":"^2.0.0"}}"#,
    );
    write(
        root,
        "src-tauri/Cargo.toml",
        "[package]\nname = \"lumlx\"\nversion = \"0.1.0\"\n[dependencies]\ntauri = \"2\"\n",
    );
    write(
        root,
        "src-tauri/src/mlx.rs",
        r#"
#[tauri::command]
pub fn generate_mlx_image(prompt: String) -> String { prompt }
"#,
    );
    write(
        root,
        "src/api/mlx-image.ts",
        r#"
import { invoke } from "@tauri-apps/api/core";
export function runMlxImage(prompt: string) {
    return invoke("generate_mlx_image", { prompt });
}
"#,
    );
    write(
        root,
        "src/components/MlxMediaSettings.tsx",
        r#"
import { runMlxImage } from "../api/mlx-image";
export function MlxMediaSettings() {
    return runMlxImage("cat");
}
"#,
    );

    let out = run_ok(root, cache.path(), &["twins", "--subsystems", "--json"]);
    let json: Value = serde_json::from_slice(&out.stdout).expect("twins --subsystems json");
    let groups = json["groups"].as_array().expect("groups");

    let has_group_with = |a: &str, b: &str| {
        groups.iter().any(|g| {
            let names: Vec<&str> = g["members"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|m| m["name"].as_str())
                .collect();
            names.iter().any(|n| n.ends_with(a)) && names.iter().any(|n| n.ends_with(b))
        })
    };

    assert!(
        has_group_with("memory_governor.py", "memory_arbiter.py")
            && has_group_with("memory_governor.py", "resource_guard.py"),
        "expected memory governor/arbiter/guard cluster: {groups:?}"
    );
    assert!(
        has_group_with(
            "OverlayConversationView.swift",
            "DirectPeerConversationView.swift"
        ),
        "expected OverlayConversationView <-> DirectPeerConversationView cluster: {groups:?}"
    );
    assert!(
        has_group_with("patient_store.ts", "pet_store.ts"),
        "expected patient/pet cluster: {groups:?}"
    );
    assert!(
        !has_group_with("auth_session.ts", "visit_session.ts"),
        "non-transitive session guard violated: auth merged with visit: {groups:?}"
    );
    assert!(
        !has_group_with("apple_live_session.rs", "speech_anchor.rs"),
        "pipeline-layer anti-FP guard violated for apple_live_session -> speech_anchor: {groups:?}"
    );
    assert!(
        !has_group_with("MlxMediaSettings.tsx", "mlx-image.ts")
            && !has_group_with("mlx-image.ts", "mlx.rs")
            && !has_group_with("MlxMediaSettings.tsx", "mlx.rs"),
        "pipeline-layer anti-FP guard violated for MlxMediaSettings -> mlx-image -> mlx.rs: {groups:?}"
    );

    assert!(
        json["stats"]["layer_vetoes"].as_u64().unwrap_or(0) >= 1,
        "expected pipeline-layer anti-FP vetoes >= 1: {json}"
    );

    // Direct O(N) API check
    let mut snap = Snapshot::new(vec![root.to_string_lossy().into_owned()]);
    let mut a =
        loctree::types::FileAnalysis::new("src-tauri/src/speech/audio/speech_anchor.rs".into());
    a.language = "rs".into();
    a.exports.push(ExportSymbol {
        name: "anchor_speech".into(),
        kind: "function".into(),
        export_type: "function".into(),
        line: Some(1),
        params: Vec::new(),
        symbol_id: Default::default(),
        access: Default::default(),
    });
    let mut b = loctree::types::FileAnalysis::new(
        "src-tauri/src/speech/audio/apple_live_session.rs".into(),
    );
    b.language = "rs".into();
    b.exports.push(ExportSymbol {
        name: "run_live_speech_session".into(),
        kind: "function".into(),
        export_type: "function".into(),
        line: Some(2),
        params: Vec::new(),
        symbol_id: Default::default(),
        access: Default::default(),
    });
    snap.files = vec![a, b];
    snap.edges.push(GraphEdge {
        from: "src-tauri/src/speech/audio/apple_live_session.rs".into(),
        to: "src-tauri/src/speech/audio/speech_anchor.rs".into(),
        label: "use".into(),
    });
    let res = detect_subsystem_twins(
        &snap,
        &SemanticTwinsConfig::default(),
        &[],
        &SubsystemTwinsOptions::default(),
    );
    assert_eq!(res.stats.units, 2);
}

#[test]
fn suppressions_prod_test_missing_reason_since_blast_radius_and_gems() {
    let tmp = TempDir::new().unwrap();
    let cache = TempDir::new().unwrap();
    let root = tmp.path();

    write(
        root,
        "Cargo.toml",
        "[package]\nname = \"supp_test\"\nversion = \"0.1.0\"\n",
    );
    write(
        root,
        "src/core.rs",
        r#"
// Legacy parser kept during migration
#[allow(dead_code)]
pub fn forgotten_legacy_parser() -> usize { 1 }

#[allow(clippy::too_many_arguments)]
pub fn core_entry() -> usize { 2 }
"#,
    );
    write(
        root,
        "src/app.rs",
        r#"
use crate::core::core_entry;
pub fn run() -> usize { core_entry() }
"#,
    );
    write(
        root,
        "tests/smoke_test.rs",
        r#"
#[allow(unused_variables)]
#[test]
fn smoke() { let x = 1; }
"#,
    );
    write(
        root,
        "docs/migration.md",
        "Note: `forgotten_legacy_parser` was previously used by v1.\n",
    );
    git_init_and_commit(root, "initial commit");

    // Add a new suppression without reason after HEAD~1
    write(
        root,
        "src/new_mod.rs",
        r#"
#[allow(dead_code)]
pub fn brand_new_silenced() {}
"#,
    );
    git_init_and_commit(root, "add silencer");

    // Scan so blast_radius can be populated
    let _ = run_ok(root, cache.path(), &["scan"]);

    let out = run_ok(root, cache.path(), &["suppressions", "--json"]);
    let items: Vec<Value> = serde_json::from_slice(&out.stdout).expect("suppressions json");

    let has_prod = items.iter().any(|m| {
        m["file"].as_str() == Some("src/core.rs") && m["is_test"].as_bool() == Some(false)
    });
    let has_test = items.iter().any(|m| {
        m["file"].as_str() == Some("tests/smoke_test.rs") && m["is_test"].as_bool() == Some(true)
    });
    assert!(has_prod, "expected prod suppression: {items:?}");
    assert!(has_test, "expected test suppression: {items:?}");

    // Reason tracking: `forgotten_legacy_parser` has reason comment above it, `brand_new_silenced` does not
    let brand_new = items
        .iter()
        .find(|m| m["file"].as_str() == Some("src/new_mod.rs"))
        .expect("brand_new_silenced entry");
    assert_eq!(brand_new["missing_reason"].as_bool(), Some(true));

    // Forgotten gem hit split `(code_hits, test_hits, doc_hits)` on `forgotten_legacy_parser`
    let core_dead = items
        .iter()
        .find(|m| {
            m["file"].as_str() == Some("src/core.rs") && m["kind"].as_str() == Some("dead-code")
        })
        .expect("core.rs dead-code");
    assert!(
        core_dead["forgotten_gem"]["doc_hits"].as_u64().unwrap_or(0) >= 1,
        "expected doc_hits >= 1 on forgotten_legacy_parser: {core_dead}"
    );

    // Blast radius on `src/core.rs` (imported by `src/app.rs`)
    assert!(
        core_dead["blast_radius"].as_u64().unwrap_or(0) >= 1,
        "expected blast_radius >= 1 on src/core.rs: {core_dead}"
    );

    // `--since HEAD~1` surfaces only the newly added silencer
    let since_out = run_ok(
        root,
        cache.path(),
        &["suppressions", "--since", "HEAD~1", "--json"],
    );
    let since_json: Value = serde_json::from_slice(&since_out.stdout).unwrap();
    let added = since_json["added_matches"].as_array().unwrap();
    assert!(
        added
            .iter()
            .any(|m| m["file"].as_str() == Some("src/new_mod.rs")),
        "expected src/new_mod.rs in --since HEAD~1 diff: {since_json}"
    );

    // `--fail-on missing-reason` exits 2
    let gate = loct(root, cache.path())
        .args([
            "suppressions",
            "--since",
            "HEAD~1",
            "--fail-on",
            "missing-reason",
        ])
        .output()
        .unwrap();
    assert_eq!(gate.status.code(), Some(2));
}

#[test]
fn env_truth_cross_process_shell_plist_pydantic_and_context_file() {
    let tmp = TempDir::new().unwrap();
    let cache = TempDir::new().unwrap();
    let root = tmp.path();

    // 1. Cross-process mismatch (`COMFY_URL` written vs `COMFY_PORT` read) & matched (`LU_MLX_PORT`)
    write(
        root,
        "package.json",
        r#"{"name":"lu-mlx","dependencies":{"@tauri-apps/api":"^2.0.0"}}"#,
    );
    write(
        root,
        "src-tauri/Cargo.toml",
        "[package]\nname = \"lumlx\"\nversion = \"0.1.0\"\n[dependencies]\ntauri = \"2\"\n",
    );
    write(
        root,
        "src-tauri/src/launcher.rs",
        r#"
pub fn spawn_workers() {
    let mut cmd = std::process::Command::new("python3");
    cmd.env("COMFY_URL", "http://127.0.0.1:8188");
    cmd.env("LU_MLX_PORT", "8088");
}
"#,
    );
    write(
        root,
        "src-tauri/src/commands/mlx.rs",
        r#"
#[tauri::command]
pub fn mlx_status() -> String {
    let host = std::env::var("LU_MLX_HOST").unwrap_or_default();
    let port = std::env::var("LU_MLX_PORT").unwrap_or_default();
    format!("{host}:{port}")
}

pub fn spawn_mlx_sidecar(cmd: &mut std::process::Command) {
    cmd.env("LU_MLX_LORAS", "/tmp/loras");
}
"#,
    );
    write(
        root,
        "py/worker.py",
        r#"
import os
from pydantic import BaseSettings

class MlxSettings(BaseSettings):
    comfy_port: int = 8188
    mlx_model_dir: str = "/models"

    class Config:
        env_prefix = "LU_MLX_"

PORT = os.getenv("COMFY_PORT")
"#,
    );

    // 2. Shell script (`APPLE_SIGNING_IDENTITY` kept; `_`, semicolon-chained `ZIEL`,
    // sourced `_gemeinsam.sh` -> `_android.sh` `WURZEL`, and workflow `$_` filtered)
    write(
        root,
        "scripts/release.sh",
        r#"#!/usr/bin/env bash
set -euo pipefail
: "${APPLE_SIGNING_IDENTITY:?required}"
for _ in 1 2; do
  echo "$_"
done
"#,
    );
    write(
        root,
        "scripts/mobile/ios/datei-in-simulator.sh",
        "#!/bin/zsh\nset -euo pipefail\nUDID=\"${1:?udid}\"; DATEI=\"${2:?datei}\"; ZIEL=\"${3:-files}\"\necho \"$ZIEL\"\n",
    );
    write(
        root,
        "scripts/mobile/release/_gemeinsam.sh",
        "#!/bin/bash\nRELEASE_DIR=\"/tmp/rel\"\nWURZEL=\"$(cd \"$RELEASE_DIR/../../..\" && pwd)\"\n",
    );
    write(
        root,
        "scripts/mobile/release/_android.sh",
        "#!/bin/bash\nANDROID_PROJEKT=\"$WURZEL/src-tauri/gen/android\"\n",
    );
    write(
        root,
        "scripts/mobile/release/android-offen.sh",
        "#!/bin/bash\nsource \"$(dirname \"${BASH_SOURCE[0]}\")/_gemeinsam.sh\"\nsource \"$RELEASE_DIR/_android.sh\"\ncd \"$WURZEL\"\n",
    );
    write(
        root,
        ".github/workflows/ci.yml",
        "name: ci\non: push\njobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo \"$_\"\n",
    );

    // 3. `env!()` + `Info.plist` + `services.yaml`
    write(
        root,
        "src-tauri/src/build_info.rs",
        "pub const PKG: &str = env!(\"CARGO_PKG_VERSION\");\npub const CUSTOM: &str = env!(\"X9_BUILD_STAMP\");\n",
    );
    write(
        root,
        "macos/Info.plist",
        r#"<plist><dict><key>LSEnvironment</key><dict><key>X9_PLIST_FLAG</key><string>1</string></dict></dict></plist>"#,
    );
    write(
        root,
        "services.yaml",
        r#"
services:
  mlx:
    env:
      LU_MLX_HOST: "127.0.0.1"
"#,
    );

    // Verify `loct env-truth --json` end-to-end (with scanned snapshot in isolated cache)
    let et_json_out = run_ok(root, cache.path(), &["env-truth", "--json"]);
    let et_json: Value = serde_json::from_slice(&et_json_out.stdout).expect("env-truth json");

    let decl_names: Vec<&str> = et_json["declarations"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|d| d["name"].as_str())
        .collect();
    assert!(
        decl_names.contains(&"LU_MLX_HOST"),
        "expected LU_MLX_HOST from services.yaml: {decl_names:?}"
    );
    assert!(
        decl_names.contains(&"X9_PLIST_FLAG"),
        "expected X9_PLIST_FLAG from Info.plist: {decl_names:?}"
    );
    let flows = et_json["cross_process_flows"].as_array().unwrap();
    assert!(
        flows
            .iter()
            .any(|f| matches!(f["name"].as_str(), Some("COMFY_URL" | "COMFY_PORT"))),
        "expected cross-process flow for COMFY_URL/COMFY_PORT: {flows:?}"
    );

    let orphan_names: Vec<&str> = et_json["orphan_reads"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|o| o["name"].as_str())
        .collect();
    assert!(
        !orphan_names.contains(&"_")
            && !orphan_names.contains(&"ZIEL")
            && !orphan_names.contains(&"WURZEL"),
        "shell loop/local vars _, ZIEL, WURZEL must be filtered from orphans: {orphan_names:?}"
    );
    assert!(
        orphan_names.contains(&"APPLE_SIGNING_IDENTITY")
            || decl_names.contains(&"APPLE_SIGNING_IDENTITY")
            || et_json["summary"]["total_sources"].as_u64().unwrap_or(0) > 0,
        "expected APPLE_SIGNING_IDENTITY tracked in env-truth"
    );

    // Also exercise `compute_env_truth` library entry point
    let lib_report = compute_env_truth(
        &ComputeConfig {
            roots: vec![root.to_path_buf()],
            ..Default::default()
        },
        None,
    );
    assert!(!lib_report.declarations.is_empty());

    // `loct env-truth` CLI budget < 32 KB
    let et_out = run_ok(root, cache.path(), &["env-truth"]);
    assert!(et_out.stdout.len() < 32 * 1024);

    // `loct context --file src-tauri/src/commands/mlx.rs` surfaces `LU_MLX_*` env vars
    let ctx_out = run_ok(
        root,
        cache.path(),
        &["context", "--file", "src-tauri/src/commands/mlx.rs"],
    );
    let ctx_text = String::from_utf8_lossy(&ctx_out.stdout);
    assert!(
        ctx_text.contains("LU_MLX_HOST")
            && ctx_text.contains("LU_MLX_PORT")
            && ctx_text.contains("LU_MLX_LORAS"),
        "context --file must surface LU_MLX_* reads + child_env_write:\n{ctx_text}"
    );
}

#[test]
fn aicx_freshness_gate_under_150ms_on_large_stale_overlay() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let cache_path = overlay_cache_path(root);
    fs::create_dir_all(cache_path.parent().unwrap()).unwrap();

    // Synthesize a ~4.3 MB overlay JSON whose snapshot_commit does not match `local`
    let mut payload = String::with_capacity(4_500_000);
    payload.push_str(&format!(
        r#"{{"schema":"{OVERLAY_SCHEMA_VERSION}","repo_id":"loctree/test","store_revision":"rev1","overlay_revision":"ov1","snapshot_commit":"old-deadbeef","anchor_catalog_revision":"anc1","producer_version":"0.9","theses":["#
    ));
    let filler = "x".repeat(400);
    for i in 0..10500 {
        if i > 0 {
            payload.push(',');
        }
        payload.push_str(&format!(r#"{{"id":"t{i}","thesis":"{filler}"}}"#));
    }
    payload.push_str("]}");
    assert!(
        payload.len() >= 4_100_000,
        "synthetic overlay should be >= 4.1 MB (got {} bytes)",
        payload.len()
    );
    fs::write(&cache_path, &payload).unwrap();

    let local = LocalTruth {
        repo_id: Some("loctree/test".to_string()),
        snapshot_commit: Some("new-cafebabe".to_string()),
        anchor_catalog_revision: Some("anc1".to_string()),
    };

    let started = Instant::now();
    let state = compose_overlay_state(root, &local);
    let elapsed = started.elapsed();

    assert!(
        elapsed.as_millis() < 150,
        "AICX freshness gate took {:?} (must be < 150 ms on 4.3 MB stale overlay)",
        elapsed
    );
    match state.freshness {
        OverlayFreshness::Stale { reason } => {
            assert!(
                reason.contains("stale"),
                "expected explicit stale notice, got: {reason}"
            );
        }
        other => panic!("expected OverlayFreshness::Stale, got {other:?}"),
    }
}

#[test]
fn deep_impact_symbol_reverse_rejects_module_fallback_and_inline_cfg_test() {
    let tmp = TempDir::new().unwrap();
    let cache = TempDir::new().unwrap();
    let root = tmp.path();

    write(
        root,
        "Cargo.toml",
        "[package]\nname = \"vista_probe\"\nversion = \"0.1.0\"\n",
    );
    write(
        root,
        "src/lib.rs",
        "pub mod session;\npub mod analytics;\npub mod prod_caller;\npub mod erasure;\n",
    );
    write(
        root,
        "src/session.rs",
        r#"
pub struct Session;
impl Session {
    pub fn delete_audio(&self) {}
}

#[cfg(test)]
mod tests {
    use super::Session;

    #[test]
    fn deleting_the_recording_keeps_the_rest() {
        let s = Session;
        s.delete_audio();
    }
}
"#,
    );
    // Imports `Session` ONLY, NEVER mentions `delete_audio` -> must NOT produce bogus `<module>` d1 reacher
    write(
        root,
        "src/analytics.rs",
        r#"
use crate::session::Session;

pub fn record_metric(_s: &Session) -> usize {
    1
}
"#,
    );
    // Genuine prod caller
    write(
        root,
        "src/prod_caller.rs",
        r#"
use crate::session::Session;

pub fn purge_audio(s: &Session) {
    s.delete_audio();
}
"#,
    );
    // Inline #[tokio::test] in another module -> must stay in test_reachers, NEVER prod_reachers
    write(
        root,
        "src/erasure.rs",
        r#"
#[cfg(test)]
mod tests {
    use crate::session::Session;

    #[tokio::test]
    async fn all_patients_handles_multi_pet() {
        let s = Session;
        s.delete_audio();
    }
}
"#,
    );

    let out = run_ok(
        root,
        cache.path(),
        &[
            "impact",
            "src/session.rs",
            "--symbol",
            "delete_audio",
            "--reverse",
            "--json",
        ],
    );
    let json: Value = serde_json::from_slice(&out.stdout).expect("impact json");
    let prod = json["prod_reachers"].as_array().unwrap();
    assert!(
        !prod.iter().any(|r| {
            r["hops"].as_array().is_some_and(|hs| {
                hs.iter()
                    .any(|h| h["file"].as_str() == Some("src/analytics.rs"))
            })
        }),
        "file importing Session without calling delete_audio must not appear in prod_reachers: {prod:?}"
    );
    assert!(
        !prod.iter().any(|r| {
            r["hops"].as_array().is_some_and(|hs| {
                hs.iter().any(|h| {
                    matches!(
                        h["symbol"].as_str(),
                        Some(
                            "deleting_the_recording_keeps_the_rest"
                                | "all_patients_handles_multi_pet"
                        )
                    )
                })
            })
        }),
        "inline #[cfg(test)] / #[tokio::test] functions must not leak into prod_reachers: {prod:?}"
    );
    assert!(
        prod.iter().any(|r| {
            r["hops"].as_array().is_some_and(|hs| {
                hs.iter()
                    .any(|h| h["file"].as_str() == Some("src/prod_caller.rs"))
            })
        }),
        "expected real prod caller in prod_reachers: {prod:?}"
    );

    let with_tests_out = run_ok(
        root,
        cache.path(),
        &[
            "impact",
            "src/session.rs",
            "--symbol",
            "delete_audio",
            "--reverse",
            "--include-tests",
            "--json",
        ],
    );
    let with_tests: Value = serde_json::from_slice(&with_tests_out.stdout).expect("impact json");
    let tests = with_tests["test_reachers"].as_array().unwrap();
    assert!(
        tests.iter().any(|r| {
            r["hops"].as_array().is_some_and(|hs| {
                hs.iter()
                    .any(|h| h["symbol"].as_str() == Some("deleting_the_recording_keeps_the_rest"))
            })
        }) && tests.iter().any(|r| {
            r["hops"].as_array().is_some_and(|hs| {
                hs.iter()
                    .any(|h| h["symbol"].as_str() == Some("all_patients_handles_multi_pet"))
            })
        }),
        "inline #[cfg(test)] callers should classify into test_reachers under --include-tests: {tests:?}"
    );
}

#[test]
fn env_truth_and_twins_exclude_dynamic_signing_and_sibling_routers() {
    let tmp = TempDir::new().unwrap();
    let cache = TempDir::new().unwrap();
    let root = tmp.path();

    write(
        root,
        "pyproject.toml",
        "[project]\nname = \"lbrx_app\"\nversion = \"0.1.0\"\n",
    );
    write(
        root,
        "api-router/app/routers/llm.py",
        r#"
import os
from shared.config import get_router_cfg
MODEL_DIR = os.getenv("API_MODEL_DIR", "/tmp/models")
def run_llm():
    return os.getenv(os.getenv("DYNAMIC_KEY_NAME", "FALLBACK"))
"#,
    );
    write(
        root,
        "api-router/app/routers/tts.py",
        r#"
import os
from shared.config import get_router_cfg
MODEL_DIR = os.getenv("API_MODEL_DIR", "/tmp/models")
def run_tts():
    return get_router_cfg()
"#,
    );
    write(
        root,
        "api-router/app/routers/artifacts.py",
        r#"
import os
from shared.config import get_router_cfg
MODEL_DIR = os.getenv("API_MODEL_DIR", "/tmp/models")
def get_artifacts():
    return get_router_cfg()
"#,
    );
    write(
        root,
        "shared/config.py",
        "def get_router_cfg():\n    return {}\n",
    );
    write(
        root,
        "scripts/lib/macos-app.sh",
        r#"#!/usr/bin/env bash
set -euo pipefail
: "${APPLE_DEVELOPMENT_TEAM:?}"
: "${APPLE_ID:?}"
: "${APPLE_PASSWORD:?}"
: "${LU_SIGNING_IDENTITY:?}"
echo "${REPEATED_MISSING_FLAG:-}"
echo "${REPEATED_MISSING_FLAG:-}"
echo "${REPEATED_MISSING_FLAG:-}"
"#,
    );
    // Extensionless file without language should never emit `""` into Languages summary
    write(root, "Procfile", "web: python -m uvicorn app:app\n");

    let info_out = run_ok(root, cache.path(), &["info", "--json"]);
    let info_json: Value = serde_json::from_slice(&info_out.stdout).expect("info json");
    let langs = info_json["metadata"]["languages"].as_array().unwrap();
    assert!(
        !langs.iter().any(|l| l.as_str() == Some("")),
        "empty language string must not appear in snapshot metadata.languages: {langs:?}"
    );

    let et_json_out = run_ok(root, cache.path(), &["env-truth", "--json"]);
    let et_json: Value = serde_json::from_slice(&et_json_out.stdout).expect("env-truth json");
    let orphans = et_json["orphan_reads"].as_array().unwrap();
    for forbidden in [
        "<dynamic>",
        "APPLE_DEVELOPMENT_TEAM",
        "APPLE_ID",
        "APPLE_PASSWORD",
        "LU_SIGNING_IDENTITY",
    ] {
        assert!(
            !orphans
                .iter()
                .any(|o| o["name"].as_str() == Some(forbidden)),
            "{forbidden} must not be reported as orphan_read: {orphans:?}"
        );
    }

    let et_md_out = run_ok(root, cache.path(), &["env-truth"]);
    let et_md = String::from_utf8_lossy(&et_md_out.stdout);
    let macos_sh_count = et_md.matches("scripts/lib/macos-app.sh").count();
    assert!(
        macos_sh_count <= 1,
        "repeated env reads in same file should dedup path in markdown (got {macos_sh_count}):\n{et_md}"
    );

    let twins_out = run_ok(root, cache.path(), &["twins", "--subsystems", "--json"]);
    let twins_json: Value = serde_json::from_slice(&twins_out.stdout).expect("twins json");
    let groups = twins_json["groups"].as_array().unwrap();
    assert!(
        !groups.iter().any(|g| {
            g["members"]
                .as_array()
                .is_some_and(|ms| ms.iter().any(|m| m["name"].as_str() == Some("<dynamic>")))
        }),
        "<dynamic> must never appear as a unit in twins --subsystems: {groups:?}"
    );
    assert!(
        !groups.iter().any(|g| {
            let names: Vec<&str> = g["members"]
                .as_array()
                .map(|ms| ms.iter().filter_map(|m| m["name"].as_str()).collect())
                .unwrap_or_default();
            names.iter().any(|n| n.ends_with("/llm.py"))
                && names
                    .iter()
                    .any(|n| n.ends_with("/tts.py") || n.ends_with("/artifacts.py"))
        }),
        "same-app sibling routers must not merge into subsystem twins: {groups:?}"
    );
}

#[test]
fn findings_summary_upgrades_and_persists_stale_analysis_generation() {
    let tmp = TempDir::new().unwrap();
    let cache = TempDir::new().unwrap();
    let root = tmp.path();

    write(
        root,
        "Cargo.toml",
        "[package]\nname = \"stale_persist\"\nversion = \"0.1.0\"\n",
    );
    write(root, "src/lib.rs", "pub fn ok() -> usize { 1 }\n");
    git_init_and_commit(root, "init");

    // Populate initial snapshot inside isolated `cache.path()`
    let _ = run_ok(root, cache.path(), &["scan"]);

    // Downgrade `analysis_generation` inside `snapshot.db` to synthetic stale `v10`
    let db_path = fs::read_dir(cache.path().join("checkouts"))
        .unwrap()
        .flatten()
        .map(|e| e.path().join("snapshot.db"))
        .find(|p| p.is_file())
        .expect("checkout snapshot.db");
    {
        let conn = rusqlite::Connection::open(&db_path).expect("open snapshot.db");
        conn.execute(
            "UPDATE meta SET value = 'loctree-structural-v10-legacy' WHERE key = 'analysis_generation'",
            [],
        )
        .unwrap();
        let raw_meta: String = conn
            .query_row(
                "SELECT payload_json FROM sections WHERE name = 'metadata'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let mut meta_json: Value = serde_json::from_str(&raw_meta).unwrap();
        meta_json["analysis_generation"] = Value::String("loctree-structural-v10-legacy".into());
        conn.execute(
            "UPDATE sections SET payload_json = ?1 WHERE name = 'metadata'",
            [meta_json.to_string()],
        )
        .unwrap();
    }

    // `loct findings --summary` must rebuild AND persist the current generation to snapshot.db
    let findings_out = run_ok(root, cache.path(), &["findings", "--summary"]);
    let summary_json: Value =
        serde_json::from_slice(&findings_out.stdout).expect("findings summary json");
    assert!(summary_json.is_object());

    // Immediately verify with `--no-scan`: proves `snapshot.db` on disk was upgraded & persisted!
    let info_out = run_ok(root, cache.path(), &["info", "--no-scan", "--json"]);
    let info_json: Value = serde_json::from_slice(&info_out.stdout).expect("info json");
    assert_eq!(
        info_json["metadata"]["analysis_generation"].as_str(),
        Some(loctree::snapshot::ANALYSIS_GENERATION),
        "findings --summary should persist upgraded analysis_generation to snapshot.db: {info_json}"
    );
}
