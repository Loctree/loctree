use super::link_inputs;
use crate::types::{CargoTarget, TargetKind};
use std::collections::{BTreeMap, BTreeSet};
#[cfg(test)]
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct WorkspaceManifest {
    pub members: Vec<PathBuf>,
    pub resolved_members: Vec<CrateManifest>,
}

#[derive(Clone, Debug)]
pub struct CrateManifest {
    pub package_name: String,
    pub lib_name: Option<String>,
    pub targets: Vec<CargoTarget>,
    pub intra_workspace_deps: Vec<String>,
}

/// Import names are scoped to the manifest declaring the dependency.
#[derive(Default)]
pub(crate) struct CargoWorkspaceIndex {
    libraries: BTreeMap<PathBuf, BTreeMap<String, BTreeSet<PathBuf>>>,
}

impl CargoWorkspaceIndex {
    pub(crate) fn build(root: &Path, authorized_root: &Path) -> Result<Self, String> {
        let authorized_root =
            link_inputs::canonicalize(authorized_root).map_err(|e| e.to_string())?;
        let root = link_inputs::canonicalize(root).map_err(|e| e.to_string())?;
        let manifest = read_manifest(&root.join("Cargo.toml"))?;
        let workspace = manifest
            .get("workspace")
            .and_then(toml::Value::as_table)
            .ok_or_else(|| format!("no workspace in {}", root.display()))?;
        let shared = workspace.get("dependencies");
        let mut pending = member_dirs(&root, &manifest, workspace);
        let mut packages = BTreeMap::new();
        let mut dependencies = BTreeMap::new();
        while let Some(dir) = pending.pop() {
            let Ok(dir) = link_inputs::canonicalize(&dir) else {
                continue;
            };
            if !dir.starts_with(&authorized_root) || dependencies.contains_key(&dir) {
                continue;
            }
            let Ok(value) = read_manifest(&dir.join("Cargo.toml")) else {
                continue;
            };
            let package = crate_from_value(&dir, &value);
            if let Some(lib) = package
                .targets
                .into_iter()
                .find(|t| t.kind == TargetKind::Lib)
            {
                packages.insert(dir.clone(), lib);
            }
            let mut edges = Vec::new();
            for table in dependency_tables(&value) {
                for (key, spec) in table {
                    let inherited =
                        spec.get("workspace").and_then(toml::Value::as_bool) == Some(true);
                    let (base, spec) = if inherited {
                        let Some(spec) = shared.and_then(|table| table.get(key)) else {
                            continue;
                        };
                        (&root, spec)
                    } else {
                        (&dir, spec)
                    };
                    let Some(path) = spec.get("path").and_then(toml::Value::as_str) else {
                        continue;
                    };
                    let Ok(dep) = link_inputs::canonicalize(base.join(path)) else {
                        continue;
                    };
                    if !dep.starts_with(&authorized_root) {
                        continue;
                    }
                    pending.push(dep.clone());
                    let alias = spec.get("package").map(|_| key.replace('-', "_"));
                    edges.push((alias, dep));
                }
            }
            dependencies.insert(dir, edges);
        }
        let mut index = Self::default();
        for (dir, edges) in dependencies {
            let names = index.libraries.entry(dir).or_default();
            for (alias, target) in edges {
                if let Some(lib) = packages.get(&target) {
                    names
                        .entry(alias.unwrap_or_else(|| lib.name.clone()))
                        .or_default()
                        .insert(lib.path.clone());
                }
            }
        }
        Ok(index)
    }

    pub(crate) fn dependency(&self, manifest: &Path, name: &str) -> Option<&BTreeSet<PathBuf>> {
        self.libraries.get(manifest.parent()?)?.get(name)
    }
}

pub(super) fn dependency_tables(value: &toml::Value) -> impl Iterator<Item = &toml::Table> {
    let targets = value
        .get("target")
        .and_then(toml::Value::as_table)
        .into_iter()
        .flat_map(|table| table.values());
    std::iter::once(value).chain(targets).flat_map(|scope| {
        ["dependencies", "dev-dependencies", "build-dependencies"]
            .into_iter()
            .filter_map(move |key| scope.get(key).and_then(toml::Value::as_table))
    })
}

fn member_dirs(root: &Path, value: &toml::Value, workspace: &toml::Table) -> Vec<PathBuf> {
    let mut members = Vec::new();
    if let Some(items) = workspace.get("members").and_then(toml::Value::as_array) {
        for item in items.iter().filter_map(toml::Value::as_str) {
            members.extend(resolve_member_pattern(root, item));
        }
    }
    if value.get("package").is_some() && !members.iter().any(|m| m == root) {
        members.push(root.to_path_buf());
    }

    members
}

pub fn parse_workspace_root(path: &Path) -> Result<WorkspaceManifest, String> {
    let manifest_path = manifest_path(path);
    let root = manifest_path
        .parent()
        .ok_or_else(|| format!("manifest has no parent: {}", manifest_path.display()))?;
    let value = read_manifest(&manifest_path)?;
    let workspace = value
        .get("workspace")
        .and_then(toml::Value::as_table)
        .ok_or_else(|| format!("not a workspace manifest: {}", manifest_path.display()))?;

    let members = member_dirs(root, &value, workspace);

    let mut resolved_pairs = Vec::new();
    for member in &members {
        let member_manifest = member.join("Cargo.toml");
        if link_inputs::exists(&member_manifest)
            && let Ok(parsed) = parse_crate_manifest(&member_manifest)
        {
            resolved_pairs.push((member_manifest, parsed));
        }
    }

    let names: BTreeSet<String> = resolved_pairs
        .iter()
        .map(|(_, member)| member.package_name.clone())
        .collect();
    for (member_manifest, member) in &mut resolved_pairs {
        member.intra_workspace_deps =
            workspace_deps_for(member_manifest, &names, workspace.get("dependencies"))
                .unwrap_or_default();
    }
    let resolved_members = resolved_pairs
        .into_iter()
        .map(|(_, member)| member)
        .collect();

    Ok(WorkspaceManifest {
        members,
        resolved_members,
    })
}

pub fn parse_crate_manifest(path: &Path) -> Result<CrateManifest, String> {
    let manifest_path = manifest_path(path);
    let root = manifest_path
        .parent()
        .ok_or_else(|| format!("manifest has no parent: {}", manifest_path.display()))?;
    let value = read_manifest(&manifest_path)?;
    Ok(crate_from_value(root, &value))
}

fn crate_from_value(root: &Path, value: &toml::Value) -> CrateManifest {
    let package_name = value
        .get("package")
        .and_then(toml::Value::as_table)
        .and_then(|package| package.get("name"))
        .and_then(toml::Value::as_str)
        .unwrap_or_else(|| {
            root.file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("crate")
        })
        .to_string();

    let mut targets = Vec::new();
    let lib_name = value.get("lib").and_then(toml::Value::as_table).map(|lib| {
        let name = lib
            .get("name")
            .and_then(toml::Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| package_name.replace('-', "_"));
        let path = lib
            .get("path")
            .and_then(toml::Value::as_str)
            .map(|p| root.join(p))
            .unwrap_or_else(|| {
                if !link_inputs::exists(root.join("src/lib.rs"))
                    && link_inputs::exists(root.join("lib.rs"))
                {
                    root.join("lib.rs")
                } else {
                    root.join("src/lib.rs")
                }
            });
        targets.push(CargoTarget {
            name: name.clone(),
            kind: TargetKind::Lib,
            path,
            crate_root: root.to_path_buf(),
        });
        name
    });

    if lib_name.is_none() {
        let default_lib = if link_inputs::exists(root.join("src/lib.rs")) {
            Some(root.join("src/lib.rs"))
        } else if link_inputs::exists(root.join("lib.rs")) {
            Some(root.join("lib.rs"))
        } else {
            None
        };
        if let Some(path) = default_lib {
            targets.push(CargoTarget {
                name: package_name.replace('-', "_"),
                kind: TargetKind::Lib,
                path,
                crate_root: root.to_path_buf(),
            });
        }
    }

    push_targets(
        &mut targets,
        value,
        root,
        "bin",
        TargetKind::Bin,
        "src/main.rs",
        &package_name,
    );
    push_targets(
        &mut targets,
        value,
        root,
        "example",
        TargetKind::Example,
        "examples",
        &package_name,
    );
    push_targets(
        &mut targets,
        value,
        root,
        "bench",
        TargetKind::Bench,
        "benches",
        &package_name,
    );
    push_targets(
        &mut targets,
        value,
        root,
        "test",
        TargetKind::Test,
        "tests",
        &package_name,
    );

    if !targets.iter().any(|target| target.kind == TargetKind::Bin)
        && link_inputs::exists(root.join("src/main.rs"))
    {
        targets.push(CargoTarget {
            name: package_name.clone(),
            kind: TargetKind::Bin,
            path: root.join("src/main.rs"),
            crate_root: root.to_path_buf(),
        });
    }

    CrateManifest {
        package_name,
        lib_name,
        targets,
        intra_workspace_deps: Vec::new(),
    }
}

fn manifest_path(path: &Path) -> PathBuf {
    if path.file_name().and_then(|name| name.to_str()) == Some("Cargo.toml") {
        path.to_path_buf()
    } else {
        path.join("Cargo.toml")
    }
}

fn read_manifest(path: &Path) -> Result<toml::Value, String> {
    let raw = link_inputs::read_source_file(path)
        .map_err(|err| format!("{}: {}", path.display(), err))?;
    crate::config::parse_toml::<toml::Value>(&raw)
        .map_err(|err| format!("{}: {}", path.display(), err))
}

fn resolve_member_pattern(root: &Path, pattern: &str) -> Vec<PathBuf> {
    if !pattern.contains('*') {
        return vec![root.join(pattern)];
    }
    let Some((prefix, suffix)) = pattern.split_once('*') else {
        return Vec::new();
    };
    let base = root.join(prefix.trim_end_matches('/'));
    let suffix = suffix.trim_start_matches('/');
    let members = matching_member_dirs(&base, suffix);
    link_inputs::observe_cargo_members(&base, suffix, &members);
    members
}

pub(super) fn matching_member_dirs(base: &Path, suffix: &str) -> Vec<PathBuf> {
    link_inputs::entries(base)
        .into_iter()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(suffix))
                && path.is_dir()
                && path.join("Cargo.toml").exists()
        })
        .collect()
}

fn push_targets(
    targets: &mut Vec<CargoTarget>,
    value: &toml::Value,
    root: &Path,
    key: &str,
    kind: TargetKind,
    default_dir_or_file: &str,
    package_name: &str,
) {
    let Some(items) = value.get(key).and_then(toml::Value::as_array) else {
        return;
    };
    for item in items.iter().filter_map(toml::Value::as_table) {
        let name = item
            .get("name")
            .and_then(toml::Value::as_str)
            .unwrap_or(package_name)
            .to_string();
        let path = item
            .get("path")
            .and_then(toml::Value::as_str)
            .map(|p| root.join(p))
            .unwrap_or_else(|| {
                if default_dir_or_file.ends_with(".rs") {
                    root.join(default_dir_or_file)
                } else {
                    root.join(default_dir_or_file).join(format!("{name}.rs"))
                }
            });
        targets.push(CargoTarget {
            name,
            kind: kind.clone(),
            path,
            crate_root: root.to_path_buf(),
        });
    }
}

fn workspace_deps_for(
    path: &Path,
    workspace_names: &BTreeSet<String>,
    inherited: Option<&toml::Value>,
) -> Result<Vec<String>, String> {
    let value = read_manifest(path)?;
    let mut deps = BTreeSet::new();
    for table in dependency_tables(&value) {
        for (key, entry) in table {
            let spec = if entry.get("workspace").and_then(toml::Value::as_bool) == Some(true) {
                inherited.and_then(|table| table.get(key)).unwrap_or(entry)
            } else {
                entry
            };
            let name = spec
                .get("package")
                .and_then(toml::Value::as_str)
                .unwrap_or(key);
            if workspace_names.contains(name) {
                deps.insert(name.to_owned());
            }
        }
    }
    Ok(deps.into_iter().collect())
}

/// A `path = "../foo"` style dependency declared in a crate's own manifest
/// (`[dependencies]` / `[dev-dependencies]` / `[build-dependencies]`).
///
/// `resolve_cross_crate_import` only ever consulted `[workspace].members`,
/// so a crate pulled in purely via a path dependency (wezterm-style: termwiz,
/// mux, codec are never listed under `[workspace].members`) never resolved —
/// `use codec::SetPaneZoomed;` stayed Unknown. This carries the identifier a
/// `use` statement would reference (the dependency's key, hyphens turned to
/// underscores — Cargo requires that same substitution for a valid Rust path)
/// plus the resolved crate-root directory the path points at.
#[derive(Clone, Debug)]
pub struct PathDependency {
    pub name: String,
    pub crate_dir: PathBuf,
}

/// Parse every `path = "..."` dependency declared directly on a crate's own
/// manifest (not the workspace root). Used as a fallback when a crate-ident
/// doesn't match any `[workspace].members` entry.
pub fn parse_path_dependencies(path: &Path) -> Vec<PathDependency> {
    let manifest_path = manifest_path(path);
    let Some(root) = manifest_path.parent() else {
        return Vec::new();
    };
    let Ok(value) = read_manifest(&manifest_path) else {
        return Vec::new();
    };

    let mut deps = Vec::new();
    for table in dependency_tables(&value) {
        for (key, entry) in table {
            let Some(entry_table) = entry.as_table() else {
                continue;
            };
            let Some(rel_path) = entry_table.get("path").and_then(toml::Value::as_str) else {
                continue;
            };
            deps.push(PathDependency {
                name: key.replace('-', "_"),
                crate_dir: root.join(rel_path),
            });
        }
    }
    deps
}

pub fn find_nearest_crate_manifest(path: &Path, root: &Path) -> Option<PathBuf> {
    let root = link_inputs::canonicalize(root).ok()?;
    let path = link_inputs::canonicalize(path).ok()?;
    if !path.starts_with(&root) {
        return None;
    }
    let mut current = if link_inputs::is_file(&path) {
        path.parent()?.to_owned()
    } else {
        path
    };
    loop {
        let candidate = current.join("Cargo.toml");
        if link_inputs::exists(&candidate) {
            return Some(candidate);
        }
        if current == root {
            return None;
        }
        current = current.parent()?.to_path_buf();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn cargo_manifest_extracts_targets_and_renamed_lib() {
        let dir = tempdir().expect("tempdir");
        fs::create_dir_all(dir.path().join("src")).expect("src");
        fs::write(
            dir.path().join("Cargo.toml"),
            r#"
[package]
name = "rust-mux"

[lib]
name = "rust_mux"
path = "src/lib.rs"

[[bin]]
name = "rust-mux-proxy"
path = "src/proxy.rs"
"#,
        )
        .expect("manifest");

        let parsed = parse_crate_manifest(dir.path()).expect("parse crate");
        assert_eq!(parsed.package_name, "rust-mux");
        assert_eq!(parsed.lib_name.as_deref(), Some("rust_mux"));
        assert!(
            parsed
                .targets
                .iter()
                .any(|target| target.name == "rust_mux")
        );
        assert!(
            parsed
                .targets
                .iter()
                .any(|target| target.name == "rust-mux-proxy")
        );
    }

    #[test]
    fn cargo_manifest_resolves_workspace_glob_members() {
        let dir = tempdir().expect("tempdir");
        fs::create_dir_all(dir.path().join("crates/a/src")).expect("a");
        fs::create_dir_all(dir.path().join("crates/b/src")).expect("b");
        fs::write(
            dir.path().join("Cargo.toml"),
            r#"[workspace]
members = ["crates/*"]
"#,
        )
        .expect("workspace");
        fs::write(
            dir.path().join("crates/a/Cargo.toml"),
            r#"[package]
name = "a"

[dependencies]
b = { path = "../b" }
"#,
        )
        .expect("a manifest");
        fs::write(
            dir.path().join("crates/b/Cargo.toml"),
            r#"[package]
name = "b"
"#,
        )
        .expect("b manifest");

        let parsed = parse_workspace_root(dir.path()).expect("parse workspace");
        assert_eq!(parsed.members.len(), 2);
        let crate_a = parsed
            .resolved_members
            .iter()
            .find(|member| member.package_name == "a")
            .expect("crate a");
        assert_eq!(crate_a.intra_workspace_deps, vec!["b"]);
    }

    #[test]
    fn parses_path_dependency_not_listed_as_workspace_member() {
        let dir = tempdir().expect("tempdir");
        fs::create_dir_all(dir.path().join("crates/a/src")).expect("a");
        fs::create_dir_all(dir.path().join("crates/b/src")).expect("b");
        fs::write(
            dir.path().join("crates/a/Cargo.toml"),
            r#"[package]
name = "a"

[dependencies]
codec = { path = "../codec-lib" }
"#,
        )
        .expect("a manifest");
        // Note: the dependency directory name ("codec-lib") deliberately
        // differs from the Rust identifier ("codec") to prove we key off the
        // dependency's manifest entry, not a directory-name guess.
        fs::create_dir_all(dir.path().join("crates/codec-lib/src")).expect("codec-lib");
        fs::write(
            dir.path().join("crates/codec-lib/Cargo.toml"),
            r#"[package]
name = "codec"
"#,
        )
        .expect("codec-lib manifest");

        let deps = parse_path_dependencies(&dir.path().join("crates/a/Cargo.toml"));
        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0].name, "codec");
        assert_eq!(
            deps[0].crate_dir,
            dir.path().join("crates/a").join("../codec-lib")
        );
    }
}
