//! Configuration file support for loctree.
//!
//! Loads optional `.loctree/config.toml` from project root.

#[cfg(test)]
use crate::test_env as env;
#[cfg(not(test))]
use std::env;

use serde::Deserialize;
use std::path::Path;

/// Root configuration structure
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct LoctreeConfig {
    /// Automatic snapshot retention. Uses the same units as `loct cache clean`.
    pub cache: CacheConfig,
    pub tauri: TauriConfig,
    /// Enable library mode to filter example/demo/fixture files
    #[serde(default)]
    pub library_mode: bool,
    /// Additional glob patterns for library example files
    #[serde(default)]
    pub library_example_globs: Vec<String>,
    /// Plan 19 Stage 1 — analyzer parser knob.
    ///
    /// `oxc` (default) keeps the existing OXC-backed JS/TS cold-scan path.
    /// `ts` opts in to the tree-sitter extractor surface from `loctree-ast`.
    /// Other values are tolerated for forward compatibility but treated as
    /// `oxc` until a corresponding extractor lands.
    #[serde(default)]
    pub analyzer: AnalyzerConfig,
    /// Event emit/listen wrapper function names (W3-b).
    ///
    /// Functions whose first string-literal argument is an event name, e.g.
    /// `event_wrappers = ["emit_compat", "emitCompat"]`. Calls like
    /// `emit_compat("visit_deleted", payload)` count as emitters of the
    /// literal event. Wrappers whose name contains `listen` (or starts with
    /// `on` + uppercase) are treated as listeners instead of emitters.
    /// Complements same-file wrapper autodetection on the Rust side.
    #[serde(default)]
    pub event_wrappers: Vec<String>,
}

/// Retention limits apply to idle, unleased generations; never to snapshot facts.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct CacheConfig {
    pub auto_clean: bool,
    pub max_size: String,
    pub older_than: String,
    pub cleanup_interval_seconds: u64,
    pub idle_grace_seconds: u64,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            auto_clean: true,
            max_size: "8GB".into(),
            older_than: "7d".into(),
            cleanup_interval_seconds: 300,
            idle_grace_seconds: 1800,
        }
    }
}

/// Cold-scan parser strategy. `oxc` is the default and tracks current
/// behavior; `ts` switches JS/TS dispatch over to the Plan 19 Stage 1
/// tree-sitter extractor pipeline. Per-language opt-in is intentionally
/// deferred to Stage 2 — Stage 1 is workspace-wide on/off.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct AnalyzerConfig {
    /// Parser knob name. Any unknown value falls back to `oxc`.
    #[serde(default = "default_parser_strategy")]
    pub parser: String,
}

fn default_parser_strategy() -> String {
    "oxc".to_string()
}

/// Tauri-specific configuration
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct TauriConfig {
    /// Additional attribute macros that generate Tauri commands.
    /// Example: `["api_cmd_tauri", "gitbutler_command"]`
    #[serde(default)]
    pub command_macros: Vec<String>,
    /// Extra DOM API names to exclude from Tauri command detection.
    #[serde(default)]
    pub dom_exclusions: Vec<String>,
    /// Extra function names to exclude from Tauri invoke detection.
    #[serde(default)]
    pub non_invoke_exclusions: Vec<String>,
    /// Extra invalid command names (CLI/test helpers) to ignore.
    #[serde(default)]
    pub invalid_command_names: Vec<String>,
}

impl LoctreeConfig {
    /// Load config from `.loctree/config.toml` in the given root directory.
    /// Returns default config if file doesn't exist or is invalid.
    pub fn load(root: &Path) -> Self {
        let config_path = crate::snapshot::project_config_dir(root).join("config.toml");
        Self::load_from_path(&config_path)
    }

    /// Load config from a specific path.
    pub fn load_from_path(path: &Path) -> Self {
        if !path.exists() {
            return Self::default();
        }

        match std::fs::read_to_string(path) {
            Ok(content) => match toml::from_str::<Self>(&content) {
                Ok(mut config) => {
                    if config.cache.auto_clean
                        && (parse_cache_size(&config.cache.max_size).is_none()
                            || parse_cache_age(&config.cache.older_than).is_none())
                    {
                        eprintln!(
                            "[loctree][warn] Invalid cache retention in {}: cache.max_size must use size units (e.g. 8GB) and cache.older_than must use days (e.g. 7d). Using default cache retention; automatic cleanup remains enabled.",
                            path.display()
                        );
                        config.cache = CacheConfig::default();
                    }
                    config
                }
                Err(e) => {
                    eprintln!("[loctree][warn] Failed to parse {}: {}", path.display(), e);
                    Self::default()
                }
            },
            Err(e) => {
                eprintln!("[loctree][warn] Failed to read {}: {}", path.display(), e);
                Self::default()
            }
        }
    }

    /// Check if any custom Tauri command macros are configured.
    pub fn has_custom_command_macros(&self) -> bool {
        !self.tauri.command_macros.is_empty()
    }

    /// Plan 19 Stage 1 — resolve the cold-scan parser strategy.
    ///
    /// Order of precedence:
    /// 1. `LOCTREE_PARSER` env var (operator override / smoke testing).
    /// 2. `analyzer.parser` field in `.loctree/config.toml`.
    /// 3. Default `oxc`.
    ///
    /// Unknown values silently fall back to `oxc` so config typos never
    /// degrade analyzer behavior.
    pub fn parser_strategy(&self) -> &'static str {
        if let Ok(env) = env::var("LOCTREE_PARSER") {
            return normalize_parser_strategy(&env);
        }
        normalize_parser_strategy(&self.analyzer.parser)
    }
}

fn normalize_parser_strategy(value: &str) -> &'static str {
    match value.trim().to_ascii_lowercase().as_str() {
        "ts" | "tree-sitter" | "treesitter" => "ts",
        "oxc" | "" => "oxc",
        _ => "oxc",
    }
}

pub fn parse_cache_age(s: &str) -> Option<u64> {
    let trimmed = s.trim().to_lowercase();
    let days = if let Some(days_str) = trimmed.strip_suffix('d') {
        days_str.parse::<u64>().ok()?
    } else {
        // Try plain number as days
        trimmed.parse::<u64>().ok()?
    };
    days.checked_mul(86400)
}

/// Parse a size budget like `1GB`, `500MB`, `250M`, `123456` into bytes.
///
/// Accepts decimal multipliers (1 GB = 1_000_000_000) because operators
/// reading vendor docs (Apple, OS reports) overwhelmingly speak in
/// SI-prefixed sizes. Internally cache sizes are byte counts so the SI
/// definition is preferred over the binary one — the user wrote `1GB`
/// because they want ~1 billion bytes, not 1_073_741_824. Whitespace
/// is stripped; case is folded.
///
/// Source hak: 2026-05-23 div0 system-cleanup (~16.6 GB cache without
/// retention policy; operator could not free disk). See private contributor feedback (not exported).
pub fn parse_cache_size(s: &str) -> Option<u64> {
    let trimmed: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    if trimmed.is_empty() {
        return None;
    }

    let lower = trimmed.to_lowercase();
    let (digits, multiplier): (&str, u64) = if let Some(rest) = lower.strip_suffix("gb") {
        (rest, 1_000_000_000)
    } else if let Some(rest) = lower.strip_suffix("mb") {
        (rest, 1_000_000)
    } else if let Some(rest) = lower.strip_suffix("kb") {
        (rest, 1_000)
    } else if let Some(rest) = lower.strip_suffix('g') {
        (rest, 1_000_000_000)
    } else if let Some(rest) = lower.strip_suffix('m') {
        (rest, 1_000_000)
    } else if let Some(rest) = lower.strip_suffix('k') {
        (rest, 1_000)
    } else if let Some(rest) = lower.strip_suffix('b') {
        (rest, 1)
    } else {
        (lower.as_str(), 1)
    };

    let number: f64 = digits.parse().ok()?;
    if number < 0.0 || !number.is_finite() {
        return None;
    }
    let bytes = (number * multiplier as f64).round();
    if bytes < 0.0 || bytes > u64::MAX as f64 {
        return None;
    }
    Some(bytes as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::TempDir;

    #[test]
    fn test_default_config() {
        let config = LoctreeConfig::default();
        assert!(config.tauri.command_macros.is_empty());
        assert!(config.tauri.dom_exclusions.is_empty());
        assert!(config.tauri.non_invoke_exclusions.is_empty());
        assert!(config.tauri.invalid_command_names.is_empty());
        assert!(!config.has_custom_command_macros());
    }

    #[test]
    fn test_load_missing_file() {
        let temp = TempDir::new().expect("temp dir");
        let config = LoctreeConfig::load(temp.path());
        assert!(config.tauri.command_macros.is_empty());
    }

    #[test]
    fn test_load_valid_config() {
        let temp = TempDir::new().expect("temp dir");
        let loctree_dir = temp.path().join(".loctree");
        std::fs::create_dir_all(&loctree_dir).expect("create .loctree");

        let config_path = loctree_dir.join("config.toml");
        let mut file = std::fs::File::create(&config_path).expect("create config");
        writeln!(
            file,
            r#"
event_wrappers = ["emit_compat"]

[tauri]
command_macros = ["api_cmd_tauri", "custom_command"]
dom_exclusions = ["fetch"]
non_invoke_exclusions = ["wrapCommand"]
invalid_command_names = ["npm"]
"#
        )
        .expect("write config");

        let config = LoctreeConfig::load(temp.path());
        assert_eq!(config.tauri.command_macros.len(), 2);
        assert!(
            config
                .tauri
                .command_macros
                .contains(&"api_cmd_tauri".to_string())
        );
        assert!(
            config
                .tauri
                .command_macros
                .contains(&"custom_command".to_string())
        );
        assert!(config.tauri.dom_exclusions.contains(&"fetch".to_string()));
        assert!(
            config
                .tauri
                .non_invoke_exclusions
                .contains(&"wrapCommand".to_string())
        );
        assert!(
            config
                .tauri
                .invalid_command_names
                .contains(&"npm".to_string())
        );
        assert!(config.event_wrappers.contains(&"emit_compat".to_string()));
        assert!(config.has_custom_command_macros());
    }

    #[test]
    #[serial_test::serial(loctree_parser_env)]
    fn parser_strategy_defaults_to_oxc() {
        // Inject an absent parser setting for this test only.
        {
            crate::test_env::remove_var("LOCTREE_PARSER");
        }
        let config = LoctreeConfig::default();
        assert_eq!(config.parser_strategy(), "oxc");
    }

    #[test]
    #[serial_test::serial(loctree_parser_env)]
    fn parser_strategy_respects_config_field() {
        {
            crate::test_env::remove_var("LOCTREE_PARSER");
        }
        let temp = TempDir::new().expect("temp dir");
        let loctree_dir = temp.path().join(".loctree");
        std::fs::create_dir_all(&loctree_dir).expect("create .loctree");
        let config_path = loctree_dir.join("config.toml");
        let mut file = std::fs::File::create(&config_path).expect("create config");
        writeln!(
            file,
            r#"
[analyzer]
parser = "ts"
"#
        )
        .expect("write config");
        let config = LoctreeConfig::load(temp.path());
        assert_eq!(config.parser_strategy(), "ts");
    }

    #[test]
    #[serial_test::serial(loctree_parser_env)]
    fn parser_strategy_falls_back_on_unknown_value() {
        {
            crate::test_env::remove_var("LOCTREE_PARSER");
        }
        let mut config = LoctreeConfig::default();
        config.analyzer.parser = "swc".to_string();
        assert_eq!(config.parser_strategy(), "oxc");
    }

    #[test]
    fn test_load_empty_config() {
        let temp = TempDir::new().expect("temp dir");
        let loctree_dir = temp.path().join(".loctree");
        std::fs::create_dir_all(&loctree_dir).expect("create .loctree");

        let config_path = loctree_dir.join("config.toml");
        std::fs::File::create(&config_path).expect("create empty config");

        let config = LoctreeConfig::load(temp.path());
        assert!(config.tauri.command_macros.is_empty());
    }

    fn load_cache_policy(text: &str) -> LoctreeConfig {
        let temp = TempDir::new().expect("config fixture");
        let path = temp.path().join("config.toml");
        std::fs::write(&path, text).expect("write config fixture");
        LoctreeConfig::load_from_path(&path)
    }

    #[test]
    fn cache_retention_load_reuses_existing_size_and_age_units() {
        let config = load_cache_policy(
            "[cache]\nmax_size='1.5 GB'\nolder_than='2D'\ncleanup_interval_seconds=19\nidle_grace_seconds=7\n",
        );
        assert!(config.cache.auto_clean);
        assert_eq!(config.cache.max_size, "1.5 GB");
        assert_eq!(config.cache.older_than, "2D");
        assert_eq!(
            parse_cache_size(&config.cache.max_size),
            Some(1_500_000_000)
        );
        assert_eq!(parse_cache_age(&config.cache.older_than), Some(172_800));
        assert_eq!(config.cache.cleanup_interval_seconds, 19);
        assert_eq!(config.cache.idle_grace_seconds, 7);
    }

    #[test]
    fn malformed_retention_limits_fall_back_without_disabling_cleanup() {
        for limits in [
            "max_size='invalid'\nolder_than='2d'",
            "max_size='1GB'\nolder_than='invalid'",
            "max_size='NaN'\nolder_than='2d'",
            "max_size='1GB'\nolder_than='18446744073709551615d'",
        ] {
            let config = load_cache_policy(&format!(
                "event_wrappers=['keep_wrapper']\n[cache]\nauto_clean=true\n{limits}\ncleanup_interval_seconds=99\nidle_grace_seconds=99\n"
            ));
            let default = CacheConfig::default();
            assert!(config.cache.auto_clean, "{limits}");
            assert_eq!(config.cache.max_size, default.max_size, "{limits}");
            assert_eq!(config.cache.older_than, default.older_than, "{limits}");
            assert_eq!(
                config.cache.cleanup_interval_seconds,
                default.cleanup_interval_seconds
            );
            assert_eq!(config.cache.idle_grace_seconds, default.idle_grace_seconds);
            assert_eq!(config.event_wrappers, ["keep_wrapper"]);
        }
    }

    #[test]
    fn explicit_retention_opt_out_preserves_unused_invalid_limits() {
        let config = load_cache_policy(
            "[cache]\nauto_clean=false\nmax_size='unused-invalid-size'\nolder_than='unused-invalid-age'\ncleanup_interval_seconds=13\nidle_grace_seconds=0\n",
        );
        assert!(!config.cache.auto_clean);
        assert_eq!(config.cache.max_size, "unused-invalid-size");
        assert_eq!(config.cache.older_than, "unused-invalid-age");
        assert_eq!(config.cache.cleanup_interval_seconds, 13);
        assert_eq!(config.cache.idle_grace_seconds, 0);
    }
}
