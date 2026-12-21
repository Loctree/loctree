//! Declarative structural graph policy engine (`.loctree/policy.toml`).
//!
//! Evaluates language-agnostic graph rules over a [`Snapshot`]:
//! - `[[forbid_import]]`: forbidden file-to-file import boundaries
//! - `[[forbid_reach]]` / `[[forbid_call]]`: forbidden transitive symbol reachability
//! - `[[max_fan_in]]`: maximum direct importer threshold per file
//!
//! Zero framework- or language-specific rules live in core; projects declare
//! their own architectural boundaries in `.loctree/policy.toml` (or via
//! `loct lint --policy <PATH>`).

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

use globset::{GlobBuilder, GlobMatcher};
use serde::{Deserialize, Serialize};

use crate::impact::{MODULE_SCOPE_SYMBOL, bridge_edges_from_snapshot, is_declaration_edge};
use crate::metrics::incoming_import_metrics;
use crate::snapshot::Snapshot;
use crate::symbols::{OccurrenceRole, SymbolEdgeKind, SymbolId, SymbolNode, TextRange};
use crate::types::{FileAnalysis, ImportEntry, ReexportKind, Visibility};

/// Relative location of the default project policy file.
pub const DEFAULT_POLICY_REL_PATH: &str = ".loctree/policy.toml";

/// Violation severity for a declarative policy rule.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum PolicySeverity {
    #[default]
    Error,
    Warning,
    Info,
}

impl PolicySeverity {
    /// Lowercase wire/display label.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warning => "warning",
            Self::Info => "info",
        }
    }

    /// SARIF 2.1.0 result level.
    pub fn sarif_level(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warning => "warning",
            Self::Info => "note",
        }
    }
}

/// Kind of declarative policy rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyRuleKind {
    ForbidImport,
    ForbidReach,
    MaxFanIn,
}

impl PolicyRuleKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ForbidImport => "forbid_import",
            Self::ForbidReach => "forbid_reach",
            Self::MaxFanIn => "max_fan_in",
        }
    }
}

/// Declarative `.loctree/policy.toml` configuration.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PolicyConfig {
    /// Forbidden direct import/re-export edges between path globs.
    #[serde(default)]
    pub forbid_import: Vec<ForbidImportRule>,
    /// Forbidden transitive symbol reachability paths.
    #[serde(default)]
    pub forbid_reach: Vec<ForbidReachRule>,
    /// Alias for `forbid_reach` for call-oriented rule naming.
    #[serde(default)]
    pub forbid_call: Vec<ForbidReachRule>,
    /// Maximum allowed direct importers (fan-in) for files matching a glob.
    #[serde(default)]
    pub max_fan_in: Vec<MaxFanInRule>,
}

impl PolicyConfig {
    /// Total number of configured rules across all sections.
    pub fn rule_count(&self) -> usize {
        self.forbid_import.len()
            + self.forbid_reach.len()
            + self.forbid_call.len()
            + self.max_fan_in.len()
    }
}

/// Rule forbidding direct import edges matching `from_glob -> to_glob`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForbidImportRule {
    #[serde(default)]
    pub id: Option<String>,
    pub from_glob: String,
    pub to_glob: String,
    #[serde(default)]
    pub severity: PolicySeverity,
    #[serde(default)]
    pub message: Option<String>,
}

/// Rule forbidding transitive symbol reachability from a file/symbol to `target_symbol`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForbidReachRule {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub from_glob: Option<String>,
    #[serde(default)]
    pub from_symbol: Option<String>,
    pub target_symbol: String,
    #[serde(default)]
    pub target_glob: Option<String>,
    #[serde(default)]
    pub max_depth: Option<usize>,
    #[serde(default)]
    pub severity: PolicySeverity,
    #[serde(default)]
    pub message: Option<String>,
}

/// Rule capping direct importer count (fan-in) on files matching `glob`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MaxFanInRule {
    #[serde(default)]
    pub id: Option<String>,
    pub glob: String,
    pub limit: usize,
    #[serde(default)]
    pub severity: PolicySeverity,
    #[serde(default)]
    pub message: Option<String>,
}

/// A single evaluated policy violation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyViolation {
    pub rule_id: String,
    pub kind: PolicyRuleKind,
    pub severity: PolicySeverity,
    pub file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_symbol: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub depth: Option<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub path: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fan_in: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    pub message: String,
}

/// Summary of policy loading and evaluation for a lint run.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PolicyReport {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_path: Option<String>,
    pub rules_evaluated: usize,
    pub violations: Vec<PolicyViolation>,
}

impl PolicyReport {
    /// Count violations matching a given severity.
    pub fn count_severity(&self, severity: PolicySeverity) -> usize {
        self.violations
            .iter()
            .filter(|v| v.severity == severity)
            .count()
    }
}

/// Discover the policy file from `--policy` or `<root>/.loctree/policy.toml`.
pub fn discover_policy_path(
    roots: &[PathBuf],
    explicit: Option<&Path>,
) -> Result<Option<PathBuf>, String> {
    if let Some(path) = explicit {
        if !path.is_file() {
            return Err(format!("Policy file not found: {}", path.display()));
        }
        return Ok(Some(path.to_path_buf()));
    }

    let mut checked = HashSet::new();
    for root in roots {
        let candidate = root.join(DEFAULT_POLICY_REL_PATH);
        let key = candidate
            .canonicalize()
            .unwrap_or_else(|_| candidate.clone());
        if checked.insert(key) && candidate.is_file() {
            return Ok(Some(candidate));
        }
    }

    let cwd_candidate = PathBuf::from(DEFAULT_POLICY_REL_PATH);
    let cwd_key = cwd_candidate
        .canonicalize()
        .unwrap_or_else(|_| cwd_candidate.clone());
    if checked.insert(cwd_key) && cwd_candidate.is_file() {
        return Ok(Some(cwd_candidate));
    }

    Ok(None)
}

/// Load and validate a `.loctree/policy.toml` file from disk.
pub fn load_policy(path: &Path) -> Result<PolicyConfig, String> {
    let content = std::fs::read_to_string(path)
        .map_err(|err| format!("Failed to read policy file {}: {}", path.display(), err))?;
    parse_policy_toml(&content)
        .map_err(|err| format!("Invalid policy file {}: {}", path.display(), err))
}

/// Parse and validate policy TOML content.
pub fn parse_policy_toml(content: &str) -> Result<PolicyConfig, String> {
    let config: PolicyConfig =
        toml::from_str(content).map_err(|err| format!("TOML parse error: {err}"))?;
    validate_policy(&config)?;
    Ok(config)
}

fn validate_policy(config: &PolicyConfig) -> Result<(), String> {
    for (idx, rule) in config.forbid_import.iter().enumerate() {
        let label = rule_label(rule.id.as_deref(), "forbid_import", idx);
        compile_path_glob(&rule.from_glob, &format!("{label}.from_glob"))?;
        compile_path_glob(&rule.to_glob, &format!("{label}.to_glob"))?;
    }
    for (idx, rule) in config
        .forbid_reach
        .iter()
        .chain(config.forbid_call.iter())
        .enumerate()
    {
        let label = rule_label(rule.id.as_deref(), "forbid_reach", idx);
        if let Some(glob) = rule.from_glob.as_deref() {
            compile_path_glob(glob, &format!("{label}.from_glob"))?;
        }
        if let Some(glob) = rule.target_glob.as_deref() {
            compile_path_glob(glob, &format!("{label}.target_glob"))?;
        }
        if let Some(sym) = rule.from_symbol.as_deref() {
            compile_symbol_glob(sym, &format!("{label}.from_symbol"))?;
        }
        compile_symbol_glob(&rule.target_symbol, &format!("{label}.target_symbol"))?;
    }
    for (idx, rule) in config.max_fan_in.iter().enumerate() {
        let label = rule_label(rule.id.as_deref(), "max_fan_in", idx);
        compile_path_glob(&rule.glob, &format!("{label}.glob"))?;
    }
    Ok(())
}

/// Evaluate a validated [`PolicyConfig`] against a [`Snapshot`].
pub fn evaluate_policy(
    snapshot: &Snapshot,
    config: &PolicyConfig,
) -> Result<Vec<PolicyViolation>, String> {
    validate_policy(config)?;
    let mut violations = Vec::new();

    if !config.forbid_import.is_empty() {
        evaluate_forbid_import(snapshot, &config.forbid_import, &mut violations)?;
    }

    let reach_rules: Vec<(&ForbidReachRule, &str)> = config
        .forbid_reach
        .iter()
        .map(|r| (r, "forbid-reach"))
        .chain(config.forbid_call.iter().map(|r| (r, "forbid-call")))
        .collect();
    if !reach_rules.is_empty() {
        evaluate_forbid_reach(snapshot, &reach_rules, &mut violations)?;
    }

    if !config.max_fan_in.is_empty() {
        evaluate_max_fan_in(snapshot, &config.max_fan_in, &mut violations)?;
    }

    violations.sort_by(|a, b| {
        (
            a.severity,
            a.kind,
            &a.rule_id,
            &a.file,
            a.line,
            &a.target_file,
            &a.target_symbol,
            &a.path,
        )
            .cmp(&(
                b.severity,
                b.kind,
                &b.rule_id,
                &b.file,
                b.line,
                &b.target_file,
                &b.target_symbol,
                &b.path,
            ))
    });
    violations.dedup();
    Ok(violations)
}

fn rule_label(explicit: Option<&str>, kind: &str, idx: usize) -> String {
    match explicit.map(str::trim).filter(|s| !s.is_empty()) {
        Some(id) => id.to_string(),
        None => format!("policy/{kind}-{}", idx + 1),
    }
}

fn normalize_rel_path(path: &str) -> String {
    let mut normalized = path.replace('\\', "/");
    while let Some(stripped) = normalized.strip_prefix("./") {
        normalized = stripped.to_string();
    }
    normalized
}

fn compile_path_glob(pattern: &str, field: &str) -> Result<GlobMatcher, String> {
    let normalized = normalize_rel_path(pattern.trim());
    if normalized.is_empty() {
        return Err(format!("{field} cannot be empty"));
    }
    GlobBuilder::new(&normalized)
        .literal_separator(true)
        .build()
        .map(|g| g.compile_matcher())
        .map_err(|err| format!("invalid glob in {field} ('{pattern}'): {err}"))
}

fn compile_symbol_glob(pattern: &str, field: &str) -> Result<GlobMatcher, String> {
    let trimmed = pattern.trim();
    if trimmed.is_empty() {
        return Err(format!("{field} cannot be empty"));
    }
    GlobBuilder::new(trimmed)
        .literal_separator(false)
        .build()
        .map(|g| g.compile_matcher())
        .map_err(|err| format!("invalid symbol pattern in {field} ('{pattern}'): {err}"))
}

fn evaluate_forbid_import(
    snapshot: &Snapshot,
    rules: &[ForbidImportRule],
    out: &mut Vec<PolicyViolation>,
) -> Result<(), String> {
    // Collect explicit file-to-file import/re-export edges, preserving line numbers
    // when FileAnalysis provides them.
    let mut edge_lines: BTreeMap<(String, String), Option<usize>> = BTreeMap::new();
    for file in &snapshot.files {
        let from = normalize_rel_path(&snapshot.normalize_path(&file.path));
        for import in &file.imports {
            if import.is_mod_declaration {
                continue;
            }
            let Some(resolved) = import.resolved_path.as_deref() else {
                continue;
            };
            let to = normalize_rel_path(&snapshot.normalize_path(resolved));
            if from.is_empty() || to.is_empty() || from == to {
                continue;
            }
            edge_lines
                .entry((from.clone(), to))
                .and_modify(|existing| {
                    if existing.is_none() {
                        *existing = import.line;
                    }
                })
                .or_insert(import.line);
        }
        for reexport in &file.reexports {
            let Some(resolved) = reexport.resolved.as_deref() else {
                continue;
            };
            let to = normalize_rel_path(&snapshot.normalize_path(resolved));
            if from.is_empty() || to.is_empty() || from == to {
                continue;
            }
            edge_lines.entry((from.clone(), to)).or_insert(None);
        }
    }

    for edge in &snapshot.edges {
        if is_declaration_edge(&edge.label) || edge.is_implicit_symbol() {
            continue;
        }
        let from = normalize_rel_path(&snapshot.normalize_path(&edge.from));
        let to = normalize_rel_path(&snapshot.normalize_path(&edge.to));
        if from.is_empty() || to.is_empty() || from == to {
            continue;
        }
        edge_lines.entry((from, to)).or_insert(None);
    }

    for (idx, rule) in rules.iter().enumerate() {
        let rule_id = rule_label(rule.id.as_deref(), "forbid-import", idx);
        let from_matcher = compile_path_glob(&rule.from_glob, &format!("{rule_id}.from_glob"))?;
        let to_matcher = compile_path_glob(&rule.to_glob, &format!("{rule_id}.to_glob"))?;

        for ((from, to), line) in &edge_lines {
            if from_matcher.is_match(from) && to_matcher.is_match(to) {
                let message = rule.message.clone().unwrap_or_else(|| {
                    format!(
                        "Forbidden import edge: '{}' imports '{}' (rule '{}')",
                        from, to, rule_id
                    )
                });
                out.push(PolicyViolation {
                    rule_id: rule_id.clone(),
                    kind: PolicyRuleKind::ForbidImport,
                    severity: rule.severity,
                    file: from.clone(),
                    line: *line,
                    symbol: None,
                    target_file: Some(to.clone()),
                    target_symbol: None,
                    depth: Some(1),
                    path: vec![from.clone(), to.clone()],
                    fan_in: None,
                    limit: None,
                    message,
                });
            }
        }
    }
    Ok(())
}

fn evaluate_max_fan_in(
    snapshot: &Snapshot,
    rules: &[MaxFanInRule],
    out: &mut Vec<PolicyViolation>,
) -> Result<(), String> {
    let metrics = incoming_import_metrics(snapshot);
    let mut sorted_files: Vec<(&String, usize)> = metrics
        .iter()
        .map(|(file, metric)| (file, metric.importers_direct))
        .collect();
    sorted_files.sort_by(|a, b| a.0.cmp(b.0));

    for (idx, rule) in rules.iter().enumerate() {
        let rule_id = rule_label(rule.id.as_deref(), "max-fan-in", idx);
        let matcher = compile_path_glob(&rule.glob, &format!("{rule_id}.glob"))?;

        for (raw_file, fan_in) in &sorted_files {
            let file = normalize_rel_path(&snapshot.normalize_path(raw_file));
            if *fan_in > rule.limit && matcher.is_match(&file) {
                let message = rule.message.clone().unwrap_or_else(|| {
                    format!(
                        "File '{}' has fan-in {} exceeding limit {} (rule '{}')",
                        file, fan_in, rule.limit, rule_id
                    )
                });
                out.push(PolicyViolation {
                    rule_id: rule_id.clone(),
                    kind: PolicyRuleKind::MaxFanIn,
                    severity: rule.severity,
                    file,
                    line: None,
                    symbol: None,
                    target_file: None,
                    target_symbol: None,
                    depth: None,
                    path: Vec::new(),
                    fan_in: Some(*fan_in),
                    limit: Some(rule.limit),
                    message,
                });
            }
        }
    }
    Ok(())
}

// --- Unified language-agnostic forward symbol graph for `forbid_reach` -----

#[derive(Debug, Clone)]
struct GraphNode {
    file: String,
    symbol: String,
    qualified_name: Option<String>,
    line: Option<usize>,
}

impl GraphNode {
    fn display_label(&self) -> String {
        format!("{}::{}", self.file, self.symbol)
    }

    fn matches_symbol(&self, matcher: &GlobMatcher) -> bool {
        matcher.is_match(&self.symbol)
            || self
                .qualified_name
                .as_deref()
                .is_some_and(|qn| matcher.is_match(qn))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ForwardEdge {
    to: usize,
    /// `0` for syntactic containment (e.g. `struct ViewA` -> `var body`),
    /// `1` for call/reference/import/boundary hops.
    cost: usize,
}

#[derive(Debug, Clone)]
struct FileDef {
    node_idx: usize,
    name: String,
    display: String,
    line: Option<usize>,
    kind: String,
    exported: bool,
}

impl FileDef {
    fn is_enclosable(&self) -> bool {
        self.exported
            || matches!(
                self.kind.as_str(),
                "function"
                    | "fn"
                    | "method"
                    | "class"
                    | "struct"
                    | "enum"
                    | "trait"
                    | "impl"
                    | "interface"
                    | "def"
                    | "async_function"
                    | "module"
            )
    }
}

struct FileSymbolIndex<'a> {
    analysis: &'a FileAnalysis,
    module_node: usize,
    defs: Vec<FileDef>,
    usages: HashMap<String, Vec<usize>>,
    starts: Vec<(usize, usize)>,
    default_export: Option<String>,
}

impl<'a> FileSymbolIndex<'a> {
    fn enclosing_node(&self, line: usize) -> usize {
        let pos = self.starts.partition_point(|(start, _)| *start <= line);
        if pos == 0 {
            self.module_node
        } else {
            self.defs[self.starts[pos - 1].1].node_idx
        }
    }

    fn resolve_def_nodes(&self, bare: &str) -> Vec<usize> {
        let mut out = Vec::new();
        for def in &self.defs {
            if def.name == bare || def.display == bare {
                out.push(def.node_idx);
            }
        }
        out
    }
}

#[derive(Clone)]
struct ImportedBinding {
    original: String,
    local: String,
    is_default: bool,
}

fn push_import_binding(part: &str, out: &mut Vec<ImportedBinding>) {
    let part = part.trim().trim_matches(|c| c == '{' || c == '}').trim();
    if part.is_empty() || part == "self" {
        return;
    }
    let (original, local) = match part.split_once(" as ") {
        Some((orig, alias)) => (orig.trim(), alias.trim()),
        None => (part, part),
    };
    let original = original.rsplit("::").next().unwrap_or(original);
    if original.is_empty() || original == "self" {
        return;
    }
    out.push(ImportedBinding {
        original: original.to_string(),
        local: local.to_string(),
        is_default: false,
    });
}

fn extract_import_bindings(import: &ImportEntry) -> (Vec<ImportedBinding>, bool) {
    let mut bindings = Vec::new();
    let mut glob = false;
    for sym in &import.symbols {
        if sym.name == "*" {
            glob = true;
            continue;
        }
        bindings.push(ImportedBinding {
            original: sym.name.clone(),
            local: sym.alias.clone().unwrap_or_else(|| sym.name.clone()),
            is_default: sym.is_default,
        });
    }
    if bindings.is_empty() && !glob {
        let raw = if import.raw_path.is_empty() {
            import.source_raw.as_str()
        } else {
            import.raw_path.as_str()
        };
        let tail = raw.trim().trim_end_matches(';').trim();
        if tail.ends_with('*') {
            glob = true;
        } else if let Some(open) = tail.find('{') {
            for part in tail[open + 1..].split(',') {
                push_import_binding(part, &mut bindings);
            }
        } else {
            push_import_binding(tail, &mut bindings);
        }
    }
    (bindings, glob)
}

struct ReexportEdge {
    target_file: String,
    star: bool,
    pairs: Vec<(String, String)>,
}

struct ForwardGraph {
    nodes: Vec<GraphNode>,
    /// Forward adjacency list: `from -> Vec<ForwardEdge>`.
    adj: Vec<Vec<ForwardEdge>>,
    /// Reverse adjacency list: `to -> Vec<(from, cost)>`.
    rev: Vec<Vec<(usize, usize)>>,
    /// Nodes contained inside an outer syntactic container at cost 0.
    has_containment_children: Vec<bool>,
}

impl ForwardGraph {
    fn build(snapshot: &Snapshot) -> Self {
        let mut graph = Self {
            nodes: Vec::new(),
            adj: Vec::new(),
            rev: Vec::new(),
            has_containment_children: Vec::new(),
        };
        let mut node_by_key: HashMap<(String, String), usize> = HashMap::new();

        let ensure_node = |graph: &mut Self,
                           node_by_key: &mut HashMap<(String, String), usize>,
                           file: &str,
                           symbol: &str,
                           qualified_name: Option<String>,
                           line: Option<usize>|
         -> usize {
            let key = (file.to_string(), symbol.to_string());
            if let Some(&idx) = node_by_key.get(&key) {
                if graph.nodes[idx].qualified_name.is_none() && qualified_name.is_some() {
                    graph.nodes[idx].qualified_name = qualified_name;
                }
                if graph.nodes[idx].line.is_none() && line.is_some() {
                    graph.nodes[idx].line = line;
                }
                return idx;
            }
            let idx = graph.nodes.len();
            graph.nodes.push(GraphNode {
                file: file.to_string(),
                symbol: symbol.to_string(),
                qualified_name,
                line,
            });
            graph.adj.push(Vec::new());
            graph.rev.push(Vec::new());
            graph.has_containment_children.push(false);
            node_by_key.insert(key, idx);
            idx
        };

        // 1. Index all FileAnalysis definitions and usages.
        let mut file_indices: BTreeMap<String, FileSymbolIndex<'_>> = BTreeMap::new();
        let mut reexports_from: HashMap<String, Vec<ReexportEdge>> = HashMap::new();

        for file in &snapshot.files {
            let rel_path = normalize_rel_path(&snapshot.normalize_path(&file.path));
            let module_node = ensure_node(
                &mut graph,
                &mut node_by_key,
                &rel_path,
                MODULE_SCOPE_SYMBOL,
                None,
                None,
            );

            let mut defs = Vec::new();
            let mut seen_defs: HashSet<(String, Option<usize>)> = HashSet::new();

            for export in &file.exports {
                if !seen_defs.insert((export.name.clone(), export.line)) {
                    continue;
                }
                let display = display_name_for(file, &export.name, export.line);
                let node_idx = ensure_node(
                    &mut graph,
                    &mut node_by_key,
                    &rel_path,
                    &display,
                    (display != export.name).then(|| display.clone()),
                    export.line,
                );
                defs.push(FileDef {
                    node_idx,
                    name: export.name.clone(),
                    display,
                    line: export.line,
                    kind: export.kind.clone(),
                    exported: true,
                });
            }

            for local in &file.local_symbols {
                if local.kind == "import" || !seen_defs.insert((local.name.clone(), local.line)) {
                    continue;
                }
                let display = display_name_for(file, &local.name, local.line);
                let node_idx = ensure_node(
                    &mut graph,
                    &mut node_by_key,
                    &rel_path,
                    &display,
                    (display != local.name).then(|| display.clone()),
                    local.line,
                );
                defs.push(FileDef {
                    node_idx,
                    name: local.name.clone(),
                    display,
                    line: local.line,
                    kind: local.kind.clone(),
                    exported: local.is_exported,
                });
            }

            for method in &file.impl_methods {
                if !method.is_definition || !seen_defs.insert((method.name.clone(), method.line)) {
                    continue;
                }
                let display = format!("{}::{}", method.qualifier, method.name);
                let node_idx = ensure_node(
                    &mut graph,
                    &mut node_by_key,
                    &rel_path,
                    &display,
                    Some(display.clone()),
                    method.line,
                );
                defs.push(FileDef {
                    node_idx,
                    name: method.name.clone(),
                    display,
                    line: method.line,
                    kind: "method".to_string(),
                    exported: matches!(method.visibility, Visibility::Public),
                });
            }

            let mut usages: HashMap<String, Vec<usize>> = HashMap::new();
            for usage in &file.symbol_usages {
                usages
                    .entry(usage.name.clone())
                    .or_default()
                    .push(usage.line);
            }
            for lines in usages.values_mut() {
                lines.sort_unstable();
                lines.dedup();
            }

            let mut starts: Vec<(usize, usize)> = defs
                .iter()
                .enumerate()
                .filter_map(|(idx, def)| match def.line {
                    Some(line) if def.is_enclosable() => Some((line, idx)),
                    _ => None,
                })
                .collect();
            starts.sort_unstable();

            let default_export = file
                .exports
                .iter()
                .find(|exp| exp.export_type == "default")
                .map(|exp| exp.name.clone());

            for reexport in &file.reexports {
                let Some(resolved) = reexport.resolved.as_deref() else {
                    continue;
                };
                let target_file = normalize_rel_path(&snapshot.normalize_path(resolved));
                let (star, pairs) = match &reexport.kind {
                    ReexportKind::Star => (true, Vec::new()),
                    ReexportKind::Named(pairs) => (false, pairs.clone()),
                };
                reexports_from
                    .entry(rel_path.clone())
                    .or_default()
                    .push(ReexportEdge {
                        target_file,
                        star,
                        pairs,
                    });
            }

            file_indices.insert(
                rel_path,
                FileSymbolIndex {
                    analysis: file,
                    module_node,
                    defs,
                    usages,
                    starts,
                    default_export,
                },
            );
        }

        let mut edge_seen: HashSet<(usize, usize, usize)> = HashSet::new();
        let mut add_edge = |graph: &mut Self, from: usize, to: usize, cost: usize| {
            if from == to || !edge_seen.insert((from, to, cost)) {
                return;
            }
            graph.adj[from].push(ForwardEdge { to, cost });
            graph.rev[to].push((from, cost));
            if cost == 0 {
                graph.has_containment_children[from] = true;
            }
        };

        // 2. In-file symbol usages -> calls/references to same-file definitions.
        for file_index in file_indices.values() {
            for def in &file_index.defs {
                let Some(lines) = file_index.usages.get(&def.name) else {
                    continue;
                };
                for &line in lines {
                    if def.line == Some(line) {
                        continue;
                    }
                    let caller = file_index.enclosing_node(line);
                    add_edge(&mut graph, caller, def.node_idx, 1);
                }
            }
        }

        // 3. Cross-file import + usage edges (resolving re-export barrels).
        for (importer_path, importer_idx) in &file_indices {
            for import in &importer_idx.analysis.imports {
                if import.is_mod_declaration {
                    continue;
                }
                let Some(resolved) = import.resolved_path.as_deref() else {
                    continue;
                };
                let target_path = normalize_rel_path(&snapshot.normalize_path(resolved));
                if target_path == *importer_path {
                    continue;
                }
                let (bindings, glob) = extract_import_bindings(import);

                if !bindings.is_empty() {
                    for binding in &bindings {
                        let resolved_targets = resolve_symbol_through_reexports(
                            &target_path,
                            &binding.original,
                            binding.is_default,
                            &file_indices,
                            &reexports_from,
                        );
                        let mut matched_usage = false;
                        if let Some(lines) = importer_idx.usages.get(&binding.local) {
                            for &line in lines {
                                if import.line == Some(line) {
                                    continue;
                                }
                                matched_usage = true;
                                let caller = importer_idx.enclosing_node(line);
                                for &target_node in &resolved_targets {
                                    add_edge(&mut graph, caller, target_node, 1);
                                }
                            }
                        }
                        // Also check `Type::method()` usages when `Type` was imported.
                        if let Some(target_idx) = file_indices.get(&target_path) {
                            for method in &target_idx.analysis.impl_methods {
                                if method.is_definition
                                    && method.qualifier == binding.original
                                    && let Some(lines) = importer_idx.usages.get(&method.name)
                                {
                                    let display = format!("{}::{}", method.qualifier, method.name);
                                    let method_nodes = target_idx.resolve_def_nodes(&display);
                                    for &line in lines {
                                        if import.line == Some(line) {
                                            continue;
                                        }
                                        matched_usage = true;
                                        let caller = importer_idx.enclosing_node(line);
                                        for &mn in &method_nodes {
                                            add_edge(&mut graph, caller, mn, 1);
                                        }
                                    }
                                }
                            }
                        }
                        if !matched_usage {
                            for &target_node in &resolved_targets {
                                add_edge(&mut graph, importer_idx.module_node, target_node, 1);
                            }
                        }
                    }
                } else if glob {
                    // Glob / wildcard import: link any exported symbol from target (or re-export)
                    // whose name is used in the importer.
                    let candidates =
                        collect_reexported_defs(&target_path, &file_indices, &reexports_from);
                    for (sym_name, target_node) in candidates {
                        if let Some(lines) = importer_idx.usages.get(&sym_name) {
                            for &line in lines {
                                if import.line == Some(line) {
                                    continue;
                                }
                                let caller = importer_idx.enclosing_node(line);
                                add_edge(&mut graph, caller, target_node, 1);
                            }
                        }
                    }
                }
            }
        }

        // 4. SymbolGraph (Swift, Objective-C, C, C++, SCIP, IndexStore).
        if let Some(sym_graph) = snapshot.symbol_graph.as_ref() {
            let mut sym_id_to_node: HashMap<&SymbolId, usize> = HashMap::new();
            let mut nodes_by_file: HashMap<String, Vec<(&SymbolNode, usize)>> = HashMap::new();

            for sym_node in &sym_graph.symbols {
                let Some(raw_file) = sym_node.file.as_ref() else {
                    continue;
                };
                let rel = normalize_rel_path(&snapshot.normalize_path(&raw_file.to_string_lossy()));
                let line = sym_node.range.map(|r| r.start_line);
                // Avoid colliding `extension T` with `struct T` if they have separate SymbolIds:
                // keep distinct nodes when they are distinct declarations unless same file+name.
                let node_idx = ensure_node(
                    &mut graph,
                    &mut node_by_key,
                    &rel,
                    &sym_node.name,
                    sym_node.qualified_name.clone(),
                    line,
                );
                sym_id_to_node.insert(&sym_node.id, node_idx);
                nodes_by_file
                    .entry(rel)
                    .or_default()
                    .push((sym_node, node_idx));
            }

            // Syntactic containment edges inside the same file (cost 0):
            // e.g. `struct ViewA` -> `var body`, `class Foo` -> `func bar`.
            for file_nodes in nodes_by_file.values() {
                for (outer, outer_idx) in file_nodes {
                    let Some(outer_range) = outer.range else {
                        continue;
                    };
                    for (inner, inner_idx) in file_nodes {
                        if outer.id == inner.id || outer_idx == inner_idx {
                            continue;
                        }
                        let Some(inner_range) = inner.range else {
                            continue;
                        };
                        if range_contains(outer_range, inner_range) {
                            add_edge(&mut graph, *outer_idx, *inner_idx, 0);
                        }
                    }
                }
            }

            // Directed SymbolEdge relations.
            for edge in &sym_graph.edges {
                if !is_reach_symbol_edge(edge.kind) {
                    continue;
                }
                if let (Some(&from_idx), Some(&to_idx)) =
                    (sym_id_to_node.get(&edge.from), sym_id_to_node.get(&edge.to))
                {
                    add_edge(&mut graph, from_idx, to_idx, 1);
                }
            }

            // Same-file and resolved SymbolOccurrences (Call / Reference) -> innermost enclosing node.
            for occ in &sym_graph.occurrences {
                if !matches!(occ.role, OccurrenceRole::Call | OccurrenceRole::Reference) {
                    continue;
                }
                let Some(&target_idx) = sym_id_to_node.get(&occ.symbol_id) else {
                    continue;
                };
                let occ_file =
                    normalize_rel_path(&snapshot.normalize_path(&occ.file.to_string_lossy()));
                let Some(file_nodes) = nodes_by_file.get(&occ_file) else {
                    continue;
                };
                if let Some(enclosing_idx) =
                    innermost_enclosing_symbol(file_nodes, occ.range, target_idx)
                {
                    add_edge(&mut graph, enclosing_idx, target_idx, 1);
                }
            }
        }

        // 5. Cross-boundary edges (Tauri commands, dispatch edges, UniFFI, etc.).
        for edge in bridge_edges_from_snapshot(snapshot) {
            if edge.external_boundary {
                continue;
            }
            let from_file = normalize_rel_path(&snapshot.normalize_path(&edge.from_file));
            let to_file = normalize_rel_path(&snapshot.normalize_path(&edge.to_file));
            if from_file.is_empty() || to_file.is_empty() {
                continue;
            }
            let from_idx = if let Some(sym) = edge.from_symbol.as_deref() {
                ensure_node(
                    &mut graph,
                    &mut node_by_key,
                    &from_file,
                    sym,
                    None,
                    edge.from_line,
                )
            } else if let (Some(line), Some(f_idx)) = (edge.from_line, file_indices.get(&from_file))
            {
                f_idx.enclosing_node(line)
            } else {
                ensure_node(
                    &mut graph,
                    &mut node_by_key,
                    &from_file,
                    MODULE_SCOPE_SYMBOL,
                    None,
                    edge.from_line,
                )
            };
            let to_idx = ensure_node(
                &mut graph,
                &mut node_by_key,
                &to_file,
                &edge.to_symbol,
                None,
                None,
            );
            add_edge(&mut graph, from_idx, to_idx, 1);
        }

        graph
    }
}

fn display_name_for(analysis: &FileAnalysis, name: &str, line: Option<usize>) -> String {
    let hit = analysis
        .impl_methods
        .iter()
        .find(|m| m.is_definition && m.name == name && m.line.is_some() && m.line == line);
    match hit {
        Some(method) => format!("{}::{}", method.qualifier, name),
        None => name.to_string(),
    }
}

fn resolve_symbol_through_reexports(
    start_file: &str,
    symbol_name: &str,
    is_default: bool,
    file_indices: &BTreeMap<String, FileSymbolIndex<'_>>,
    reexports_from: &HashMap<String, Vec<ReexportEdge>>,
) -> Vec<usize> {
    let mut results = Vec::new();
    let mut queue = VecDeque::new();
    let mut visited = HashSet::new();

    let first_sym = if is_default {
        file_indices
            .get(start_file)
            .and_then(|idx| idx.default_export.as_deref())
            .unwrap_or(symbol_name)
            .to_string()
    } else {
        symbol_name.to_string()
    };
    queue.push_back((start_file.to_string(), first_sym, 0usize));

    while let Some((file, sym, depth)) = queue.pop_front() {
        if depth > 16 || !visited.insert((file.clone(), sym.clone())) {
            continue;
        }
        if let Some(idx) = file_indices.get(&file) {
            let direct = idx.resolve_def_nodes(&sym);
            if !direct.is_empty() {
                results.extend(direct);
                continue;
            }
        }
        if let Some(edges) = reexports_from.get(&file) {
            for edge in edges {
                if edge.star {
                    queue.push_back((edge.target_file.clone(), sym.clone(), depth + 1));
                } else {
                    for (original, exported) in &edge.pairs {
                        if exported == &sym {
                            queue.push_back((
                                edge.target_file.clone(),
                                original.clone(),
                                depth + 1,
                            ));
                        }
                    }
                }
            }
        }
    }

    results.sort_unstable();
    results.dedup();
    results
}

fn collect_reexported_defs(
    start_file: &str,
    file_indices: &BTreeMap<String, FileSymbolIndex<'_>>,
    reexports_from: &HashMap<String, Vec<ReexportEdge>>,
) -> Vec<(String, usize)> {
    let mut out = Vec::new();
    let mut queue = VecDeque::new();
    let mut visited = HashSet::new();
    queue.push_back((start_file.to_string(), 0usize));

    while let Some((file, depth)) = queue.pop_front() {
        if depth > 16 || !visited.insert(file.clone()) {
            continue;
        }
        if let Some(idx) = file_indices.get(&file) {
            for def in &idx.defs {
                if def.exported {
                    out.push((def.name.clone(), def.node_idx));
                }
            }
        }
        if let Some(edges) = reexports_from.get(&file) {
            for edge in edges {
                if edge.star {
                    queue.push_back((edge.target_file.clone(), depth + 1));
                } else if let Some(target_idx) = file_indices.get(&edge.target_file) {
                    for (original, exported) in &edge.pairs {
                        for node_idx in target_idx.resolve_def_nodes(original) {
                            out.push((exported.clone(), node_idx));
                        }
                    }
                }
            }
        }
    }
    out
}

fn range_contains(outer: TextRange, inner: TextRange) -> bool {
    if outer.start_byte > 0 || outer.end_byte > 0 || inner.start_byte > 0 || inner.end_byte > 0 {
        return outer.start_byte <= inner.start_byte && inner.end_byte <= outer.end_byte;
    }
    outer.start_line <= inner.start_line && inner.end_line <= outer.end_line
}

fn range_span(range: TextRange) -> usize {
    if range.end_byte > range.start_byte {
        range.end_byte - range.start_byte
    } else {
        range.end_line.saturating_sub(range.start_line)
    }
}

fn innermost_enclosing_symbol(
    file_nodes: &[(&SymbolNode, usize)],
    occ_range: TextRange,
    target_idx: usize,
) -> Option<usize> {
    file_nodes
        .iter()
        .filter(|(node, idx)| {
            *idx != target_idx
                && !node.kind.is_extension()
                && node.range.is_some_and(|r| range_contains(r, occ_range))
        })
        .min_by_key(|(node, _)| node.range.map_or(usize::MAX, range_span))
        .map(|(_, idx)| *idx)
}

fn is_reach_symbol_edge(kind: SymbolEdgeKind) -> bool {
    matches!(
        kind,
        SymbolEdgeKind::Calls
            | SymbolEdgeKind::References
            | SymbolEdgeKind::Overrides
            | SymbolEdgeKind::Conforms
            | SymbolEdgeKind::Implements
            | SymbolEdgeKind::Inherits
            | SymbolEdgeKind::Instantiates
            | SymbolEdgeKind::MacroExpands
            | SymbolEdgeKind::SelectorMessage
            | SymbolEdgeKind::NotificationObserve
            | SymbolEdgeKind::Bridges
    )
}

fn evaluate_forbid_reach(
    snapshot: &Snapshot,
    rules: &[(&ForbidReachRule, &str)],
    out: &mut Vec<PolicyViolation>,
) -> Result<(), String> {
    let graph = ForwardGraph::build(snapshot);
    let node_count = graph.nodes.len();

    for (idx, (rule, default_prefix)) in rules.iter().enumerate() {
        let rule_id = rule_label(rule.id.as_deref(), default_prefix, idx);
        let from_glob_pattern = rule.from_glob.as_deref().unwrap_or("**");
        let from_glob = compile_path_glob(from_glob_pattern, &format!("{rule_id}.from_glob"))?;
        let from_sym = rule
            .from_symbol
            .as_deref()
            .map(|s| compile_symbol_glob(s, &format!("{rule_id}.from_symbol")))
            .transpose()?;
        let target_sym =
            compile_symbol_glob(&rule.target_symbol, &format!("{rule_id}.target_symbol"))?;
        let target_glob = rule
            .target_glob
            .as_deref()
            .map(|g| compile_path_glob(g, &format!("{rule_id}.target_glob")))
            .transpose()?;

        let targets: Vec<usize> = (0..node_count)
            .filter(|&n| {
                let node = &graph.nodes[n];
                node.symbol != MODULE_SCOPE_SYMBOL
                    && node.matches_symbol(&target_sym)
                    && target_glob.as_ref().is_none_or(|g| g.is_match(&node.file))
            })
            .collect();

        if targets.is_empty() {
            continue;
        }

        // Reverse 0-1 BFS from all matching target nodes to compute shortest
        // hop distance and next-hop witness toward the nearest target.
        let mut dist: Vec<Option<usize>> = vec![None; node_count];
        let mut next_hop: Vec<Option<usize>> = vec![None; node_count];
        let mut queue: VecDeque<usize> = VecDeque::new();

        for &target in &targets {
            dist[target] = Some(0);
            queue.push_back(target);
        }

        while let Some(cur) = queue.pop_front() {
            let Some(cur_dist) = dist[cur] else {
                continue;
            };
            if rule.max_depth.is_some_and(|max| cur_dist > max) {
                continue;
            }
            for &(prev, cost) in &graph.rev[cur] {
                let next_dist = cur_dist + cost;
                if rule.max_depth.is_some_and(|max| next_dist > max) {
                    continue;
                }
                let should_update = match dist[prev] {
                    None => true,
                    Some(existing) => next_dist < existing,
                };
                if should_update {
                    dist[prev] = Some(next_dist);
                    next_hop[prev] = Some(cur);
                    if cost == 0 {
                        queue.push_front(prev);
                    } else {
                        queue.push_back(prev);
                    }
                }
            }
        }

        for src in 0..node_count {
            let Some(hops) = dist[src] else {
                continue;
            };
            // Defining the target symbol itself (0 hops) is not a reach violation.
            if hops == 0 {
                continue;
            }
            if rule.max_depth.is_some_and(|max| hops > max) {
                continue;
            }
            let src_node = &graph.nodes[src];
            if !from_glob.is_match(&src_node.file) {
                continue;
            }
            if let Some(sym_matcher) = &from_sym {
                if !src_node.matches_symbol(sym_matcher) {
                    continue;
                }
            } else if graph.has_containment_children[src] {
                // When no specific `from_symbol` was requested, skip outer container nodes
                // whose contained child in the same file owns the shorter/direct call hop.
                let child_owns_same_path = graph.adj[src].iter().any(|edge| {
                    edge.cost == 0
                        && dist[edge.to] == Some(hops)
                        && graph.nodes[edge.to].file == src_node.file
                });
                if child_owns_same_path {
                    continue;
                }
            }

            // Reconstruct witness path from `src` to `target`.
            let mut witness_nodes = vec![src];
            let mut cursor = src;
            let mut safety = 0usize;
            while let Some(next) = next_hop[cursor] {
                witness_nodes.push(next);
                cursor = next;
                safety += 1;
                if safety > node_count {
                    break;
                }
            }
            let target_idx = *witness_nodes.last().unwrap_or(&src);
            let target_node = &graph.nodes[target_idx];
            let witness_path: Vec<String> = witness_nodes
                .iter()
                .map(|&n| graph.nodes[n].display_label())
                .collect();

            let message = rule.message.clone().unwrap_or_else(|| {
                format!(
                    "'{}' reaches forbidden symbol '{}' in {} hop(s): {} (rule '{}')",
                    src_node.display_label(),
                    target_node.display_label(),
                    hops,
                    witness_path.join(" -> "),
                    rule_id
                )
            });

            out.push(PolicyViolation {
                rule_id: rule_id.clone(),
                kind: PolicyRuleKind::ForbidReach,
                severity: rule.severity,
                file: src_node.file.clone(),
                line: src_node.line,
                symbol: Some(src_node.symbol.clone()),
                target_file: Some(target_node.file.clone()),
                target_symbol: Some(target_node.symbol.clone()),
                depth: Some(hops),
                path: witness_path,
                fan_in: None,
                limit: None,
                message,
            });
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::{GraphEdge, Snapshot};
    use crate::symbols::{
        Confidence, LanguageId, SymbolEdge, SymbolEdgeKind, SymbolGraph, SymbolId, SymbolKind,
        SymbolNode, SymbolProvenance,
    };
    use crate::types::{ExportSymbol, ImportEntry, ImportKind, ImportResolutionKind, ImportSymbol};
    use std::path::PathBuf;

    fn make_file(path: &str) -> FileAnalysis {
        FileAnalysis::new(path.to_string())
    }

    fn make_import(resolved: &str, line: usize, symbols: Vec<ImportSymbol>) -> ImportEntry {
        ImportEntry {
            line: Some(line),
            source: resolved.to_string(),
            source_raw: resolved.to_string(),
            kind: ImportKind::Static,
            resolved_path: Some(resolved.to_string()),
            is_bare: false,
            symbols,
            resolution: ImportResolutionKind::Local,
            is_type_checking: false,
            is_lazy: false,
            is_crate_relative: false,
            is_super_relative: false,
            is_self_relative: false,
            is_mod_declaration: false,
            raw_path: String::new(),
        }
    }

    #[test]
    fn parses_policy_toml_with_forbid_call_alias_and_validates_globs() {
        let toml_str = r#"
[[forbid_import]]
id = "no-ui-to-db"
from_glob = "src/ui/**"
to_glob = "src/db/**"
severity = "error"
message = "UI cannot import DB"

[[forbid_call]]
from_glob = "src/views/**"
from_symbol = "ProfileView"
target_symbol = "blockingQuery"
max_depth = 4
severity = "warning"

[[max_fan_in]]
glob = "src/**"
limit = 10
severity = "info"
"#;
        let cfg = parse_policy_toml(toml_str).expect("valid policy TOML");
        assert_eq!(cfg.rule_count(), 3);
        assert_eq!(cfg.forbid_import[0].severity, PolicySeverity::Error);
        assert_eq!(cfg.forbid_call[0].severity, PolicySeverity::Warning);
        assert_eq!(cfg.max_fan_in[0].severity, PolicySeverity::Info);

        let bad_glob = r#"
[[forbid_import]]
from_glob = "[unclosed"
to_glob = "src/db/**"
"#;
        assert!(parse_policy_toml(bad_glob).is_err());

        let unknown_key = r#"
[[forbid_import]]
from_globs = "src/**"
to_glob = "src/db/**"
"#;
        assert!(parse_policy_toml(unknown_key).is_err());
    }

    #[test]
    fn evaluate_forbid_import_and_max_fan_in() {
        let mut ui = make_file("src/ui/Card.ts");
        ui.imports
            .push(make_import("src/db/client.ts", 3, Vec::new()));
        let db = make_file("src/db/client.ts");
        let shared = make_file("src/core/shared.ts");

        let mut snap = Snapshot::new(vec![".".to_string()]);
        snap.files = vec![ui, db, shared];
        snap.edges = vec![
            GraphEdge {
                from: "src/ui/Card.ts".to_string(),
                to: "src/db/client.ts".to_string(),
                label: "import".to_string(),
            },
            GraphEdge {
                from: "src/a.ts".to_string(),
                to: "src/core/shared.ts".to_string(),
                label: "import".to_string(),
            },
            GraphEdge {
                from: "src/b.ts".to_string(),
                to: "src/core/shared.ts".to_string(),
                label: "import".to_string(),
            },
            GraphEdge {
                from: "src/c.ts".to_string(),
                to: "src/core/shared.ts".to_string(),
                label: "implicit_symbol".to_string(),
            },
        ];

        let cfg = parse_policy_toml(
            r#"
[[forbid_import]]
from_glob = "src/ui/**"
to_glob = "src/db/**"

[[max_fan_in]]
glob = "src/core/**"
limit = 1
severity = "warning"
"#,
        )
        .expect("policy");

        let violations = evaluate_policy(&snap, &cfg).expect("evaluate");
        assert_eq!(violations.len(), 2, "got: {violations:#?}");

        let import_v = violations
            .iter()
            .find(|v| v.kind == PolicyRuleKind::ForbidImport)
            .expect("forbid_import violation");
        assert_eq!(import_v.file, "src/ui/Card.ts");
        assert_eq!(import_v.target_file.as_deref(), Some("src/db/client.ts"));
        assert_eq!(import_v.line, Some(3));
        assert_eq!(import_v.severity, PolicySeverity::Error);

        let fan_v = violations
            .iter()
            .find(|v| v.kind == PolicyRuleKind::MaxFanIn)
            .expect("max_fan_in violation");
        assert_eq!(fan_v.file, "src/core/shared.ts");
        // implicit_symbol edge must NOT inflate fan-in
        assert_eq!(fan_v.fan_in, Some(2));
        assert_eq!(fan_v.limit, Some(1));
        assert_eq!(fan_v.severity, PolicySeverity::Warning);
    }

    #[test]
    fn evaluate_forbid_reach_cross_file_js_and_swift_containment() {
        // Cross-file FileAnalysis chain:
        // src/views/ViewA.ts::ViewA -> src/helpers/helper.ts::renderHelper -> src/db/store.ts::blockingQuery
        let mut view = make_file("src/views/ViewA.ts");
        view.exports.push(ExportSymbol::new(
            "ViewA".to_string(),
            "function",
            "named",
            Some(3),
        ));
        view.imports.push(make_import(
            "src/helpers/helper.ts",
            1,
            vec![ImportSymbol {
                name: "renderHelper".to_string(),
                alias: None,
                is_default: false,
            }],
        ));
        view.symbol_usages.push(crate::types::SymbolUsage {
            name: "renderHelper".to_string(),
            line: 4,
            context: String::new(),
        });

        let mut helper = make_file("src/helpers/helper.ts");
        helper.exports.push(ExportSymbol::new(
            "renderHelper".to_string(),
            "function",
            "named",
            Some(3),
        ));
        helper.imports.push(make_import(
            "src/db/store.ts",
            1,
            vec![ImportSymbol {
                name: "blockingQuery".to_string(),
                alias: None,
                is_default: false,
            }],
        ));
        helper.symbol_usages.push(crate::types::SymbolUsage {
            name: "blockingQuery".to_string(),
            line: 4,
            context: String::new(),
        });

        let mut store = make_file("src/db/store.ts");
        store.exports.push(ExportSymbol::new(
            "blockingQuery".to_string(),
            "function",
            "named",
            Some(1),
        ));

        let mut snap = Snapshot::new(vec![".".to_string()]);
        snap.files = vec![view, helper, store];

        // Also include Swift SymbolGraph containment:
        // Sources/App/SwiftView.swift::SwiftView (struct containing `body`)
        //   -> Sources/App/SwiftHelper.swift::swiftHelper
        //   -> Sources/App/SwiftStore.swift::blockingQuery
        let mut sg = SymbolGraph::new();
        let id_struct =
            SymbolId::from_parts("Sources/App/SwiftView.swift", "struct", "SwiftView", 1);
        let id_body = SymbolId::from_parts("Sources/App/SwiftView.swift", "property", "body", 2);
        let id_s_helper =
            SymbolId::from_parts("Sources/App/SwiftHelper.swift", "func", "swiftHelper", 3);
        let id_s_target =
            SymbolId::from_parts("Sources/App/SwiftStore.swift", "func", "blockingQuery", 4);

        sg.symbols.extend([
            SymbolNode {
                id: id_struct.clone(),
                language: LanguageId::Swift,
                kind: SymbolKind::Struct,
                name: "SwiftView".to_string(),
                qualified_name: None,
                module: None,
                usr: None,
                file: Some(PathBuf::from("Sources/App/SwiftView.swift")),
                range: Some(TextRange {
                    start_byte: 0,
                    end_byte: 200,
                    start_line: 1,
                    start_col: 1,
                    end_line: 10,
                    end_col: 1,
                }),
                signature: None,
                visibility: None,
                provenance: SymbolProvenance::TreeSitter,
            },
            SymbolNode {
                id: id_body.clone(),
                language: LanguageId::Swift,
                kind: SymbolKind::Property,
                name: "body".to_string(),
                qualified_name: Some("SwiftView.body".to_string()),
                module: None,
                usr: None,
                file: Some(PathBuf::from("Sources/App/SwiftView.swift")),
                range: Some(TextRange {
                    start_byte: 20,
                    end_byte: 180,
                    start_line: 2,
                    start_col: 5,
                    end_line: 9,
                    end_col: 5,
                }),
                signature: None,
                visibility: None,
                provenance: SymbolProvenance::TreeSitter,
            },
            SymbolNode {
                id: id_s_helper.clone(),
                language: LanguageId::Swift,
                kind: SymbolKind::Func,
                name: "swiftHelper".to_string(),
                qualified_name: None,
                module: None,
                usr: None,
                file: Some(PathBuf::from("Sources/App/SwiftHelper.swift")),
                range: Some(TextRange {
                    start_byte: 0,
                    end_byte: 80,
                    start_line: 1,
                    start_col: 1,
                    end_line: 5,
                    end_col: 1,
                }),
                signature: None,
                visibility: None,
                provenance: SymbolProvenance::TreeSitter,
            },
            SymbolNode {
                id: id_s_target.clone(),
                language: LanguageId::Swift,
                kind: SymbolKind::Func,
                name: "blockingQuery".to_string(),
                qualified_name: None,
                module: None,
                usr: None,
                file: Some(PathBuf::from("Sources/App/SwiftStore.swift")),
                range: Some(TextRange {
                    start_byte: 0,
                    end_byte: 50,
                    start_line: 1,
                    start_col: 1,
                    end_line: 3,
                    end_col: 1,
                }),
                signature: None,
                visibility: None,
                provenance: SymbolProvenance::TreeSitter,
            },
        ]);
        sg.edges.extend([
            SymbolEdge {
                from: id_body,
                to: id_s_helper.clone(),
                kind: SymbolEdgeKind::Calls,
                confidence: Confidence::Heuristic,
                provenance: SymbolProvenance::TreeSitter,
            },
            SymbolEdge {
                from: id_s_helper,
                to: id_s_target,
                kind: SymbolEdgeKind::Calls,
                confidence: Confidence::Heuristic,
                provenance: SymbolProvenance::TreeSitter,
            },
        ]);
        snap.symbol_graph = Some(sg);

        let cfg = parse_policy_toml(
            r#"
[[forbid_reach]]
id = "no-ts-view-blocking"
from_glob = "src/views/**"
from_symbol = "ViewA"
target_symbol = "blockingQuery"
max_depth = 2

[[forbid_reach]]
id = "no-swift-view-blocking"
from_glob = "Sources/**"
from_symbol = "SwiftView"
target_symbol = "blockingQuery"
max_depth = 2
"#,
        )
        .expect("policy");

        let violations = evaluate_policy(&snap, &cfg).expect("evaluate");
        assert_eq!(violations.len(), 2, "got: {violations:#?}");

        let ts_v = violations
            .iter()
            .find(|v| v.rule_id == "no-ts-view-blocking")
            .expect("TS reach");
        assert_eq!(ts_v.depth, Some(2));
        assert_eq!(
            ts_v.path,
            vec![
                "src/views/ViewA.ts::ViewA",
                "src/helpers/helper.ts::renderHelper",
                "src/db/store.ts::blockingQuery",
            ]
        );

        let swift_v = violations
            .iter()
            .find(|v| v.rule_id == "no-swift-view-blocking")
            .expect("Swift reach");
        assert_eq!(swift_v.depth, Some(2));
        assert_eq!(
            swift_v.path,
            vec![
                "Sources/App/SwiftView.swift::SwiftView",
                "Sources/App/SwiftView.swift::body",
                "Sources/App/SwiftHelper.swift::swiftHelper",
                "Sources/App/SwiftStore.swift::blockingQuery",
            ]
        );

        // `max_depth = 1` should NOT match 2-hop chains
        let shallow_cfg = parse_policy_toml(
            r#"
[[forbid_reach]]
from_glob = "src/views/**"
from_symbol = "ViewA"
target_symbol = "blockingQuery"
max_depth = 1
"#,
        )
        .expect("shallow policy");
        let shallow_v = evaluate_policy(&snap, &shallow_cfg).expect("evaluate shallow");
        assert!(
            shallow_v.is_empty(),
            "1-hop limit must not match 2-hop path"
        );
    }
}
