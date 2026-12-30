//! Project temporal path identities relative to one admitted scan root.
//! This is a typed projection, never a replacement across serialized JSON or source text.
use crate::semantic::ReachReason;
use crate::snapshot::Snapshot;
use crate::symbols::SymbolGraph;
use std::path::{Component, Path, PathBuf};

struct ExportPaths {
    root: PathBuf,
    canonical_root: PathBuf,
    destination: Option<PathBuf>,
    validate_ancestry: bool,
}

/// Private, absolute coordinates for immutable cache payloads. Never substitute
/// this token in source text: only the typed path visitor below may rebind it.
#[cfg(not(windows))]
pub(crate) const SNAPSHOT_STORE_ROOT: &str = "/__loctree_snapshot_root__";
#[cfg(windows)]
pub(crate) const SNAPSHOT_STORE_ROOT: &str = r"C:\__loctree_snapshot_root__";

impl ExportPaths {
    fn relative(&self, value: &Path) -> Option<PathBuf> {
        if !value.is_absolute() {
            return None;
        }
        let relative = value
            .strip_prefix(&self.root)
            .or_else(|_| value.strip_prefix(&self.canonical_root))
            .ok()?;
        if relative
            .components()
            .any(|part| matches!(part, Component::ParentDir))
        {
            return None;
        }
        // Verify the existing ancestry while the export is alive. This admits
        // missing owned targets too, but never a symlink escaping the export.
        let candidate = self.canonical_root.join(relative);
        let mut ancestor = candidate.as_path();
        if self.validate_ancestry {
            loop {
                match ancestor.symlink_metadata() {
                    Ok(_) => {
                        if !ancestor
                            .canonicalize()
                            .ok()?
                            .starts_with(&self.canonical_root)
                        {
                            return None;
                        }
                        break;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        ancestor = ancestor.parent()?;
                    }
                    Err(_) => return None,
                }
            }
        }
        Some(if relative.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            relative.to_path_buf()
        })
    }

    fn path(&self, value: &mut PathBuf) {
        if let Some(relative) = self.relative(value) {
            *value = self.project(relative);
        }
    }

    fn project(&self, relative: PathBuf) -> PathBuf {
        match &self.destination {
            Some(root) if relative == Path::new(".") => root.clone(),
            Some(root) => root.join(relative),
            None => relative,
        }
    }

    fn text(&self, value: &mut String) {
        if let Some(relative) = self.relative(Path::new(value)) {
            *value = self.project(relative).to_string_lossy().into_owned();
        }
    }

    fn optional(&self, value: &mut Option<String>) {
        if let Some(value) = value {
            self.text(value);
        }
    }

    fn texts(&self, values: &mut [String]) {
        for value in values {
            self.text(value);
        }
    }

    fn symbol(&self, value: &mut String) {
        if let Some((file, suffix)) = value.split_once("::")
            && let Some(relative) = self.relative(Path::new(file))
        {
            *value = format!("{}::{suffix}", self.project(relative).display());
        }
    }

    fn symbols(&self, graph: &mut SymbolGraph) {
        if let Some(replay) = &mut graph.syntax_replay {
            for file in &mut replay.projection_files {
                self.path(file);
            }
            for (_, occurrence) in &mut replay.dropped {
                self.symbol(&mut occurrence.symbol_id.0);
                self.path(&mut occurrence.file);
            }
        }
        for node in &mut graph.symbols {
            self.symbol(&mut node.id.0);
            if let Some(file) = &mut node.file {
                self.path(file);
            }
        }
        for occurrence in &mut graph.occurrences {
            self.symbol(&mut occurrence.symbol_id.0);
            self.path(&mut occurrence.file);
        }
        for edge in &mut graph.edges {
            self.symbol(&mut edge.from.0);
            self.symbol(&mut edge.to.0);
        }
        for projection in &mut graph.file_projection {
            self.path(&mut projection.file);
            for id in projection
                .defined
                .iter_mut()
                .chain(&mut projection.referenced)
            {
                self.symbol(&mut id.0);
            }
        }
    }
}

pub(crate) fn normalize_owned_paths(snapshot: &mut Snapshot, export: &Path) -> std::io::Result<()> {
    let paths = ExportPaths {
        root: export.to_path_buf(),
        canonical_root: export.canonicalize()?,
        destination: None,
        validate_ancestry: true,
    };
    // metadata.roots retains the physical scan provenance. It is deliberately
    // not a working-checkout identity; structural fingerprints include that
    // provenance and are not a cross-export semantic equality assertion.
    project_typed_paths(snapshot, &paths);
    Ok(())
}

/// Move only absolute, owned path fields to another root. Relative paths stay
/// relative and source strings, labels and signatures are never rewritten.
///
/// A real source root is checked against symlink escapes while it exists. The
/// reserved store root is purely lexical, allowing a payload to be restored
/// after its originating checkout has disappeared.
pub(crate) fn rebind_snapshot_root(
    snapshot: &mut Snapshot,
    old: &Path,
    new: &Path,
) -> std::io::Result<()> {
    rebind_root(snapshot, old, new, old != Path::new(SNAPSHOT_STORE_ROOT))
}

/// Rebind a validated, immutable cache payload after the source checkout may
/// have disappeared. The caller must authenticate the payload and its root
/// binding before using this lexical projection. Absolute root boundaries and
/// traversal rejection still apply; no filesystem state is consulted.
pub(crate) fn rebind_cached_snapshot_root(
    snapshot: &mut Snapshot,
    old: &Path,
    new: &Path,
) -> std::io::Result<()> {
    rebind_root(snapshot, old, new, false)
}

fn rebind_root(
    snapshot: &mut Snapshot,
    old: &Path,
    new: &Path,
    validate_ancestry: bool,
) -> std::io::Result<()> {
    if !old.is_absolute()
        || !new.is_absolute()
        || old
            .components()
            .chain(new.components())
            .any(|part| matches!(part, Component::ParentDir))
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "snapshot roots must be absolute and cannot contain parent traversal",
        ));
    }
    let paths = ExportPaths {
        root: old.to_path_buf(),
        canonical_root: if validate_ancestry {
            old.canonicalize()?
        } else {
            old.to_path_buf()
        },
        destination: Some(new.to_path_buf()),
        validate_ancestry,
    };
    project_typed_paths(snapshot, &paths);
    paths.texts(&mut snapshot.metadata.roots);
    Ok(())
}

fn project_typed_paths(snapshot: &mut Snapshot, paths: &ExportPaths) {
    for file in &mut snapshot.files {
        paths.text(&mut file.path);
        for import in &mut file.imports {
            // `source` is normalized/resolved; source_raw and raw_path are
            // the authored specifiers and are deliberately never projected.
            paths.text(&mut import.source);
            paths.optional(&mut import.resolved_path);
        }
        for reexport in &mut file.reexports {
            if paths.destination.is_none() {
                paths.text(&mut reexport.source);
            }
            paths.optional(&mut reexport.resolved);
        }
        // Module specifiers belong to source. Moving a checkout does not
        // rewrite an authored absolute import to point into the new root.
        // Preserve the established temporal-normalization contract separately.
        if paths.destination.is_none() {
            paths.texts(&mut file.dynamic_imports);
        }
        for export in &mut file.exports {
            paths.symbol(&mut export.symbol_id.0);
        }
        for target in &mut file.cargo_targets {
            paths.path(&mut target.path);
            paths.path(&mut target.crate_root);
        }
        for casing in &mut file.command_payload_casing {
            paths.text(&mut casing.path);
        }
        if let Some(fragment) = &mut file.symbol_fragment {
            paths.symbols(fragment);
        }
    }
    for edge in &mut snapshot.edges {
        paths.text(&mut edge.from);
        paths.text(&mut edge.to);
    }
    for files in snapshot.export_index.values_mut() {
        paths.texts(files);
    }
    for bridge in &mut snapshot.command_bridges {
        for (file, _) in &mut bridge.frontend_calls {
            paths.text(file);
        }
        if let Some((file, _)) = &mut bridge.backend_handler {
            paths.text(file);
        }
    }
    for bridge in &mut snapshot.event_bridges {
        for (file, _, _) in &mut bridge.emits {
            paths.text(file);
        }
        for (file, _) in &mut bridge.listens {
            paths.text(file);
        }
    }
    for barrel in &mut snapshot.barrels {
        paths.text(&mut barrel.path);
        paths.text(&mut barrel.module_id);
        paths.texts(&mut barrel.targets);
    }
    if let Some(facts) = &mut snapshot.semantic_facts {
        facts.idiom_tags = std::mem::take(&mut facts.idiom_tags)
            .into_iter()
            .map(|(mut id, tags)| {
                paths.symbol(&mut id);
                (id, tags)
            })
            .collect();
        for set in [
            &mut facts.reachability.reached_symbols,
            &mut facts.reachability.unreached_symbols,
        ] {
            *set = std::mem::take(set)
                .into_iter()
                .map(|mut id| {
                    paths.symbol(&mut id);
                    id
                })
                .collect();
        }
        facts.reachability.reasons = std::mem::take(&mut facts.reachability.reasons)
            .into_iter()
            .map(|(mut id, mut reason)| {
                paths.symbol(&mut id);
                match &mut reason {
                    ReachReason::SourceInclude { from_file } => paths.text(from_file),
                    ReachReason::DispatchHandler { from_symbol, .. } => paths.symbol(from_symbol),
                    ReachReason::RecipeShellCall { recipe_owner } => paths.symbol(recipe_owner),
                    _ => {}
                }
                (id, reason)
            })
            .collect();
        for edge in &mut facts.dispatch_edges {
            paths.text(&mut edge.from_file);
            paths.optional(&mut edge.handler_file);
            paths.symbol(&mut edge.handler_symbol);
        }
        for contract in &mut facts.env_contracts {
            paths.texts(&mut contract.used_in_files);
            for occurrence in &mut contract.occurrences {
                paths.text(&mut occurrence.file);
            }
        }
    }
    if let Some(graph) = &mut snapshot.symbol_graph {
        paths.symbols(graph);
    }
    if let Some(config) = &mut snapshot.metadata.resolver_config {
        paths.optional(&mut config.ts_base_url);
        paths.texts(&mut config.py_roots);
        paths.texts(&mut config.rust_crate_roots);
        if paths.destination.is_none() {
            for values in config.ts_paths.values_mut() {
                paths.texts(values);
            }
        }
    }
    for manifest in &mut snapshot.metadata.manifest_summary {
        paths.text(&mut manifest.root);
        if paths.destination.is_none()
            && let Some(package) = &mut manifest.package_json
        {
            paths.optional(&mut package.main);
            paths.optional(&mut package.module);
            paths.optional(&mut package.types);
            paths.texts(&mut package.workspaces);
            for entry in package.exports.iter_mut().chain(&mut package.bin) {
                paths.text(&mut entry.path);
            }
        }
        if let Some(cargo) = &mut manifest.cargo_toml {
            paths.texts(&mut cargo.crate_roots);
            if paths.destination.is_none() {
                paths.texts(&mut cargo.workspace_members);
                paths.texts(&mut cargo.workspace_default_members);
                paths.optional(&mut cargo.lib_path);
                for bin in &mut cargo.bins {
                    paths.optional(&mut bin.path);
                }
            }
        }
        if paths.destination.is_none()
            && let Some(pyproject) = &mut manifest.pyproject_toml
        {
            for entry in &mut pyproject.script_entries {
                paths.text(&mut entry.path);
            }
        }
    }
    for entry in &mut snapshot.metadata.entrypoints {
        paths.text(&mut entry.path);
    }
    let drift = &mut snapshot.metadata.entrypoint_drift;
    for entry in drift
        .declared_missing
        .iter_mut()
        .chain(&mut drift.declared_without_marker)
        .chain(&mut drift.declared_unresolved)
    {
        paths.text(&mut entry.path);
    }
    for entry in &mut drift.code_only_entrypoints {
        paths.text(&mut entry.path);
    }
    if let Some(diagnostics) = &mut snapshot.scan_diagnostics {
        for bucket in &mut diagnostics.buckets {
            paths.texts(&mut bucket.sample);
        }
    }
}

/// Whether raw inputs can retain their meaning when facts move to another
/// checkout. Derived absolute file identities are safe to rebind; authored
/// absolute module/config paths require an independent scan at the new root.
pub(crate) fn snapshot_inputs_portable(snapshot: &Snapshot) -> bool {
    let sensitive = |value: &str| {
        let value = value.trim().trim_matches(['\'', '"', '`']);
        let bytes = value.as_bytes();
        let windows_absolute = bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && matches!(bytes[2], b'/' | b'\\');
        Path::new(value).is_absolute()
            || windows_absolute
            || value.starts_with("file://")
            || snapshot.metadata.roots.iter().any(|root| {
                let root = root.trim_end_matches(['/', '\\']);
                !root.is_empty()
                    && value.match_indices(root).any(|(offset, _)| {
                        value[offset + root.len()..]
                            .chars()
                            .next()
                            .is_none_or(|next| matches!(next, '/' | '\\' | ':' | '?' | '#'))
                    })
            })
    };
    if snapshot
        .cache_lease
        .link_inputs
        .as_deref()
        .is_none_or(|roots| roots.iter().any(|inputs| !inputs.is_portable()))
    {
        return false;
    }
    for file in &snapshot.files {
        if file
            .scan_reuse
            .as_ref()
            .is_some_and(|inputs| !inputs.parse.is_portable())
        {
            return false;
        }
        for import in &file.imports {
            if sensitive(&import.source_raw) || sensitive(&import.raw_path)
                // Older snapshots may not preserve raw provenance. A derived
                // absolute `source` is safe only with a known relative raw input.
                || (import.source_raw.is_empty() && sensitive(&import.source))
            {
                return false;
            }
        }
        if file.reexports.iter().any(|entry| sensitive(&entry.source))
            || file.dynamic_imports.iter().any(|entry| sensitive(entry))
        {
            return false;
        }
    }
    if let Some(config) = &snapshot.metadata.resolver_config
        && config
            .ts_paths
            .values()
            .flatten()
            .any(|path| sensitive(path))
    {
        return false;
    }
    for manifest in &snapshot.metadata.manifest_summary {
        if let Some(package) = &manifest.package_json
            && ([
                package.main.as_deref(),
                package.module.as_deref(),
                package.types.as_deref(),
            ]
            .into_iter()
            .flatten()
            .any(&sensitive)
                || package
                    .exports
                    .iter()
                    .chain(&package.bin)
                    .any(|entry| sensitive(&entry.path))
                || package.workspaces.iter().any(|path| sensitive(path)))
        {
            return false;
        }
        if let Some(cargo) = &manifest.cargo_toml
            && (cargo.lib_path.as_deref().is_some_and(sensitive)
                || cargo
                    .bins
                    .iter()
                    .filter_map(|bin| bin.path.as_deref())
                    .any(&sensitive)
                || cargo
                    .workspace_members
                    .iter()
                    .chain(&cargo.workspace_default_members)
                    .any(|path| sensitive(path)))
        {
            return false;
        }
        if let Some(pyproject) = &manifest.pyproject_toml
            && pyproject
                .script_entries
                .iter()
                .any(|entry| sensitive(&entry.path))
        {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::semantic::{ReachReason, SemanticFacts};
    use crate::snapshot::GraphEdge;
    use crate::types::{ExportSymbol, FileAnalysis, ImportEntry, ImportKind, StringLiteral};
    use std::collections::HashMap;

    #[test]
    fn checkout_rebinding_preserves_raw_absolute_source_module_specifiers() {
        let first = tempfile::tempdir().expect("source checkout");
        let second = tempfile::tempdir().expect("destination checkout");
        let old = first.path().canonicalize().expect("source root");
        let new = second.path().canonicalize().expect("destination root");
        let literal = old.join("dependency.ts").display().to_string();
        let resolved = new.join("dependency.ts").display().to_string();
        let mut original = Snapshot::new(vec![old.display().to_string()]);
        let mut file = FileAnalysis::new("entry.ts".into());
        let mut import = ImportEntry::new(literal.clone(), ImportKind::Static);
        import.resolved_path = Some(literal.clone());
        file.imports.push(import);
        file.reexports.push(crate::types::ReexportEntry {
            source: literal.clone(),
            kind: crate::types::ReexportKind::Star,
            resolved: Some(literal.clone()),
        });
        file.dynamic_imports.push(literal.clone());
        file.string_literals.push(StringLiteral {
            value: literal.clone(),
            line: 1,
        });
        original.files.push(file);
        for cached in [false, true] {
            let mut snapshot = original.clone();
            if cached {
                rebind_cached_snapshot_root(&mut snapshot, &old, &new).expect("cached rebind");
            } else {
                rebind_snapshot_root(&mut snapshot, &old, &new).expect("live rebind");
            }
            let file = &snapshot.files[0];
            assert_eq!(file.imports[0].source, resolved);
            assert_eq!(file.imports[0].source_raw, literal);
            assert_eq!(
                file.imports[0].resolved_path.as_deref(),
                Some(resolved.as_str())
            );
            assert_eq!(file.reexports[0].source, literal);
            assert_eq!(
                file.reexports[0].resolved.as_deref(),
                Some(resolved.as_str())
            );
            assert_eq!(file.dynamic_imports, vec![literal.clone()]);
            assert_eq!(file.string_literals[0].value, literal);
        }
    }

    #[test]
    fn checkout_rebinding_preserves_authored_config_paths_and_moves_derived_roots() {
        use crate::snapshot::{
            CargoBinSummary, CargoTomlSummary, ManifestEntry, ManifestSummary, PackageJsonSummary,
            PyProjectSummary, ResolverConfig,
        };
        let first = tempfile::tempdir().expect("source checkout");
        let second = tempfile::tempdir().expect("destination checkout");
        let old = first.path().canonicalize().expect("source root");
        let new = second.path().canonicalize().expect("destination root");
        let literal = old.join("dependency.ts").display().to_string();
        let old_root = old.display().to_string();
        let new_root = new.display().to_string();
        let mut original = Snapshot::new(vec![old_root.clone()]);
        original.metadata.resolver_config = Some(ResolverConfig {
            ts_paths: HashMap::from([("@dep".into(), vec![literal.clone()])]),
            ts_base_url: Some(old_root.clone()),
            py_roots: vec![old_root.clone()],
            rust_crate_roots: vec![old_root.clone()],
        });
        original.metadata.manifest_summary.push(ManifestSummary {
            root: old_root.clone(),
            package_json: Some(PackageJsonSummary {
                main: Some(literal.clone()),
                module: Some(literal.clone()),
                types: Some(literal.clone()),
                exports: vec![ManifestEntry {
                    key: ".".into(),
                    path: literal.clone(),
                }],
                bin: vec![ManifestEntry {
                    key: "cli".into(),
                    path: literal.clone(),
                }],
                workspaces: vec![literal.clone()],
                ..Default::default()
            }),
            cargo_toml: Some(CargoTomlSummary {
                lib_path: Some(literal.clone()),
                bins: vec![CargoBinSummary {
                    name: "cli".into(),
                    path: Some(literal.clone()),
                }],
                workspace_members: vec![literal.clone()],
                workspace_default_members: vec![literal.clone()],
                crate_roots: vec![old_root.clone()],
                ..Default::default()
            }),
            pyproject_toml: Some(PyProjectSummary {
                script_entries: vec![ManifestEntry {
                    key: "cli".into(),
                    path: literal.clone(),
                }],
                ..Default::default()
            }),
        });
        assert!(!snapshot_inputs_portable(&original));
        for cached in [false, true] {
            let mut snapshot = original.clone();
            if cached {
                rebind_cached_snapshot_root(&mut snapshot, &old, &new).expect("cached rebind");
            } else {
                rebind_snapshot_root(&mut snapshot, &old, &new).expect("live rebind");
            }
            let config = snapshot
                .metadata
                .resolver_config
                .as_ref()
                .expect("resolver config");
            assert_eq!(config.ts_paths["@dep"], vec![literal.clone()]);
            assert_eq!(config.ts_base_url.as_deref(), Some(new_root.as_str()));
            assert_eq!(config.py_roots, vec![new_root.clone()]);
            assert_eq!(config.rust_crate_roots, vec![new_root.clone()]);
            let manifest = &snapshot.metadata.manifest_summary[0];
            assert_eq!(manifest.root, new_root);
            let package = manifest.package_json.as_ref().expect("package");
            assert_eq!(package.main.as_deref(), Some(literal.as_str()));
            assert_eq!(package.module.as_deref(), Some(literal.as_str()));
            assert_eq!(package.types.as_deref(), Some(literal.as_str()));
            assert_eq!(package.exports[0].path, literal);
            assert_eq!(package.bin[0].path, literal);
            assert_eq!(package.workspaces, vec![literal.clone()]);
            let cargo = manifest.cargo_toml.as_ref().expect("cargo");
            assert_eq!(cargo.lib_path.as_deref(), Some(literal.as_str()));
            assert_eq!(cargo.bins[0].path.as_deref(), Some(literal.as_str()));
            assert_eq!(cargo.workspace_members, vec![literal.clone()]);
            assert_eq!(cargo.workspace_default_members, vec![literal.clone()]);
            assert_eq!(cargo.crate_roots, vec![new_root.clone()]);
            assert_eq!(
                manifest
                    .pyproject_toml
                    .as_ref()
                    .expect("pyproject")
                    .script_entries[0]
                    .path,
                literal
            );
            assert!(!snapshot_inputs_portable(&snapshot));
        }
    }

    #[test]
    fn portability_distinguishes_raw_inputs_from_derived_absolute_identities() {
        let dir = tempfile::tempdir().expect("checkout");
        let root = dir.path().canonicalize().expect("root");
        let root_text = root.display().to_string();
        let absolute = root.join("dependency.ts").display().to_string();
        let mut snapshot = Snapshot::new(vec![root_text.clone()]);
        let mut file = FileAnalysis::new(absolute.clone());
        let mut import = ImportEntry::new("./dependency.ts".into(), ImportKind::Static);
        import.source = absolute.clone();
        import.resolved_path = Some(absolute.clone());
        file.imports.push(import);
        snapshot.files.push(file);
        snapshot.metadata.resolver_config = Some(crate::snapshot::ResolverConfig {
            ts_paths: HashMap::from([("@dep".into(), vec!["./dependency.ts".into()])]),
            ts_base_url: Some(root_text.clone()),
            py_roots: vec![root_text.clone()],
            rust_crate_roots: vec![root_text],
        });
        assert!(
            snapshot_inputs_portable(&snapshot),
            "derived absolute roots do not make raw relative inputs nonportable"
        );
        let mut legacy = snapshot.clone();
        legacy.files[0].imports[0].source_raw.clear();
        assert!(
            !snapshot_inputs_portable(&legacy),
            "unknown raw provenance cannot certify absolute normalized imports"
        );
        let mut embedded = snapshot.clone();
        embedded.files[0].imports[0].source_raw = format!("loader!file://{absolute}");
        assert!(
            !snapshot_inputs_portable(&embedded),
            "root-sensitive URI inputs require their original checkout"
        );
        snapshot.files[0].imports[0].raw_path = r"C:\checkout\dependency.rs".into();
        assert!(
            !snapshot_inputs_portable(&snapshot),
            "raw Windows absolute paths remain nonportable on every host"
        );
    }

    #[test]
    fn cache_coordinates_roundtrip_absolute_paths_without_rewriting_source() {
        let dir = tempfile::tempdir().expect("checkout");
        let root = dir.path().canonicalize().expect("canonical checkout");
        let absolute = root.join("src/lib.rs").display().to_string();
        let mut snapshot = Snapshot::new(vec![root.display().to_string()]);
        let mut file = FileAnalysis::new("Cargo.toml".into());
        file.cargo_targets.push(crate::types::CargoTarget {
            name: "example".into(),
            kind: crate::types::TargetKind::Lib,
            path: PathBuf::from(&absolute),
            crate_root: root.clone(),
        });
        let mut import = ImportEntry::new(absolute.clone(), ImportKind::Static);
        import.resolved_path = Some(absolute.clone());
        file.imports.push(import);
        file.string_literals.push(StringLiteral {
            value: absolute.clone(),
            line: 1,
        });
        file.string_literals.push(StringLiteral {
            value: SNAPSHOT_STORE_ROOT.into(),
            line: 2,
        });
        snapshot.files.push(file);
        snapshot.files.push(FileAnalysis::new("src/lib.rs".into()));
        snapshot
            .metadata
            .manifest_summary
            .push(crate::snapshot::ManifestSummary {
                root: root.display().to_string(),
                cargo_toml: Some(crate::snapshot::CargoTomlSummary {
                    crate_roots: vec![root.display().to_string()],
                    lib_path: Some(absolute.clone()),
                    ..Default::default()
                }),
                ..Default::default()
            });
        snapshot.metadata.resolver_config = Some(crate::snapshot::ResolverConfig {
            ts_paths: Default::default(),
            ts_base_url: None,
            py_roots: vec![],
            rust_crate_roots: vec![root.display().to_string()],
        });
        let original = serde_json::to_value(&snapshot).expect("serialize original");
        rebind_snapshot_root(&mut snapshot, &root, Path::new(SNAPSHOT_STORE_ROOT)).expect("store");
        assert_eq!(snapshot.files[0].path, "Cargo.toml");
        assert_eq!(snapshot.files[1].path, "src/lib.rs");
        assert_eq!(
            snapshot.files[0].cargo_targets[0].path,
            Path::new(SNAPSHOT_STORE_ROOT).join("src/lib.rs")
        );
        assert_eq!(snapshot.files[0].imports[0].source_raw, absolute);
        assert_eq!(snapshot.files[0].string_literals[0].value, absolute);
        assert_eq!(
            snapshot.files[0].string_literals[1].value,
            SNAPSHOT_STORE_ROOT
        );
        rebind_snapshot_root(&mut snapshot, Path::new(SNAPSHOT_STORE_ROOT), &root)
            .expect("restore");
        assert_eq!(
            serde_json::to_value(&snapshot).expect("serialize restored"),
            original
        );
    }

    #[test]
    fn cache_coordinates_share_typed_facts_across_checkouts() {
        let first = tempfile::tempdir().expect("first checkout");
        let second = tempfile::tempdir().expect("second checkout");
        let first_root = first.path().canonicalize().expect("first root");
        let second_root = second.path().canonicalize().expect("second root");
        let mut snapshot = Snapshot::new(vec![first_root.display().to_string()]);
        let absolute = first_root.join("entry.ts").display().to_string();
        let mut file = FileAnalysis::new(absolute.clone());
        file.exports.push(
            ExportSymbol::new("value".into(), "const", "named", Some(1)).with_symbol_id(&absolute),
        );
        snapshot.files.push(file);
        let mut other = snapshot.clone();
        rebind_snapshot_root(&mut other, &first_root, &second_root).expect("rebind checkout");
        rebind_snapshot_root(&mut snapshot, &first_root, Path::new(SNAPSHOT_STORE_ROOT))
            .expect("first store");
        rebind_snapshot_root(&mut other, &second_root, Path::new(SNAPSHOT_STORE_ROOT))
            .expect("second store");
        assert_eq!(
            serde_json::to_value(&snapshot).expect("first json"),
            serde_json::to_value(&other).expect("second json")
        );
    }

    #[test]
    fn cache_rebinding_rejects_traversal_and_keeps_external_paths() {
        let dir = tempfile::tempdir().expect("checkout");
        let root = dir.path().canonicalize().expect("root");
        let mut snapshot = Snapshot::new(vec![root.display().to_string()]);
        snapshot.files.push(FileAnalysis::new(format!(
            "{}-other/entry.ts",
            root.display()
        )));
        snapshot.files.push(FileAnalysis::new(
            root.join("../entry.ts").display().to_string(),
        ));
        let original = serde_json::to_value(&snapshot).expect("original json");
        rebind_snapshot_root(&mut snapshot, &root, Path::new(SNAPSHOT_STORE_ROOT)).expect("store");
        assert_eq!(
            snapshot.files[0].path,
            original["files"][0]["path"].as_str().expect("file path")
        );
        assert_eq!(
            snapshot.files[1].path,
            original["files"][1]["path"].as_str().expect("file path")
        );
        let before = serde_json::to_value(&snapshot).expect("before invalid bind");
        assert!(
            rebind_snapshot_root(
                &mut snapshot,
                Path::new(SNAPSHOT_STORE_ROOT),
                &root.join("../escape")
            )
            .is_err()
        );
        assert_eq!(
            serde_json::to_value(&snapshot).expect("after invalid bind"),
            before
        );
    }

    #[test]
    fn validated_cache_rebinds_after_original_checkout_disappears() {
        let source = tempfile::tempdir().expect("source checkout");
        let destination = tempfile::tempdir().expect("destination checkout");
        let old = source.path().canonicalize().expect("source root");
        let new = destination.path().canonicalize().expect("destination root");
        let mut snapshot = Snapshot::new(vec![old.display().to_string()]);
        snapshot.files.push(FileAnalysis::new(
            old.join("entry.ts").display().to_string(),
        ));
        snapshot.files.push(FileAnalysis::new("relative.ts".into()));
        snapshot.files.push(FileAnalysis::new(format!(
            "{}-external/file.ts",
            old.display()
        )));
        drop(source);
        let original = serde_json::to_value(&snapshot).expect("original");
        assert!(rebind_snapshot_root(&mut snapshot, &old, &new).is_err());
        assert_eq!(
            serde_json::to_value(&snapshot).expect("unchanged"),
            original
        );
        rebind_cached_snapshot_root(&mut snapshot, &old, &new).expect("authenticated cache rebind");
        assert_eq!(snapshot.metadata.roots, vec![new.display().to_string()]);
        assert_eq!(
            snapshot.files[0].path,
            new.join("entry.ts").display().to_string()
        );
        assert_eq!(snapshot.files[1].path, "relative.ts");
        assert_eq!(
            snapshot.files[2].path,
            format!("{}-external/file.ts", old.display())
        );
    }

    #[test]
    fn typed_paths_and_symbol_ids_detach_without_rewriting_source() {
        let dir = tempfile::tempdir().expect("export");
        std::fs::write(dir.path().join("entry.ts"), "export const value = 1;").expect("file");
        let absolute = dir.path().join("entry.ts").to_string_lossy().into_owned();
        let canonical = dir
            .path()
            .canonicalize()
            .expect("canonical export")
            .join("entry.ts")
            .to_string_lossy()
            .into_owned();
        let mut snapshot = Snapshot::new(vec![dir.path().display().to_string()]);
        let mut file = FileAnalysis::new(absolute.clone());
        file.exports.push(
            ExportSymbol::new("value".into(), "const", "named", Some(1)).with_symbol_id(&absolute),
        );
        let raw_source = canonical.clone();
        let mut import = ImportEntry::new(canonical.clone(), ImportKind::Static);
        import.resolved_path = Some(canonical.clone());
        file.imports.push(import);
        file.string_literals.push(StringLiteral {
            value: absolute.clone(),
            line: 1,
        });
        snapshot.files.push(file);
        snapshot.files.push(FileAnalysis::new("relative.ts".into()));
        snapshot.edges.push(GraphEdge {
            from: absolute.clone(),
            to: canonical,
            label: absolute.clone(),
        });
        snapshot
            .export_index
            .insert("value".into(), vec![absolute.clone()]);
        let mut facts = SemanticFacts::default();
        let id = format!("{absolute}::value");
        facts.reachability.reached_symbols.insert(id.clone());
        facts.reachability.reasons.insert(
            id,
            ReachReason::SourceInclude {
                from_file: absolute.clone(),
            },
        );
        snapshot.semantic_facts = Some(facts);
        let mut graph = SymbolGraph::default();
        graph
            .file_projection
            .push(crate::symbols::FileSymbolSummary {
                file: PathBuf::from(&absolute),
                defined: vec![crate::symbols::SymbolId::from_parts(
                    &absolute, "var", "value", 7,
                )],
                referenced: vec![crate::symbols::SymbolId::from(
                    "/external/file::var::external::7",
                )],
            });
        snapshot.symbol_graph = Some(graph);
        normalize_owned_paths(&mut snapshot, dir.path()).expect("detach");
        assert_eq!(snapshot.files[0].path, "entry.ts");
        assert_eq!(snapshot.files[1].path, "relative.ts");
        assert_eq!(
            snapshot.files[0].exports[0].symbol_id.as_str(),
            "entry.ts::value"
        );
        assert_eq!(snapshot.files[0].imports[0].source, "entry.ts");
        assert_eq!(
            snapshot.files[0].imports[0].resolved_path.as_deref(),
            Some("entry.ts")
        );
        assert_eq!(snapshot.files[0].imports[0].source_raw, raw_source);
        assert_eq!(snapshot.files[0].string_literals[0].value, absolute);
        assert_eq!(snapshot.edges[0].from, "entry.ts");
        assert_eq!(snapshot.edges[0].to, "entry.ts");
        assert_eq!(snapshot.edges[0].label, absolute);
        assert_eq!(snapshot.export_index["value"], ["entry.ts"]);
        let projection = &snapshot
            .symbol_graph
            .as_ref()
            .expect("symbol graph")
            .file_projection[0];
        assert_eq!(projection.file, Path::new("entry.ts"));
        assert_eq!(
            projection.defined[0].as_str(),
            "entry.ts::var::value::0000000000000007"
        );
        assert_eq!(
            projection.referenced[0].as_str(),
            "/external/file::var::external::7"
        );
        let facts = snapshot.semantic_facts.as_ref().expect("facts");
        assert!(
            facts
                .reachability
                .reached_symbols
                .contains("entry.ts::value")
        );
        assert!(
            matches!(&facts.reachability.reasons["entry.ts::value"], ReachReason::SourceInclude { from_file } if from_file == "entry.ts")
        );
        let before = serde_json::to_value(&snapshot).expect("serialize");
        normalize_owned_paths(&mut snapshot, dir.path()).expect("idempotent");
        assert_eq!(serde_json::to_value(&snapshot).expect("serialize"), before);
    }

    #[test]
    fn exact_root_boundary_preserves_external_paths_and_rejects_symlink_escape() {
        let dir = tempfile::tempdir().expect("export");
        let external = tempfile::tempdir().expect("external");
        std::fs::write(external.path().join("outside.mk"), "X=1").expect("external file");
        let paths = ExportPaths {
            root: dir.path().to_path_buf(),
            canonical_root: dir.path().canonicalize().expect("canonical root"),
            destination: None,
            validate_ancestry: true,
        };
        assert!(
            paths
                .relative(&external.path().join("outside.mk"))
                .is_none()
        );
        assert!(
            paths
                .relative(&PathBuf::from(format!(
                    "{}-other/file",
                    dir.path().display()
                )))
                .is_none()
        );
        assert!(paths.relative(&dir.path().join("../outside.mk")).is_none());
        assert_eq!(
            paths.relative(&dir.path().join("missing/target.mk")),
            Some(PathBuf::from("missing/target.mk"))
        );
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(external.path(), dir.path().join("escape"))
                .expect("escape fixture");
            assert!(
                paths
                    .relative(&dir.path().join("escape/outside.mk"))
                    .is_none()
            );
            assert!(
                paths
                    .relative(&dir.path().join("escape/missing.mk"))
                    .is_none()
            );
        }
        let mut snapshot = Snapshot::new(vec![dir.path().display().to_string()]);
        let external_path = external.path().join("outside.mk").display().to_string();
        snapshot.edges.push(GraphEdge {
            from: "Makefile".into(),
            to: external_path.clone(),
            label: String::new(),
        });
        normalize_owned_paths(&mut snapshot, dir.path()).expect("detach");
        assert_eq!(snapshot.edges[0].to, external_path);
    }
}
