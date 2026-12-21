//! Idempotent Section 5 onboarding installers for the canonical `loctree` skill
//! and `loctree-mcp` client registration.
//!
//! All filesystem operations are pure over explicit `home` / `canonical_base` /
//! `project_root` roots so tests run in isolated `TempDir`s without touching
//! the operator's real `$HOME` or reading/logging any secrets.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;

pub const CANONICAL_SKILL_MD: &str = include_str!("skill_assets/SKILL.md");
pub const CANONICAL_COMMANDS_FLAGS_MD: &str =
    include_str!("skill_assets/references/commands-and-flags.md");
pub const CANONICAL_MCP_PARITY_MD: &str = include_str!("skill_assets/references/mcp-parity.md");

const SKILL_FILES: &[(&str, &str)] = &[
    ("SKILL.md", CANONICAL_SKILL_MD),
    (
        "references/commands-and-flags.md",
        CANONICAL_COMMANDS_FLAGS_MD,
    ),
    ("references/mcp-parity.md", CANONICAL_MCP_PARITY_MD),
];

/// Options controlling Section 5 integration actions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IntegrationsOptions {
    pub install_skill: bool,
    pub install_mcp: bool,
    pub include_project_mcp: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillInspectState {
    UpToDate,
    Missing,
    NonCanonical,
    NotDetected,
}

#[derive(Debug, Clone, Serialize)]
pub struct SkillTargetInspect {
    pub agent: String,
    pub path: String,
    pub detected: bool,
    pub state: SkillInspectState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum McpInspectState {
    Configured,
    Missing,
    InvalidFormat,
    NotDetected,
}

#[derive(Debug, Clone, Serialize)]
pub struct McpTargetInspect {
    pub client: String,
    pub path: String,
    pub detected: bool,
    pub state: McpInspectState,
    pub existing_key: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct IntegrationsInspectReport {
    pub home_resolved: bool,
    pub canonical_skill_dir: Option<String>,
    pub skill_targets: Vec<SkillTargetInspect>,
    pub mcp_targets: Vec<McpTargetInspect>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillInstallStatus {
    Installed,
    UpdatedWithBackup,
    AlreadyUpToDate,
    SkippedNotDetected,
    Failed,
}

#[derive(Debug, Clone, Serialize)]
pub struct SkillTargetOutcome {
    pub agent: String,
    pub path: String,
    pub status: SkillInstallStatus,
    pub backup_path: Option<String>,
    pub detail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum McpInstallStatus {
    Installed,
    AlreadyConfigured,
    SkippedNotDetected,
    SkippedInvalidFormat,
    Failed,
}

#[derive(Debug, Clone, Serialize)]
pub struct McpTargetOutcome {
    pub client: String,
    pub path: String,
    pub status: McpInstallStatus,
    pub existing_key: Option<String>,
    pub detail: String,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct IntegrationsApplyReport {
    pub skill_requested: bool,
    pub mcp_requested: bool,
    pub canonical_skill_dir: Option<String>,
    pub skill_outcomes: Vec<SkillTargetOutcome>,
    pub mcp_outcomes: Vec<McpTargetOutcome>,
}

/// Resolve the current user's home directory without caching process-wide.
pub fn resolve_home_dir() -> Option<PathBuf> {
    if let Some(home) = std::env::var_os("HOME") {
        let s = home.to_string_lossy();
        if !s.trim().is_empty() {
            return Some(PathBuf::from(home));
        }
    }
    #[cfg(windows)]
    if let Some(profile) = std::env::var_os("USERPROFILE") {
        let s = profile.to_string_lossy();
        if !s.trim().is_empty() {
            return Some(PathBuf::from(profile));
        }
    }
    dirs::home_dir()
}

struct SkillCandidate {
    agent: &'static str,
    detected: bool,
    target: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum McpConfigFormat {
    JsonMcpServers,
    TomlMcpServers,
}

struct McpCandidate {
    client: &'static str,
    detected: bool,
    path: PathBuf,
    format: McpConfigFormat,
}

fn canonical_skill_dir(home: Option<&Path>, canonical_base: Option<&Path>) -> Option<PathBuf> {
    canonical_base
        .map(Path::to_path_buf)
        .or_else(|| home.map(|h| h.join(".loctree")))
        .map(|base| base.join("skills").join("loctree"))
}

fn discover_skill_candidates(home: &Path) -> Vec<SkillCandidate> {
    let claude_root = home.join(".claude");
    let agents_root = home.join(".agents");
    let codex_root = home.join(".codex");
    let gemini_config_root = home.join(".gemini").join("config");
    let gemini_root = home.join(".gemini");

    vec![
        SkillCandidate {
            agent: "claude",
            detected: claude_root.is_dir(),
            target: claude_root.join("skills").join("loctree"),
        },
        SkillCandidate {
            agent: "agents",
            detected: agents_root.is_dir(),
            target: agents_root.join("skills").join("loctree"),
        },
        SkillCandidate {
            agent: "codex",
            detected: codex_root.is_dir(),
            target: codex_root.join("skills").join("loctree"),
        },
        SkillCandidate {
            agent: "gemini",
            detected: gemini_config_root.is_dir() || gemini_root.is_dir(),
            target: gemini_config_root.join("skills").join("loctree"),
        },
    ]
}

fn discover_mcp_candidates(
    home: Option<&Path>,
    project_root: Option<&Path>,
    include_project_mcp: bool,
) -> Vec<McpCandidate> {
    let mut list = Vec::new();
    if let Some(home) = home {
        let claude_json = home.join(".claude.json");
        let claude_dir = home.join(".claude");
        list.push(McpCandidate {
            client: "claude-code",
            detected: claude_json.is_file() || claude_dir.is_dir(),
            path: claude_json,
            format: McpConfigFormat::JsonMcpServers,
        });

        let claude_mcp_json = claude_dir.join("mcp.json");
        if claude_mcp_json.is_file() {
            list.push(McpCandidate {
                client: "claude-mcp",
                detected: true,
                path: claude_mcp_json,
                format: McpConfigFormat::JsonMcpServers,
            });
        }

        let codex_toml = home.join(".codex").join("config.toml");
        list.push(McpCandidate {
            client: "codex",
            detected: codex_toml.is_file() || home.join(".codex").is_dir(),
            path: codex_toml,
            format: McpConfigFormat::TomlMcpServers,
        });

        let gemini_mcp = home.join(".gemini").join("config").join("mcp_config.json");
        list.push(McpCandidate {
            client: "gemini-antigravity",
            detected: gemini_mcp.is_file()
                || home.join(".gemini").join("config").is_dir()
                || home.join(".gemini").is_dir(),
            path: gemini_mcp,
            format: McpConfigFormat::JsonMcpServers,
        });

        let gemini_settings = home.join(".gemini").join("settings.json");
        if gemini_settings.is_file() {
            list.push(McpCandidate {
                client: "gemini-cli",
                detected: true,
                path: gemini_settings,
                format: McpConfigFormat::JsonMcpServers,
            });
        }

        let cursor_mcp = home.join(".cursor").join("mcp.json");
        if cursor_mcp.is_file() || home.join(".cursor").is_dir() {
            list.push(McpCandidate {
                client: "cursor",
                detected: true,
                path: cursor_mcp,
                format: McpConfigFormat::JsonMcpServers,
            });
        }
    }

    if include_project_mcp && let Some(root) = project_root {
        list.push(McpCandidate {
            client: "project",
            detected: true,
            path: root.join(".mcp.json"),
            format: McpConfigFormat::JsonMcpServers,
        });
    }

    list
}

fn is_canonical_skill_dir(dir: &Path) -> bool {
    let Ok(meta) = fs::metadata(dir) else {
        return false;
    };
    if !meta.is_dir() {
        return false;
    }
    SKILL_FILES.iter().all(|(rel, expected)| {
        fs::read_to_string(dir.join(rel))
            .map(|actual| actual == *expected)
            .unwrap_or(false)
    })
}

/// Read-only inspection of detected skill and MCP targets.
pub fn inspect_integrations(
    home: Option<&Path>,
    canonical_base: Option<&Path>,
    project_root: Option<&Path>,
    include_project_mcp: bool,
) -> IntegrationsInspectReport {
    let canon_dir = canonical_skill_dir(home, canonical_base);
    let skill_targets = match home {
        Some(home_dir) => discover_skill_candidates(home_dir)
            .into_iter()
            .map(|cand| {
                let state = if !cand.detected {
                    SkillInspectState::NotDetected
                } else {
                    match fs::symlink_metadata(&cand.target) {
                        Err(err) if err.kind() == io::ErrorKind::NotFound => {
                            SkillInspectState::Missing
                        }
                        Err(_) => SkillInspectState::NonCanonical,
                        Ok(_) => {
                            if is_canonical_skill_dir(&cand.target) {
                                SkillInspectState::UpToDate
                            } else {
                                SkillInspectState::NonCanonical
                            }
                        }
                    }
                };
                SkillTargetInspect {
                    agent: cand.agent.to_string(),
                    path: cand.target.display().to_string(),
                    detected: cand.detected,
                    state,
                }
            })
            .collect(),
        None => Vec::new(),
    };

    let mcp_targets = discover_mcp_candidates(home, project_root, include_project_mcp)
        .into_iter()
        .map(|cand| {
            if !cand.detected {
                return McpTargetInspect {
                    client: cand.client.to_string(),
                    path: cand.path.display().to_string(),
                    detected: false,
                    state: McpInspectState::NotDetected,
                    existing_key: None,
                };
            }
            let (state, existing_key) = inspect_mcp_file(&cand.path, cand.format);
            McpTargetInspect {
                client: cand.client.to_string(),
                path: cand.path.display().to_string(),
                detected: true,
                state,
                existing_key,
            }
        })
        .collect();

    IntegrationsInspectReport {
        home_resolved: home.is_some(),
        canonical_skill_dir: canon_dir.map(|p| p.display().to_string()),
        skill_targets,
        mcp_targets,
    }
}

/// Apply requested Section 5 integrations idempotently.
pub fn apply_integrations(
    home: Option<&Path>,
    canonical_base: Option<&Path>,
    project_root: Option<&Path>,
    opts: IntegrationsOptions,
) -> IntegrationsApplyReport {
    let mut report = IntegrationsApplyReport {
        skill_requested: opts.install_skill,
        mcp_requested: opts.install_mcp,
        canonical_skill_dir: None,
        skill_outcomes: Vec::new(),
        mcp_outcomes: Vec::new(),
    };

    if opts.install_skill {
        match canonical_skill_dir(home, canonical_base) {
            Some(canon_dir) => {
                report.canonical_skill_dir = Some(canon_dir.display().to_string());
                if let Err(err) = materialize_canonical_skill(&canon_dir) {
                    report.skill_outcomes.push(SkillTargetOutcome {
                        agent: "canonical".to_string(),
                        path: canon_dir.display().to_string(),
                        status: SkillInstallStatus::Failed,
                        backup_path: None,
                        detail: format!("failed to write canonical skill: {err}"),
                    });
                } else if let Some(home_dir) = home {
                    for cand in discover_skill_candidates(home_dir) {
                        report
                            .skill_outcomes
                            .push(install_skill_target(&cand, &canon_dir));
                    }
                }
            }
            None => {
                report.skill_outcomes.push(SkillTargetOutcome {
                    agent: "home".to_string(),
                    path: String::new(),
                    status: SkillInstallStatus::Failed,
                    backup_path: None,
                    detail: "could not resolve HOME directory".to_string(),
                });
            }
        }
    }

    if opts.install_mcp {
        for cand in discover_mcp_candidates(home, project_root, opts.include_project_mcp) {
            report.mcp_outcomes.push(install_mcp_target(&cand));
        }
    }

    report
}

fn materialize_canonical_skill(canon_dir: &Path) -> io::Result<()> {
    match fs::symlink_metadata(canon_dir) {
        Ok(meta) if !meta.is_dir() => {
            let backup = unique_backup_path(canon_dir);
            fs::rename(canon_dir, &backup)?;
        }
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }

    for (rel, contents) in SKILL_FILES {
        let dest = canon_dir.join(rel);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        // The CLI installer appends only embedded SKILL_FILES names to the selected local install root.
        // nosemgrep: rust.actix.path-traversal.tainted-path.tainted-path
        let matches = fs::read_to_string(&dest)
            .map(|existing| existing == *contents)
            .unwrap_or(false);
        if !matches {
            write_atomic_file(&dest, contents.as_bytes(), false)?;
        }
    }
    Ok(())
}

fn install_skill_target(cand: &SkillCandidate, canon_dir: &Path) -> SkillTargetOutcome {
    let path_str = cand.target.display().to_string();
    if !cand.detected {
        return SkillTargetOutcome {
            agent: cand.agent.to_string(),
            path: path_str,
            status: SkillInstallStatus::SkippedNotDetected,
            backup_path: None,
            detail: "agent directory not found".to_string(),
        };
    }

    // Check existing entry via symlink_metadata so broken symlinks are caught too.
    match fs::symlink_metadata(&cand.target) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            match link_or_copy_skill(&cand.target, canon_dir) {
                Ok(mode) => SkillTargetOutcome {
                    agent: cand.agent.to_string(),
                    path: path_str,
                    status: SkillInstallStatus::Installed,
                    backup_path: None,
                    detail: format!("installed ({mode})"),
                },
                Err(err) => SkillTargetOutcome {
                    agent: cand.agent.to_string(),
                    path: path_str,
                    status: SkillInstallStatus::Failed,
                    backup_path: None,
                    detail: format!("install failed: {err}"),
                },
            }
        }
        Err(err) => SkillTargetOutcome {
            agent: cand.agent.to_string(),
            path: path_str,
            status: SkillInstallStatus::Failed,
            backup_path: None,
            detail: format!("stat failed: {err}"),
        },
        Ok(_meta) => {
            if is_canonical_skill_dir(&cand.target) {
                return SkillTargetOutcome {
                    agent: cand.agent.to_string(),
                    path: path_str,
                    status: SkillInstallStatus::AlreadyUpToDate,
                    backup_path: None,
                    detail: "already canonical".to_string(),
                };
            }

            let backup = unique_backup_path(&cand.target);
            if let Err(err) = fs::rename(&cand.target, &backup) {
                return SkillTargetOutcome {
                    agent: cand.agent.to_string(),
                    path: path_str,
                    status: SkillInstallStatus::Failed,
                    backup_path: None,
                    detail: format!("failed to back up non-canonical entry: {err}"),
                };
            }
            match link_or_copy_skill(&cand.target, canon_dir) {
                Ok(mode) => SkillTargetOutcome {
                    agent: cand.agent.to_string(),
                    path: path_str,
                    status: SkillInstallStatus::UpdatedWithBackup,
                    backup_path: Some(backup.display().to_string()),
                    detail: format!("backed up non-canonical entry and installed ({mode})"),
                },
                Err(err) => SkillTargetOutcome {
                    agent: cand.agent.to_string(),
                    path: path_str,
                    status: SkillInstallStatus::Failed,
                    backup_path: Some(backup.display().to_string()),
                    detail: format!("backed up, but install failed: {err}"),
                },
            }
        }
    }
}

fn link_or_copy_skill(target: &Path, canon_dir: &Path) -> io::Result<&'static str> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }

    #[cfg(unix)]
    {
        // Both link endpoints are local CLI skill paths built from fixed agent and skill directory names.
        // nosemgrep: rust.actix.path-traversal.tainted-path.tainted-path
        if std::os::unix::fs::symlink(canon_dir, target).is_ok() {
            return Ok("symlink");
        }
    }

    #[cfg(windows)]
    {
        if std::os::windows::fs::symlink_dir(canon_dir, target).is_ok() {
            return Ok("symlink");
        }
    }

    // Fallback: copy canonical files directly when symlinks are unsupported.
    materialize_canonical_skill(target)?;
    Ok("copy")
}

fn unique_backup_path(target: &Path) -> PathBuf {
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("loctree");
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let direct = parent.join(format!("{file_name}.bak"));
    if fs::symlink_metadata(&direct).is_err() {
        return direct;
    }
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    for idx in 0..1000u32 {
        let candidate = if idx == 0 {
            parent.join(format!("{file_name}.bak.{ts}"))
        } else {
            parent.join(format!("{file_name}.bak.{ts}.{idx}"))
        };
        if fs::symlink_metadata(&candidate).is_err() {
            return candidate;
        }
    }
    parent.join(format!("{file_name}.bak.{ts}.overflow"))
}

fn inspect_mcp_file(path: &Path, format: McpConfigFormat) -> (McpInspectState, Option<String>) {
    let raw = match fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return (McpInspectState::Missing, None);
        }
        Err(_) => return (McpInspectState::InvalidFormat, None),
    };
    if raw.trim().is_empty() {
        return (McpInspectState::Missing, None);
    }

    match format {
        McpConfigFormat::JsonMcpServers => {
            let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) else {
                return (McpInspectState::InvalidFormat, None);
            };
            let Some(root_obj) = value.as_object() else {
                return (McpInspectState::InvalidFormat, None);
            };
            let Some(servers_val) = root_obj.get("mcpServers") else {
                return (McpInspectState::Missing, None);
            };
            let Some(servers) = servers_val.as_object() else {
                return (McpInspectState::InvalidFormat, None);
            };
            match find_loctree_json_key(servers) {
                Some(key) => (McpInspectState::Configured, Some(key)),
                None => (McpInspectState::Missing, None),
            }
        }
        McpConfigFormat::TomlMcpServers => {
            let Ok(table) = toml::from_str::<toml::Table>(&raw) else {
                return (McpInspectState::InvalidFormat, None);
            };
            let Some(servers_val) = table.get("mcp_servers") else {
                return (McpInspectState::Missing, None);
            };
            let Some(servers) = servers_val.as_table() else {
                return (McpInspectState::InvalidFormat, None);
            };
            match find_loctree_toml_key(servers) {
                Some(key) => (McpInspectState::Configured, Some(key)),
                None => (McpInspectState::Missing, None),
            }
        }
    }
}

fn command_is_loctree_mcp(command: &str) -> bool {
    let trimmed = command.trim();
    trimmed == "loctree-mcp"
        || trimmed == "loct-mcp"
        || trimmed.ends_with("/loctree-mcp")
        || trimmed.ends_with("\\loctree-mcp")
}

fn find_loctree_json_key(servers: &serde_json::Map<String, serde_json::Value>) -> Option<String> {
    if servers.contains_key("loctree-mcp") {
        return Some("loctree-mcp".to_string());
    }
    if servers.contains_key("loctree") {
        return Some("loctree".to_string());
    }
    for (key, entry) in servers {
        if let Some(cmd) = entry.get("command").and_then(|v| v.as_str())
            && command_is_loctree_mcp(cmd)
        {
            return Some(key.clone());
        }
    }
    None
}

fn find_loctree_toml_key(servers: &toml::map::Map<String, toml::Value>) -> Option<String> {
    if servers.contains_key("loctree-mcp") {
        return Some("loctree-mcp".to_string());
    }
    if servers.contains_key("loctree") {
        return Some("loctree".to_string());
    }
    for (key, entry) in servers {
        if let Some(cmd) = entry.get("command").and_then(|v| v.as_str())
            && command_is_loctree_mcp(cmd)
        {
            return Some(key.clone());
        }
    }
    None
}

fn install_mcp_target(cand: &McpCandidate) -> McpTargetOutcome {
    let path_str = cand.path.display().to_string();
    if !cand.detected {
        return McpTargetOutcome {
            client: cand.client.to_string(),
            path: path_str,
            status: McpInstallStatus::SkippedNotDetected,
            existing_key: None,
            detail: "client directory/config not found".to_string(),
        };
    }

    match cand.format {
        McpConfigFormat::JsonMcpServers => install_json_mcp(cand.client, &cand.path),
        McpConfigFormat::TomlMcpServers => install_toml_mcp(cand.client, &cand.path),
    }
}

fn install_json_mcp(client: &str, path: &Path) -> McpTargetOutcome {
    let path_str = path.display().to_string();
    let mut root_obj = match fs::read_to_string(path) {
        Ok(raw) if !raw.trim().is_empty() => {
            match serde_json::from_str::<serde_json::Value>(&raw) {
                Ok(serde_json::Value::Object(map)) => map,
                Ok(_) => {
                    return McpTargetOutcome {
                        client: client.to_string(),
                        path: path_str,
                        status: McpInstallStatus::SkippedInvalidFormat,
                        existing_key: None,
                        detail: "skipped: root JSON value is not an object".to_string(),
                    };
                }
                Err(err) => {
                    return McpTargetOutcome {
                        client: client.to_string(),
                        path: path_str,
                        status: McpInstallStatus::SkippedInvalidFormat,
                        existing_key: None,
                        detail: format!("skipped: invalid JSON ({err})"),
                    };
                }
            }
        }
        Ok(_) => serde_json::Map::new(),
        Err(err) if err.kind() == io::ErrorKind::NotFound => serde_json::Map::new(),
        Err(err) => {
            return McpTargetOutcome {
                client: client.to_string(),
                path: path_str,
                status: McpInstallStatus::Failed,
                existing_key: None,
                detail: format!("read failed: {err}"),
            };
        }
    };

    let servers_entry = root_obj
        .entry("mcpServers".to_string())
        .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
    let Some(servers) = servers_entry.as_object_mut() else {
        return McpTargetOutcome {
            client: client.to_string(),
            path: path_str,
            status: McpInstallStatus::SkippedInvalidFormat,
            existing_key: None,
            detail: "skipped: `mcpServers` is not a JSON object".to_string(),
        };
    };

    if let Some(existing_key) = find_loctree_json_key(servers) {
        return McpTargetOutcome {
            client: client.to_string(),
            path: path_str,
            status: McpInstallStatus::AlreadyConfigured,
            existing_key: Some(existing_key.clone()),
            detail: format!("already configured under mcpServers.{existing_key}"),
        };
    }

    servers.insert(
        "loctree-mcp".to_string(),
        serde_json::json!({
            "command": "loctree-mcp",
            "args": []
        }),
    );

    let serialized = match serde_json::to_string_pretty(&serde_json::Value::Object(root_obj)) {
        Ok(mut text) => {
            text.push('\n');
            text
        }
        Err(err) => {
            return McpTargetOutcome {
                client: client.to_string(),
                path: path_str,
                status: McpInstallStatus::Failed,
                existing_key: None,
                detail: format!("serialize failed: {err}"),
            };
        }
    };

    match write_atomic_file(path, serialized.as_bytes(), true) {
        Ok(()) => McpTargetOutcome {
            client: client.to_string(),
            path: path_str,
            status: McpInstallStatus::Installed,
            existing_key: Some("loctree-mcp".to_string()),
            detail: "added mcpServers.loctree-mcp".to_string(),
        },
        Err(err) => McpTargetOutcome {
            client: client.to_string(),
            path: path_str,
            status: McpInstallStatus::Failed,
            existing_key: None,
            detail: format!("write failed: {err}"),
        },
    }
}

fn install_toml_mcp(client: &str, path: &Path) -> McpTargetOutcome {
    let path_str = path.display().to_string();
    let existing_raw = match fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == io::ErrorKind::NotFound => String::new(),
        Err(err) => {
            return McpTargetOutcome {
                client: client.to_string(),
                path: path_str,
                status: McpInstallStatus::Failed,
                existing_key: None,
                detail: format!("read failed: {err}"),
            };
        }
    };

    let mut table = if existing_raw.trim().is_empty() {
        toml::Table::new()
    } else {
        match toml::from_str::<toml::Table>(&existing_raw) {
            Ok(tbl) => tbl,
            Err(err) => {
                return McpTargetOutcome {
                    client: client.to_string(),
                    path: path_str,
                    status: McpInstallStatus::SkippedInvalidFormat,
                    existing_key: None,
                    detail: format!("skipped: invalid TOML ({err})"),
                };
            }
        }
    };

    if let Some(servers_val) = table.get("mcp_servers") {
        let Some(servers) = servers_val.as_table() else {
            return McpTargetOutcome {
                client: client.to_string(),
                path: path_str,
                status: McpInstallStatus::SkippedInvalidFormat,
                existing_key: None,
                detail: "skipped: `mcp_servers` is not a TOML table".to_string(),
            };
        };
        if let Some(existing_key) = find_loctree_toml_key(servers) {
            return McpTargetOutcome {
                client: client.to_string(),
                path: path_str,
                status: McpInstallStatus::AlreadyConfigured,
                existing_key: Some(existing_key.clone()),
                detail: format!("already configured under [mcp_servers.{existing_key}]"),
            };
        }
    }

    // Prefer lossless append (preserves all comments, key order, and formatting).
    // Validate the resulting TOML before writing; if appending would collide with
    // an inline `mcp_servers = { ... }` assignment, fall back to structured write.
    let block = "[mcp_servers.loctree-mcp]\ncommand = \"loctree-mcp\"\nargs = []\n";
    let candidate = if existing_raw.trim().is_empty() {
        block.to_string()
    } else if existing_raw.ends_with('\n') {
        format!("{existing_raw}\n{block}")
    } else {
        format!("{existing_raw}\n\n{block}")
    };

    let final_toml = if toml::from_str::<toml::Table>(&candidate).is_ok() {
        candidate
    } else {
        let entry = toml::Value::Table(toml::Table::from_iter([
            (
                "command".to_string(),
                toml::Value::String("loctree-mcp".to_string()),
            ),
            ("args".to_string(), toml::Value::Array(Vec::new())),
        ]));
        let servers = table
            .entry("mcp_servers".to_string())
            .or_insert_with(|| toml::Value::Table(toml::Table::new()));
        let Some(servers_tbl) = servers.as_table_mut() else {
            return McpTargetOutcome {
                client: client.to_string(),
                path: path_str,
                status: McpInstallStatus::SkippedInvalidFormat,
                existing_key: None,
                detail: "skipped: `mcp_servers` is not a TOML table".to_string(),
            };
        };
        servers_tbl.insert("loctree-mcp".to_string(), entry);
        match toml::to_string_pretty(&table) {
            Ok(rendered) => rendered,
            Err(err) => {
                return McpTargetOutcome {
                    client: client.to_string(),
                    path: path_str,
                    status: McpInstallStatus::Failed,
                    existing_key: None,
                    detail: format!("serialize failed: {err}"),
                };
            }
        }
    };

    match write_atomic_file(path, final_toml.as_bytes(), true) {
        Ok(()) => McpTargetOutcome {
            client: client.to_string(),
            path: path_str,
            status: McpInstallStatus::Installed,
            existing_key: Some("loctree-mcp".to_string()),
            detail: "added [mcp_servers.loctree-mcp]".to_string(),
        },
        Err(err) => McpTargetOutcome {
            client: client.to_string(),
            path: path_str,
            status: McpInstallStatus::Failed,
            existing_key: None,
            detail: format!("write failed: {err}"),
        },
    }
}

fn write_atomic_file(path: &Path, bytes: &[u8], restrict_0600: bool) -> io::Result<()> {
    use std::io::Write;

    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("config target missing parent directory"))?;
    fs::create_dir_all(parent)?;

    let mut tmp = tempfile::Builder::new()
        .prefix(".loctree_onboard_")
        .tempfile_in(parent)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;

    #[cfg(unix)]
    if restrict_0600 {
        use std::os::unix::fs::PermissionsExt;
        // Preserve tighter existing permissions if file already exists, else 0600.
        let mode = fs::metadata(path)
            .map(|m| m.permissions().mode() & 0o777)
            .unwrap_or(0o600);
        let target_mode = if mode == 0 { 0o600 } else { mode.min(0o600) };
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(target_mode))?;
    }
    #[cfg(not(unix))]
    let _ = restrict_0600;

    tmp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn embedded_skill_matches_workspace_plugin_canonical_files() {
        let plugin_dir =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../loctree-plugin/skills/loctree");
        if !plugin_dir.is_dir() {
            // Standalone loctree-rs packaging excludes sibling workspace crates.
            return;
        }
        for (rel, embedded) in SKILL_FILES {
            let disk = fs::read_to_string(plugin_dir.join(rel))
                .unwrap_or_else(|e| panic!("missing canonical {rel}: {e}"));
            assert_eq!(
                *embedded, disk,
                "embedded skill_assets/{rel} drifted from loctree-plugin/skills/loctree/{rel}"
            );
        }
    }

    #[test]
    fn skill_install_is_idempotent_and_backs_up_non_canonical_entries() {
        let temp_home = TempDir::new().expect("temp home");
        let home = temp_home.path();
        let canonical_base = home.join(".loctree");

        // Create two detected agent roots: .claude and .codex (.agents/.gemini absent).
        fs::create_dir_all(home.join(".claude/skills/loctree")).expect("claude non-canonical");
        fs::write(
            home.join(".claude/skills/loctree/SKILL.md"),
            "# custom user skill\n",
        )
        .expect("write custom skill");
        fs::create_dir_all(home.join(".codex")).expect("codex root");

        let first = apply_integrations(
            Some(home),
            Some(&canonical_base),
            None,
            IntegrationsOptions {
                install_skill: true,
                install_mcp: false,
                include_project_mcp: false,
            },
        );

        let claude = first
            .skill_outcomes
            .iter()
            .find(|o| o.agent == "claude")
            .expect("claude outcome");
        assert_eq!(claude.status, SkillInstallStatus::UpdatedWithBackup);
        let backup = PathBuf::from(claude.backup_path.as_ref().expect("backup path"));
        assert_eq!(
            fs::read_to_string(backup.join("SKILL.md")).expect("backup preserved"),
            "# custom user skill\n"
        );
        assert!(is_canonical_skill_dir(&home.join(".claude/skills/loctree")));

        let codex = first
            .skill_outcomes
            .iter()
            .find(|o| o.agent == "codex")
            .expect("codex outcome");
        assert_eq!(codex.status, SkillInstallStatus::Installed);
        assert!(is_canonical_skill_dir(&home.join(".codex/skills/loctree")));

        let agents = first
            .skill_outcomes
            .iter()
            .find(|o| o.agent == "agents")
            .expect("agents outcome");
        assert_eq!(agents.status, SkillInstallStatus::SkippedNotDetected);

        // Second run is a pure no-op (no duplicate backups, all detected up-to-date).
        let second = apply_integrations(
            Some(home),
            Some(&canonical_base),
            None,
            IntegrationsOptions {
                install_skill: true,
                install_mcp: false,
                include_project_mcp: false,
            },
        );
        for outcome in &second.skill_outcomes {
            if outcome.agent == "claude" || outcome.agent == "codex" {
                assert_eq!(outcome.status, SkillInstallStatus::AlreadyUpToDate);
                assert!(outcome.backup_path.is_none());
            }
        }
    }

    #[test]
    fn mcp_install_preserves_existing_entries_and_is_idempotent() {
        let temp_home = TempDir::new().expect("temp home");
        let home = temp_home.path();

        // Seed Claude Code config with an existing unrelated server + secret-like token.
        fs::create_dir_all(home.join(".claude")).expect("claude dir");
        fs::write(
            home.join(".claude.json"),
            r#"{
  "oauthAccount": "keep-me-intact",
  "mcpServers": {
    "other-tool": {
      "command": "other-mcp",
      "env": { "API_KEY": "do-not-touch" }
    }
  }
}
"#,
        )
        .expect("write .claude.json");

        // Seed Codex config.toml with comments and an existing server.
        fs::create_dir_all(home.join(".codex")).expect("codex dir");
        fs::write(
            home.join(".codex/config.toml"),
            "# User codex config\nmodel = \"gpt-5\"\n\n[mcp_servers.existing]\ncommand = \"existing-mcp\"\n",
        )
        .expect("write codex config.toml");

        // Seed Gemini directory with an already-configured "loctree" alias.
        fs::create_dir_all(home.join(".gemini/config")).expect("gemini config dir");
        fs::write(
            home.join(".gemini/config/mcp_config.json"),
            r#"{"mcpServers":{"loctree":{"command":"loctree-mcp","args":[]}}}"#,
        )
        .expect("write gemini mcp_config.json");

        let first = apply_integrations(
            Some(home),
            None,
            None,
            IntegrationsOptions {
                install_skill: false,
                install_mcp: true,
                include_project_mcp: false,
            },
        );

        let claude = first
            .mcp_outcomes
            .iter()
            .find(|o| o.client == "claude-code")
            .expect("claude-code outcome");
        assert_eq!(claude.status, McpInstallStatus::Installed);
        let claude_json: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(home.join(".claude.json")).unwrap()).unwrap();
        assert_eq!(claude_json["oauthAccount"], "keep-me-intact");
        assert_eq!(
            claude_json["mcpServers"]["other-tool"]["env"]["API_KEY"],
            "do-not-touch"
        );
        assert_eq!(
            claude_json["mcpServers"]["loctree-mcp"]["command"],
            "loctree-mcp"
        );

        let codex = first
            .mcp_outcomes
            .iter()
            .find(|o| o.client == "codex")
            .expect("codex outcome");
        assert_eq!(codex.status, McpInstallStatus::Installed);
        let codex_raw = fs::read_to_string(home.join(".codex/config.toml")).unwrap();
        assert!(codex_raw.contains("# User codex config"));
        assert!(codex_raw.contains("[mcp_servers.existing]"));
        assert!(codex_raw.contains("[mcp_servers.loctree-mcp]"));

        let gemini = first
            .mcp_outcomes
            .iter()
            .find(|o| o.client == "gemini-antigravity")
            .expect("gemini outcome");
        assert_eq!(gemini.status, McpInstallStatus::AlreadyConfigured);
        assert_eq!(gemini.existing_key.as_deref(), Some("loctree"));

        // Second run must report AlreadyConfigured everywhere without rewriting.
        let second = apply_integrations(
            Some(home),
            None,
            None,
            IntegrationsOptions {
                install_skill: false,
                install_mcp: true,
                include_project_mcp: false,
            },
        );
        for outcome in &second.mcp_outcomes {
            if matches!(
                outcome.client.as_str(),
                "claude-code" | "codex" | "gemini-antigravity"
            ) {
                assert_eq!(outcome.status, McpInstallStatus::AlreadyConfigured);
            }
        }
    }

    #[test]
    fn mcp_install_skips_corrupt_json_without_overwriting() {
        let temp_home = TempDir::new().expect("temp home");
        let home = temp_home.path();
        fs::create_dir_all(home.join(".claude")).expect("claude dir");
        fs::write(home.join(".claude.json"), "{ invalid json").expect("corrupt json");

        let report = apply_integrations(
            Some(home),
            None,
            None,
            IntegrationsOptions {
                install_skill: false,
                install_mcp: true,
                include_project_mcp: false,
            },
        );
        let claude = report
            .mcp_outcomes
            .iter()
            .find(|o| o.client == "claude-code")
            .expect("claude-code");
        assert_eq!(claude.status, McpInstallStatus::SkippedInvalidFormat);
        assert_eq!(
            fs::read_to_string(home.join(".claude.json")).unwrap(),
            "{ invalid json"
        );
    }
}
