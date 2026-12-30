//! Configuration file support for loctree.
//!
//! Loads optional user-level (`~/.loctree/config.toml`) and project-level
//! (`.loctree/config.toml`) configuration, merging user defaults under project
//! overrides cleanly.

#[cfg(test)]
use crate::test_env as env;
#[cfg(not(test))]
use std::env;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions, TryLockError};
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};

/// Scope for reading or writing `config.toml`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConfigScope {
    /// Global user configuration (`~/.loctree/config.toml` or `$LOCTREE_CONFIG_DIR/config.toml`).
    #[default]
    User,
    /// Project-local configuration (`<project>/.loctree/config.toml`).
    Project,
}

/// User-facing onboarding preferences written into `config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnboardingPreferences {
    pub auto_clean: bool,
    pub max_size: String,
    pub older_than: String,
    pub parser: String,
    pub library_mode: bool,
}

impl Default for OnboardingPreferences {
    fn default() -> Self {
        let defaults = LoctreeConfig::default();
        Self {
            auto_clean: defaults.cache.auto_clean,
            max_size: defaults.cache.max_size,
            older_than: defaults.cache.older_than,
            parser: defaults.analyzer.parser,
            library_mode: defaults.library_mode,
        }
    }
}

impl OnboardingPreferences {
    /// Extract onboarding-managed fields from an existing [`LoctreeConfig`].
    pub fn from_config(config: &LoctreeConfig) -> Self {
        Self {
            auto_clean: config.cache.auto_clean,
            max_size: config.cache.max_size.clone(),
            older_than: config.cache.older_than.clone(),
            parser: normalize_parser_strategy(&config.analyzer.parser).to_string(),
            library_mode: config.library_mode,
        }
    }
}

/// Root configuration structure
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LoctreeConfig {
    /// Whether interactive onboarding has been completed.
    #[serde(default)]
    pub onboarding_completed: bool,
    /// Automatic snapshot retention. Uses the same units as `loct cache clean`.
    pub cache: CacheConfig,
    pub tauri: TauriConfig,
    /// Enable library mode to filter example/demo/fixture files
    #[serde(default)]
    pub library_mode: bool,
    /// Additional glob patterns for library example files
    #[serde(default)]
    pub library_example_globs: Vec<String>,
    /// analyzer parser knob.
    ///
    /// `oxc` (default) keeps the existing OXC-backed JS/TS cold-scan path.
    /// `ts` opts in to the tree-sitter extractor surface from `loctree-ast`.
    /// Other values are tolerated for forward compatibility but treated as
    /// `oxc` until a corresponding extractor lands.
    #[serde(default)]
    pub analyzer: AnalyzerConfig,
    /// Event emit/listen wrapper function names.
    ///
    /// Functions whose first string-literal argument is an event name, e.g.
    /// `event_wrappers = ["emit_compat", "emitCompat"]`. Calls like
    /// `emit_compat("visit_deleted", payload)` count as emitters of the
    /// literal event. Wrappers whose name contains `listen` (or starts with
    /// `on` + uppercase) are treated as listeners instead of emitters.
    /// Complements same-file wrapper autodetection on the Rust side.
    #[serde(default)]
    pub event_wrappers: Vec<String>,
    /// Per-repo vocabulary for `loct twins --subsystems` (`[semantic_twins]`).
    #[serde(default)]
    pub semantic_twins: SemanticTwinsConfig,
}

/// Project vocabulary for subsystem twins.
///
/// The built-in synonym table lives in `analyzer::semantic_twins`; this
/// section only *adds* buckets. A config bucket never merges into a built-in
/// one — a name that collides with a built-in bucket becomes a separate bucket
/// (`config:<name>`), so a project cannot silently re-wire the shared table
/// and polysemous words (`session`) can never bridge two domains.
///
/// ```toml
/// [semantic_twins]
/// # Two spellings of one concept, compared only with each other.
/// aliases = [["LOCAL_API_BASE", "REMOTE_MEDIA_BASE"], ["exampleapp", "a1bus"]]
/// # A named domain bucket of its own.
/// [semantic_twins.synonyms]
/// media_base = ["media_base", "house_media", "local_api"]
/// ```
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SemanticTwinsConfig {
    /// Named extra buckets: `name = ["token", "token", ...]`.
    pub synonyms: BTreeMap<String, Vec<String>>,
    /// Equivalence groups; each group is its own bucket.
    pub aliases: Vec<Vec<String>>,
    /// Override of the per-bucket member cap (default `MAX_BUCKET_MEMBERS`).
    pub max_bucket_members: Option<usize>,
}

/// Retention limits apply to idle, unleased generations; never to snapshot facts.
#[derive(Debug, Clone, Serialize, Deserialize)]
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
/// behavior; `ts` switches JS/TS dispatch over to the
/// tree-sitter pipeline. This setting applies to the whole workspace.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AnalyzerConfig {
    /// Parser knob name. Any unknown value falls back to `oxc`.
    #[serde(default = "default_parser_strategy")]
    pub parser: String,
}

impl Default for AnalyzerConfig {
    fn default() -> Self {
        Self {
            parser: default_parser_strategy(),
        }
    }
}

fn default_parser_strategy() -> String {
    "oxc".to_string()
}

/// Tauri-specific configuration
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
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

/// Resolve the user-level Loctree config directory (`~/.loctree`).
///
/// Precedence:
/// 1. `LOCTREE_CONFIG_DIR` (if non-empty)
/// 2. `HOME` + `/.loctree` (if non-empty)
/// 3. `dirs::home_dir()` + `/.loctree`
pub fn user_config_dir() -> Option<PathBuf> {
    if let Some(custom) = env::var_os("LOCTREE_CONFIG_DIR") {
        let custom_str = custom.to_string_lossy();
        let trimmed = custom_str.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    if let Some(home) = env::var_os("HOME") {
        let home_str = home.to_string_lossy();
        if !home_str.trim().is_empty() {
            return Some(PathBuf::from(home).join(".loctree"));
        }
    }
    #[cfg(windows)]
    if let Some(profile) = env::var_os("USERPROFILE") {
        let profile_str = profile.to_string_lossy();
        if !profile_str.trim().is_empty() {
            return Some(PathBuf::from(profile).join(".loctree"));
        }
    }
    dirs::home_dir().map(|home| home.join(".loctree"))
}

/// Resolve the user-level `config.toml` path (`~/.loctree/config.toml`).
pub fn user_config_path() -> Option<PathBuf> {
    user_config_dir().map(|dir| dir.join("config.toml"))
}

/// Resolve the project-level `config.toml` path (`<root>/.loctree/config.toml`).
pub fn project_config_path(root: &Path) -> PathBuf {
    crate::snapshot::project_config_dir(root).join("config.toml")
}

/// Resolve the target `config.toml` path for the requested scope.
pub fn config_path_for_scope(scope: ConfigScope, project_root: Option<&Path>) -> Option<PathBuf> {
    match scope {
        ConfigScope::User => user_config_path(),
        ConfigScope::Project => {
            let root = project_root.unwrap_or_else(|| Path::new("."));
            Some(project_config_path(root))
        }
    }
}

/// TOML's Display includes the offending source line. Even message() can
/// contain a key, a value or a user-defined deserialization error. Replace
/// the error at the parse boundary so Debug and chained errors are safe too.
pub(crate) fn parse_toml<T: serde::de::DeserializeOwned>(
    input: &str,
) -> Result<T, toml::de::Error> {
    toml::from_str(input).map_err(|error| {
        let reason = match error.message() {
            s if s.starts_with("invalid type") => "invalid type",
            s if s.starts_with("unknown field") => "unknown field",
            s if s.starts_with("missing field") => "missing field",
            s if s.starts_with("duplicate") => "duplicate key",
            _ => "invalid TOML syntax or value",
        };
        let Some(span) = error.span() else {
            return serde::de::Error::custom(reason);
        };
        let prefix = &input[..input.floor_char_boundary(span.start)];
        let line = prefix.bytes().filter(|b| *b == b'\n').count() + 1;
        let column = prefix
            .rsplit('\n')
            .next()
            .unwrap_or_default()
            .chars()
            .count()
            + 1;
        serde::de::Error::custom(format!("line {line}, column {column}: {reason}"))
    })
}

fn read_toml_table(path: &Path) -> Option<toml::Table> {
    if !path.exists() {
        return None;
    }
    match std::fs::read_to_string(path) {
        Ok(content) => match parse_toml::<toml::Table>(&content) {
            Ok(table) => Some(table),
            Err(e) => {
                eprintln!("[loctree][warn] Failed to parse {}: {}", path.display(), e);
                None
            }
        },
        Err(e) => {
            eprintln!("[loctree][warn] Failed to read {}: {}", path.display(), e);
            None
        }
    }
}

fn read_project_table(path: &Path) -> (toml::Table, Option<toml::Value>) {
    let mut table = read_toml_table(path).unwrap_or_default();
    let cache_section = table.remove("cache");
    (table, cache_section)
}

/// Save only the section fingerprint, so unrelated settings do not rearm the
/// notice and concurrent commands using the same cache claim it only once.
fn record_cache_notice(root: &Path, fingerprint: &str) -> io::Result<bool> {
    use crate::snapshot::{
        cache_base_dir, canonicalize_existing_ancestor, project_cache_id,
        validate_cache_base_for_root, validate_cache_path_for_root,
    };

    let base = cache_base_dir();
    let notices = base.join(".notices");
    if fingerprint.is_empty() && !notices.is_dir() {
        return Ok(false);
    }
    validate_cache_base_for_root(root)?;
    let dir = canonicalize_existing_ancestor(&notices);
    if !dir.starts_with(canonicalize_existing_ancestor(&base)) {
        return Err(io::Error::other("notice directory escapes the cache"));
    }
    validate_cache_path_for_root(root, &dir)?;
    let marker = dir.join(format!("{}.cache-config", project_cache_id(root)));
    if fingerprint.is_empty() && !marker.is_file() {
        return Ok(false);
    }
    fs::create_dir_all(&dir)?;
    if let Ok(metadata) = fs::symlink_metadata(&marker)
        && !metadata.is_file()
    {
        return Err(io::Error::other("cache notice is not a regular file"));
    }
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(true)
        .create(!fingerprint.is_empty());
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut state = options.open(marker)?;
    match state.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Ok(false),
        Err(TryLockError::Error(err)) => return Err(err),
    }
    if !state.metadata()?.is_file() {
        return Err(io::Error::other("cache notice is not a regular file"));
    }
    let mut recorded = Vec::new();
    (&mut state).take(65).read_to_end(&mut recorded)?;
    if recorded == fingerprint.as_bytes() {
        return Ok(false);
    }
    state.rewind()?;
    state.set_len(0)?;
    state.write_all(fingerprint.as_bytes())?;
    Ok(!fingerprint.is_empty())
}

fn notify_ignored_cache_section(
    root: &Path,
    project_path: &Path,
    user_path: Option<&Path>,
    section: Option<&toml::Value>,
    effective: &CacheConfig,
) {
    let fingerprint = section
        .map(|value| crate::snapshot::sha256_hex(Sha256::digest(value.to_string())))
        .unwrap_or_default();
    let should_notice = record_cache_notice(root, &fingerprint).unwrap_or_else(|_| {
        // A read-only or unavailable cache can still show the notice once
        // within this process.
        use std::sync::Mutex;
        static SEEN: Mutex<BTreeMap<PathBuf, String>> = Mutex::new(BTreeMap::new());
        let Ok(mut seen) = SEEN.lock() else {
            return false;
        };
        let project = crate::snapshot::cache_key_root(root);
        if fingerprint.is_empty() {
            seen.remove(&project);
            return false;
        }
        let entry = seen.entry(project).or_default();
        if *entry == fingerprint {
            return false;
        }
        *entry = fingerprint;
        true
    });
    if !should_notice {
        return;
    }
    let user_path = user_path.unwrap_or_else(|| Path::new("~/.loctree/config.toml"));
    let retention = if effective.auto_clean {
        format!(
            "Automatic cache cleaning is enabled (maximum size {}, maximum age {}).",
            effective.max_size, effective.older_than
        )
    } else {
        "Automatic cache cleaning is disabled in your user settings.".to_owned()
    };
    eprintln!(
        "[loctree][notice] Ignoring [cache] in {}. Configure cache retention in {}. {retention}",
        project_path.display(),
        user_path.display(),
    );
}

fn merge_toml_tables(base: &mut toml::Table, overlay: toml::Table) {
    for (key, value) in overlay {
        match (base.get_mut(&key), value) {
            (Some(toml::Value::Table(base_sub)), toml::Value::Table(overlay_sub)) => {
                merge_toml_tables(base_sub, overlay_sub);
            }
            (_, val) => {
                base.insert(key, val);
            }
        }
    }
}

fn validate_cache_retention(config: &mut LoctreeConfig, source_label: &str) {
    if config.cache.auto_clean
        && (parse_cache_size(&config.cache.max_size).is_none()
            || parse_cache_age(&config.cache.older_than).is_none())
    {
        eprintln!(
            "[loctree][warn] Invalid cache retention in {source_label}: cache.max_size must use size units (e.g. 8GB) and cache.older_than must use days (e.g. 7d). Using default cache retention; automatic cleanup remains enabled."
        );
        config.cache = CacheConfig::default();
    }
}

impl LoctreeConfig {
    /// Load merged config: user-level `~/.loctree/config.toml` defaults overlaid
    /// with project-level `.loctree/config.toml`.
    /// Returns default config if neither file exists or is valid.
    pub fn load(root: &Path) -> Self {
        let user_path = user_config_path();
        let user_table = user_path.as_deref().and_then(read_toml_table);
        let project_path = project_config_path(root);
        let (project_table, cache_section) = read_project_table(&project_path);

        let mut merged = user_table.unwrap_or_default();
        merge_toml_tables(&mut merged, project_table);

        let config = if merged.is_empty() {
            Self::default()
        } else {
            match toml::Value::Table(merged).try_into::<Self>() {
                Ok(mut config) => {
                    if let Some(path) = &user_path {
                        validate_cache_retention(&mut config, &path.display().to_string());
                    }
                    config
                }
                Err(_) => {
                    eprintln!(
                        "[loctree][warn] Failed to deserialize merged config for {}: invalid setting or type",
                        project_path.display()
                    );
                    Self::load_user()
                }
            }
        };
        notify_ignored_cache_section(
            root,
            &project_path,
            user_path.as_deref(),
            cache_section.as_ref(),
            &config.cache,
        );
        config
    }

    /// Load only user-level `~/.loctree/config.toml` (without project overrides).
    pub fn load_user() -> Self {
        user_config_path()
            .map(|path| Self::load_from_path(&path))
            .unwrap_or_default()
    }

    /// Load only project-level `.loctree/config.toml` (without user defaults).
    pub fn load_project_only(root: &Path) -> Self {
        let path = project_config_path(root);
        let (table, _) = read_project_table(&path);
        match toml::Value::Table(table).try_into::<Self>() {
            Ok(config) => config,
            Err(_) => {
                eprintln!(
                    "[loctree][warn] Invalid setting or type in {}",
                    path.display()
                );
                Self::default()
            }
        }
    }

    /// Load config from a specific path.
    pub fn load_from_path(path: &Path) -> Self {
        if !path.exists() {
            return Self::default();
        }

        match std::fs::read_to_string(path) {
            Ok(content) => match parse_toml::<Self>(&content) {
                Ok(mut config) => {
                    validate_cache_retention(&mut config, &path.display().to_string());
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

    /// resolve the cold-scan parser strategy.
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

/// Returns `true` if either user-level `~/.loctree/config.toml` or
/// project-level `.loctree/config.toml` marks `onboarding_completed = true`.
pub fn is_onboarding_completed(project_root: Option<&Path>) -> bool {
    if LoctreeConfig::load_user().onboarding_completed {
        return true;
    }
    project_root.is_some_and(|root| LoctreeConfig::load_project_only(root).onboarding_completed)
}

/// Atomically write `content` to `path` via a same-directory temp file,
/// enforcing `0600` permissions on Unix before renaming into place.
pub fn write_atomic_config(path: &Path, content: &str) -> std::io::Result<()> {
    let dir = path.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "config path has no parent directory",
        )
    })?;
    std::fs::create_dir_all(dir)?;

    let mut tmp = tempfile::Builder::new()
        .prefix(".config.toml.tmp")
        .tempfile_in(dir)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tmp.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }

    tmp.write_all(content.as_bytes())?;
    tmp.flush()?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|err| err.error)?;
    Ok(())
}

/// Render an updated TOML representation preserving unrelated keys from
/// `existing_table` (if any) and validating against [`LoctreeConfig`].
pub fn render_onboarding_toml(
    existing_table: Option<toml::Table>,
    prefs: &OnboardingPreferences,
    onboarding_completed: bool,
) -> std::io::Result<String> {
    render_scoped_onboarding_toml(
        ConfigScope::User,
        existing_table,
        prefs,
        onboarding_completed,
    )
}

pub(crate) fn render_scoped_onboarding_toml(
    scope: ConfigScope,
    existing_table: Option<toml::Table>,
    prefs: &OnboardingPreferences,
    onboarding_completed: bool,
) -> std::io::Result<String> {
    if scope == ConfigScope::User && prefs.auto_clean {
        if parse_cache_size(&prefs.max_size).is_none() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "Invalid cache.max_size '{}': expected size like '1GB', '2GB', or '500MB'",
                    prefs.max_size
                ),
            ));
        }
        if parse_cache_age(&prefs.older_than).is_none() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "Invalid cache.older_than '{}': expected age in days like '7d' or '30d'",
                    prefs.older_than
                ),
            ));
        }
    }

    let parser = match prefs.parser.trim().to_ascii_lowercase().as_str() {
        "ts" | "tree-sitter" | "treesitter" => "ts",
        "oxc" | "" => "oxc",
        other => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("Invalid analyzer.parser '{other}': expected 'oxc' or 'ts'"),
            ));
        }
    };

    let mut root = existing_table.unwrap_or_default();
    root.insert(
        "onboarding_completed".to_string(),
        toml::Value::Boolean(onboarding_completed),
    );
    root.insert(
        "library_mode".to_string(),
        toml::Value::Boolean(prefs.library_mode),
    );

    if scope == ConfigScope::User {
        let mut cache_table = match root.remove("cache") {
            Some(toml::Value::Table(t)) => t,
            _ => toml::Table::new(),
        };
        cache_table.insert(
            "auto_clean".to_string(),
            toml::Value::Boolean(prefs.auto_clean),
        );
        cache_table.insert(
            "max_size".to_string(),
            toml::Value::String(prefs.max_size.trim().to_string()),
        );
        cache_table.insert(
            "older_than".to_string(),
            toml::Value::String(prefs.older_than.trim().to_string()),
        );
        root.insert("cache".to_string(), toml::Value::Table(cache_table));
    }

    let mut analyzer_table = match root.remove("analyzer") {
        Some(toml::Value::Table(t)) => t,
        _ => toml::Table::new(),
    };
    analyzer_table.insert(
        "parser".to_string(),
        toml::Value::String(parser.to_string()),
    );
    root.insert("analyzer".to_string(), toml::Value::Table(analyzer_table));

    // Verify rendered TOML round-trips cleanly through LoctreeConfig before writing.
    let body = toml::to_string_pretty(&root).map_err(|err| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("Failed to serialize TOML config: {err}"),
        )
    })?;
    let rendered = format!("# Loctree configuration\n{body}");
    if scope == ConfigScope::Project {
        root.remove("cache");
    }
    let _: LoctreeConfig = toml::Value::Table(root).try_into().map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "Rendered config failed LoctreeConfig validation",
        )
    })?;
    Ok(rendered)
}

/// Atomically save onboarding preferences to `path`, setting
/// `onboarding_completed` and preserving unrelated existing keys.
pub fn save_onboarding_config(
    path: &Path,
    prefs: &OnboardingPreferences,
    onboarding_completed: bool,
) -> std::io::Result<String> {
    save_scoped_onboarding_config(ConfigScope::User, path, prefs, onboarding_completed)
}

pub(crate) fn save_scoped_onboarding_config(
    scope: ConfigScope,
    path: &Path,
    prefs: &OnboardingPreferences,
    onboarding_completed: bool,
) -> std::io::Result<String> {
    let existing = read_toml_table(path);
    let rendered = render_scoped_onboarding_toml(scope, existing, prefs, onboarding_completed)?;
    write_atomic_config(path, &rendered)?;
    Ok(rendered)
}

/// Reset `onboarding_completed = false` in `path` atomically (`0600` on Unix),
/// preserving all other configured keys.
pub fn reset_onboarding_flag(path: &Path) -> std::io::Result<()> {
    let mut root = read_toml_table(path).unwrap_or_default();
    root.insert(
        "onboarding_completed".to_string(),
        toml::Value::Boolean(false),
    );
    let body = toml::to_string_pretty(&root).map_err(|err| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("Failed to serialize TOML config: {err}"),
        )
    })?;
    let rendered = format!("# Loctree configuration\n{body}");
    let _parsed: LoctreeConfig = parse_toml(&rendered).map_err(|err| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("Rendered config failed LoctreeConfig validation: {err}"),
        )
    })?;
    write_atomic_config(path, &rendered)
}

pub(crate) fn normalize_parser_strategy(value: &str) -> &'static str {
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

    fn isolate_user_config_dir(dir: &Path) {
        crate::test_env::set_var("LOCTREE_CONFIG_DIR", dir);
    }

    #[test]
    fn test_default_config() {
        let config = LoctreeConfig::default();
        assert!(!config.onboarding_completed);
        assert!(config.tauri.command_macros.is_empty());
        assert!(config.tauri.dom_exclusions.is_empty());
        assert!(config.tauri.non_invoke_exclusions.is_empty());
        assert!(config.tauri.invalid_command_names.is_empty());
        assert!(!config.has_custom_command_macros());
    }

    #[test]
    fn test_load_missing_file() {
        let user_dir = TempDir::new().expect("user dir");
        isolate_user_config_dir(user_dir.path());
        let temp = TempDir::new().expect("temp dir");
        let config = LoctreeConfig::load(temp.path());
        assert!(config.tauri.command_macros.is_empty());
    }

    #[test]
    fn test_load_valid_config() {
        let user_dir = TempDir::new().expect("user dir");
        isolate_user_config_dir(user_dir.path());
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
        let user_dir = TempDir::new().expect("user dir");
        isolate_user_config_dir(user_dir.path());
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
        let user_dir = TempDir::new().expect("user dir");
        isolate_user_config_dir(user_dir.path());
        let temp = TempDir::new().expect("temp dir");
        let loctree_dir = temp.path().join(".loctree");
        std::fs::create_dir_all(&loctree_dir).expect("create .loctree");

        let config_path = loctree_dir.join("config.toml");
        std::fs::File::create(&config_path).expect("create empty config");

        let config = LoctreeConfig::load(temp.path());
        assert!(config.tauri.command_macros.is_empty());
    }

    #[test]
    fn user_config_dir_honors_loctree_config_dir_and_home() {
        let custom = TempDir::new().expect("custom config dir");
        crate::test_env::set_var("LOCTREE_CONFIG_DIR", custom.path());
        assert_eq!(user_config_dir().as_deref(), Some(custom.path()));
        assert_eq!(
            user_config_path().as_deref(),
            Some(custom.path().join("config.toml").as_path())
        );

        let home = TempDir::new().expect("fake home");
        crate::test_env::remove_var("LOCTREE_CONFIG_DIR");
        crate::test_env::set_var("HOME", home.path());
        assert_eq!(
            user_config_dir().as_deref(),
            Some(home.path().join(".loctree").as_path())
        );
    }

    #[test]
    fn user_defaults_merge_cleanly_under_project_overrides() {
        let user_dir = TempDir::new().expect("user dir");
        isolate_user_config_dir(user_dir.path());
        let project_dir = TempDir::new().expect("project dir");

        std::fs::write(
            user_dir.path().join("config.toml"),
            r#"
onboarding_completed = true
library_mode = true

[cache]
auto_clean = false
max_size = "2GB"
older_than = "14d"

[analyzer]
parser = "ts"
"#,
        )
        .expect("write user config");

        let proj_loctree = project_dir.path().join(".loctree");
        std::fs::create_dir_all(&proj_loctree).expect("create .loctree");
        std::fs::write(
            proj_loctree.join("config.toml"),
            r#"
[cache]
max_size = 5
auto_clean = true

[tauri]
command_macros = ["custom_cmd"]
"#,
        )
        .expect("write project config");

        let merged = LoctreeConfig::load(project_dir.path());
        assert!(merged.onboarding_completed);
        assert!(merged.library_mode);
        assert!(!merged.cache.auto_clean);
        assert_eq!(merged.cache.max_size, "2GB");
        assert_eq!(merged.cache.older_than, "14d");
        assert_eq!(merged.analyzer.parser, "ts");
        assert_eq!(merged.tauri.command_macros, vec!["custom_cmd"]);
    }

    #[test]
    fn save_onboarding_config_writes_atomically_with_0600_and_preserves_existing_keys() {
        let temp = TempDir::new().expect("temp dir");
        let path = temp.path().join("nested/config.toml");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(
            &path,
            "event_wrappers = [\"emit_custom\"]\n\n[tauri]\ncommand_macros = [\"my_macro\"]\n",
        )
        .expect("seed existing config");

        let prefs = OnboardingPreferences {
            auto_clean: true,
            max_size: "2GB".to_string(),
            older_than: "30d".to_string(),
            parser: "ts".to_string(),
            library_mode: true,
        };

        let written = save_onboarding_config(&path, &prefs, true).expect("save onboarding config");
        assert!(written.contains("onboarding_completed = true"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }

        let loaded = LoctreeConfig::load_from_path(&path);
        assert!(loaded.onboarding_completed);
        assert!(loaded.library_mode);
        assert!(loaded.cache.auto_clean);
        assert_eq!(loaded.cache.max_size, "2GB");
        assert_eq!(loaded.cache.older_than, "30d");
        assert_eq!(loaded.analyzer.parser, "ts");
        assert_eq!(loaded.event_wrappers, vec!["emit_custom"]);
        assert_eq!(loaded.tauri.command_macros, vec!["my_macro"]);

        reset_onboarding_flag(&path).expect("reset flag");
        let after_reset = LoctreeConfig::load_from_path(&path);
        assert!(!after_reset.onboarding_completed);
        assert_eq!(after_reset.cache.max_size, "2GB");
        assert_eq!(after_reset.tauri.command_macros, vec!["my_macro"]);
    }

    #[test]
    fn is_onboarding_completed_checks_user_or_project() {
        let user_dir = TempDir::new().expect("user dir");
        isolate_user_config_dir(user_dir.path());
        let project_dir = TempDir::new().expect("project dir");

        assert!(!is_onboarding_completed(Some(project_dir.path())));

        let proj_cfg = project_config_path(project_dir.path());
        let written = save_scoped_onboarding_config(
            ConfigScope::Project,
            &proj_cfg,
            &OnboardingPreferences::default(),
            true,
        )
        .expect("save project config");
        assert!(!written.contains("[cache]"));
        assert!(is_onboarding_completed(Some(project_dir.path())));
        assert!(!is_onboarding_completed(None));

        reset_onboarding_flag(&proj_cfg).expect("reset project flag");
        assert!(!is_onboarding_completed(Some(project_dir.path())));

        let user_cfg = user_config_path().expect("user path");
        save_onboarding_config(&user_cfg, &OnboardingPreferences::default(), true)
            .expect("save user config");
        assert!(is_onboarding_completed(Some(project_dir.path())));
        assert!(is_onboarding_completed(None));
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
