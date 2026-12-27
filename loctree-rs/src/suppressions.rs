//! Suppression system for false positives in loctree analysis.
//!
//! Allows users to mark findings as "reviewed and OK" so they don't
//! appear in subsequent runs.
//!
//! Suppressions are stored in `.loctree/suppressions.toml`.

use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::Path;

/// Type of finding that can be suppressed
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SuppressionType {
    /// Exact twin (same symbol exported from multiple files)
    Twins,
    /// Dead parrot (export with 0 imports)
    DeadParrot,
    /// Dead export (unused export)
    DeadExport,
    /// Circular import
    Circular,
}

impl std::fmt::Display for SuppressionType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SuppressionType::Twins => write!(f, "twins"),
            SuppressionType::DeadParrot => write!(f, "dead_parrot"),
            SuppressionType::DeadExport => write!(f, "dead_export"),
            SuppressionType::Circular => write!(f, "circular"),
        }
    }
}

impl std::str::FromStr for SuppressionType {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "twins" | "twin" => Ok(SuppressionType::Twins),
            "dead_parrot" | "dead-parrot" | "parrot" => Ok(SuppressionType::DeadParrot),
            "dead_export" | "dead-export" | "dead" => Ok(SuppressionType::DeadExport),
            "circular" | "cycle" => Ok(SuppressionType::Circular),
            _ => Err(format!("Unknown suppression type: {}", s)),
        }
    }
}

/// A single suppression entry
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Suppression {
    /// Type of finding
    #[serde(rename = "type")]
    pub suppression_type: SuppressionType,
    /// Symbol name to suppress
    pub symbol: String,
    /// Optional: specific file path (if not set, suppresses all locations)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// Reason for suppression (for documentation)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// When this suppression was added
    pub added: String,
}

/// Collection of all suppressions
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Suppressions {
    #[serde(default, rename = "suppress")]
    pub items: Vec<Suppression>,
}

impl Suppressions {
    /// Load suppressions from `.loctree/suppressions.toml`
    pub fn load(root: &Path) -> Self {
        let path = crate::snapshot::project_config_dir(root).join("suppressions.toml");
        Self::load_from_path(&path)
    }

    /// Load from a specific path
    pub fn load_from_path(path: &Path) -> Self {
        match Self::try_load_from_path(path) {
            Ok(value) => value,
            Err(error) => {
                eprintln!("[loctree][warn] {error}");
                Self::default()
            }
        }
    }

    /// Strict loading for management: never overwrite invalid user rules.
    pub fn try_load(root: &Path) -> Result<Self, String> {
        Self::try_load_from_path(
            &crate::snapshot::project_config_dir(root).join("suppressions.toml"),
        )
    }

    fn try_load_from_path(path: &Path) -> Result<Self, String> {
        let content = match crate::fs_utils::read_source_file(path) {
            Ok(content) => content,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => return Err(format!("Cannot read {}: {error}", path.display())),
        };
        let value: Self = crate::config::parse_toml(&content)
            .map_err(|error| format!("Cannot parse {}: {error}", path.display()))?;
        for rule in &value.items {
            validate_rule(&rule.suppression_type, &rule.symbol, rule.file.as_deref())
                .map_err(|error| format!("Invalid suppression in {}: {error}", path.display()))?;
        }
        Ok(value)
    }

    /// Save suppressions to `.loctree/suppressions.toml`
    pub fn save(&self, root: &Path) -> std::io::Result<()> {
        let dir = crate::snapshot::project_config_dir(root);
        std::fs::create_dir_all(&dir)?;

        let path = dir.join("suppressions.toml");
        let content = toml::to_string_pretty(self).map_err(std::io::Error::other)?;

        // Add header comment
        let with_header = format!(
            "# Loctree suppressions - findings marked as reviewed/OK\n\
             # Edit manually or use: loct suppress <type> <symbol>\n\
             # Clear all: loct suppress --clear\n\n{}",
            content
        );

        std::fs::write(&path, with_header)?;
        eprintln!("[loctree] Saved suppressions to {}", path.display());
        Ok(())
    }

    /// Add a new suppression
    pub fn add(
        &mut self,
        suppression_type: SuppressionType,
        symbol: String,
        file: Option<String>,
        reason: Option<String>,
    ) {
        // Check if already exists
        if self.is_suppressed(&suppression_type, &symbol, file.as_deref()) {
            return;
        }

        self.items.push(Suppression {
            suppression_type,
            symbol,
            file,
            reason,
            added: Utc::now().format("%Y-%m-%d").to_string(),
        });
    }

    /// Remove a suppression
    pub fn remove(&mut self, suppression_type: &SuppressionType, symbol: &str) -> bool {
        let before = self.items.len();
        self.items
            .retain(|s| !(&s.suppression_type == suppression_type && s.symbol == symbol));
        self.items.len() < before
    }

    /// Clear all suppressions
    pub fn clear(&mut self) {
        self.items.clear();
    }

    /// Check if a finding is suppressed
    pub fn is_suppressed(
        &self,
        suppression_type: &SuppressionType,
        symbol: &str,
        file: Option<&str>,
    ) -> bool {
        self.items.iter().any(|s| {
            if &s.suppression_type != suppression_type || s.symbol != symbol {
                return false;
            }
            // If suppression has no file, it matches all files
            // If suppression has a file, it must match
            match (&s.file, file) {
                (None, _) => true,              // Suppress all locations
                (Some(sf), Some(f)) => sf == f, // Must match specific file
                (Some(_), None) => false,       // Suppression is file-specific but no file given
            }
        })
    }

    /// Get all suppressed symbols for a type
    pub fn suppressed_symbols(&self, suppression_type: &SuppressionType) -> HashSet<String> {
        self.items
            .iter()
            .filter(|s| &s.suppression_type == suppression_type)
            .map(|s| s.symbol.clone())
            .collect()
    }

    /// Count suppressions by type
    pub fn count_by_type(&self, suppression_type: &SuppressionType) -> usize {
        self.items
            .iter()
            .filter(|s| &s.suppression_type == suppression_type)
            .count()
    }

    /// Check if empty
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Total count
    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// Return suppressions present in `self` that were not in `base` (by `(type, symbol, file)`).
    pub fn diff_against(&self, base: &Suppressions) -> Vec<Suppression> {
        let base_keys: HashSet<(&SuppressionType, &str, Option<&str>)> = base
            .items
            .iter()
            .map(|s| (&s.suppression_type, s.symbol.as_str(), s.file.as_deref()))
            .collect();
        self.items
            .iter()
            .filter(|s| {
                !base_keys.contains(&(&s.suppression_type, s.symbol.as_str(), s.file.as_deref()))
            })
            .cloned()
            .collect()
    }

    /// Count `(prod, test)` suppression entries based on their file path.
    pub fn prod_vs_test_counts(&self) -> (usize, usize) {
        let mut prod = 0usize;
        let mut test = 0usize;
        for item in &self.items {
            if item.is_test_scope() {
                test += 1;
            } else {
                prod += 1;
            }
        }
        (prod, test)
    }

    /// Return all suppressions missing a non-empty justification `reason`.
    pub fn missing_reason_items(&self) -> Vec<&Suppression> {
        self.items
            .iter()
            .filter(|item| item.is_missing_reason())
            .collect()
    }
}

impl Suppression {
    /// True when no justification `reason` was recorded.
    pub fn is_missing_reason(&self) -> bool {
        self.reason
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .is_empty()
    }

    /// True when the suppression targets a test file.
    pub fn is_test_scope(&self) -> bool {
        self.file
            .as_deref()
            .is_some_and(crate::analyzer::classify::is_test_file)
    }
}

/// Stable cycle identity: sorted unique member paths, joined by ` -> `.
/// This identifies the observed component, not an edge-deletion certificate.
pub fn cycle_identity(nodes: &[String]) -> String {
    let mut nodes = nodes.to_vec();
    nodes.sort();
    nodes.dedup();
    nodes.join(" -> ")
}

pub fn validate_rule(
    kind: &SuppressionType,
    symbol: &str,
    file: Option<&str>,
) -> Result<(), String> {
    if symbol.trim().is_empty() || symbol.trim() != symbol || symbol.contains(['\n', '\r']) {
        return Err(
            "suppression symbol must be non-empty, without surrounding whitespace or newlines"
                .into(),
        );
    }
    if let Some(file) = file {
        normalize_location(file)
            .ok_or("suppression file must be a non-empty path without parent traversal")?;
    }
    if *kind == SuppressionType::Circular {
        let nodes: Vec<String> = symbol.split(" -> ").map(str::to_string).collect();
        if nodes.len() < 2
            || nodes
                .iter()
                .any(|node| normalize_location(node).as_deref() != Some(node.as_str()))
            || cycle_identity(&nodes) != symbol
        {
            return Err("circular suppression requires the exact cycle identity: sorted unique member paths joined by ' -> ' (example: 'a.ts -> b.ts')".into());
        }
        if let Some(file) = file
            && !nodes.contains(&normalize_location(file).expect("validated location"))
        {
            return Err("circular --file must be an exact member of the cycle identity".into());
        }
    }
    Ok(())
}

fn normalize_location(file: &str) -> Option<String> {
    if file.trim().is_empty() || file.contains(['\n', '\r', '\0']) {
        return None;
    }
    let replaced = file.replace('\\', "/");
    let path = Path::new(&replaced);
    path.file_name()?;
    if path
        .components()
        .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        return None;
    }
    let value = path
        .components()
        .filter(|part| !matches!(part, std::path::Component::CurDir))
        .collect::<std::path::PathBuf>()
        .to_string_lossy()
        .replace('\\', "/");
    if value.is_empty() { None } else { Some(value) }
}

/// One query-view owner for reviewed findings. It loads only explicit project
/// owners; relative multi-root locations remain ambiguous and unfiltered.
/// Raw snapshot files, graph edges, source addresses and navigation are immutable.
#[derive(Default)]
pub struct ReviewedView {
    owners: Vec<(std::path::PathBuf, std::path::PathBuf, Suppressions)>,
    allow_relative: bool,
}

impl ReviewedView {
    pub fn for_root(root: &Path) -> Self {
        Self::for_roots([root.to_path_buf()], true)
    }

    pub fn for_snapshot(snapshot: &crate::snapshot::Snapshot) -> Self {
        Self::for_roots(
            snapshot
                .metadata
                .roots
                .iter()
                .map(std::path::PathBuf::from)
                .filter(|root| root.is_absolute()),
            snapshot.metadata.roots.len() == 1,
        )
    }

    pub(crate) fn for_roots(
        roots: impl IntoIterator<Item = std::path::PathBuf>,
        allow_relative: bool,
    ) -> Self {
        Self {
            owners: roots
                .into_iter()
                .filter_map(|root| {
                    let root = std::path::absolute(root).ok()?;
                    let suppressions = Suppressions::load(&root);
                    // Keep a declared owner reserved even when its directory is
                    // unavailable; a parent rule must not borrow its findings.
                    let canonical = root.canonicalize().unwrap_or_else(|_| root.clone());
                    Some((root, canonical, suppressions))
                })
                .collect(),
            allow_relative,
        }
    }

    fn relative_location(root: &Path, file: &str) -> Option<String> {
        let normalized = normalize_location(file)?;
        let path = Path::new(&normalized);
        if path.is_absolute() {
            // Canonicalize the owner prefix (e.g. macOS /var alias), never the
            // source file itself: a display path must not authorize source I/O.
            let absolute = std::path::absolute(path).ok()?;
            let relative = absolute
                .strip_prefix(root)
                .ok()
                .map(Path::to_path_buf)
                .or_else(|| {
                    absolute
                        .strip_prefix(root.canonicalize().ok()?)
                        .ok()
                        .map(Path::to_path_buf)
                })?;
            normalize_location(&relative.to_string_lossy())
        } else {
            Some(normalized)
        }
    }

    fn owner(&self, file: &str) -> Option<(&Path, &Suppressions)> {
        let owner = crate::analyzer::twins::explicit_source_owner(
            self.owners
                .iter()
                .map(|(declared, canonical, _)| (declared.as_path(), canonical.as_path())),
            self.allow_relative,
            file,
        )?;
        self.owners
            .iter()
            .find(|(_, canonical, _)| canonical == owner)
            .map(|(declared, _, rules)| (declared.as_path(), rules))
    }

    pub fn is_suppressed(&self, kind: &SuppressionType, symbol: &str, file: &str) -> bool {
        let Some((root, rules)) = self.owner(file) else {
            return false;
        };
        let Some(file) = Self::relative_location(root, file) else {
            return false;
        };
        rules.items.iter().any(|rule| {
            &rule.suppression_type == kind
                && rule.symbol == symbol
                && rule.file.as_deref().is_none_or(|path| {
                    Self::relative_location(root, path).as_deref() == Some(file.as_str())
                })
        })
    }

    pub fn dead_suppressed(&self, symbol: &str, file: &str) -> bool {
        self.is_suppressed(&SuppressionType::DeadExport, symbol, file)
            || self.is_suppressed(&SuppressionType::DeadParrot, symbol, file)
    }

    pub fn parrots(&self, parrots: &mut Vec<crate::analyzer::twins::SymbolEntry>) {
        parrots.retain(|item| !self.dead_suppressed(&item.name, &item.file_path));
    }

    pub fn ranked_duplicates(
        &self,
        groups: &mut Vec<crate::analyzer::report::RankedDup>,
        analyses: &[crate::types::FileAnalysis],
    ) {
        let mut reviewed = Vec::new();
        for group in groups.drain(..) {
            let files: Vec<String> = group
                .files
                .iter()
                .filter(|file| !self.is_suppressed(&SuppressionType::Twins, &group.name, file))
                .cloned()
                .collect();
            if files == group.files {
                reviewed.push(group);
            } else {
                // Reuse the ranking owner for every dependent field: score,
                // prod/dev counts, package/severity, canonical line, refactors.
                let index = [(group.name, files)].into_iter().collect();
                reviewed.extend(crate::analyzer::root_scan::rank_duplicates(
                    &index,
                    analyses,
                    &HashSet::new(),
                    &[],
                ));
            }
        }
        *groups = reviewed;
    }

    pub fn dead(&self, dead: &mut Vec<crate::analyzer::dead_parrots::DeadExport>) {
        dead.retain(|item| !self.dead_suppressed(&item.symbol, &item.file));
    }

    pub fn cycle_suppressed(&self, nodes: &[String]) -> bool {
        let Some((root, rules)) = nodes.first().and_then(|node| self.owner(node)) else {
            return false;
        };
        if nodes
            .iter()
            .any(|node| self.owner(node).is_none_or(|(owner, _)| owner != root))
        {
            return false;
        }
        let Some(relative) = nodes
            .iter()
            .map(|node| Self::relative_location(root, node))
            .collect::<Option<Vec<_>>>()
        else {
            return false;
        };
        let identity = cycle_identity(&relative);
        rules.items.iter().any(|rule| {
            rule.suppression_type == SuppressionType::Circular
                && rule.symbol == identity
                && rule.file.as_deref().is_none_or(|file| {
                    Self::relative_location(root, file).is_some_and(|file| relative.contains(&file))
                })
        })
    }

    /// Reuse the actual detector over a temporary export view, so class,
    /// signatures, canonical location and source evidence are recomputed from
    /// surviving locations. Never splice stale group metadata after filtering.
    pub fn twins(
        &self,
        files: &[crate::types::FileAnalysis],
        include_tests: bool,
        frameworks: Option<&[crate::analyzer::frameworks::Framework]>,
        sources: &mut crate::analyzer::twins::TwinSources,
    ) -> Vec<crate::analyzer::twins::ExactTwin> {
        let mut filtered;
        let files = if self.owners.iter().any(|(_, _, rules)| {
            rules
                .items
                .iter()
                .any(|rule| rule.suppression_type == SuppressionType::Twins)
        }) {
            filtered = files.to_vec();
            for file in &mut filtered {
                file.exports.retain(|export| {
                    !self.is_suppressed(&SuppressionType::Twins, &export.name, &file.path)
                });
            }
            filtered.as_slice()
        } else {
            files
        };
        crate::analyzer::twins::detect_exact_twins_with_sources(
            files,
            include_tests,
            frameworks,
            sources,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn reviewed_view_matches_exact_symbols_types_and_owned_locations() {
        let own = TempDir::new().expect("own project");
        let other = TempDir::new().expect("other project");
        let mut rules = Suppressions::default();
        rules.add(
            SuppressionType::Twins,
            "invoice".into(),
            Some("src/a.ts".into()),
            None,
        );
        rules.add(SuppressionType::DeadExport, "invoice".into(), None, None);
        rules.add(
            SuppressionType::Circular,
            "a.ts -> b.ts".into(),
            Some("a.ts".into()),
            None,
        );
        rules.save(own.path()).expect("rules");
        let view = ReviewedView::for_root(own.path());
        assert!(view.is_suppressed(&SuppressionType::Twins, "invoice", "./src/a.ts"));
        assert!(view.is_suppressed(
            &SuppressionType::Twins,
            "invoice",
            &own.path().join("src/a.ts").display().to_string()
        ));
        assert!(!view.is_suppressed(&SuppressionType::Twins, "invoice_extra", "src/a.ts"));
        assert!(!view.is_suppressed(&SuppressionType::Twins, "invoice", "src/ba.ts"));
        assert!(!view.is_suppressed(&SuppressionType::Twins, "invoice", "src/b.ts"));
        assert!(!view.is_suppressed(
            &SuppressionType::Twins,
            "invoice",
            &other.path().join("src/a.ts").display().to_string()
        ));
        assert!(!ReviewedView::for_root(other.path()).dead_suppressed("invoice", "src/a.ts"));
        assert!(view.dead_suppressed("invoice", "src/b.ts"));
        assert!(!view.dead_suppressed("invoice_extra", "src/b.ts"));
        assert!(view.cycle_suppressed(&["b.ts".into(), "a.ts".into()]));
        assert!(!view.cycle_suppressed(&["a.ts".into(), "b.ts".into(), "c.ts".into()]));
        assert!(!view.cycle_suppressed(&["a.ts".into(), "c.ts".into()]));
        let multiroot = ReviewedView::for_roots(
            [own.path().to_path_buf(), other.path().to_path_buf()],
            false,
        );
        assert!(!multiroot.dead_suppressed("invoice", "src/a.ts"));
        assert!(multiroot.dead_suppressed(
            "invoice",
            &own.path().join("src/a.ts").display().to_string()
        ));
    }

    #[test]
    fn nested_explicit_projects_use_only_the_most_specific_owner() {
        let parent = TempDir::new().expect("parent project");
        let child = parent.path().join("child");
        std::fs::create_dir(&child).expect("child project");
        let parent_file = parent.path().join("src/a.ts").display().to_string();
        let child_file = child.join("src/a.ts").display().to_string();
        let child_peer = child.join("src/b.ts").display().to_string();
        let mut parent_rules = Suppressions::default();
        for kind in [SuppressionType::Twins, SuppressionType::DeadExport] {
            parent_rules.add(kind, "invoice".into(), None, None);
        }
        parent_rules.add(
            SuppressionType::Circular,
            "child/src/a.ts -> child/src/b.ts".into(),
            None,
            None,
        );
        parent_rules.save(parent.path()).expect("parent rules");
        // A nested directory still belongs to its sole declared project.
        let single = ReviewedView::for_root(parent.path());
        assert!(single.dead_suppressed("invoice", &child_file));
        assert!(single.cycle_suppressed(&[child_file.clone(), child_peer.clone()]));
        for roots in [
            vec![parent.path().to_path_buf(), child.clone()],
            vec![child.clone(), parent.path().to_path_buf()],
        ] {
            let view = ReviewedView::for_roots(roots.clone(), false);
            assert!(view.dead_suppressed("invoice", &parent_file));
            assert!(view.is_suppressed(&SuppressionType::Twins, "invoice", &parent_file));
            assert!(
                !view.dead_suppressed("invoice", &child_file),
                "parent global rule leaked into explicit child"
            );
            assert!(!view.is_suppressed(&SuppressionType::Twins, "invoice", &child_file));
            assert!(!view.cycle_suppressed(&[child_file.clone(), child_peer.clone()]));
            let mut child_rules = Suppressions::default();
            child_rules.add(
                SuppressionType::DeadExport,
                "invoice".into(),
                Some("src/a.ts".into()),
                None,
            );
            child_rules.add(
                SuppressionType::Twins,
                "invoice".into(),
                Some("src/a.ts".into()),
                None,
            );
            child_rules.add(
                SuppressionType::Circular,
                "src/a.ts -> src/b.ts".into(),
                None,
                None,
            );
            child_rules.save(&child).expect("child rules");
            let reviewed = ReviewedView::for_roots(roots, false);
            assert!(reviewed.dead_suppressed("invoice", &child_file));
            assert!(reviewed.is_suppressed(&SuppressionType::Twins, "invoice", &child_file));
            assert!(!reviewed.dead_suppressed("invoice", &child_peer));
            assert!(reviewed.cycle_suppressed(&[child_file.clone(), child_peer.clone()]));
            Suppressions::default()
                .save(&child)
                .expect("clear child rules");
        }
    }

    #[test]
    fn malformed_rules_are_errors_and_do_not_become_global_rules() {
        let root = TempDir::new().expect("project");
        for text in [
            "[[suppress]]\ntype='twins'\nsymbol=''\nadded='today'\n",
            "[[suppress]]\ntype='twins'\nsymbol='invoice'\nfiles='src/a.ts'\nadded='today'\n",
            "[[suppress]]\ntype='circular'\nsymbol='invoice'\nadded='today'\n",
            "[[suppress]]\ntype='unknown'\nsymbol='invoice'\nadded='today'\n",
        ] {
            std::fs::create_dir_all(root.path().join(".loctree")).expect("config");
            let path = root.path().join(".loctree/suppressions.toml");
            std::fs::write(&path, text).expect("invalid fixture");
            assert!(Suppressions::try_load(root.path()).is_err());
            assert_eq!(std::fs::read_to_string(&path).expect("preserved"), text);
        }
        assert!(validate_rule(&SuppressionType::Circular, "a.ts -> b.ts", Some("x.ts")).is_err());
        assert!(validate_rule(&SuppressionType::Twins, "invoice", Some("../a.ts")).is_err());
    }

    #[test]
    fn test_suppression_type_parsing() {
        assert_eq!(
            "twins".parse::<SuppressionType>().unwrap(),
            SuppressionType::Twins
        );
        assert_eq!(
            "dead_parrot".parse::<SuppressionType>().unwrap(),
            SuppressionType::DeadParrot
        );
        assert_eq!(
            "dead-export".parse::<SuppressionType>().unwrap(),
            SuppressionType::DeadExport
        );
    }

    #[test]
    fn test_add_and_check_suppression() {
        let mut suppressions = Suppressions::default();

        suppressions.add(
            SuppressionType::Twins,
            "Message".to_string(),
            None,
            Some("FE/BE mirror".to_string()),
        );

        assert!(suppressions.is_suppressed(&SuppressionType::Twins, "Message", None));
        assert!(suppressions.is_suppressed(
            &SuppressionType::Twins,
            "Message",
            Some("src/types.ts")
        ));
        assert!(!suppressions.is_suppressed(&SuppressionType::Twins, "Other", None));
        assert!(!suppressions.is_suppressed(&SuppressionType::DeadParrot, "Message", None));
    }

    #[test]
    fn test_file_specific_suppression() {
        let mut suppressions = Suppressions::default();

        suppressions.add(
            SuppressionType::DeadParrot,
            "unusedFunc".to_string(),
            Some("src/utils.ts".to_string()),
            None,
        );

        // Should match specific file
        assert!(suppressions.is_suppressed(
            &SuppressionType::DeadParrot,
            "unusedFunc",
            Some("src/utils.ts")
        ));
        // Should NOT match other file
        assert!(!suppressions.is_suppressed(
            &SuppressionType::DeadParrot,
            "unusedFunc",
            Some("src/other.ts")
        ));
    }

    #[test]
    fn test_save_and_load() {
        let tmp = TempDir::new().unwrap();
        let mut suppressions = Suppressions::default();

        suppressions.add(
            SuppressionType::Twins,
            "Message".to_string(),
            None,
            Some("OK".to_string()),
        );

        suppressions.save(tmp.path()).unwrap();

        let loaded = Suppressions::load(tmp.path());
        assert_eq!(loaded.items.len(), 1);
        assert_eq!(loaded.items[0].symbol, "Message");
    }

    #[test]
    fn test_remove_suppression() {
        let mut suppressions = Suppressions::default();

        suppressions.add(SuppressionType::Twins, "A".to_string(), None, None);
        suppressions.add(SuppressionType::Twins, "B".to_string(), None, None);

        assert!(suppressions.remove(&SuppressionType::Twins, "A"));
        assert_eq!(suppressions.items.len(), 1);
        assert_eq!(suppressions.items[0].symbol, "B");
    }
}
