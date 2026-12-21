//! Shared 5-section content definitions for CLI TUI and local HTTP onboarding.
//!
//! Keeps both onboarding surfaces aligned on the exact capabilities,
//! architecture flow, preferences, Quick Start commands, and Section 5
//! Skill + MCP integration steps.

use crate::config::{ConfigScope, OnboardingPreferences};

pub const SECTION_1_TITLE: &str = "1. What Loctree Is (Co to)";
pub const SECTION_1_SUBTITLE: &str = "Structural perception for the agent era";

pub const SECTION_1_POINTS: &[(&str, &str)] = &[
    (
        "AST + Import Graph + Semantic Twins",
        "Maps exports, imports, barrels, and semantic twins across JS/TS, Rust, Python, Swift, ObjC, C/C++, and CSS.",
    ),
    (
        "Cross-Boundary Pipelines",
        "Traces Tauri IPC FE <-> BE commands, ghost events, orphan handlers, and web framework routes.",
    ),
    (
        "Structural Health & Trust",
        "Surfaces dead exports, circular imports, source suppressions, env-truth drift, and deep blast-radius impact.",
    ),
];

pub const SECTION_2_TITLE: &str = "2. How It Works (Jak działa)";
pub const SECTION_2_SUBTITLE: &str = "100% local & offline — shared truth for CLI and MCP";

pub const SECTION_2_STAGES: &[(&str, &str)] = &[
    (
        "Stage 1 · Local AST Scan",
        "Parses source files offline via OXC (JS/TS) and tree-sitter (Rust, Python, C-family) without network egress.",
    ),
    (
        "Stage 2 · SQLite Snapshot Cache",
        "Persists per-checkout structural facts incrementally in snapshot.db (outside git working trees, LOCT_CACHE_DIR overridable).",
    ),
    (
        "Stage 3 · Sub-Second Shared Queries",
        "Powers both `loct` CLI and `loctree-mcp` from the same snapshot authority and deterministic receipts.",
    ),
];

pub const SECTION_3_TITLE: &str = "3. User Preferences (Konfigurator -> config.toml)";
pub const SECTION_3_SUBTITLE: &str =
    "Choose config scope, cache retention, parser engine, and library filtering";

pub const SECTION_4_TITLE: &str = "4. Quick Start";
pub const SECTION_4_SUBTITLE: &str =
    "Configuration saved — concrete commands you can run right now";

pub const SECTION_5_TITLE: &str = "5. Install Skill + MCP";
pub const SECTION_5_SUBTITLE: &str =
    "Optionally install the canonical loctree skill and register loctree-mcp in detected agents";

pub const QUICK_START_COMMANDS: &[(&str, &str)] = &[
    (
        "loct repo-view",
        "Instant compact repo map (hubs, languages, structural health)",
    ),
    (
        "loct slice <file>",
        "Surgical 3-layer file context: core + dependencies + consumers",
    ),
    (
        "loct findings",
        "Canonical structural health findings JSON for agents and CI",
    ),
    (
        "loct twins --subsystems",
        "Detect semantic subsystem duplicates and dead parrots",
    ),
    (
        "loct impact <file>",
        "Measure blast radius before editing, moving, or deleting a file",
    ),
];

pub const MCP_SNIPPET_JSON: &str = r#"{
  "mcpServers": {
    "loctree": {
      "command": "loctree-mcp",
      "args": []
    }
  }
}"#;

pub const RERUN_COMMANDS: &[(&str, &str)] = &[
    ("loct onboard", "Re-open the 5-section terminal wizard"),
    (
        "loct onboard --web",
        "Re-open the local offline Mineral Editorial configurator",
    ),
];

pub const MAX_SIZE_PRESETS: &[&str] = &["1GB", "2GB", "5GB", "8GB"];
pub const OLDER_THAN_PRESETS: &[&str] = &["7d", "14d", "30d"];
pub const PARSER_PRESETS: &[&str] = &["oxc", "ts"];

/// Snapshot of user/project onboarding initial values for UI hydration.
#[derive(Debug, Clone)]
pub struct OnboardingInitialState {
    pub scope: ConfigScope,
    pub user_path: String,
    pub project_path: String,
    pub prefs: OnboardingPreferences,
}
