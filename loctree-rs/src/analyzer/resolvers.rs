use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use regex::Regex;
use serde_json;
use serde_json::Value;

use crate::analyzer::rust::skip_char_literal;

use super::link_inputs::{self, LinkInputs};
use crate::types::TargetKind;

/// SvelteKit virtual modules that are provided by the framework at runtime.
/// These don't have actual file sources and should be recognized as valid imports.
/// See: https://kit.svelte.dev/docs/modules
const SVELTEKIT_VIRTUAL_MODULES: &[&str] = &[
    "$app/environment",
    "$app/forms",
    "$app/navigation",
    "$app/paths",
    "$app/server",
    "$app/stores",
    "$app/state",
    "$env/static/public",
    "$env/static/private",
    "$env/dynamic/public",
    "$env/dynamic/private",
    "$service-worker",
];

/// Check if an import specifier is a SvelteKit virtual module
pub(crate) fn is_sveltekit_virtual_module(spec: &str) -> bool {
    // Exact match for known virtual modules
    if SVELTEKIT_VIRTUAL_MODULES.contains(&spec) {
        return true;
    }
    // Check prefix patterns for $app/* and $env/*
    spec.starts_with("$app/") || spec.starts_with("$env/") || spec == "$service-worker"
}

/// Simple TS/JS path resolver backed by tsconfig.json `baseUrl` and `paths`.
/// Supports alias patterns with wildcards and falls back to `baseUrl`.
/// Also checks package.json exports field as fallback.
/// Now also parses vite.config.js/ts for resolve.alias configuration.
#[derive(Debug)]
pub(crate) struct TsPathResolver {
    base_dir: PathBuf,
    root: PathBuf,
    mappings: Vec<AliasMapping>,
    cache: Mutex<HashMap<String, (Option<String>, LinkInputs)>>,
    package_exports: HashMap<String, String>,
    /// Vite resolve.alias mappings (prefix -> target path)
    vite_aliases: HashMap<String, PathBuf>,
}

#[derive(Debug, Clone)]
struct AliasMapping {
    pattern: String,
    targets: Vec<String>,
    wildcard_count: usize,
}

/// Extracted resolver configuration for caching in snapshots
#[derive(Debug, Clone, Default)]
pub struct ExtractedResolverConfig {
    /// TypeScript path aliases
    pub ts_paths: HashMap<String, Vec<String>>,
    /// Base URL for resolution
    pub ts_base_url: Option<String>,
}

impl TsPathResolver {
    pub(crate) fn from_tsconfig(root: &Path) -> Option<Self> {
        let ts_path = find_tsconfig(root)?;
        Self::from_config_path(root, &ts_path)
    }

    /// Keep alias targets relative to their config, but emit paths in the
    /// same coordinates as the rest of the scan, including sibling packages.
    pub(crate) fn from_config_path(root: &Path, ts_path: &Path) -> Option<Self> {
        let json = load_tsconfig_recursive(ts_path, &mut HashSet::new())?;
        let compiler = json
            .get("compilerOptions")
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default();

        let base_url = compiler
            .get("baseUrl")
            .and_then(|v| v.as_str())
            .unwrap_or(".");
        let base_dir = ts_path.parent().unwrap_or(root).join(base_url);

        let mut mappings = Vec::new();
        if let Some(paths) = compiler.get("paths").and_then(|p| p.as_object()) {
            for (alias, targets) in paths {
                let targets_vec: Vec<String> = targets
                    .as_array()
                    .into_iter()
                    .flat_map(|arr| arr.iter())
                    .filter_map(|v| v.as_str())
                    .map(|s| s.replace('\\', "/"))
                    .collect();
                if targets_vec.is_empty() {
                    continue;
                }

                let alias_norm = alias.replace('\\', "/");
                let wildcard_count = alias_norm.matches('*').count();

                mappings.push(AliasMapping {
                    pattern: alias_norm,
                    targets: targets_vec,
                    wildcard_count,
                });
            }
        }

        // Load package.json exports if available
        let package_exports = load_package_exports(root).unwrap_or_default();

        // Load SvelteKit aliases from svelte.config.js
        // These take precedence over tsconfig paths for $-prefixed aliases
        let sveltekit_aliases = load_sveltekit_aliases(root);
        for (alias, target_path) in sveltekit_aliases {
            // Convert to tsconfig-style mapping: $components/* -> src/components/*
            let pattern = format!("{}/*", alias);
            let target = format!("{}/*", target_path);
            mappings.push(AliasMapping {
                pattern,
                targets: vec![target],
                wildcard_count: 1,
            });
            // Also add exact match without wildcard for direct imports
            mappings.push(AliasMapping {
                pattern: alias,
                targets: vec![target_path],
                wildcard_count: 0,
            });
        }

        // Load Vite aliases from vite.config.js/ts
        let vite_aliases = load_vite_aliases(root);

        Some(Self {
            base_dir: link_inputs::canonicalize(&base_dir).unwrap_or(base_dir),
            root: root.to_path_buf(),
            mappings,
            cache: Mutex::new(HashMap::new()),
            package_exports,
            vite_aliases,
        })
    }

    /// Extract the resolver configuration for caching in snapshots
    pub(crate) fn extract_config(&self) -> ExtractedResolverConfig {
        let ts_paths: HashMap<String, Vec<String>> = self
            .mappings
            .iter()
            .map(|m| (m.pattern.clone(), m.targets.clone()))
            .collect();

        let ts_base_url = self
            .base_dir
            .strip_prefix(&self.root)
            .ok()
            .map(|p| p.to_string_lossy().to_string())
            .or_else(|| Some(self.base_dir.to_string_lossy().to_string()));

        ExtractedResolverConfig {
            ts_paths,
            ts_base_url,
        }
    }

    pub(crate) fn resolve(&self, spec: &str, exts: Option<&HashSet<String>>) -> Option<String> {
        if spec.starts_with('.') {
            return None;
        }

        // Check cache first
        let cache_key = format!("{:?}:{}", exts, spec);
        if let Ok(cache) = self.cache.lock()
            && let Some((cached, inputs)) = cache.get(&cache_key)
        {
            inputs.replay_for_file();
            return cached.clone();
        }

        let normalized = spec.replace('\\', "/");
        let (result, inputs) = link_inputs::capture(|| self.resolve_internal(&normalized, exts));

        // Store in cache
        if let Ok(mut cache) = self.cache.lock() {
            cache.insert(cache_key, (result.clone(), inputs));
        }

        result
    }

    fn resolve_internal(&self, normalized: &str, exts: Option<&HashSet<String>>) -> Option<String> {
        // SvelteKit virtual module resolution:
        // 1. $lib/* - user code in src/lib/
        // 2. $app/*, $env/* - framework runtime code or build-time generated

        // SvelteKit convention: $lib/ maps to src/lib/ (user code)
        if let Some(rest) = normalized.strip_prefix("$lib/") {
            let candidate = self.root.join("src/lib").join(rest);
            if let Some(res) = resolve_with_extensions(candidate, &self.root, exts) {
                return Some(res);
            }
        }

        // Try to resolve SvelteKit runtime virtual modules to actual files
        // $app/* and $env/* map to @sveltejs/kit runtime in node_modules or packages/kit
        if normalized.starts_with("$app/") || normalized.starts_with("$env/") {
            // Try monorepo layout first (e.g., packages/kit/src/runtime/...)
            if let Some(resolved) = self.resolve_sveltekit_runtime(normalized, exts) {
                return Some(resolved);
            }

            // Try node_modules/@sveltejs/kit/src/runtime/...
            if let Some(resolved) = self.resolve_sveltekit_node_modules(normalized, exts) {
                return Some(resolved);
            }

            // Fallback: return synthetic path for truly virtual modules (build-time generated)
            // This indicates they're valid imports but not file-based
            if is_sveltekit_virtual_module(normalized) {
                return Some(format!("__virtual__/{}", normalized));
            }
        }

        // Other SvelteKit virtual modules ($service-worker, etc.)
        if is_sveltekit_virtual_module(normalized) {
            return Some(format!("__virtual__/{}", normalized));
        }

        // Try Vite aliases (resolve.alias from vite.config.js/ts)
        // Sort by prefix length (longest first) to ensure @core matches before @
        let mut sorted_aliases: Vec<_> = self.vite_aliases.iter().collect();
        sorted_aliases.sort_by_key(|b| std::cmp::Reverse(b.0.len()));

        for (prefix, target_path) in sorted_aliases {
            if let Some(rest) = normalized.strip_prefix(prefix.as_str()) {
                let candidate = if rest.is_empty() || rest == "/" {
                    target_path.clone()
                } else {
                    let rest_clean = rest.strip_prefix('/').unwrap_or(rest);
                    target_path.join(rest_clean)
                };
                if let Some(res) = resolve_with_extensions(candidate, &self.root, exts) {
                    return Some(res);
                }
            }
        }

        // Try tsconfig path mappings
        for mapping in &self.mappings {
            if mapping.wildcard_count > 0 {
                if let Some(res) = self.match_wildcard_pattern(
                    &mapping.pattern,
                    normalized,
                    &mapping.targets,
                    exts,
                ) {
                    return Some(res);
                }
            } else if normalized == mapping.pattern {
                for target in &mapping.targets {
                    let candidate = self.base_dir.join(target);
                    if let Some(res) = resolve_with_extensions(candidate, &self.root, exts) {
                        return Some(res);
                    }
                }
            }
        }

        // Try package.json exports
        if let Some(export_path) = self.package_exports.get(normalized) {
            let candidate = self.root.join(export_path.trim_start_matches("./"));
            if let Some(res) = resolve_with_extensions(candidate, &self.root, exts) {
                return Some(res);
            }
        }

        // Fallback to baseUrl resolution
        if normalized.starts_with('/') {
            let candidate = self.root.join(normalized.trim_start_matches('/'));
            return resolve_with_extensions(candidate, &self.root, exts);
        }

        let candidate = self.base_dir.join(normalized);
        resolve_with_extensions(candidate, &self.root, exts)
    }

    /// Resolve SvelteKit runtime virtual modules in monorepo layout
    /// E.g., $app/paths/internal/server -> packages/kit/src/runtime/app/paths/internal/server.js
    fn resolve_sveltekit_runtime(
        &self,
        normalized: &str,
        exts: Option<&HashSet<String>>,
    ) -> Option<String> {
        // Strip $app/ or $env/ prefix
        let rest = if let Some(r) = normalized.strip_prefix("$app/") {
            format!("app/{}", r)
        } else {
            format!("env/{}", normalized.strip_prefix("$env/")?)
        };

        // Try monorepo layout: packages/kit/src/runtime/{app|env}/...
        let monorepo_candidates = [
            self.root.join("packages/kit/src/runtime").join(&rest),
            // Also try from current directory in case we're inside packages/kit
            self.root.join("src/runtime").join(&rest),
        ];

        for candidate in monorepo_candidates {
            if let Some(res) = resolve_with_extensions(candidate, &self.root, exts) {
                return Some(res);
            }
        }

        None
    }

    /// Resolve SvelteKit runtime virtual modules from node_modules
    /// E.g., $app/paths/internal/server -> node_modules/@sveltejs/kit/src/runtime/app/paths/internal/server.js
    fn resolve_sveltekit_node_modules(
        &self,
        normalized: &str,
        exts: Option<&HashSet<String>>,
    ) -> Option<String> {
        // Strip $app/ or $env/ prefix
        let rest = if let Some(r) = normalized.strip_prefix("$app/") {
            format!("app/{}", r)
        } else {
            format!("env/{}", normalized.strip_prefix("$env/")?)
        };

        // Try node_modules layout
        let candidate = self
            .root
            .join("node_modules/@sveltejs/kit/src/runtime")
            .join(&rest);

        resolve_with_extensions(candidate, &self.root, exts)
    }

    fn match_wildcard_pattern(
        &self,
        pattern: &str,
        spec: &str,
        targets: &[String],
        exts: Option<&HashSet<String>>,
    ) -> Option<String> {
        let parts: Vec<&str> = pattern.split('*').collect();

        if parts.len() < 2 {
            return None;
        }

        let mut spec_rest = spec;
        let mut captures = Vec::new();

        for (i, part) in parts.iter().enumerate() {
            if i == 0 {
                spec_rest = spec_rest.strip_prefix(part)?;
            } else if i == parts.len() - 1 {
                if !spec_rest.ends_with(part) {
                    return None;
                }
                let captured = spec_rest.strip_suffix(part).unwrap_or(spec_rest);
                captures.push(captured);
            } else {
                let idx = spec_rest.find(part)?;
                captures.push(&spec_rest[..idx]);
                spec_rest = &spec_rest[idx + part.len()..];
            }
        }

        for target in targets {
            let replaced = if captures.len() == 1 {
                target.replace('*', captures[0])
            } else {
                let mut result = target.to_string();
                for capture in &captures {
                    if let Some(idx) = result.find('*') {
                        result.replace_range(idx..=idx, capture);
                    }
                }
                result
            };

            let candidate = self.base_dir.join(replaced);
            if let Some(res) = resolve_with_extensions(candidate, &self.root, exts) {
                return Some(res);
            }
        }

        None
    }
}

pub(crate) fn resolve_reexport_target(
    file_path: &Path,
    root: &Path,
    spec: &str,
    exts: Option<&HashSet<String>>,
) -> Option<String> {
    if !spec.starts_with('.') {
        return None;
    }
    let parent = file_path.parent()?;
    let candidate = parent.join(spec);
    let ext = file_path.extension().and_then(|e| e.to_str()).unwrap_or("");
    if ext == "py" || ext == "pyi" {
        // No registered py_roots reach this call site (a relative reexport
        // spec is always resolved against the importing file, never a
        // registered root) — is_namespace_package falls back to its
        // permissive (root-agnostic) behaviour for an empty slice.
        resolve_python_candidate(candidate, root, &[], exts)
    } else {
        resolve_with_extensions_hint(candidate, root, exts, Some("ts"))
    }
}

pub(crate) fn resolve_python_relative(
    module: &str,
    file_path: &Path,
    root: &Path,
    exts: Option<&HashSet<String>>,
) -> Option<String> {
    if !module.starts_with('.') {
        return None;
    }

    let mut leading = 0usize;
    for ch in module.chars() {
        if ch == '.' {
            leading += 1;
        } else {
            break;
        }
    }

    let mut base = file_path.parent()?;
    for _ in 1..leading {
        base = base.parent()?;
    }

    let remainder = module.trim_start_matches('.').replace('.', "/");
    let joined = if remainder.is_empty() {
        base.to_path_buf()
    } else {
        base.join(remainder)
    };

    // Same as resolve_reexport_target above: a relative import has no
    // registered py_roots list at this call site.
    resolve_python_candidate(joined, root, &[], exts)
}

pub(crate) fn resolve_js_relative(
    file_path: &Path,
    root: &Path,
    spec: &str,
    exts: Option<&HashSet<String>>,
) -> Option<String> {
    if !spec.starts_with('.') {
        return None;
    }
    let parent = file_path.parent()?;
    let candidate = parent.join(spec);
    resolve_with_extensions_hint(candidate, root, exts, Some("ts"))
}

pub(crate) fn resolve_python_candidate(
    candidate: PathBuf,
    root: &Path,
    py_roots: &[PathBuf],
    exts: Option<&HashSet<String>>,
) -> Option<String> {
    if link_inputs::is_dir(&candidate) {
        let init_candidates = [
            candidate.join("__init__.py"),
            candidate.join("__init__.pyi"),
            candidate.join("mod.py"),
        ];
        for init in init_candidates {
            if link_inputs::exists(&init) {
                return canonical_rel(&init, root).or_else(|| canonical_abs(&init));
            }
        }

        if is_namespace_package(&candidate, root, py_roots) {
            return canonical_rel(&candidate, root).or_else(|| canonical_abs(&candidate));
        }

        // this directory is neither a regular package (`__init__.py`)
        // nor a qualifying namespace package — refuse it outright instead of
        // falling through to resolve_with_extensions_hint below. That
        // function's directory branch unconditionally resolves ANY existing
        // directory to its own path once it decides the candidate "exists"
        // (it has no notion of package-shape at all), which would silently
        // re-admit exactly the phantom nodes is_namespace_package above was
        // just tightened to reject (a bare `scripts` dir, a Zig `src/os`
        // dir) — the bounded namespace-package check would otherwise have
        // been checked for nothing.
        return None;
    }

    resolve_with_extensions_hint(candidate, root, exts, Some("py"))
}

/// a namespace package (PEP 420 — no `__init__.py`) is only a real import
/// target when `dir` (a) is actually reachable from one of the registered
/// `py_roots` and (b) directly looks package-shaped: it either holds a `.py`/
/// `.pyi` file itself, or a direct child subdirectory that is a regular
/// package (`__init__.py`) or itself directly holds `.py` files. The previous
/// version recursed without any depth bound, so ANY directory that
/// transitively contained a `.py` file *anywhere* below it — a bare `scripts`
/// dir, a Zig `src/os` dir — was wrongly accepted as a namespace package,
/// producing phantom graph nodes.
fn is_namespace_package(dir: &Path, root: &Path, py_roots: &[PathBuf]) -> bool {
    if !is_reachable_from_py_root(dir, py_roots) {
        return false;
    }

    let (local, external) = python_namespace_layout(dir, root);
    link_inputs::observe_python_namespace(dir, local, &external);
    local
        || external.iter().any(|path| {
            // A live scan can inspect these children. Reuse can only check their
            // identity and directory stamp, without listing outside the project.
            link_inputs::canonicalize(path).ok();
            link_inputs::observe_directory(path);
            directly_holds_py_files(path)
        })
}

pub(super) fn python_namespace_layout(dir: &Path, root: &Path) -> (bool, Vec<PathBuf>) {
    let Ok(entries) = link_inputs::entries(dir) else {
        return (false, Vec::new());
    };
    let mut external = Vec::new();
    for entry in entries {
        let path = entry.path();
        if path.is_file() && python_suffix(&path) {
            return (true, Vec::new());
        }
        if !path.is_dir() {
            continue;
        }
        if path.join("__init__.py").exists() {
            return (true, Vec::new());
        }
        if path.canonicalize().is_ok_and(|dir| dir.starts_with(root)) {
            if directly_holds_py_files(&path) {
                return (true, Vec::new());
            }
        } else {
            external.push(path);
        }
    }
    (false, external)
}

/// True when `dir` sits at or under one of `py_roots`. An empty `py_roots`
/// slice means the call site has no root list to check against (relative
/// imports / reexports never carry one) — permissive by design, since those
/// resolutions are always anchored to a real file the caller already knows
/// about, not a bare directory guess.
fn is_reachable_from_py_root(dir: &Path, py_roots: &[PathBuf]) -> bool {
    if py_roots.is_empty() {
        return true;
    }
    let dir_canon = link_inputs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    py_roots.iter().any(|py_root| {
        let root_canon = link_inputs::canonicalize(py_root).unwrap_or_else(|_| py_root.clone());
        dir_canon.starts_with(&root_canon)
    })
}

/// One bounded level: does `dir` itself (not a further descendant) contain a
/// `.py`/`.pyi` file directly?
fn directly_holds_py_files(dir: &Path) -> bool {
    link_inputs::entries(dir).is_ok_and(|entries| {
        entries.into_iter().any(|entry| {
            let path = entry.path();
            python_suffix(&path) && path.is_file()
        })
    })
}

pub(super) fn directory_has_python_suffix(dir: &Path) -> bool {
    link_inputs::entries(dir).is_ok_and(|entries| {
        entries
            .into_iter()
            .any(|entry| python_suffix(&entry.path()))
    })
}

fn python_suffix(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext == "py" || ext == "pyi")
}

pub(crate) fn has_py_typed_marker(package_dir: &Path) -> bool {
    link_inputs::exists(package_dir.join("py.typed"))
}

pub(crate) fn resolve_python_absolute(
    module: &str,
    roots: &[PathBuf],
    root_for_rel: &Path,
    exts: Option<&HashSet<String>>,
) -> Option<String> {
    let normalized = module.replace('.', "/");
    for base in roots {
        let candidate = base.join(&normalized);
        if let Some(resolved) =
            resolve_python_candidate(candidate.clone(), root_for_rel, roots, exts)
        {
            return Some(resolved);
        }
    }
    None
}

const KNOWN_JS_EXTENSIONS: &[&str] = &[
    "ts", "tsx", "js", "jsx", "mjs", "cjs", "mts", "cts", "svelte", "vue", "astro",
];

fn has_known_js_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| KNOWN_JS_EXTENSIONS.contains(&e.to_lowercase().as_str()))
        .unwrap_or(false)
}

/// TypeScript ESM (`moduleResolution: Node16 | NodeNext | Bundler`) writes
/// runtime extensions (`.js`, `.jsx`, `.mjs`, `.cjs`) in source imports whose
/// backing files on disk are `.ts`, `.tsx`, `.mts`, `.cts`, or `.d.ts`.
fn ts_esm_fallback_extensions(path: &Path) -> &'static [&'static str] {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("js") => &["ts", "tsx", "d.ts"],
        Some("jsx") => &["tsx"],
        Some("mjs") => &["mts", "d.mts"],
        Some("cjs") => &["cts", "d.cts"],
        _ => &[],
    }
}

fn detect_directory_dominant_language(dir: &Path) -> Option<String> {
    let found = directory_dominant_language(dir);
    link_inputs::observe_dominant_language(dir, found.as_deref());
    found
}

pub(super) fn directory_dominant_language(dir: &Path) -> Option<String> {
    let entries = std::fs::read_dir(dir).ok()?;
    let mut counts: HashMap<String, usize> = HashMap::new();
    for entry in entries.flatten() {
        let path = entry.path();
        // Only a link needs another look at the disk.
        if entry
            .file_type()
            .is_ok_and(|kind| kind.is_file() || (!kind.is_dir() && path.is_file()))
            && let Some(ext) = path.extension().and_then(|e| e.to_str())
        {
            let lang = crate::analyzer::classify::detect_language(ext);
            if !lang.is_empty() {
                *counts.entry(lang).or_insert(0) += 1;
            }
        }
    }
    let mut ranked: Vec<(String, usize)> = counts.into_iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    match ranked.as_slice() {
        [(lang, count), rest @ ..] if rest.iter().all(|(_, other)| other < count) => {
            Some(lang.clone())
        }
        _ => None,
    }
}

fn is_language_compatible(ext: &str, target_lang: &str) -> bool {
    match target_lang {
        "py" => matches!(ext, "py" | "pyi"),
        "ts" => matches!(
            ext,
            "ts" | "tsx"
                | "mts"
                | "cts"
                | "js"
                | "jsx"
                | "mjs"
                | "cjs"
                | "svelte"
                | "vue"
                | "astro"
                | "json"
                | "css"
        ),
        "js" => matches!(
            ext,
            "js" | "jsx"
                | "mjs"
                | "cjs"
                | "ts"
                | "tsx"
                | "mts"
                | "cts"
                | "svelte"
                | "vue"
                | "astro"
                | "json"
                | "css"
        ),
        "swift" => matches!(ext, "swift"),
        "rs" => matches!(ext, "rs"),
        other => crate::analyzer::classify::detect_language(ext) == other || ext == other,
    }
}

fn order_extensions<'a>(
    exts: &'a HashSet<String>,
    candidate_parent: Option<&Path>,
    lang_hint: Option<&str>,
) -> Vec<&'a str> {
    let mut all: Vec<&'a str> = exts.iter().map(String::as_str).collect();
    all.sort();

    let preferred_lang = lang_hint
        .map(str::to_string)
        .or_else(|| candidate_parent.and_then(detect_directory_dominant_language));

    if let Some(pref) = preferred_lang {
        if lang_hint.is_some() {
            let mut compatible: Vec<&'a str> = all
                .into_iter()
                .filter(|ext| is_language_compatible(ext, &pref))
                .collect();
            compatible.sort();
            compatible
        } else {
            let (mut matching, mut rest): (Vec<&'a str>, Vec<&'a str>) = all
                .into_iter()
                .partition(|ext| is_language_compatible(ext, &pref));
            matching.sort();
            rest.sort();
            matching.extend(rest);
            matching
        }
    } else {
        all
    }
}

pub(crate) fn resolve_with_extensions(
    candidate: PathBuf,
    root: &Path,
    exts: Option<&HashSet<String>>,
) -> Option<String> {
    resolve_with_extensions_hint(candidate, root, exts, None)
}

pub(crate) fn resolve_with_extensions_hint(
    candidate: PathBuf,
    root: &Path,
    exts: Option<&HashSet<String>>,
    lang_hint: Option<&str>,
) -> Option<String> {
    if !has_known_js_extension(&candidate)
        && let Some(set) = exts
    {
        // An extension with a dot of its own is not in that list.
        let possible = set
            .iter()
            .all(|ext| ext.is_ascii() && !ext.contains('.'))
            .then(|| link_inputs::possible_extensions(&candidate, root))
            .flatten();
        let may_exist = |ext: &str| {
            possible.as_deref().is_none_or(|found| {
                found
                    .split('.')
                    .any(|found| found.eq_ignore_ascii_case(ext))
            })
        };
        // The language of the directory settles only a choice between files.
        let is_choice = possible.as_deref().is_none_or(|found| found.contains('.'));
        let parent = candidate.parent().filter(|_| is_choice);
        let ordered = order_extensions(set, parent, lang_hint);
        for ext in ordered.into_iter().filter(|ext| may_exist(ext)) {
            let mut new_name = candidate.as_os_str().to_os_string();
            new_name.push(".");
            new_name.push(ext);
            let with_ext = PathBuf::from(new_name);
            if link_inputs::exists(&with_ext) {
                return canonical_rel(&with_ext, root).or_else(|| canonical_abs(&with_ext));
            }
        }
    }

    if link_inputs::exists(&candidate) {
        // If the candidate is a directory, try to resolve to an index file
        if link_inputs::is_dir(&candidate)
            && !has_known_js_extension(&candidate)
            && lang_hint != Some("py")
        {
            for index_name in [
                "index.ts",
                "index.tsx",
                "index.js",
                "index.jsx",
                "index.svelte",
                "index.vue",
                "index.astro",
            ] {
                let index_candidate = candidate.join(index_name);
                if link_inputs::exists(&index_candidate) {
                    return canonical_rel(&index_candidate, root)
                        .or_else(|| canonical_abs(&index_candidate));
                }
            }
        }
        canonical_rel(&candidate, root).or_else(|| canonical_abs(&candidate))
    } else {
        if lang_hint != Some("py") {
            for ts_ext in ts_esm_fallback_extensions(&candidate) {
                let ts_candidate = candidate.with_extension(ts_ext);
                if link_inputs::is_file(&ts_candidate) {
                    return canonical_rel(&ts_candidate, root)
                        .or_else(|| canonical_abs(&ts_candidate));
                }
            }
        }
        // A path that does not exist has no index file either.
        None
    }
}

fn canonical_rel(path: &Path, root: &Path) -> Option<String> {
    let p = canonicalize_cached(path)?;
    let canon_root = canonicalize_cached(root).unwrap_or_else(|| root.to_path_buf());
    p.strip_prefix(&canon_root)
        .or_else(|_| p.strip_prefix(root))
        .ok()
        .map(|q| q.to_string_lossy().to_string())
}

fn canonical_abs(path: &Path) -> Option<String> {
    canonicalize_cached(path).map(|p| p.to_string_lossy().to_string())
}

pub(crate) fn find_tsconfig(start: &Path) -> Option<PathBuf> {
    let root = link_inputs::canonicalize(start).unwrap_or_else(|_| start.to_path_buf());
    let candidate = root.join("tsconfig.json");
    if link_inputs::exists(&candidate) {
        Some(candidate)
    } else {
        link_inputs::config_above(&root, false)
    }
}

fn load_tsconfig_recursive(ts_path: &Path, seen: &mut HashSet<PathBuf>) -> Option<Value> {
    if seen.len() >= 64 || !seen.insert(link_inputs::canonicalize(ts_path).ok()?) {
        return None;
    }
    let content = link_inputs::read_source_file(ts_path).ok()?;
    let mut current: Value = parse_tsconfig_value(&content)?;

    if let Some(ext) = current.get("extends").and_then(|v| v.as_str()) {
        let base_path = if Path::new(ext).is_absolute() {
            PathBuf::from(ext)
        } else {
            ts_path
                .parent()
                .map(|p| p.join(ext))
                .unwrap_or_else(|| PathBuf::from(ext))
        };
        if link_inputs::exists(&base_path)
            && let Some(parent) = load_tsconfig_recursive(&base_path, seen)
        {
            if let (Some(child_co), Some(parent_co)) = (
                current
                    .get("compilerOptions")
                    .and_then(|v| v.as_object())
                    .cloned(),
                parent
                    .get("compilerOptions")
                    .and_then(|v| v.as_object())
                    .cloned(),
            ) {
                let merged = merge_compiler_options(&parent_co, &child_co);
                current["compilerOptions"] = Value::Object(merged);
            } else if let Some(parent_co) = parent
                .get("compilerOptions")
                .and_then(|v| v.as_object())
                .cloned()
            {
                current["compilerOptions"] = Value::Object(parent_co);
            }
        }
    }

    Some(current)
}

pub(crate) fn parse_tsconfig_value(content: &str) -> Option<Value> {
    if let Ok(v) = serde_json::from_str(content) {
        return Some(v);
    }
    if let Ok(v) = json_five::from_str::<serde_json::Value>(content) {
        return Some(v);
    }
    None
}

fn merge_compiler_options(
    parent: &serde_json::Map<String, Value>,
    child: &serde_json::Map<String, Value>,
) -> serde_json::Map<String, Value> {
    let mut merged = parent.clone();
    for (k, v) in child {
        if k == "paths" {
            let mut combined = parent
                .get("paths")
                .and_then(|v| v.as_object())
                .cloned()
                .unwrap_or_default();
            if let Some(child_paths) = v.as_object() {
                for (alias, targets) in child_paths {
                    combined.insert(alias.clone(), targets.clone());
                }
            }
            merged.insert(k.clone(), Value::Object(combined));
        } else {
            merged.insert(k.clone(), v.clone());
        }
    }
    merged
}

fn load_package_exports(root: &Path) -> Option<HashMap<String, String>> {
    let package_json_path = root.join("package.json");
    if !link_inputs::exists(&package_json_path) {
        return None;
    }

    let content = link_inputs::read_source_file(&package_json_path).ok()?;
    let json: Value = serde_json::from_str(&content).ok()?;

    let exports = json.get("exports")?;
    let mut result = HashMap::new();

    match exports {
        Value::String(path) => {
            result.insert(".".to_string(), path.clone());
        }
        Value::Object(map) => {
            for (key, value) in map {
                let export_path = match value {
                    Value::String(s) => Some(s.clone()),
                    Value::Object(conditions) => conditions
                        .get("import")
                        .or_else(|| conditions.get("require"))
                        .or_else(|| conditions.get("default"))
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string()),
                    _ => None,
                };

                if let Some(path) = export_path {
                    result.insert(key.clone(), path);
                }
            }
        }
        _ => {}
    }

    Some(result)
}

const VITE_CONFIG_NAMES: &[&str] = &[
    "vite.config.js",
    "vite.config.ts",
    "vite.config.mjs",
    "vite.config.mts",
];
const SVELTE_CONFIG_NAMES: &[&str] = &["svelte.config.js", "svelte.config.ts"];

pub(super) fn child_config_paths(dir: &Path, vite: bool) -> Vec<PathBuf> {
    let names = if vite {
        VITE_CONFIG_NAMES
    } else {
        SVELTE_CONFIG_NAMES
    };
    link_inputs::entries(dir)
        .into_iter()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .flat_map(|path| names.iter().map(move |name| path.join(name)))
        .filter(|path| path.exists())
        .collect()
}

fn load_sveltekit_aliases(root: &Path) -> HashMap<String, String> {
    let mut result = HashMap::new();

    let mut all_candidates: Vec<_> = SVELTE_CONFIG_NAMES
        .iter()
        .map(|name| root.join(name))
        .collect();
    for entry in ["apps", "packages"] {
        let dir = root.join(entry);
        let configs = child_config_paths(&dir, false);
        link_inputs::observe_child_configs(&dir, false, &configs);
        all_candidates.extend(configs);
    }

    all_candidates[SVELTE_CONFIG_NAMES.len()..].sort_unstable();
    let alias_regex = match Regex::new(r#"alias\s*:\s*\{([^}]+)\}"#) {
        Ok(re) => re,
        Err(_) => return result,
    };
    let entry_regex =
        match Regex::new(r#"['"]?(\$[a-zA-Z_][a-zA-Z0-9_]*)['"]?\s*:\s*['"]([^'"]+)['"]"#) {
            Ok(re) => re,
            Err(_) => return result,
        };

    for config_path in all_candidates {
        if !link_inputs::exists(&config_path) {
            continue;
        }

        let content = match link_inputs::read_source_file(&config_path) {
            Ok(c) => c,
            Err(_) => continue,
        };

        if let Some(caps) = alias_regex.captures(&content) {
            let alias_block = &caps[1];
            let config_dir = config_path.parent().unwrap_or(root);

            for entry_caps in entry_regex.captures_iter(alias_block) {
                let alias = entry_caps[1].to_string();
                let path_str = entry_caps[2].to_string();

                let resolved = if let Some(stripped) = path_str.strip_prefix("./") {
                    config_dir.join(stripped)
                } else {
                    config_dir.join(&path_str)
                };

                if let Ok(canonical) = link_inputs::canonicalize(&resolved)
                    && let Ok(rel) = canonical.strip_prefix(root)
                {
                    result.insert(alias, rel.to_string_lossy().to_string());
                }
            }
        }
    }

    result
}

fn load_vite_aliases(root: &Path) -> HashMap<String, PathBuf> {
    let mut result = HashMap::new();

    let mut all_candidates: Vec<_> = VITE_CONFIG_NAMES
        .iter()
        .map(|name| root.join(name))
        .collect();
    for entry in ["apps", "packages"] {
        let dir = root.join(entry);
        let configs = child_config_paths(&dir, true);
        link_inputs::observe_child_configs(&dir, true, &configs);
        all_candidates.extend(configs);
    }

    all_candidates[VITE_CONFIG_NAMES.len()..].sort_unstable();
    let alias_block_regex = match Regex::new(r#"resolve\s*:\s*\{[^}]*alias\s*:\s*\{([^}]+)\}"#) {
        Ok(re) => re,
        Err(_) => return result,
    };

    // Regex for array format: alias: [ { find: '@', replacement: '/src' }, ... ]
    let alias_array_regex = match Regex::new(r#"resolve\s*:\s*\{[^}]*alias\s*:\s*\[([^\]]+)\]"#) {
        Ok(re) => re,
        Err(_) => return result,
    };

    // Regex for array entries: { find: '@', replacement: '/src' }
    let array_entry_regex = match Regex::new(
        r#"\{\s*find\s*:\s*['"](@[a-zA-Z0-9_/-]*|\$[a-zA-Z_][a-zA-Z0-9_]*)['"].*?replacement\s*:\s*(?:['"]([^'"]+)['"]|(?:path\.)?resolve\s*\([^)]*['"]([^'"]+)['"]\s*\))"#,
    ) {
        Ok(re) => re,
        Err(_) => return result,
    };

    let entry_regex = match Regex::new(
        r#"['"]?(@[a-zA-Z0-9_/-]*|\$[a-zA-Z_][a-zA-Z0-9_]*)['"]?\s*:\s*(?:['"]([^'"]+)['"]|(?:path\.)?resolve\s*\([^)]*['"]([^'"]+)['"]\s*\))"#,
    ) {
        Ok(re) => re,
        Err(_) => return result,
    };

    let simple_alias_regex =
        match Regex::new(r#"['"](@[a-zA-Z0-9_/-]*)['"]?\s*:\s*['"]([^'"]+)['"]"#) {
            Ok(re) => re,
            Err(_) => return result,
        };

    for config_path in all_candidates {
        if !link_inputs::exists(&config_path) {
            continue;
        }

        let content = match link_inputs::read_source_file(&config_path) {
            Ok(c) => c,
            Err(_) => continue,
        };

        let config_dir = config_path.parent().unwrap_or(root);

        // Try object format: alias: { '@': './src' }
        if let Some(caps) = alias_block_regex.captures(&content) {
            let alias_block = &caps[1];

            for entry_caps in entry_regex.captures_iter(alias_block) {
                let alias = entry_caps[1].to_string();
                let path_str = entry_caps
                    .get(2)
                    .or_else(|| entry_caps.get(3))
                    .map(|m| m.as_str().to_string());

                if let Some(path_str) = path_str {
                    let resolved = if let Some(stripped) = path_str.strip_prefix("./") {
                        config_dir.join(stripped)
                    } else if path_str.starts_with('/') {
                        PathBuf::from(&path_str)
                    } else {
                        config_dir.join(&path_str)
                    };

                    let final_path = link_inputs::canonicalize(&resolved).unwrap_or(resolved);
                    result.insert(alias, final_path);
                }
            }
        }

        // Try array format: alias: [{ find: '@', replacement: './src' }]
        if let Some(caps) = alias_array_regex.captures(&content) {
            let alias_array = &caps[1];

            for entry_caps in array_entry_regex.captures_iter(alias_array) {
                let alias = entry_caps[1].to_string();
                let path_str = entry_caps
                    .get(2)
                    .or_else(|| entry_caps.get(3))
                    .map(|m| m.as_str().to_string());

                if let Some(path_str) = path_str {
                    // Skip if already found via object format
                    if result.contains_key(&alias) {
                        continue;
                    }

                    let resolved = if let Some(stripped) = path_str.strip_prefix("./") {
                        config_dir.join(stripped)
                    } else if path_str.starts_with('/') {
                        PathBuf::from(&path_str)
                    } else {
                        config_dir.join(&path_str)
                    };

                    let final_path = link_inputs::canonicalize(&resolved).unwrap_or(resolved);
                    result.insert(alias, final_path);
                }
            }
        }

        for entry_caps in simple_alias_regex.captures_iter(&content) {
            let alias = entry_caps[1].to_string();
            let path_str = entry_caps[2].to_string();

            if result.contains_key(&alias) {
                continue;
            }

            let resolved = if let Some(stripped) = path_str.strip_prefix("./") {
                config_dir.join(stripped)
            } else if path_str.starts_with('/') {
                PathBuf::from(&path_str)
            } else {
                config_dir.join(&path_str)
            };

            let final_path = link_inputs::canonicalize(&resolved).unwrap_or(resolved);
            result.insert(alias, final_path);
        }
    }

    result
}

pub(crate) fn resolve_rust_filesystem_path(
    source: &str,
    file_path: &Path,
    crate_root: &Path,
    root: &Path,
) -> Option<String> {
    let path_str = if let Some(stripped) = source.strip_prefix("include::") {
        stripped
    } else {
        source
    };

    let is_fs_path = path_str.starts_with('.')
        || path_str.starts_with('/')
        || path_str.starts_with('\\')
        || path_str.contains('/')
        || path_str.contains('\\')
        || (path_str.contains('.') && !path_str.contains("::"))
        || path_str.starts_with("env:CARGO_MANIFEST_DIR");

    if !is_fs_path {
        // Bare extensionless names (`include_str!("LICENSE")`) carry no path
        // signature at all. They are still tried against the candidate roots
        // below and only resolve when such a file actually exists — module
        // paths (`foo::bar`) are never filesystem candidates.
        if path_str.contains("::") {
            return None;
        }
    }

    let clean_path = if let Some(stripped) = path_str.strip_prefix("env:CARGO_MANIFEST_DIR") {
        stripped.trim_start_matches('/').trim_start_matches('\\')
    } else {
        path_str
    };

    let parent = file_path.parent().unwrap_or(root);

    let candidates = [
        parent.join(clean_path),
        crate_root.join(clean_path),
        root.join(clean_path),
    ];

    let current_canon = canonical_rel(file_path, root);

    for candidate in &candidates {
        if link_inputs::exists(candidate) {
            let target_path = if link_inputs::is_dir(candidate) {
                let main_rs = candidate.join("src/main.rs");
                if link_inputs::exists(&main_rs) {
                    main_rs
                } else {
                    let lib_rs = candidate.join("src/lib.rs");
                    if link_inputs::exists(&lib_rs) {
                        lib_rs
                    } else {
                        let cargo_toml = candidate.join("Cargo.toml");
                        if link_inputs::exists(&cargo_toml) {
                            cargo_toml
                        } else {
                            candidate.clone()
                        }
                    }
                }
            } else {
                candidate.clone()
            };

            if let Some(rel) =
                canonical_rel(&target_path, root).or_else(|| canonical_abs(&target_path))
            {
                if Some(&rel) == current_canon.as_ref() {
                    continue;
                }
                return Some(rel);
            }
        }
    }

    None
}

#[derive(Debug, Clone, Default)]
struct DirEntries {
    files: HashSet<String>,
    dirs: HashSet<String>,
}

#[derive(Default)]
pub(crate) struct FileModDeclarations {
    pub(crate) declared_names: HashSet<String>,
    pub(crate) path_decls: HashMap<String, PathBuf>,
    pub(crate) resolved_mods: HashMap<String, PathBuf>,
    pub(crate) use_imports: HashMap<String, String>,
}

#[derive(Default)]
struct RustResolverCache {
    dir_entries: Memo<PathBuf, Arc<DirEntries>>,
    pub_use_reexports: Memo<PathBuf, Arc<Vec<(String, String)>>>,
    reexported_modules: Memo<(PathBuf, String, usize), Option<PathBuf>>,
    reexported_items: Memo<(PathBuf, String, Option<PathBuf>, usize), Option<PathBuf>>,
    glob_bindings: Memo<(PathBuf, PathBuf), Arc<ExportBindingMap>>,
    public_items: Memo<(PathBuf, PathBuf), Arc<HashSet<String>>>,
    local_mod_decls: Memo<PathBuf, Arc<HashSet<String>>>,
    file_mod_decls: Memo<PathBuf, Arc<FileModDeclarations>>,
    declaring_parents: Memo<(PathBuf, PathBuf), Option<(PathBuf, String)>>,
    crate_roots: Memo<PathBuf, Option<PathBuf>>,
    above_manifests: Memo<PathBuf, Option<PathBuf>>,
    nearest_manifests: Memo<(PathBuf, PathBuf), Option<PathBuf>>,
    crate_manifests: Memo<PathBuf, Option<crate::analyzer::cargo_manifest::CrateManifest>>,
    path_dependencies: Memo<PathBuf, Arc<Vec<crate::analyzer::cargo_manifest::PathDependency>>>,
    declared_dependencies: Memo<PathBuf, Arc<HashSet<String>>>,
    workspace_roots: Memo<(PathBuf, PathBuf), Option<PathBuf>>,
    workspace_members:
        Memo<(PathBuf, PathBuf), Option<Arc<crate::analyzer::cargo_manifest::CargoWorkspaceIndex>>>,
    canonical_paths: Memo<PathBuf, Option<PathBuf>>,
}

/// One scan's resolver facts. Overlapping scans must not share it: directory
/// listings and parsed manifests are not revalidated, so a neighbor scan that
/// keeps a process-global cache alive would serve stale edges after an edit.
#[derive(Clone)]
pub(crate) struct RustResolverCacheHandle {
    cache: Arc<Mutex<RustResolverCache>>,
}

thread_local! {
    static RUST_RESOLVER_CACHE: RefCell<Option<RustResolverCacheHandle>> = const { RefCell::new(None) };
}

pub(crate) struct RustResolverScanScope {
    previous: Option<RustResolverCacheHandle>,
}

pub(crate) fn enter_rust_resolver_scan_scope() -> RustResolverScanScope {
    let previous = RUST_RESOLVER_CACHE.with(|slot| slot.borrow().clone());
    if previous.is_none() {
        RUST_RESOLVER_CACHE.with(|slot| {
            *slot.borrow_mut() = Some(RustResolverCacheHandle {
                cache: Arc::new(Mutex::new(RustResolverCache::default())),
            });
        });
    }
    RustResolverScanScope { previous }
}

impl Drop for RustResolverScanScope {
    fn drop(&mut self) {
        let previous = self.previous.take();
        RUST_RESOLVER_CACHE.with(|slot| *slot.borrow_mut() = previous);
    }
}

pub(crate) fn current_rust_resolver_cache() -> Option<RustResolverCacheHandle> {
    RUST_RESOLVER_CACHE.with(|slot| slot.borrow().clone())
}

/// Install this scan's cache on a worker thread. `thread::scope` does not
/// inherit thread-locals, and a worker that missed the binding would recompute
/// rather than observe another scan's facts.
#[cfg(test)]
pub(crate) struct RustResolverCacheBinding {
    previous: Option<RustResolverCacheHandle>,
}

#[cfg(test)]
pub(crate) fn bind_rust_resolver_cache(
    cache: Option<RustResolverCacheHandle>,
) -> RustResolverCacheBinding {
    let previous = RUST_RESOLVER_CACHE.with(|slot| slot.replace(cache));
    RustResolverCacheBinding { previous }
}

#[cfg(test)]
impl Drop for RustResolverCacheBinding {
    fn drop(&mut self) {
        let previous = self.previous.take();
        RUST_RESOLVER_CACHE.with(|slot| *slot.borrow_mut() = previous);
    }
}

type Memo<K, V> = HashMap<K, V>;

/// Rust bindings and edges run in one root capture. A memo hit can use the
/// probes already recorded by the first computation.
fn memo<K, V>(
    field: impl Fn(&mut RustResolverCache) -> &mut Memo<K, V>,
    key: K,
    compute: impl FnOnce() -> V,
) -> V
where
    K: std::hash::Hash + Eq,
    V: Clone,
{
    let Some(handle) = current_rust_resolver_cache() else {
        return compute();
    };
    let cached = handle
        .cache
        .lock()
        .ok()
        .and_then(|mut cache| field(&mut cache).get(&key).cloned());
    if let Some(value) = cached {
        return value;
    }
    let value = compute();
    if let Ok(mut cache) = handle.cache.lock() {
        field(&mut cache).insert(key, value.clone());
    }
    value
}

fn canonicalize_cached(path: &Path) -> Option<PathBuf> {
    // JS/Python can use this helper during isolated file captures.
    if link_inputs::capturing_file() {
        return link_inputs::canonicalize(path).ok();
    }
    memo(
        |cache| &mut cache.canonical_paths,
        path.to_path_buf(),
        || link_inputs::canonicalize(path).ok(),
    )
}

fn get_dir_entries(dir: &Path) -> Arc<DirEntries> {
    memo(
        |cache| &mut cache.dir_entries,
        dir.to_path_buf(),
        || {
            let mut entries = DirEntries::default();
            if let Ok(read_dir) = link_inputs::entries(dir) {
                for entry in read_dir {
                    let file_name = entry.file_name();
                    let Some(name) = file_name.to_str() else {
                        continue;
                    };
                    let path = entry.path();
                    let is_file = path.is_file();
                    let is_dir = !is_file && path.is_dir();
                    if is_file {
                        entries.files.insert(name.to_string());
                    }
                    if is_dir {
                        entries.dirs.insert(name.to_string());
                    }
                }
            }

            Arc::new(entries)
        },
    )
}

fn has_case_exact_file(dir: &Path, file_name: &str) -> bool {
    let found = case_exact_file(dir, file_name);
    link_inputs::observe_case_exact(&dir.join(file_name), false, found);
    found
}

fn has_case_exact_dir(dir: &Path, dir_name: &str) -> bool {
    let found = get_dir_entries(dir).dirs.contains(dir_name);
    link_inputs::observe_case_exact(&dir.join(dir_name), true, found);
    found
}

pub(super) fn case_exact_file(dir: &Path, name: &str) -> bool {
    get_dir_entries(dir).files.contains(name)
}

pub(super) fn rust_source_names(dir: &Path) -> Vec<String> {
    let entries = get_dir_entries(dir);
    let mut names: Vec<_> = entries
        .files
        .iter()
        .filter(|name| name.ends_with(".rs"))
        .cloned()
        .collect();
    names.sort_unstable();
    names
}

pub(crate) fn find_nearest_crate_manifest_cached(path: &Path, root: &Path) -> Option<PathBuf> {
    let start_dir = if path.extension().is_some() || link_inputs::is_file(path) {
        path.parent()?.to_path_buf()
    } else {
        path.to_path_buf()
    };
    let key = (start_dir.clone(), root.to_path_buf());
    memo(
        |cache| &mut cache.nearest_manifests,
        key,
        || crate::analyzer::cargo_manifest::find_nearest_crate_manifest(&start_dir, root),
    )
}

pub(crate) fn parse_crate_manifest_cached(
    manifest_path: &Path,
) -> Option<crate::analyzer::cargo_manifest::CrateManifest> {
    memo(
        |cache| &mut cache.crate_manifests,
        manifest_path.to_path_buf(),
        || crate::analyzer::cargo_manifest::parse_crate_manifest(manifest_path).ok(),
    )
}

fn parse_path_dependencies_cached(
    manifest_path: &Path,
) -> Arc<Vec<crate::analyzer::cargo_manifest::PathDependency>> {
    memo(
        |cache| &mut cache.path_dependencies,
        manifest_path.to_path_buf(),
        || {
            Arc::new(crate::analyzer::cargo_manifest::parse_path_dependencies(
                manifest_path,
            ))
        },
    )
}

pub(crate) fn resolve_rust_import(
    source: &str,
    file_path: &Path,
    crate_root: &Path,
    root: &Path,
) -> Option<String> {
    // Handle mod declarations: mod::foo or mod::path:foo.rs
    if source.starts_with("mod::") {
        let remainder = source.strip_prefix("mod::")?;

        // Determine the directory to search for the module
        // For mod.rs, lib.rs, main.rs: search in the same directory
        // For other files like foo.rs: search in foo/ directory
        let file_name = file_path.file_name()?.to_str()?;
        let parent = file_path.parent()?;

        let search_dir = if file_name == "mod.rs" || file_name == "lib.rs" || file_name == "main.rs"
        {
            parent.to_path_buf()
        } else {
            // For foo.rs, submodules are in foo/ directory
            let stem = file_path.file_stem()?.to_str()?;
            parent.join(stem)
        };

        let module_path = if let Some(explicit_path) = remainder.strip_prefix("path:") {
            // #[path = "foo.rs"] mod bar; -> resolve the explicit path
            let resolved = parent.join(explicit_path);
            if link_inputs::exists(&resolved) {
                Some(resolved)
            } else {
                None
            }
        } else {
            // Regular mod foo; -> check for foo.rs or foo/mod.rs (case-exact)
            let mod_name = remainder;
            let file_candidate = format!("{mod_name}.rs");

            if has_case_exact_file(&search_dir, &file_candidate) {
                Some(search_dir.join(&file_candidate))
            } else if has_case_exact_dir(&search_dir, mod_name)
                && has_case_exact_file(&search_dir.join(mod_name), "mod.rs")
            {
                Some(search_dir.join(mod_name).join("mod.rs"))
            } else if has_case_exact_file(parent, &file_candidate) {
                // Also check in parent dir for foo.rs (for lib.rs/main.rs importing sibling modules)
                Some(parent.join(&file_candidate))
            } else if has_case_exact_dir(parent, mod_name)
                && has_case_exact_file(&parent.join(mod_name), "mod.rs")
            {
                Some(parent.join(mod_name).join("mod.rs"))
            } else {
                None
            }
        };

        return module_path.and_then(|p| canonical_rel(&p, root));
    }

    // Handle filesystem paths (include_str!, include_bytes!, build.rs reads, rerun-if-changed)
    if let Some(resolved) = resolve_rust_filesystem_path(source, file_path, crate_root, root) {
        return Some(resolved);
    }

    if source.starts_with("std::") || source.starts_with("core::") || source.starts_with("alloc::")
    {
        return None;
    }

    let module_path = if source.starts_with("crate::") {
        let remainder = source.strip_prefix("crate::")?;
        resolve_rust_module_path(remainder, crate_root)
    } else if source.starts_with("super::") {
        let mut remainder = source;
        let mut cur_file = Some(file_path.to_path_buf());
        let mut target_dir = rust_file_module_dir(file_path)?;
        // `super::super` is two climbs. Stopping when the remainder is the bare
        // word `super` (no trailing `::`) leaves the walk one module short, so
        // the hop records the intermediate file beside the real ancestor.
        loop {
            let next_remainder = if let Some(rest) = remainder.strip_prefix("super::") {
                rest
            } else if remainder == "super" {
                ""
            } else {
                break;
            };
            if let Some(parent_file) = cur_file
                .as_deref()
                .and_then(|f| find_declaring_parent_module(f, crate_root))
            {
                target_dir = rust_file_module_dir(&parent_file)?;
                cur_file = Some(parent_file);
            } else {
                target_dir = target_dir.parent()?.to_path_buf();
                cur_file = find_module_entry_file(&target_dir);
            }
            remainder = next_remainder;
        }
        let parent_file = cur_file.filter(|pf| {
            canonicalize_cached(pf).as_deref() != canonicalize_cached(file_path).as_deref()
        });
        let check_parent_submodule = |sub: &str| -> Option<PathBuf> {
            let first = sub
                .split("::")
                .next()
                .unwrap_or(sub)
                .split_once(" as ")
                .map(|(s, _)| s.trim())
                .unwrap_or_else(|| sub.split("::").next().unwrap_or(sub).trim());
            if let Some(pf) = parent_file.as_deref() {
                if let Some(decl_path) = get_file_mod_declarations(pf).path_decls.get(first) {
                    let rest_segs: Vec<&str> = sub.split("::").skip(1).collect();
                    if rest_segs.is_empty() {
                        return Some(decl_path.clone());
                    }
                    if let Some(sub_dir) = rust_file_module_dir(decl_path) {
                        return resolve_rust_module_path(&rest_segs.join("::"), &sub_dir)
                            .or_else(|| Some(decl_path.clone()));
                    }
                    return Some(decl_path.clone());
                }
                if let Some(reexp) = resolve_reexported_module_in_file(pf, first, 0) {
                    return Some(reexp);
                }
            }
            resolve_rust_module_path(sub, &target_dir)
        };
        if remainder.is_empty() {
            // The path named a module and nothing after it (`super::super`).
            parent_file
        } else if remainder.starts_with('{') && remainder.ends_with('}') {
            let inner = &remainder[1..remainder.len() - 1];
            let expanded = crate::analyzer::rust::expand_use_brace_paths("", inner);
            let mut submodule_targets = Vec::new();
            for (sub_path, _orig, _alias) in &expanded {
                if sub_path.is_empty() || sub_path == "self" {
                    continue;
                }
                if let Some(sub_mod) = check_parent_submodule(sub_path)
                    && !submodule_targets.contains(&sub_mod)
                {
                    submodule_targets.push(sub_mod);
                }
            }
            if submodule_targets.len() == 1 {
                Some(submodule_targets.remove(0))
            } else if submodule_targets.is_empty() && !expanded.is_empty() {
                parent_file
            } else {
                None
            }
        } else {
            check_parent_submodule(remainder).or_else(|| {
                let trimmed = remainder
                    .split_once(" as ")
                    .map(|(s, _)| s.trim())
                    .unwrap_or_else(|| remainder.trim());
                if !trimmed.is_empty()
                    && trimmed != "*"
                    && !trimmed.starts_with('{')
                    && !trimmed.contains("::")
                {
                    parent_file
                        .as_deref()
                        .and_then(|pf| resolve_reexported_item_in_file(pf, trimmed, Some(root), 0))
                        .or(parent_file)
                } else {
                    None
                }
            })
        }
    } else if source.starts_with("self::") {
        let remainder = source.strip_prefix("self::")?;
        let current_dir = rust_file_module_dir(file_path)?;
        resolve_rust_module_path(remainder, &current_dir)
    } else {
        if let Some(resolved) = resolve_cross_crate_import(source, file_path, crate_root, root) {
            return Some(resolved);
        }
        if !source.contains("::") {
            return None;
        }
        // a bare `use foo::Bar;` that didn't resolve as a workspace
        // member or a `path = "../foo"` dependency above still isn't
        // automatically a *local* module. If `foo` is a dependency this
        // crate's own manifest actually declares (registry or otherwise) and
        // there is no explicit `mod foo;` bringing a same-named local file
        // into the module tree, falling through to resolve_rust_module_path
        // below would coincidentally match an unrelated local file that
        // merely happens to share the dependency's name (e.g. a local
        // `rmp.rs` shadowing the `rmp` crate). Refuse that coincidental
        // match and report unresolved-external instead.
        let head = source.split("::").next().unwrap_or(source);
        if is_declared_external_dependency(head, crate_root, root)
            && !has_local_mod_declaration(head, crate_root)
        {
            return None;
        }
        resolve_rust_module_path(source, crate_root)
    };

    module_path.and_then(|p| canonical_rel(&p, root))
}

fn cargo_workspace_index(
    crate_root: &Path,
    root: &Path,
) -> Option<Arc<crate::analyzer::cargo_manifest::CargoWorkspaceIndex>> {
    let ws_root = find_workspace_root_dir(crate_root, root)?;
    let ws_root_canon = canonicalize_cached(&ws_root).unwrap_or_else(|| ws_root.clone());

    let key = (ws_root_canon, canonicalize_cached(root)?);
    memo(
        |cache| &mut cache.workspace_members,
        key,
        || {
            crate::analyzer::cargo_manifest::CargoWorkspaceIndex::build(&ws_root, root)
                .ok()
                .map(Arc::new)
        },
    )
}

fn find_workspace_root_dir(crate_root: &Path, root: &Path) -> Option<PathBuf> {
    let key = (crate_root.to_path_buf(), root.to_path_buf());
    memo(
        |cache| &mut cache.workspace_roots,
        key,
        || find_workspace_root_dir_uncached(crate_root, root),
    )
}

fn find_workspace_root_dir_uncached(crate_root: &Path, root: &Path) -> Option<PathBuf> {
    let root = canonicalize_cached(root)?;
    let start = canonicalize_cached(crate_root)?;
    for directory in start.ancestors().take_while(|dir| dir.starts_with(&root)) {
        if has_case_exact_file(directory, "Cargo.toml")
            && let Ok(content) = link_inputs::read_source_file(directory.join("Cargo.toml"))
            && content.contains("[workspace]")
        {
            return Some(directory.to_owned());
        }
    }

    None
}

fn resolve_crate_manifest_import(
    member: &crate::analyzer::cargo_manifest::CrateManifest,
    crate_ident: &str,
    remainder: &str,
    root: &Path,
) -> Option<String> {
    let matches = member.lib_name.as_deref() == Some(crate_ident)
        || member.package_name == crate_ident
        || member.package_name.replace('-', "_") == crate_ident
        || member
            .targets
            .iter()
            .any(|t| t.kind == TargetKind::Lib && t.name == crate_ident);

    if !matches {
        return None;
    }

    let target = member
        .targets
        .iter()
        .find(|t| t.kind == TargetKind::Lib)
        .or_else(|| member.targets.iter().find(|t| t.kind == TargetKind::Bin))?;

    let lib_path = &target.path;
    let search_dir = lib_path.parent()?;

    if !remainder.is_empty()
        && let Some(mod_file) = resolve_rust_module_path(remainder, search_dir)
    {
        return canonical_rel(&mod_file, root);
    }

    canonical_rel(lib_path, root)
}

pub(crate) fn resolve_cross_crate_import(
    source: &str,
    _file_path: &Path,
    crate_root: &Path,
    root: &Path,
) -> Option<String> {
    let (crate_ident, remainder) = match source.split_once("::") {
        Some((c, r)) => (c, r),
        None => (source, ""),
    };

    if let Some(index) = cargo_workspace_index(crate_root, root)
        && let Some(manifest) = find_nearest_crate_manifest_cached(crate_root, root)
        && let Some(manifest) = canonicalize_cached(&manifest)
        && let Some(libraries) = index.dependency(&manifest, crate_ident)
    {
        if libraries.len() != 1 {
            return None;
        }
        let lib = libraries.first()?;
        let file =
            resolve_rust_module_path(remainder, lib.parent()?).unwrap_or_else(|| lib.clone());
        return canonical_rel(&file, root);
    }

    // crate pulled in via a `path = "../foo"` dependency declared on the
    // importing crate's OWN manifest, without being listed under
    // `[workspace].members` (wezterm-style: termwiz, mux, codec are wired
    // together purely through path deps). `get_workspace_members` above only
    // ever sees `[workspace].members`, so this never resolved before.
    if let Some(resolved) = resolve_path_dependency_import(crate_ident, remainder, crate_root, root)
    {
        return Some(resolved);
    }

    // Single-package manifest whose own `[lib]` target is imported by crate
    // name from a `[[bin]]` or `tests/` target in the same package.
    if !has_local_mod_declaration(crate_ident, crate_root)
        && let Some(manifest_path) = find_nearest_crate_manifest_cached(crate_root, root)
        && let Some(manifest) = parse_crate_manifest_cached(&manifest_path)
        && manifest.targets.iter().any(|t| t.kind == TargetKind::Lib)
        && let Some(resolved) =
            resolve_crate_manifest_import(&manifest, crate_ident, remainder, root)
    {
        return Some(resolved);
    }

    None
}

/// Resolve `crate_ident::remainder` against the path dependencies declared on
/// the nearest Cargo.toml above `crate_root` — the fallback for crates
/// that participate via `path = "../foo"` without being workspace members.
fn resolve_path_dependency_import(
    crate_ident: &str,
    remainder: &str,
    crate_root: &Path,
    root: &Path,
) -> Option<String> {
    let manifest_path = find_nearest_crate_manifest_cached(crate_root, root)?;
    let deps = parse_path_dependencies_cached(&manifest_path);
    let dep = deps.iter().find(|d| d.name == crate_ident)?;

    let dep_manifest = dep.crate_dir.join("Cargo.toml");
    let lib_path = has_case_exact_file(&dep.crate_dir, "Cargo.toml")
        .then(|| parse_crate_manifest_cached(&dep_manifest))
        .flatten()
        .and_then(|manifest| {
            manifest
                .targets
                .into_iter()
                .find(|t| t.kind == TargetKind::Lib)
                .map(|t| t.path)
        })
        .unwrap_or_else(|| dep.crate_dir.join("src/lib.rs"));

    if !remainder.is_empty()
        && let Some(search_dir) = lib_path.parent()
        && let Some(mod_file) = resolve_rust_module_path(remainder, search_dir)
    {
        return canonical_rel(&mod_file, root);
    }

    canonical_rel(&lib_path, root)
}

fn get_declared_dependencies(manifest_path: &Path) -> Arc<HashSet<String>> {
    memo(
        |cache| &mut cache.declared_dependencies,
        manifest_path.to_path_buf(),
        || {
            let mut deps = HashSet::new();
            if let Ok(content) = link_inputs::read_source_file(manifest_path)
                && let Ok(value) = toml::from_str::<toml::Value>(&content)
            {
                for table_name in ["dependencies", "dev-dependencies", "build-dependencies"] {
                    let Some(table) = value.get(table_name).and_then(toml::Value::as_table) else {
                        continue;
                    };
                    for key in table.keys() {
                        deps.insert(key.replace('-', "_"));
                    }
                }
            }

            Arc::new(deps)
        },
    )
}

/// does the importing crate's own manifest declare `ident` as a
/// dependency (registry or path — either way, the identifier belongs to an
/// external crate, not a local module)?
pub(crate) fn is_declared_external_dependency(ident: &str, crate_root: &Path, root: &Path) -> bool {
    let Some(manifest_path) = find_nearest_crate_manifest_cached(crate_root, root) else {
        return false;
    };
    get_declared_dependencies(&manifest_path).contains(ident)
}

fn get_local_mod_declarations(crate_root: &Path) -> Arc<HashSet<String>> {
    memo(
        |cache| &mut cache.local_mod_decls,
        crate_root.to_path_buf(),
        || {
            let mut mods = HashSet::new();
            for entry_name in ["lib.rs", "main.rs", "mod.rs"] {
                if !has_case_exact_file(crate_root, entry_name) {
                    continue;
                }
                let path = crate_root.join(entry_name);
                let Ok(content) = link_inputs::read_source_file(&path) else {
                    continue;
                };
                collect_declared_mods(&content, &mut mods);
            }

            Arc::new(mods)
        },
    )
}

/// is there an explicit `mod <ident>;` (or `pub mod <ident>;` /
/// `pub(crate) mod <ident>;`) declaration in one of the crate's likely
/// module-tree entry files? A real local module is always brought into scope
/// this way; a bare filesystem coincidence (a local file sharing a
/// dependency's name) never is.
pub(crate) fn has_local_mod_declaration(ident: &str, crate_root: &Path) -> bool {
    get_local_mod_declarations(crate_root).contains(ident)
}

fn collect_declared_mods(content: &str, out: &mut HashSet<String>) {
    let stripped =
        crate::semantic::rust::strip_comments(&crate::analyzer::rust::strip_string_spans(
            &crate::analyzer::rust::strip_cfg_test_modules(content),
        ));
    for caps in crate::analyzer::regexes::regex_rust_mod_decl().captures_iter(&stripped) {
        if let Some(m) = caps.get(2) {
            out.insert(m.as_str().to_string());
        }
    }
    for line in stripped.lines() {
        let trimmed = line.trim_start();
        let after_mod = trimmed
            .strip_prefix("pub(crate) mod ")
            .or_else(|| trimmed.strip_prefix("pub(super) mod "))
            .or_else(|| trimmed.strip_prefix("pub mod "))
            .or_else(|| trimmed.strip_prefix("mod "));
        let Some(rest) = after_mod else {
            continue;
        };
        let rest = rest.trim_start();
        let ident_end = rest
            .find(|c: char| c == ';' || c == '{' || c.is_whitespace())
            .unwrap_or(rest.len());
        let ident = &rest[..ident_end];
        if !ident.is_empty() {
            out.insert(ident.to_string());
        }
    }
    // The strip above drops external `#[cfg(test)] mod name;` with its path.
    // The name is still a module this crate declares.
    for decl in crate::analyzer::rust::cfg_test_external_mod_declarations(content) {
        out.insert(decl.name);
    }
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn keyword_at(content: &str, i: usize, keyword: &str) -> bool {
    let bytes = content.as_bytes();
    let kw = keyword.as_bytes();
    if i + kw.len() > bytes.len() || &bytes[i..i + kw.len()] != kw {
        return false;
    }
    let after = i + kw.len();
    after == bytes.len() || !is_ident_byte(bytes[after])
}

fn try_skip_comment(content: &str, i: usize) -> Option<usize> {
    let bytes = content.as_bytes();
    if i + 1 >= bytes.len() || bytes[i] != b'/' {
        return None;
    }
    if bytes[i + 1] == b'/' {
        let mut j = i + 2;
        while j < bytes.len() && bytes[j] != b'\n' {
            j += 1;
        }
        return Some(j);
    }
    if bytes[i + 1] == b'*' {
        let mut j = i + 2;
        while j + 1 < bytes.len() && !(bytes[j] == b'*' && bytes[j + 1] == b'/') {
            j += 1;
        }
        return Some((j + 2).min(bytes.len()));
    }
    None
}

/// Skip a string or raw-string literal starting at `i`. Returns `None` when
/// `i` is an identifier that merely starts with `b` or `r`.
fn try_skip_string(content: &str, i: usize) -> Option<usize> {
    let bytes = content.as_bytes();
    let n = bytes.len();
    if i >= n {
        return None;
    }
    let mut j = i;
    if bytes[j] == b'b' {
        if j + 1 < n && (bytes[j + 1] == b'"' || bytes[j + 1] == b'r') {
            j += 1;
        } else {
            return None;
        }
    }
    if j < n && bytes[j] == b'r' {
        let mut k = j + 1;
        let mut hashes = 0usize;
        while k < n && bytes[k] == b'#' {
            hashes += 1;
            k += 1;
        }
        if k >= n || bytes[k] != b'"' {
            return None;
        }
        k += 1;
        while k < n {
            if bytes[k] == b'"' {
                let mut seen = 0usize;
                while seen < hashes && k + 1 + seen < n && bytes[k + 1 + seen] == b'#' {
                    seen += 1;
                }
                if seen == hashes {
                    return Some(k + 1 + hashes);
                }
            }
            k += 1;
        }
        return Some(n);
    }
    if j < n && bytes[j] == b'"' {
        j += 1;
        while j < n {
            if bytes[j] == b'\\' {
                j += 1;
                if j < n {
                    j += 1;
                }
                continue;
            }
            if bytes[j] == b'"' {
                return Some(j + 1);
            }
            j += 1;
        }
        return Some(n);
    }
    None
}

fn try_skip_char_or_lifetime(content: &str, i: usize) -> Option<usize> {
    let bytes = content.as_bytes();
    if i >= bytes.len() || bytes[i] != b'\'' {
        return None;
    }
    // A lifetime has no closing quote: only its mark is skipped.
    skip_char_literal(content, i).or(Some(i + 1))
}

fn try_read_attribute(content: &str, i: usize) -> Option<(String, usize)> {
    let bytes = content.as_bytes();
    if i + 1 >= bytes.len() || bytes[i] != b'#' || bytes[i + 1] != b'[' {
        return None;
    }
    let mut j = i + 2;
    let mut depth = 1i32;
    while j < bytes.len() {
        if let Some(next) = try_skip_string(content, j) {
            j = next;
            continue;
        }
        if let Some(next) = try_skip_comment(content, j) {
            j = next;
            continue;
        }
        match bytes[j] {
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                j += 1;
                if depth == 0 {
                    return Some((content[i..j].to_string(), j));
                }
                continue;
            }
            _ => {}
        }
        j += 1;
    }
    None
}

fn path_attr_value(attr: &str) -> Option<String> {
    let bytes = attr.as_bytes();
    let mut i = 0;
    while i + 4 <= bytes.len() {
        let boundary_ok = i == 0 || !is_ident_byte(bytes[i - 1]);
        if boundary_ok
            && &bytes[i..i + 4] == b"path"
            && (i + 4 == bytes.len() || !is_ident_byte(bytes[i + 4]))
        {
            let mut j = i + 4;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'=' {
                j += 1;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < bytes.len() && bytes[j] == b'"' {
                    j += 1;
                    let start = j;
                    while j < bytes.len() && bytes[j] != b'"' && bytes[j] != b'\\' {
                        j += 1;
                    }
                    if j < bytes.len() && bytes[j] == b'"' {
                        return Some(attr[start..j].to_string());
                    }
                }
            }
        }
        i += 1;
    }
    None
}

fn skip_visibility(content: &str, i: usize) -> usize {
    if !keyword_at(content, i, "pub") {
        return i;
    }
    let bytes = content.as_bytes();
    let mut j = i + 3;
    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
        j += 1;
    }
    if j < bytes.len() && bytes[j] == b'(' {
        let mut depth = 1i32;
        j += 1;
        while j < bytes.len() && depth > 0 {
            match bytes[j] {
                b'(' => depth += 1,
                b')' => depth -= 1,
                _ => {}
            }
            j += 1;
        }
    }
    j
}

fn skip_ascii_ws(bytes: &[u8], mut j: usize) -> usize {
    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
        j += 1;
    }
    j
}

/// External `mod name;` declarations. `#[path = "..."]` is read from text that
/// still contains the string literal, and it may sit before or after any other
/// outer attribute. `strip_string_spans` turns `"audio_retention.rs"` into
/// spaces, so a regex on that text stores an empty path and the leaf stop
/// returns the declaring file.
fn scan_external_mod_decls(content: &str) -> Vec<(String, Option<String>)> {
    let bytes = content.as_bytes();
    let n = bytes.len();
    let mut i = 0;
    let mut attrs: Vec<String> = Vec::new();
    let mut out = Vec::new();
    while i < n {
        if bytes[i].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if let Some(next) = try_skip_comment(content, i) {
            i = next;
            continue;
        }
        if let Some(next) = try_skip_string(content, i) {
            attrs.clear();
            i = next;
            continue;
        }
        if bytes[i] == b'\''
            && let Some(next) = try_skip_char_or_lifetime(content, i)
        {
            attrs.clear();
            i = next;
            continue;
        }
        if let Some((attr, next)) = try_read_attribute(content, i) {
            attrs.push(attr);
            i = next;
            continue;
        }
        if keyword_at(content, i, "pub") {
            i = skip_visibility(content, i);
            continue;
        }
        if keyword_at(content, i, "mod") {
            let mut j = skip_ascii_ws(bytes, i + 3);
            if j < n && (bytes[j].is_ascii_alphabetic() || bytes[j] == b'_') {
                let start = j;
                j += 1;
                while j < n && is_ident_byte(bytes[j]) {
                    j += 1;
                }
                let name = content[start..j].to_string();
                let k = skip_ascii_ws(bytes, j);
                if k < n && bytes[k] == b';' {
                    let path = attrs.iter().find_map(|attr| path_attr_value(attr));
                    out.push((name, path.filter(|value| !value.is_empty())));
                    attrs.clear();
                    i = k + 1;
                    continue;
                }
            }
            attrs.clear();
            i = j;
            continue;
        }
        attrs.clear();
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            i += 1;
            while i < n && is_ident_byte(bytes[i]) {
                i += 1;
            }
            continue;
        }
        i += 1;
    }
    out
}

pub(crate) fn get_file_mod_declarations(mod_file: &Path) -> Arc<FileModDeclarations> {
    memo(
        |cache| &mut cache.file_mod_decls,
        mod_file.to_path_buf(),
        || {
            let mut decls = FileModDeclarations::default();
            if let (Some(parent), Some(file_name)) = (
                mod_file.parent(),
                mod_file.file_name().and_then(|n| n.to_str()),
            ) && let Ok(content) = link_inputs::read_to_string_within(parent, mod_file)
            {
                let cfg_kept = crate::analyzer::rust::strip_cfg_test_modules(&content);
                let stripped = crate::semantic::rust::strip_comments(
                    &crate::analyzer::rust::strip_string_spans(&cfg_kept),
                );
                let search_dir = if matches!(file_name, "mod.rs" | "lib.rs" | "main.rs") {
                    parent.to_path_buf()
                } else if let Some(stem) = mod_file.file_stem().and_then(|s| s.to_str()) {
                    parent.join(stem)
                } else {
                    parent.to_path_buf()
                };

                // cfg_kept has already dropped each external `#[cfg(test)]` module
                // together with that module's `#[path]`, so the path cannot attach to
                // the next declaration. Put those declarations back from the original
                // text, each with its own path.
                let mut found = scan_external_mod_decls(&cfg_kept);
                for decl in crate::analyzer::rust::cfg_test_external_mod_declarations(&content) {
                    if found.iter().any(|(name, _)| name == &decl.name) {
                        continue;
                    }
                    found.push((decl.name, decl.path));
                }

                for (mod_name, path_attr) in found {
                    decls.declared_names.insert(mod_name.clone());

                    if let Some(explicit_rel) = path_attr.as_deref() {
                        let resolved_raw = parent.join(explicit_rel);
                        let exists_exact = resolved_raw
                            .parent()
                            .zip(resolved_raw.file_name().and_then(|n| n.to_str()))
                            .is_some_and(|(dir, fname)| has_case_exact_file(dir, fname));
                        if exists_exact {
                            let canon = canonicalize_cached(&resolved_raw)
                                .unwrap_or_else(|| resolved_raw.clone());
                            decls.path_decls.insert(mod_name.clone(), canon.clone());
                            decls.resolved_mods.insert(mod_name, canon);
                        }
                    } else {
                        let file_candidate = format!("{mod_name}.rs");
                        let resolved_raw = if has_case_exact_file(&search_dir, &file_candidate) {
                            Some(search_dir.join(&file_candidate))
                        } else if has_case_exact_dir(&search_dir, &mod_name)
                            && has_case_exact_file(&search_dir.join(&mod_name), "mod.rs")
                        {
                            Some(search_dir.join(&mod_name).join("mod.rs"))
                        } else if matches!(file_name, "mod.rs" | "lib.rs" | "main.rs")
                            && has_case_exact_file(parent, &file_candidate)
                        {
                            Some(parent.join(&file_candidate))
                        } else if matches!(file_name, "mod.rs" | "lib.rs" | "main.rs")
                            && has_case_exact_dir(parent, &mod_name)
                            && has_case_exact_file(&parent.join(&mod_name), "mod.rs")
                        {
                            Some(parent.join(&mod_name).join("mod.rs"))
                        } else {
                            None
                        };
                        if let Some(raw_p) = resolved_raw {
                            let canon = canonicalize_cached(&raw_p).unwrap_or(raw_p);
                            decls.resolved_mods.insert(mod_name, canon);
                        }
                    }
                }

                for caps in crate::analyzer::regexes::regex_rust_use().captures_iter(&stripped) {
                    let raw = caps.get(1).map(|m| m.as_str()).unwrap_or("").trim();
                    if raw.is_empty() {
                        continue;
                    }
                    if raw.contains('{') && raw.contains('}') {
                        if let Some((prefix, braces)) =
                            crate::analyzer::rust::split_use_prefix_and_braces(raw)
                        {
                            for (source, _orig, alias) in
                                crate::analyzer::rust::expand_use_brace_paths(prefix, braces)
                            {
                                if !alias.is_empty() && alias != "*" {
                                    decls.use_imports.entry(alias).or_insert(source);
                                }
                            }
                        }
                    } else if let Some((path, alias)) = raw.split_once(" as ") {
                        let alias = alias.trim();
                        if !alias.is_empty() && alias != "_" {
                            decls
                                .use_imports
                                .entry(alias.to_string())
                                .or_insert_with(|| path.trim().to_string());
                        }
                    } else {
                        let name = raw.rsplit("::").next().unwrap_or(raw).trim();
                        if !name.is_empty() && name != "self" && name != "*" {
                            decls
                                .use_imports
                                .entry(name.to_string())
                                .or_insert_with(|| raw.to_string());
                        }
                    }
                }
            }

            Arc::new(decls)
        },
    )
}

fn find_declaring_parent_and_name(
    file_path: &Path,
    crate_root: &Path,
) -> Option<(PathBuf, String)> {
    let file_canon = canonicalize_cached(file_path).unwrap_or_else(|| file_path.to_path_buf());
    let key = (file_canon.clone(), crate_root.to_owned());
    memo(
        |cache| &mut cache.declaring_parents,
        key,
        || {
            let crate_root_canon =
                canonicalize_cached(crate_root).unwrap_or_else(|| crate_root.to_path_buf());
            let file_name = file_canon
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("");
            if file_canon.parent() == Some(crate_root_canon.as_path())
                && matches!(file_name, "lib.rs" | "main.rs")
            {
                return None;
            }

            let mut found: Option<(PathBuf, String)> = None;
            let mut cur_dir = file_canon.parent().map(Path::to_path_buf);
            while let Some(dir) = cur_dir {
                let mut files = rust_source_names(&dir);
                link_inputs::observe_rust_files(&dir, &files);
                files.sort_by_cached_key(|f| {
                    let priority = match f.as_str() {
                        "lib.rs" => 0,
                        "main.rs" => 1,
                        "mod.rs" => 2,
                        _ => 3,
                    };
                    (priority, f.clone())
                });
                for fname in files {
                    let candidate = dir.join(fname);
                    let candidate_canon = canonicalize_cached(&candidate).unwrap_or(candidate);
                    if candidate_canon == file_canon {
                        continue;
                    }
                    let decls = get_file_mod_declarations(&candidate_canon);
                    if let Some((mod_name, _)) = decls
                        .resolved_mods
                        .iter()
                        .find(|(_, target)| **target == file_canon)
                    {
                        found = Some((candidate_canon, mod_name.clone()));
                        break;
                    }
                }
                if found.is_some() || dir == crate_root_canon {
                    break;
                }
                let Some(parent_dir) = dir.parent() else {
                    break;
                };
                if !parent_dir.starts_with(&crate_root_canon) && parent_dir != crate_root_canon {
                    break;
                }
                cur_dir = Some(parent_dir.to_path_buf());
            }

            if found.is_none()
                && let Some(parent_dir) = file_canon.parent()
            {
                if file_name == "mod.rs" {
                    if let (Some(grandparent), Some(dir_name)) = (
                        parent_dir.parent(),
                        parent_dir.file_name().and_then(|n| n.to_str()),
                    ) {
                        for entry in ["lib.rs", "main.rs", "mod.rs"] {
                            if has_case_exact_file(grandparent, entry) {
                                let cand = canonicalize_cached(&grandparent.join(entry))
                                    .unwrap_or_else(|| grandparent.join(entry));
                                found = Some((cand, dir_name.to_string()));
                                break;
                            }
                        }
                        if found.is_none()
                            && let (Some(ggp), Some(gp_stem)) = (
                                grandparent.parent(),
                                grandparent.file_name().and_then(|n| n.to_str()),
                            )
                        {
                            let sibling = format!("{gp_stem}.rs");
                            if has_case_exact_file(ggp, &sibling) {
                                let cand = canonicalize_cached(&ggp.join(&sibling))
                                    .unwrap_or_else(|| ggp.join(&sibling));
                                found = Some((cand, dir_name.to_string()));
                            }
                        }
                    }
                } else if let Some(stem) = file_canon.file_stem().and_then(|s| s.to_str()) {
                    for entry in ["mod.rs", "lib.rs", "main.rs"] {
                        if has_case_exact_file(parent_dir, entry) {
                            let cand = canonicalize_cached(&parent_dir.join(entry))
                                .unwrap_or_else(|| parent_dir.join(entry));
                            if cand != file_canon {
                                found = Some((cand, stem.to_string()));
                                break;
                            }
                        }
                    }
                    if found.is_none()
                        && let (Some(grandparent), Some(dir_name)) = (
                            parent_dir.parent(),
                            parent_dir.file_name().and_then(|n| n.to_str()),
                        )
                    {
                        let owner_file = format!("{dir_name}.rs");
                        if has_case_exact_file(grandparent, &owner_file) {
                            let cand = canonicalize_cached(&grandparent.join(&owner_file))
                                .unwrap_or_else(|| grandparent.join(&owner_file));
                            if cand != file_canon {
                                found = Some((cand, stem.to_string()));
                            }
                        }
                    }
                }
            }

            found
        },
    )
}

pub(crate) fn find_declaring_parent_module(file_path: &Path, crate_root: &Path) -> Option<PathBuf> {
    find_declaring_parent_and_name(file_path, crate_root).map(|(parent, _)| parent)
}

pub(crate) fn rust_module_parts_for_file(file: &Path, crate_root: &Path) -> Option<Vec<String>> {
    let crate_root_canon =
        canonicalize_cached(crate_root).unwrap_or_else(|| crate_root.to_path_buf());
    let mut cur = canonicalize_cached(file).unwrap_or_else(|| file.to_path_buf());
    let mut rev_parts = Vec::new();
    for _ in 0..16 {
        let fname = cur.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if cur.parent() == Some(crate_root_canon.as_path())
            && matches!(fname, "lib.rs" | "main.rs" | "mod.rs")
        {
            rev_parts.reverse();
            return Some(rev_parts);
        }
        let Some((parent_file, mod_name)) = find_declaring_parent_and_name(&cur, &crate_root_canon)
        else {
            break;
        };
        if parent_file == cur {
            break;
        }
        rev_parts.push(mod_name);
        cur = parent_file;
    }

    let relative = cur
        .strip_prefix(&crate_root_canon)
        .ok()
        .or_else(|| file.strip_prefix(crate_root).ok())?;
    let mut parts: Vec<String> = relative
        .parent()?
        .iter()
        .map(|s| s.to_string_lossy().into_owned())
        .collect();
    let stem = relative.file_stem()?.to_str()?;
    if !matches!(stem, "lib" | "main" | "mod") {
        parts.push(stem.to_string());
    }
    rev_parts.reverse();
    parts.extend(rev_parts);
    Some(parts)
}

fn rust_file_module_dir(file_path: &Path) -> Option<PathBuf> {
    let parent = file_path.parent()?;
    let file_name = file_path.file_name()?.to_str()?;
    if matches!(file_name, "mod.rs" | "lib.rs" | "main.rs") {
        Some(parent.to_path_buf())
    } else {
        let stem = file_path.file_stem()?.to_str()?;
        Some(parent.join(stem))
    }
}

fn find_module_entry_file(dir: &Path) -> Option<PathBuf> {
    for entry_name in ["lib.rs", "mod.rs", "main.rs"] {
        if has_case_exact_file(dir, entry_name) {
            return Some(dir.join(entry_name));
        }
    }
    if let (Some(parent), Some(stem)) = (dir.parent(), dir.file_name().and_then(|n| n.to_str())) {
        let file_name = format!("{stem}.rs");
        if has_case_exact_file(parent, &file_name) {
            return Some(parent.join(file_name));
        }
    }
    None
}

fn get_pub_use_reexports(mod_file: &Path) -> Arc<Vec<(String, String)>> {
    memo(
        |cache| &mut cache.pub_use_reexports,
        mod_file.to_path_buf(),
        || {
            let mut pairs = Vec::new();
            if let Some(allowed_root) = mod_file.parent()
                && let Ok(content) = link_inputs::read_to_string_within(allowed_root, mod_file)
            {
                let stripped = crate::semantic::rust::strip_comments(
                    &crate::analyzer::rust::strip_string_spans(
                        &crate::analyzer::rust::strip_cfg_test_modules(&content),
                    ),
                );

                for caps in crate::analyzer::regexes::regex_rust_pub_use().captures_iter(&stripped)
                {
                    let raw = caps.get(1).map(|m| m.as_str()).unwrap_or("").trim();
                    if raw.is_empty() {
                        continue;
                    }

                    if raw.contains('{') && raw.contains('}') {
                        if let Some((prefix, braces)) =
                            crate::analyzer::rust::split_use_prefix_and_braces(raw)
                        {
                            for (source, _orig, exported) in
                                crate::analyzer::rust::expand_use_brace_paths(prefix, braces)
                            {
                                pairs.push((source, exported));
                            }
                        }
                    } else if let Some((path, alias)) = raw.split_once(" as ") {
                        pairs.push((path.trim().to_string(), alias.trim().to_string()));
                    } else {
                        let name = raw.rsplit("::").next().unwrap_or(raw).trim();
                        pairs.push((raw.to_string(), name.to_string()));
                    }
                }
            }

            Arc::new(pairs)
        },
    )
}

fn resolve_reexported_module_in_file(mod_file: &Path, seg: &str, depth: usize) -> Option<PathBuf> {
    if depth > 8 {
        return None;
    }
    let key = (mod_file.to_path_buf(), seg.to_string(), depth);
    memo(
        |cache| &mut cache.reexported_modules,
        key,
        || {
            let candidates = get_pub_use_reexports(mod_file);
            let mut result = None;
            for (target_path, exported_name) in candidates.iter() {
                if exported_name != seg {
                    continue;
                }
                let resolved = if let Some(rem) = target_path.strip_prefix("crate::") {
                    find_rust_crate_root(mod_file)
                        .and_then(|cr| resolve_rust_module_path_inner(rem, &cr, true, depth))
                } else if target_path.starts_with("super::") {
                    let mut rem = target_path.as_str();
                    let mut cur_file = Some(mod_file.to_path_buf());
                    let crate_root = find_rust_crate_root(mod_file);
                    while let Some(rest) = rem.strip_prefix("super::") {
                        cur_file = cur_file.and_then(|f| {
                            crate_root
                                .as_deref()
                                .and_then(|cr| find_declaring_parent_module(&f, cr))
                                .or_else(|| {
                                    rust_file_module_dir(&f)
                                        .and_then(|d| d.parent().map(Path::to_path_buf))
                                        .and_then(|d| find_module_entry_file(&d))
                                })
                        });
                        rem = rest;
                    }
                    cur_file
                        .and_then(|f| rust_file_module_dir(&f))
                        .and_then(|d| resolve_rust_module_path_inner(rem, &d, true, depth))
                } else if let Some(rem) = target_path.strip_prefix("self::") {
                    rust_file_module_dir(mod_file)
                        .and_then(|d| resolve_rust_module_path_inner(rem, &d, true, depth))
                } else {
                    rust_file_module_dir(mod_file)
                        .and_then(|d| resolve_rust_module_path_inner(target_path, &d, true, depth))
                        .or_else(|| {
                            find_rust_crate_root(mod_file).and_then(|cr| {
                                resolve_rust_module_path_inner(target_path, &cr, true, depth)
                            })
                        })
                };
                if resolved.is_some() {
                    result = resolved;
                    break;
                }
            }

            result
        },
    )
}

fn resolve_reexported_item_in_file(
    mod_file: &Path,
    item_name: &str,
    root: Option<&Path>,
    depth: usize,
) -> Option<PathBuf> {
    if depth > 8 || item_name.is_empty() || item_name == "*" || item_name == "self" {
        return None;
    }
    let key = (
        mod_file.to_path_buf(),
        item_name.to_string(),
        root.map(Path::to_owned),
        depth,
    );
    memo(
        |cache| &mut cache.reexported_items,
        key,
        || {
            let candidates = get_pub_use_reexports(mod_file);
            let crate_root = find_rust_crate_root(mod_file);
            let mut result = None;
            for (target_path, exported_name) in candidates.iter() {
                if exported_name != item_name {
                    continue;
                }
                let orig_item = target_path
                    .rsplit("::")
                    .next()
                    .unwrap_or(target_path)
                    .split_once(" as ")
                    .map(|(s, _)| s.trim())
                    .unwrap_or_else(|| {
                        target_path
                            .rsplit("::")
                            .next()
                            .unwrap_or(target_path)
                            .trim()
                    });

                let resolved_file = if let Some(rem) = target_path.strip_prefix("crate::") {
                    crate_root
                        .as_deref()
                        .and_then(|cr| resolve_rust_module_path_inner(rem, cr, false, depth))
                } else if target_path.starts_with("super::") {
                    let mut rem = target_path.as_str();
                    let mut cur_file = Some(mod_file.to_path_buf());
                    while let Some(rest) = rem.strip_prefix("super::") {
                        cur_file = cur_file.and_then(|f| {
                            crate_root
                                .as_deref()
                                .and_then(|cr| find_declaring_parent_module(&f, cr))
                                .or_else(|| {
                                    rust_file_module_dir(&f)
                                        .and_then(|d| d.parent().map(Path::to_path_buf))
                                        .and_then(|d| find_module_entry_file(&d))
                                })
                        });
                        rem = rest;
                    }
                    cur_file
                        .and_then(|f| rust_file_module_dir(&f))
                        .and_then(|d| resolve_rust_module_path_inner(rem, &d, false, depth))
                } else if let Some(rem) = target_path.strip_prefix("self::") {
                    rust_file_module_dir(mod_file)
                        .and_then(|d| resolve_rust_module_path_inner(rem, &d, false, depth))
                } else {
                    let cross = if let (Some(cr), Some(r)) = (crate_root.as_deref(), root) {
                        resolve_cross_crate_import(target_path, mod_file, cr, r)
                            .map(|rel| r.join(rel))
                    } else {
                        None
                    };
                    cross
                        .or_else(|| {
                            rust_file_module_dir(mod_file).and_then(|d| {
                                resolve_rust_module_path_inner(target_path, &d, false, depth)
                            })
                        })
                        .or_else(|| {
                            crate_root.as_deref().and_then(|cr| {
                                resolve_rust_module_path_inner(target_path, cr, false, depth)
                            })
                        })
                };

                if let Some(next_file) = resolved_file {
                    let next_canon =
                        canonicalize_cached(&next_file).unwrap_or_else(|| next_file.clone());
                    let mod_canon =
                        canonicalize_cached(mod_file).unwrap_or_else(|| mod_file.to_path_buf());
                    if next_canon != mod_canon {
                        let chained = resolve_reexported_item_in_file(
                            &next_canon,
                            orig_item,
                            root,
                            depth + 1,
                        )
                        .unwrap_or(next_canon);
                        result = Some(chained);
                        break;
                    }
                }
            }

            result
        },
    )
}

/// Climb `times` `super` modules from `from_file`. The same fallback as
/// `resolve_rust_import`: the declaring parent when one exists, otherwise the
/// module entry above the current directory.
fn climb_super_file(from_file: &Path, crate_root: &Path, times: usize) -> Option<PathBuf> {
    let mut cur_file = Some(from_file.to_path_buf());
    let mut target_dir = rust_file_module_dir(from_file)?;
    for _ in 0..times {
        if let Some(parent_file) = cur_file
            .as_deref()
            .and_then(|file| find_declaring_parent_module(file, crate_root))
        {
            target_dir = rust_file_module_dir(&parent_file)?;
            cur_file = Some(parent_file);
        } else {
            target_dir = target_dir.parent()?.to_path_buf();
            cur_file = find_module_entry_file(&target_dir);
        }
    }
    cur_file.filter(|parent| {
        canonicalize_cached(parent).as_deref() != canonicalize_cached(from_file).as_deref()
    })
}

fn resolve_named_module_file(
    spec: &str,
    from_file: &Path,
    crate_root: &Path,
    root: &Path,
) -> Option<PathBuf> {
    // A bare `super` or `self` is the module the path names. Returning None
    // for `super` dropped that hop, so `use super::Config` edged only the
    // file that defines `Config` and not the parent module. A bare `crate`
    // is not a hop: `use crate::api` and `use crate::cursor::{...}` already
    // resolve the named module, and an edge to the crate entry file is the
    // `lib.rs` target those paths must not gain.
    if spec.is_empty() || spec == "*" || spec == "crate" {
        return None;
    }
    if spec == "self" {
        return Some(from_file.to_path_buf());
    }
    if spec == "super" {
        return climb_super_file(from_file, crate_root, 1);
    }
    if spec.starts_with("crate::") || spec.starts_with("super::") || spec.starts_with("self::") {
        return resolve_rust_import(spec, from_file, crate_root, root).map(|rel| root.join(rel));
    }
    if spec.contains("::") {
        return resolve_rust_import(spec, from_file, crate_root, root).map(|rel| root.join(rel));
    }
    let dir = rust_file_module_dir(from_file)?;
    resolve_rust_module_path(spec, &dir).or_else(|| resolve_rust_module_path(spec, crate_root))
}

/// Files named by a `pub use` chain for `source`.
///
/// `lib.rs` has `pub use cli::Command` and `cli/mod.rs` has
/// `pub use command::Command`, while `command/mod.rs` has
/// `pub use types::Command`. The item walk ends on `types.rs`. The listed
/// edge is `command/mod.rs`, the module the previous `pub use` names.
/// Each hop is that module file. A path whose last module already defines
/// the item returns that one file.
pub(crate) fn rust_reexport_module_hops(
    source: &str,
    file_path: &Path,
    crate_root: &Path,
    root: &Path,
) -> Vec<String> {
    let (mut module_spec, mut item) = match source.rsplit_once("::") {
        Some((module_spec, item)) => (module_spec.trim().to_string(), item.trim().to_string()),
        None => return Vec::new(),
    };
    if let Some((name, _)) = item.split_once(" as ") {
        item = name.trim().to_string();
    }
    if item == "*"
        && let Some(target) = resolve_cross_crate_import(&module_spec, file_path, crate_root, root)
            .map(|rel| root.join(rel))
            .or_else(|| resolve_named_module_file(&module_spec, file_path, crate_root, root))
    {
        return glob_targets(&target, "*", root)
            .iter()
            .filter_map(|path| canonical_rel(path, root))
            .collect();
    }
    if module_spec.is_empty() || item.is_empty() || item == "*" || item == "self" {
        return Vec::new();
    }

    let mut out = Vec::new();
    let mut cursor = file_path.to_path_buf();
    let mut seen = HashSet::new();
    for _ in 0..16 {
        let Some(module_file) = resolve_named_module_file(&module_spec, &cursor, crate_root, root)
        else {
            break;
        };
        let canon = canonicalize_cached(&module_file).unwrap_or(module_file);
        if !seen.insert(canon.clone()) {
            break;
        }
        if let Some(rel) = canonical_rel(&canon, root)
            && !out.contains(&rel)
        {
            out.push(rel);
        }

        let next = get_pub_use_reexports(&canon)
            .iter()
            .find(|(_, exported)| exported == &item)
            .map(|(target_path, _)| target_path.clone());
        let Some(target_path) = next else {
            break;
        };
        let Some((next_module, next_item)) = target_path.rsplit_once("::") else {
            break;
        };
        let next_item = next_item
            .split_once(" as ")
            .map(|(name, _)| name.trim())
            .unwrap_or(next_item.trim());
        if next_module.is_empty() || next_item.is_empty() {
            break;
        }
        module_spec = next_module.to_string();
        item = next_item.to_string();
        cursor = canon;
    }
    out
}

type ExportBindings =
    std::collections::BTreeMap<String, std::collections::BTreeSet<(PathBuf, String)>>;

/// Budget for both the module-surface walk depth and the fixed-point rounds
/// over the glob re-export graph. Exceeding it marks the affected symbols
/// `CapReached`; it never discards bindings that already converged.
pub(crate) const GLOB_REEXPORT_MAX_ROUNDS: usize = 16;

/// Per-symbol verdict for an item that a facade exports through glob
/// re-exports. `Ambiguous` and `CapReached` never pick a side: the import
/// stays on the module the `use` path named.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GlobReexportOutcome {
    Resolved(PathBuf),
    Ambiguous(Vec<PathBuf>),
    CapReached,
    NotFound,
}

/// Converged export surface of one facade file. `capped` lists symbols whose
/// chains were still moving when the round budget ran out; `cap_tainted` says
/// the module walk itself hit the depth budget, so absent names are unknown
/// rather than absent.
#[derive(Default)]
struct ExportBindingMap {
    bindings: ExportBindings,
    capped: std::collections::BTreeSet<String>,
    cap_tainted: bool,
}

struct ExportSurface {
    local: Arc<HashSet<String>>,
    explicit: HashSet<String>,
    edges: Vec<(PathBuf, String, String)>,
}

/// Compute a facade's exported bindings, retaining origin names to distinguish
/// two definitions in the same file. Explicit exports shadow glob exports.
fn glob_targets(file: &Path, name: &str, root: &Path) -> Vec<PathBuf> {
    let Some(file) = canonicalize_cached(file) else {
        return Vec::new();
    };
    let map = cached_export_bindings(&file, root);
    let mut targets = Vec::new();
    for (export, origins) in map.bindings.iter() {
        if (name == "*" || name == export)
            && origins.len() == 1
            && let Some((path, _)) = origins.first()
        {
            targets.push(path.clone());
        }
    }
    targets.sort();
    targets.dedup();
    targets
}

/// Fetch (or compute and cache) the converged export surface of `file`.
fn cached_export_bindings(file: &Path, root: &Path) -> Arc<ExportBindingMap> {
    let key = (root.to_owned(), file.to_owned());
    memo(
        |cache| &mut cache.glob_bindings,
        key,
        || Arc::new(compute_export_bindings(file, root)),
    )
}

/// Resolve one item that `file` may export through glob re-exports, with a
/// per-symbol verdict. Running over budget on one chain caps that symbol; it
/// never discards exports that already converged elsewhere in the map.
pub(crate) fn resolve_glob_reexported_item(
    file: &Path,
    name: &str,
    root: Option<&Path>,
) -> GlobReexportOutcome {
    let Some(root) = root else {
        return GlobReexportOutcome::NotFound;
    };
    let Some(file) = canonicalize_cached(file) else {
        return GlobReexportOutcome::NotFound;
    };
    let map = cached_export_bindings(&file, root);
    match map.bindings.get(name) {
        Some(origins) => {
            let mut paths: Vec<PathBuf> = origins.iter().map(|(path, _)| path.clone()).collect();
            paths.sort();
            paths.dedup();
            match paths.len() {
                0 => GlobReexportOutcome::NotFound,
                1 => {
                    let path = paths.remove(0);
                    if path == file {
                        // The item is the facade's own: nothing glob-imported.
                        GlobReexportOutcome::NotFound
                    } else {
                        GlobReexportOutcome::Resolved(path)
                    }
                }
                _ => GlobReexportOutcome::Ambiguous(paths),
            }
        }
        None if map.capped.contains(name) || map.cap_tainted => GlobReexportOutcome::CapReached,
        None => GlobReexportOutcome::NotFound,
    }
}

fn compute_export_bindings(file: &Path, root: &Path) -> ExportBindingMap {
    let mut graph = HashMap::new();
    let mut bindings = HashMap::<PathBuf, ExportBindings>::new();
    let mut queue = std::collections::VecDeque::from([(file.to_owned(), 0)]);
    let mut capped = HashSet::new();
    while let Some((file, depth)) = queue.pop_front() {
        if graph.contains_key(&file) || canonical_rel(&file, root).is_none() {
            continue;
        }
        if depth > GLOB_REEXPORT_MAX_ROUNDS {
            capped.insert(file);
            continue;
        }
        let Some(crate_root) = find_rust_crate_root(&file) else {
            continue;
        };
        let local = public_item_names(&file, root);
        let mut initial = ExportBindings::new();
        for name in local.iter() {
            initial
                .entry(name.clone())
                .or_default()
                .insert((file.clone(), name.clone()));
        }
        let mut explicit = HashSet::new();
        let mut edges = Vec::new();
        for (path, alias) in get_pub_use_reexports(&file).iter() {
            if alias != "*" {
                explicit.insert(alias.clone());
            }
            let Some((module, original)) = path.rsplit_once("::") else {
                if local.contains(path) {
                    initial
                        .entry(alias.clone())
                        .or_default()
                        .insert((file.clone(), path.clone()));
                }
                continue;
            };
            let target = match module {
                "crate" => find_module_entry_file(&crate_root),
                "self" => Some(file.clone()),
                "super" => climb_super_file(&file, &crate_root, 1),
                _ => resolve_cross_crate_import(module, &file, &crate_root, root)
                    .map(|rel| root.join(rel))
                    .or_else(|| resolve_named_module_file(module, &file, &crate_root, root)),
            };
            if let Some(target) = target.and_then(|p| canonicalize_cached(&p))
                && canonical_rel(&target, root).is_some()
            {
                queue.push_back((target.clone(), depth + 1));
                edges.push((target, original.to_owned(), alias.clone()));
            }
        }
        bindings.insert(file.clone(), initial);
        graph.insert(
            file,
            ExportSurface {
                local,
                explicit,
                edges,
            },
        );
    }
    // Surfaces past the depth budget stay unknown; bindings that converged
    // through other chains remain valid, so the map is only tainted, not
    // discarded (an over-budget branch must not zero resolved exports).
    let cap_tainted = !capped.is_empty();
    if cap_tainted {
        eprintln!(
            "loct: re-export depth limit at {} ({} unresolved module surfaces)",
            file.display(),
            capped.len()
        );
    }
    let mut capped_symbols = std::collections::BTreeSet::new();
    for round in 0..=GLOB_REEXPORT_MAX_ROUNDS {
        let mut additions = Vec::new();
        for (owner, surface) in &graph {
            for (target, original, alias) in &surface.edges {
                let Some(source) = bindings.get(target) else {
                    continue;
                };
                for (symbol, origins) in source {
                    let export = if original == "*" {
                        if surface.local.contains(symbol) || surface.explicit.contains(symbol) {
                            continue;
                        }
                        symbol
                    } else if original == symbol {
                        alias
                    } else {
                        continue;
                    };
                    let known = bindings.get(owner).and_then(|b| b.get(export));
                    for origin in origins {
                        if !known.is_some_and(|s| s.contains(origin)) {
                            additions.push((owner.clone(), export.clone(), origin.clone()));
                        }
                    }
                }
            }
        }
        if additions.is_empty() {
            break;
        }
        if round == GLOB_REEXPORT_MAX_ROUNDS {
            // One branch out of budget caps only the symbols still moving;
            // everything that converged in earlier rounds stays resolved.
            eprintln!(
                "loct: re-export round limit at {} ({} pending bindings)",
                file.display(),
                additions.len()
            );
            for (_, export, _) in additions {
                capped_symbols.insert(export);
            }
            break;
        }
        for (owner, export, origin) in additions {
            bindings
                .entry(owner)
                .or_default()
                .entry(export)
                .or_default()
                .insert(origin);
        }
    }
    let result = bindings.remove(file).unwrap_or_default();
    for (symbol, origins) in &result {
        if origins.len() > 1 {
            eprintln!(
                "loct: ambiguous glob {}::{symbol} ({} definitions)",
                file.display(),
                origins.len()
            );
        }
    }
    // A symbol that both converged for this facade and was pending elsewhere
    // when the budget ran out is resolved here: drop it from the capped set.
    capped_symbols.retain(|symbol| !result.contains_key(symbol));
    ExportBindingMap {
        bindings: result,
        capped: capped_symbols,
        cap_tainted,
    }
}

fn public_item_names(file: &Path, root: &Path) -> Arc<HashSet<String>> {
    memo(
        |cache| &mut cache.public_items,
        (file.to_owned(), root.to_owned()),
        || {
            let mut names = HashSet::new();
            if let Ok(source) = link_inputs::read_to_string_within(root, file) {
                let mut parser = tree_sitter::Parser::new();
                if parser
                    .set_language(&tree_sitter_rust::LANGUAGE.into())
                    .is_ok()
                    && let Some(tree) = parser.parse(&source, None)
                {
                    let node = tree.root_node();
                    let mut cursor = node.walk();
                    for item in node.named_children(&mut cursor) {
                        if item.kind() == "use_declaration" {
                            continue;
                        }
                        let mut children = item.walk();
                        if item.named_children(&mut children).any(|n| {
                            n.kind() == "visibility_modifier"
                                && n.utf8_text(source.as_bytes()) == Ok("pub")
                        }) && let Some(name) = item.child_by_field_name("name")
                            && let Ok(name) = name.utf8_text(source.as_bytes())
                        {
                            names.insert(name.to_owned());
                        }
                    }
                }
            }

            Arc::new(names)
        },
    )
}

pub(crate) fn resolve_rust_reexport_targets(
    target_rel: &str,
    symbol_names: &[String],
    root: &Path,
) -> Vec<String> {
    if symbol_names.is_empty() {
        return Vec::new();
    }
    let mod_file = root.join(target_rel);
    let mut out = Vec::new();
    for sym in symbol_names {
        let reexports = get_pub_use_reexports(&mod_file);
        if sym == "*" {
            for target in glob_targets(&mod_file, sym, root) {
                if let Some(rel) = canonical_rel(&target, root)
                    && rel != target_rel
                    && !out.contains(&rel)
                {
                    out.push(rel);
                }
            }
            continue;
        }
        if reexports.iter().any(|(_, name)| name == "*" || name == sym) {
            // Per-symbol verdict: Ambiguous and CapReached never pick a side,
            // so only a Resolved outcome contributes a target.
            if let GlobReexportOutcome::Resolved(target) =
                resolve_glob_reexported_item(&mod_file, sym, Some(root))
                && let Some(rel) = canonical_rel(&target, root)
                && rel != target_rel
                && !out.contains(&rel)
            {
                out.push(rel);
            }
            continue;
        }
        if sym.is_empty() || sym == "*" || sym == "self" {
            continue;
        }
        if let Some(defining_file) = resolve_reexported_item_in_file(&mod_file, sym, Some(root), 0)
            && let Some(rel) = canonical_rel(&defining_file, root)
            && rel != target_rel
            && !out.contains(&rel)
        {
            out.push(rel);
        }
    }
    out
}

pub(crate) fn resolve_exact_rust_module_path(
    module: &str,
    base: &Path,
    root: &Path,
) -> Option<String> {
    resolve_rust_module_path_inner(module, base, true, 0).and_then(|p| canonical_rel(&p, root))
}

fn resolve_rust_module_path(module: &str, base: &Path) -> Option<PathBuf> {
    resolve_rust_module_path_inner(module, base, false, 0)
}

fn resolve_rust_module_path_inner(
    module: &str,
    base: &Path,
    require_all_segments: bool,
    depth: usize,
) -> Option<PathBuf> {
    if depth > 8 || module.is_empty() {
        return None;
    }
    let segments: Vec<&str> = module.split("::").filter(|s| !s.is_empty()).collect();
    if segments.is_empty() {
        return None;
    }

    let mut last_resolved: Option<PathBuf> = None;
    let mut search_base = base.to_path_buf();
    let mut in_leaf_file = false;

    for (idx, &raw_seg) in segments.iter().enumerate() {
        let seg = raw_seg
            .split_once(" as ")
            .map(|(s, _)| s.trim())
            .unwrap_or_else(|| raw_seg.trim());
        if seg == "self" {
            continue;
        }
        if seg.starts_with('{') || seg == "*" {
            return if require_all_segments {
                None
            } else {
                last_resolved
            };
        }

        let has_later_non_self_segments = segments[idx + 1..].iter().any(|s| {
            let trimmed = s
                .split_once(" as ")
                .map(|(name, _)| name.trim())
                .unwrap_or_else(|| s.trim());
            !trimmed.is_empty() && trimmed != "self"
        });

        let current_mod_file = last_resolved
            .clone()
            .or_else(|| find_module_entry_file(&search_base));

        // 1. Check explicit `#[path = "..."] mod <seg>;` on the current module file FIRST,
        // before probing sibling files, so a decoy `<seg>.rs` never shadows `#[path]` and
        // a leaf file without a `<stem>/` directory can still declare `#[path]` submodules.
        if let Some(declared_path) = current_mod_file
            .as_deref()
            .and_then(|mf| get_file_mod_declarations(mf).path_decls.get(seg).cloned())
        {
            let can_have_submodules = declared_path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| matches!(name, "mod.rs" | "lib.rs" | "main.rs"))
                || declared_path
                    .parent()
                    .zip(declared_path.file_stem().and_then(|s| s.to_str()))
                    .is_some_and(|(parent, stem)| has_case_exact_dir(parent, stem));
            last_resolved = Some(declared_path.clone());
            if can_have_submodules {
                search_base = rust_file_module_dir(&declared_path).unwrap_or(search_base);
                in_leaf_file = false;
            } else {
                in_leaf_file = true;
            }
            continue;
        }

        if !in_leaf_file {
            // 2. Try seg.rs (single-file module or leaf under current search dir).
            // Module file matching is case-exact on every filesystem so UpperCamelCase
            // item segments (`Worker`, `Config`) never match `worker.rs` or a sibling
            // `config.rs` on case-insensitive APFS.
            let file_name = format!("{seg}.rs");
            if has_case_exact_file(&search_base, &file_name) {
                let as_file = search_base.join(&file_name);
                last_resolved = Some(as_file);
                if has_case_exact_dir(&search_base, seg) {
                    search_base = search_base.join(seg);
                    in_leaf_file = false;
                } else {
                    in_leaf_file = true;
                }
                continue;
            }

            // 3. Try seg/mod.rs (directory module)
            if has_case_exact_dir(&search_base, seg) {
                let mod_dir = search_base.join(seg);
                if has_case_exact_file(&mod_dir, "mod.rs") {
                    last_resolved = Some(mod_dir.join("mod.rs"));
                    search_base = mod_dir;
                    in_leaf_file = false;
                    continue;
                }
            }
        }

        // 4. Check if the current module file re-exports `seg` as a module (e.g. `pub use llm::{fmt};`).
        if let Some(reexported_mod) = current_mod_file
            .as_deref()
            .and_then(|mf| resolve_reexported_module_in_file(mf, seg, depth + 1))
        {
            let can_have_submodules = reexported_mod
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| matches!(name, "mod.rs" | "lib.rs" | "main.rs"))
                || reexported_mod
                    .parent()
                    .zip(reexported_mod.file_stem().and_then(|s| s.to_str()))
                    .is_some_and(|(parent, stem)| has_case_exact_dir(parent, stem));
            last_resolved = Some(reexported_mod.clone());
            if can_have_submodules {
                search_base = rust_file_module_dir(&reexported_mod).unwrap_or(search_base);
                in_leaf_file = false;
            } else {
                in_leaf_file = true;
            }
            continue;
        }

        // 5. If this is the final segment of an item import on a resolved module
        // (e.g. `use crate::cli::Command;` where `cli/mod.rs` has `pub use command::Command;`),
        // follow `pub use` item re-exports in `current_mod_file` to the defining file.
        if !require_all_segments
            && !has_later_non_self_segments
            && last_resolved.is_some()
            && let Some(reexported_item_file) = current_mod_file
                .as_deref()
                .and_then(|mf| resolve_reexported_item_in_file(mf, seg, None, depth + 1))
        {
            return Some(reexported_item_file);
        }

        if require_all_segments {
            return None;
        }

        // This segment did not name a module file/dir.
        // If we already resolved a prior module, this segment is an item name (or braced list)
        // inside that module — return the last resolved module file (the true target for
        // consumer wiring).
        if last_resolved.is_some() {
            return last_resolved;
        }

        // Cannot resolve even the first segment here.
        break;
    }

    // If we walked everything and have a resolution, return it (covers pure module paths
    // that end on a file or mod.rs).
    if let Some(p) = last_resolved {
        return Some(p);
    }

    // Fallback: first segment as mod dir (len==1 case that had no early .rs)
    let first = segments[0];
    if has_case_exact_dir(base, first) {
        let first_dir = base.join(first);
        if has_case_exact_file(&first_dir, "mod.rs") {
            return Some(first_dir.join("mod.rs"));
        }
    }

    None
}

pub(crate) fn find_rust_crate_root(file_path: &Path) -> Option<PathBuf> {
    memo(
        |cache| &mut cache.crate_roots,
        file_path.to_path_buf(),
        || find_rust_crate_root_uncached(file_path),
    )
}

fn find_rust_crate_root_uncached(file_path: &Path) -> Option<PathBuf> {
    let mut current = file_path.parent()?;
    let root = link_inputs::project_root().filter(|root| file_path.starts_with(root));
    let manifest_path = loop {
        if let Some(root) = root.as_deref()
            && !current.starts_with(root)
        {
            break memo(
                |cache| &mut cache.above_manifests,
                root.to_owned(),
                || link_inputs::config_above(root, true),
            )?;
        }
        if has_case_exact_file(current, "Cargo.toml") {
            break current.join("Cargo.toml");
        }
        current = current.parent()?;
    };
    let current = manifest_path.parent()?;
    if let Some(manifest) = parse_crate_manifest_cached(&manifest_path) {
        let file_canon = canonicalize_cached(file_path).unwrap_or_else(|| file_path.to_path_buf());
        let mut target_roots: Vec<PathBuf> = manifest
            .targets
            .iter()
            .filter_map(|target| target.path.parent().map(Path::to_path_buf))
            .collect();
        target_roots.sort_by_key(|path| std::cmp::Reverse(path.components().count()));
        for target_root in target_roots {
            let target_canon =
                canonicalize_cached(&target_root).unwrap_or_else(|| target_root.clone());
            if file_canon.starts_with(&target_canon) {
                return Some(target_root);
            }
        }
    }

    if has_case_exact_dir(current, "src") {
        return Some(current.join("src"));
    }
    Some(current.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::{Arc, Barrier};
    use std::thread;
    use tempfile::TempDir;

    #[test]
    fn overlapping_scans_do_not_share_resolver_directory_cache() {
        let dir = TempDir::new().expect("temp dir");
        let path = dir.path().to_path_buf();
        fs::write(path.join("a.rs"), "").expect("seed file");
        let barrier = Arc::new(Barrier::new(2));
        let hold = barrier.clone();
        let held = path.clone();
        let holder = thread::spawn(move || {
            let _scope = enter_rust_resolver_scan_scope();
            assert!(get_dir_entries(&held).files.contains("a.rs"));
            hold.wait();
            hold.wait();
        });
        barrier.wait();
        fs::write(path.join("b.rs"), "").expect("file added during foreign scan");
        let _scope = enter_rust_resolver_scan_scope();
        let entries = get_dir_entries(&path);
        assert!(
            entries.files.contains("b.rs"),
            "a live scan on another thread must not freeze this scan's directory listing"
        );
        drop(_scope);
        barrier.wait();
        holder.join().expect("holder thread");
    }

    #[test]
    fn bound_worker_reuses_its_scan_cache_without_seeing_later_disk_edits() {
        let dir = TempDir::new().expect("temp dir");
        let path = dir.path().to_path_buf();
        fs::write(path.join("a.rs"), "").expect("seed file");
        let _scope = enter_rust_resolver_scan_scope();
        assert!(get_dir_entries(&path).files.contains("a.rs"));
        fs::write(path.join("b.rs"), "").expect("mutation after the scan cached the directory");
        let handle = current_rust_resolver_cache();
        let seen = thread::spawn(move || {
            let _bound = bind_rust_resolver_cache(handle);
            get_dir_entries(&path).files.contains("b.rs")
        })
        .join()
        .expect("worker");
        assert!(!seen, "workers of one scan share that scan's cache");
    }

    fn create_test_project() -> TempDir {
        let dir = TempDir::new().unwrap();
        let tsconfig = r#"{"compilerOptions":{"baseUrl":".","paths":{"@/*":["src/*"],"@components/*":["src/components/*"],"utils":["src/utils/index.ts"]}}}"#;
        fs::write(dir.path().join("tsconfig.json"), tsconfig).unwrap();
        fs::create_dir_all(dir.path().join("src/components")).unwrap();
        fs::create_dir_all(dir.path().join("src/utils")).unwrap();
        fs::write(dir.path().join("src/index.ts"), "export {}").unwrap();
        fs::write(dir.path().join("src/components/Button.tsx"), "export {}").unwrap();
        fs::write(dir.path().join("src/utils/index.ts"), "export {}").unwrap();
        dir
    }

    fn create_python_project() -> TempDir {
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join("src/mypackage")).unwrap();
        fs::write(dir.path().join("src/mypackage/__init__.py"), "").unwrap();
        fs::write(dir.path().join("src/mypackage/utils.py"), "").unwrap();
        fs::write(dir.path().join("src/mypackage/helpers.py"), "").unwrap();
        dir
    }

    fn create_rust_project() -> TempDir {
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(dir.path().join("Cargo.toml"), "[package]\nname = \"test\"").unwrap();
        fs::write(dir.path().join("src/main.rs"), "fn main() {}").unwrap();
        fs::write(dir.path().join("src/lib.rs"), "mod utils;").unwrap();
        fs::write(dir.path().join("src/utils.rs"), "pub fn helper() {}").unwrap();
        dir
    }

    #[test]
    fn test_sveltekit_virtual_module_detection() {
        assert!(is_sveltekit_virtual_module("$app/forms"));
        assert!(is_sveltekit_virtual_module("$app/navigation"));
        assert!(is_sveltekit_virtual_module("$env/static/public"));
        assert!(is_sveltekit_virtual_module("$service-worker"));
        assert!(!is_sveltekit_virtual_module("$lib/components"));
        assert!(!is_sveltekit_virtual_module("lodash"));
    }

    #[test]
    fn test_sveltekit_virtual_module_resolution() {
        let dir = TempDir::new().unwrap();
        let tsconfig = r#"{"compilerOptions": {"baseUrl": "."}}"#;
        fs::write(dir.path().join("tsconfig.json"), tsconfig).unwrap();
        let resolver = TsPathResolver::from_tsconfig(dir.path()).unwrap();
        let result = resolver.resolve("$app/forms", None);
        assert!(result.is_some());
        assert_eq!(result.unwrap(), "__virtual__/$app/forms");
    }

    #[test]
    fn test_vite_alias_loading() {
        let dir = TempDir::new().unwrap();
        let vite_config = r#"export default { resolve: { alias: { '@': './src' } } };"#;
        fs::write(dir.path().join("vite.config.ts"), vite_config).unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(dir.path().join("src/index.ts"), "export {}").unwrap();
        let tsconfig = r#"{"compilerOptions": {"baseUrl": "."}}"#;
        fs::write(dir.path().join("tsconfig.json"), tsconfig).unwrap();
        let resolver = TsPathResolver::from_tsconfig(dir.path()).unwrap();
        let exts: HashSet<String> = ["ts"].iter().map(|s| s.to_string()).collect();
        let result = resolver.resolve("@/index", Some(&exts));
        assert!(result.is_some());
    }

    #[test]
    fn test_vite_alias_array_format() {
        let dir = TempDir::new().unwrap();
        let vite_config = r#"export default {
            resolve: {
                alias: [
                    { find: '@', replacement: './src' },
                    { find: '@core', replacement: './core' }
                ]
            }
        };"#;
        fs::write(dir.path().join("vite.config.ts"), vite_config).unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::create_dir_all(dir.path().join("core")).unwrap();
        fs::write(dir.path().join("src/index.ts"), "export {}").unwrap();
        fs::write(dir.path().join("core/utils.ts"), "export {}").unwrap();
        let tsconfig = r#"{"compilerOptions": {"baseUrl": "."}}"#;
        fs::write(dir.path().join("tsconfig.json"), tsconfig).unwrap();
        let resolver = TsPathResolver::from_tsconfig(dir.path()).unwrap();
        let exts: HashSet<String> = ["ts"].iter().map(|s| s.to_string()).collect();

        // Test both aliases work
        let result1 = resolver.resolve("@/index", Some(&exts));
        assert!(result1.is_some());

        let result2 = resolver.resolve("@core/utils", Some(&exts));
        assert!(result2.is_some());
    }

    #[test]
    fn test_sveltekit_runtime_virtual_module_monorepo() {
        let dir = TempDir::new().unwrap();
        // Create SvelteKit monorepo structure
        fs::create_dir_all(
            dir.path()
                .join("packages/kit/src/runtime/app/paths/internal"),
        )
        .unwrap();
        fs::write(
            dir.path()
                .join("packages/kit/src/runtime/app/paths/internal/server.js"),
            "export function set_assets() {}",
        )
        .unwrap();

        let tsconfig = r#"{"compilerOptions": {"baseUrl": "."}}"#;
        fs::write(dir.path().join("tsconfig.json"), tsconfig).unwrap();

        let resolver = TsPathResolver::from_tsconfig(dir.path()).unwrap();
        let exts: HashSet<String> = ["js"].iter().map(|s| s.to_string()).collect();

        // Should resolve $app/paths/internal/server to the actual file
        let result = resolver.resolve("$app/paths/internal/server", Some(&exts));
        assert!(result.is_some(), "Should resolve SvelteKit virtual module");
        let resolved = result.unwrap();
        assert!(
            resolved.contains("packages/kit/src/runtime/app/paths/internal/server"),
            "Should resolve to actual file path, got: {}",
            resolved
        );
    }

    #[test]
    fn test_sveltekit_runtime_virtual_module_node_modules() {
        let dir = TempDir::new().unwrap();
        // Create node_modules structure
        fs::create_dir_all(
            dir.path()
                .join("node_modules/@sveltejs/kit/src/runtime/app/forms"),
        )
        .unwrap();
        fs::write(
            dir.path()
                .join("node_modules/@sveltejs/kit/src/runtime/app/forms.js"),
            "export function enhance() {}",
        )
        .unwrap();

        let tsconfig = r#"{"compilerOptions": {"baseUrl": "."}}"#;
        fs::write(dir.path().join("tsconfig.json"), tsconfig).unwrap();

        let resolver = TsPathResolver::from_tsconfig(dir.path()).unwrap();
        let exts: HashSet<String> = ["js"].iter().map(|s| s.to_string()).collect();

        // Should resolve $app/forms to the actual file
        let result = resolver.resolve("$app/forms", Some(&exts));
        assert!(result.is_some(), "Should resolve SvelteKit virtual module");
        let resolved = result.unwrap();
        assert!(
            resolved.contains("node_modules/@sveltejs/kit/src/runtime/app/forms"),
            "Should resolve to node_modules path, got: {}",
            resolved
        );
    }

    #[test]
    fn test_sveltekit_virtual_module_fallback() {
        let dir = TempDir::new().unwrap();
        let tsconfig = r#"{"compilerOptions": {"baseUrl": "."}}"#;
        fs::write(dir.path().join("tsconfig.json"), tsconfig).unwrap();

        let resolver = TsPathResolver::from_tsconfig(dir.path()).unwrap();

        // For virtual modules that don't have physical files (build-time generated),
        // should return synthetic path
        let result = resolver.resolve("$env/static/public", None);
        assert!(result.is_some());
        assert_eq!(result.unwrap(), "__virtual__/$env/static/public");
    }

    #[test]
    fn test_vite_alias_overlapping_prefixes() {
        let dir = TempDir::new().unwrap();
        let vite_config = r#"export default {
            resolve: {
                alias: {
                    '@': './src',
                    '@core': './core'
                }
            }
        };"#;
        fs::write(dir.path().join("vite.config.ts"), vite_config).unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::create_dir_all(dir.path().join("core")).unwrap();
        fs::write(dir.path().join("core/utils.ts"), "export {}").unwrap();
        let tsconfig = r#"{"compilerOptions": {"baseUrl": "."}}"#;
        fs::write(dir.path().join("tsconfig.json"), tsconfig).unwrap();
        let resolver = TsPathResolver::from_tsconfig(dir.path()).unwrap();
        let exts: HashSet<String> = ["ts"].iter().map(|s| s.to_string()).collect();

        // Test that @core matches @core, not @
        // This ensures longest prefix matching works correctly
        let result = resolver.resolve("@core/utils", Some(&exts));
        assert!(result.is_some());
        let resolved = result.unwrap();
        // Should resolve to core/utils.ts, not src/core/utils.ts
        assert!(resolved.contains("core") && resolved.contains("utils"));
        assert!(!resolved.contains("src/core"));
    }

    #[test]
    fn test_parse_tsconfig_value_valid_json() {
        let content = r#"{"compilerOptions": {"strict": true}}"#;
        assert!(parse_tsconfig_value(content).is_some());
    }

    #[test]
    fn test_parse_tsconfig_value_json5() {
        let content = r#"{// comment
            "compilerOptions": {"strict": true,}}"#;
        assert!(parse_tsconfig_value(content).is_some());
    }

    #[test]
    fn test_parse_tsconfig_value_invalid() {
        assert!(parse_tsconfig_value("not valid").is_none());
    }

    #[test]
    fn test_find_tsconfig() {
        let dir = create_test_project();
        let result = find_tsconfig(dir.path());
        assert!(result.is_some());
    }

    #[test]
    fn test_find_tsconfig_not_found() {
        let dir = TempDir::new().unwrap();
        assert!(find_tsconfig(dir.path()).is_none());
    }

    #[test]
    fn test_ts_path_resolver_from_tsconfig() {
        let dir = create_test_project();
        assert!(TsPathResolver::from_tsconfig(dir.path()).is_some());
    }

    #[test]
    fn test_ts_path_resolver_no_tsconfig() {
        let dir = TempDir::new().unwrap();
        assert!(TsPathResolver::from_tsconfig(dir.path()).is_none());
    }

    #[test]
    fn test_ts_path_resolver_resolve_relative_skipped() {
        let dir = create_test_project();
        let resolver = TsPathResolver::from_tsconfig(dir.path()).unwrap();
        assert!(resolver.resolve("./utils", None).is_none());
    }

    #[test]
    fn test_resolve_reexport_target_relative() {
        let dir = create_test_project();
        let file = dir.path().join("src/index.ts");
        let exts: HashSet<String> = ["ts", "tsx"].iter().map(|s| s.to_string()).collect();
        assert!(resolve_reexport_target(&file, dir.path(), "./utils/index", Some(&exts)).is_some());
    }

    #[test]
    fn test_resolve_reexport_target_non_relative() {
        let dir = create_test_project();
        let file = dir.path().join("src/index.ts");
        assert!(resolve_reexport_target(&file, dir.path(), "@/utils", None).is_none());
    }

    #[test]
    fn test_resolve_js_relative() {
        let dir = create_test_project();
        let file = dir.path().join("src/index.ts");
        let exts: HashSet<String> = ["ts", "tsx"].iter().map(|s| s.to_string()).collect();
        assert!(
            resolve_js_relative(&file, dir.path(), "./components/Button", Some(&exts)).is_some()
        );
    }

    #[test]
    fn test_resolve_js_relative_non_relative() {
        let dir = create_test_project();
        let file = dir.path().join("src/index.ts");
        assert!(resolve_js_relative(&file, dir.path(), "lodash", None).is_none());
    }

    #[test]
    fn test_resolve_python_relative() {
        let dir = create_python_project();
        let file = dir.path().join("src/mypackage/utils.py");
        let exts: HashSet<String> = ["py"].iter().map(|s| s.to_string()).collect();
        assert!(resolve_python_relative(".helpers", &file, dir.path(), Some(&exts)).is_some());
    }

    #[test]
    fn test_resolve_python_relative_double_dot() {
        let dir = create_python_project();
        fs::create_dir_all(dir.path().join("src/other")).unwrap();
        fs::write(dir.path().join("src/other/module.py"), "").unwrap();
        let file = dir.path().join("src/mypackage/utils.py");
        let exts: HashSet<String> = ["py"].iter().map(|s| s.to_string()).collect();
        assert!(
            resolve_python_relative("..other.module", &file, dir.path(), Some(&exts)).is_some()
        );
    }

    #[test]
    fn test_resolve_python_relative_non_relative() {
        let dir = create_python_project();
        let file = dir.path().join("src/mypackage/utils.py");
        assert!(resolve_python_relative("os", &file, dir.path(), None).is_none());
    }

    #[test]
    fn test_resolve_python_candidate_directory_with_init() {
        let dir = create_python_project();
        assert!(
            resolve_python_candidate(dir.path().join("src/mypackage"), dir.path(), &[], None)
                .is_some()
        );
    }

    #[test]
    fn test_resolve_python_candidate_file() {
        let dir = create_python_project();
        assert!(
            resolve_python_candidate(
                dir.path().join("src/mypackage/utils.py"),
                dir.path(),
                &[],
                None
            )
            .is_some()
        );
    }

    #[test]
    fn test_resolve_python_absolute() {
        let dir = create_python_project();
        let roots = vec![dir.path().join("src")];
        let exts: HashSet<String> = ["py"].iter().map(|s| s.to_string()).collect();
        assert!(
            resolve_python_absolute("mypackage.utils", &roots, dir.path(), Some(&exts)).is_some()
        );
    }

    #[test]
    fn test_resolve_python_absolute_not_found() {
        let dir = create_python_project();
        let roots = vec![dir.path().join("src")];
        assert!(resolve_python_absolute("nonexistent.module", &roots, dir.path(), None).is_none());
    }

    #[test]
    fn namespace_package_rejects_bare_dir_with_only_deep_py_file() {
        // A `scripts` dir with no package shape at all: only non-Python
        // content at the top, and a single .py file buried several levels
        // down. Nothing about this directory looks like a namespace package
        // — it just happens to contain a .py file somewhere underneath.
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("scripts/deploy/tools/misc")).unwrap();
        fs::write(root.join("scripts/readme.txt"), "not python").unwrap();
        fs::write(
            root.join("scripts/deploy/tools/misc/helper.py"),
            "VALUE = 1",
        )
        .unwrap();

        let py_roots = vec![root.to_path_buf()];
        let result = resolve_python_candidate(root.join("scripts"), root, &py_roots, None);
        assert!(
            result.is_none(),
            "bare 'scripts' dir with only a deeply nested .py file must not resolve as a namespace package, got: {result:?}"
        );
    }

    #[test]
    fn namespace_package_accepts_directly_package_shaped_dir() {
        // Sanity check: a directory that DOES directly look like a namespace
        // package (holds a .py file itself, or a direct child that is a
        // regular/namespace package) must still resolve — the fix bounds the
        // recursion depth, it does not disable namespace packages outright.
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("ns_pkg/sub")).unwrap();
        fs::write(root.join("ns_pkg/module.py"), "VALUE = 1").unwrap();

        let py_roots = vec![root.to_path_buf()];
        let result = resolve_python_candidate(root.join("ns_pkg"), root, &py_roots, None);
        assert!(
            result.is_some(),
            "expected ns_pkg to resolve as a namespace package"
        );
    }

    #[test]
    fn test_resolve_with_extensions_adds_extension() {
        let dir = create_test_project();
        let exts: HashSet<String> = ["ts"].iter().map(|s| s.to_string()).collect();
        assert!(
            resolve_with_extensions(dir.path().join("src/index"), dir.path(), Some(&exts))
                .is_some()
        );
    }

    #[test]
    fn test_resolve_with_extensions_index_file() {
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join("src/utils")).unwrap();
        fs::write(dir.path().join("src/utils/index.ts"), "").unwrap();
        assert!(resolve_with_extensions(dir.path().join("src/utils"), dir.path(), None).is_some());
    }

    #[test]
    fn a_language_hint_refuses_other_languages_with_and_without_receipts() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::write(root.join("tool.ts"), "").unwrap();
        let exts: HashSet<String> = ["py", "ts"].map(String::from).into();
        let find =
            |hint| resolve_with_extensions_hint(root.join("tool"), &root, Some(&exts), Some(hint));
        for (hint, expected) in [("py", None), ("ts", Some("tool.ts"))] {
            assert_eq!(find(hint).as_deref(), expected);
            let (found, _) = link_inputs::capture_isolated(|| find(hint));
            assert_eq!(found.as_deref(), expected);
        }
    }

    #[test]
    fn test_resolve_with_extensions_not_found() {
        let dir = TempDir::new().unwrap();
        assert!(
            resolve_with_extensions(dir.path().join("nonexistent"), dir.path(), None).is_none()
        );
    }

    #[test]
    fn test_barrel_resolution_with_directory_alias() {
        // Test that @/components/auth resolves to @/components/auth/index.ts
        // This is the main use case to fix false positives in dead parrot detection
        let dir = TempDir::new().unwrap();
        let tsconfig = r#"{"compilerOptions":{"baseUrl":".","paths":{"@/*":["src/*"]}}}"#;
        fs::write(dir.path().join("tsconfig.json"), tsconfig).unwrap();
        fs::create_dir_all(dir.path().join("src/components/auth")).unwrap();
        fs::write(
            dir.path().join("src/components/auth/index.ts"),
            "export const login = () => {}",
        )
        .unwrap();

        let resolver = TsPathResolver::from_tsconfig(dir.path()).unwrap();
        let exts: HashSet<String> = ["ts", "tsx"].iter().map(|s| s.to_string()).collect();

        // Import: import { login } from '@/components/auth'
        // Should resolve to: src/components/auth/index.ts
        let result = resolver.resolve("@/components/auth", Some(&exts));
        assert!(
            result.is_some(),
            "Should resolve barrel directory to index file"
        );
        let resolved = result.unwrap();
        assert!(
            resolved.ends_with("src/components/auth/index.ts")
                || resolved.contains("components/auth/index.ts"),
            "Should resolve to index.ts file, got: {}",
            resolved
        );
    }

    #[test]
    fn test_find_rust_crate_root() {
        let dir = create_rust_project();
        let result = find_rust_crate_root(&dir.path().join("src/main.rs"));
        assert!(result.is_some());
        assert!(result.unwrap().ends_with("src"));
    }

    #[test]
    fn test_find_rust_crate_root_honors_custom_lib_path() {
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join("app/presentation")).unwrap();
        fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"test\"\n\n[lib]\npath = \"app/lib.rs\"\n",
        )
        .unwrap();
        fs::write(dir.path().join("app/lib.rs"), "pub mod presentation;").unwrap();
        fs::write(
            dir.path().join("app/presentation/mod.rs"),
            "pub mod emitter;",
        )
        .unwrap();
        fs::write(
            dir.path().join("app/presentation/emitter.rs"),
            "pub struct PresentationEmitter;",
        )
        .unwrap();

        let result = find_rust_crate_root(&dir.path().join("app/presentation/emitter.rs"));
        assert_eq!(result.as_deref(), Some(dir.path().join("app").as_path()));
    }

    #[test]
    fn test_find_rust_crate_root_not_found() {
        let dir = TempDir::new().unwrap();
        assert!(find_rust_crate_root(&dir.path().join("some/random/file.rs")).is_none());
    }

    #[test]
    fn test_resolve_rust_import_crate() {
        let dir = create_rust_project();
        let file = dir.path().join("src/main.rs");
        let crate_root = dir.path().join("src");
        assert!(resolve_rust_import("crate::utils", &file, &crate_root, dir.path()).is_some());
    }

    #[test]
    fn test_resolve_rust_import_stdlib_skipped() {
        let dir = create_rust_project();
        let file = dir.path().join("src/main.rs");
        let crate_root = dir.path().join("src");
        assert!(
            resolve_rust_import("std::collections::HashMap", &file, &crate_root, dir.path())
                .is_none()
        );
    }

    #[test]
    fn test_resolve_rust_import_no_separator() {
        let dir = create_rust_project();
        let file = dir.path().join("src/main.rs");
        let crate_root = dir.path().join("src");
        assert!(resolve_rust_import("serde", &file, &crate_root, dir.path()).is_none());
    }

    #[test]
    fn test_resolve_rust_import_nested_module() {
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join("src/analyzer")).unwrap();
        fs::write(dir.path().join("Cargo.toml"), "[package]\nname = \"test\"").unwrap();
        fs::write(dir.path().join("src/lib.rs"), "mod analyzer;").unwrap();
        fs::write(dir.path().join("src/analyzer/mod.rs"), "pub mod scan;").unwrap();
        fs::write(dir.path().join("src/analyzer/scan.rs"), "pub fn scan() {}").unwrap();
        let file = dir.path().join("src/lib.rs");
        let crate_root = dir.path().join("src");
        let result = resolve_rust_import("crate::analyzer::scan", &file, &crate_root, dir.path());
        assert!(result.is_some());
        assert!(result.unwrap().ends_with("scan.rs"));
    }

    #[test]
    fn module_file_then_subdirectory_resolves_to_submodule() {
        // store.rs declares `pub mod entry;` backed by a store/entry.rs file
        // living *alongside* store.rs (not inside a store/mod.rs facade).
        // `crate::store::entry::KvEntry` must resolve to store/entry.rs, not
        // to store.rs (the module surface that owns the `entry` item name).
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join("src/store")).unwrap();
        fs::write(dir.path().join("Cargo.toml"), "[package]\nname = \"test\"").unwrap();
        fs::write(dir.path().join("src/lib.rs"), "mod store;").unwrap();
        fs::write(dir.path().join("src/store.rs"), "pub mod entry;").unwrap();
        fs::write(dir.path().join("src/store/entry.rs"), "pub struct KvEntry;").unwrap();

        let file = dir.path().join("src/lib.rs");
        let crate_root = dir.path().join("src");
        let result = resolve_rust_import(
            "crate::store::entry::KvEntry",
            &file,
            &crate_root,
            dir.path(),
        );
        assert!(result.is_some());
        let result_path = result.unwrap();
        assert!(
            result_path.ends_with("store/entry.rs"),
            "Expected store/entry.rs, got: {result_path}"
        );
    }

    #[test]
    fn test_resolve_rust_import_nested_module_dir() {
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join("src/foo/bar")).unwrap();
        fs::write(dir.path().join("Cargo.toml"), "[package]\nname = \"test\"").unwrap();
        fs::write(dir.path().join("src/lib.rs"), "mod foo;").unwrap();
        fs::write(dir.path().join("src/foo/mod.rs"), "pub mod bar;").unwrap();
        fs::write(dir.path().join("src/foo/bar/mod.rs"), "pub struct Baz;").unwrap();
        let file = dir.path().join("src/lib.rs");
        let crate_root = dir.path().join("src");
        let result = resolve_rust_import("crate::foo::bar", &file, &crate_root, dir.path());
        assert!(result.is_some());
    }

    #[test]
    fn test_ts_path_resolver_multiple_wildcards() {
        let dir = TempDir::new().unwrap();
        let tsconfig = r#"{"compilerOptions":{"baseUrl":".","paths":{"**/*":["src/**/*"]}}}"#;
        fs::write(dir.path().join("tsconfig.json"), tsconfig).unwrap();
        fs::create_dir_all(dir.path().join("src/components/ui")).unwrap();
        fs::write(dir.path().join("src/components/ui/Button.tsx"), "export {}").unwrap();
        let resolver = TsPathResolver::from_tsconfig(dir.path()).unwrap();
        let exts: HashSet<String> = ["tsx", "ts"].iter().map(|s| s.to_string()).collect();
        assert!(
            resolver
                .resolve("components/ui/Button", Some(&exts))
                .is_some()
        );
    }

    #[test]
    fn test_ts_path_resolver_caching() {
        let dir = create_test_project();
        let resolver = TsPathResolver::from_tsconfig(dir.path()).unwrap();
        let exts: HashSet<String> = ["ts"].iter().map(|s| s.to_string()).collect();
        let result1 = resolver.resolve("src/index", Some(&exts));
        let result2 = resolver.resolve("src/index", Some(&exts));
        assert!(result1.is_some());
        assert_eq!(result1, result2);
    }

    #[test]
    fn test_load_package_exports() {
        let dir = TempDir::new().unwrap();
        let package_json = r#"{"name":"test","exports":{".":"./dist/index.js","./utils":"./dist/utils/index.js"}}"#;
        fs::write(dir.path().join("package.json"), package_json).unwrap();
        let exports = load_package_exports(dir.path()).unwrap();
        assert_eq!(exports.get("."), Some(&"./dist/index.js".to_string()));
    }

    #[test]
    fn test_ts_path_resolver_with_package_exports() {
        let dir = TempDir::new().unwrap();
        let tsconfig = r#"{"compilerOptions": {"baseUrl": "."}}"#;
        fs::write(dir.path().join("tsconfig.json"), tsconfig).unwrap();
        let package_json = r#"{"exports":{"./utils":"./dist/utils.js"}}"#;
        fs::write(dir.path().join("package.json"), package_json).unwrap();
        fs::create_dir_all(dir.path().join("dist")).unwrap();
        fs::write(dir.path().join("dist/utils.js"), "export {}").unwrap();
        let resolver = TsPathResolver::from_tsconfig(dir.path()).unwrap();
        assert!(resolver.resolve("./utils", None).is_none());
    }

    #[test]
    fn crosslang_resolution_deterministic() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("src");
        fs::create_dir_all(&src).unwrap();

        // Create sibling files with different language extensions
        fs::write(src.join("helper.py"), "def run(): pass\n").unwrap();
        fs::write(src.join("helper.swift"), "func run() {}\n").unwrap();
        fs::write(src.join("helper.ts"), "export function run() {}\n").unwrap();

        // HashSet with extensions in non-deterministic order
        let mut exts = HashSet::new();
        exts.insert("swift".to_string());
        exts.insert("py".to_string());
        exts.insert("ts".to_string());

        // 1. Python candidate resolution must deterministically choose .py, never .swift
        for _ in 0..10 {
            let res = resolve_python_candidate(src.join("helper"), dir.path(), &[], Some(&exts));
            assert!(res.is_some());
            let path = res.unwrap();
            assert!(
                path.ends_with("helper.py"),
                "Expected helper.py, got: {path}"
            );
        }

        // 2. Python candidate resolution must NEVER resolve to .swift even if .py does not exist
        fs::remove_file(src.join("helper.py")).unwrap();
        let res_no_py = resolve_python_candidate(src.join("helper"), dir.path(), &[], Some(&exts));
        assert!(
            res_no_py.is_none(),
            "Python candidate must not resolve to swift or other languages, got: {:?}",
            res_no_py
        );

        // 3. Two runs on the same fixture must yield identical edge resolution
        fs::write(src.join("helper.py"), "def run(): pass\n").unwrap();
        let run1 = resolve_with_extensions(src.join("helper"), dir.path(), Some(&exts));
        let run2 = resolve_with_extensions(src.join("helper"), dir.path(), Some(&exts));
        assert_eq!(run1, run2);
    }

    #[test]
    fn globs_converge_through_a_cycle_and_preserve_explicit_precedence() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir(root.join("src")).unwrap();
        for (file, contents) in [
            ("Cargo.toml", "[package]\nname='facade'"),
            (
                "src/lib.rs",
                "pub mod a;\npub mod b;\npub use a::*;\npub use b::*;\npub use a::Choice;",
            ),
            (
                "src/a.rs",
                "pub struct Choice;\npub struct Ambiguous;\npub use crate::b::*;",
            ),
            (
                "src/b.rs",
                "pub struct Choice;\npub struct Ambiguous;\npub struct Unique;\npub use crate::a::*;",
            ),
        ] {
            fs::write(root.join(file), contents).unwrap();
        }
        let query = |name: &str| resolve_rust_reexport_targets("src/lib.rs", &[name.into()], root);
        assert_eq!(query("Choice"), ["src/a.rs"]);
        assert!(query("Ambiguous").is_empty());
        assert_eq!(query("Unique"), ["src/b.rs"]);
    }

    fn glob_crate(root: &Path, files: &[(&str, &str)]) {
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"globs\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        for (rel, content) in files {
            let path = root.join(rel);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(path, content).unwrap();
        }
    }

    #[test]
    fn glob_prelude_chain_resolves_item_to_defining_file() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        glob_crate(
            root,
            &[
                (
                    "src/lib.rs",
                    "pub mod prelude;\npub mod api;\npub mod models;\n",
                ),
                ("src/prelude.rs", "pub use crate::api::*;\n"),
                ("src/api.rs", "pub use crate::models::*;\n"),
                ("src/models.rs", "pub struct User;\npub fn load() {}\n"),
            ],
        );
        let prelude = root.join("src/prelude.rs");
        match resolve_glob_reexported_item(&prelude, "load", Some(root)) {
            GlobReexportOutcome::Resolved(path) => {
                assert!(path.ends_with("src/models.rs"), "got {}", path.display())
            }
            other => panic!("expected Resolved, got {other:?}"),
        }
        assert_eq!(
            resolve_glob_reexported_item(&prelude, "Nowhere", Some(root)),
            GlobReexportOutcome::NotFound
        );
    }

    #[test]
    fn explicit_item_shadows_glob_and_conflicting_globs_are_ambiguous() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        glob_crate(
            root,
            &[
                (
                    "src/lib.rs",
                    "pub mod prelude;\npub mod a;\npub mod b;\npub mod own;\n",
                ),
                (
                    "src/prelude.rs",
                    "pub use crate::a::*;\npub use crate::b::*;\n",
                ),
                ("src/a.rs", "pub struct Dup;\npub struct OnlyA;\n"),
                ("src/b.rs", "pub struct Dup;\n"),
                ("src/own.rs", "pub use crate::a::*;\npub struct OnlyA;\n"),
            ],
        );
        let prelude = root.join("src/prelude.rs");
        match resolve_glob_reexported_item(&prelude, "Dup", Some(root)) {
            GlobReexportOutcome::Ambiguous(candidates) => assert_eq!(candidates.len(), 2),
            other => panic!("expected Ambiguous, got {other:?}"),
        }
        // Ambiguity never picks a side: the facade yields no target for `Dup`.
        assert!(resolve_rust_reexport_targets("src/prelude.rs", &["Dup".into()], root).is_empty());
        // `own.rs` defines `OnlyA` itself: the glob from `a` is shadowed.
        assert_eq!(
            resolve_glob_reexported_item(&root.join("src/own.rs"), "OnlyA", Some(root)),
            GlobReexportOutcome::NotFound
        );
    }

    #[test]
    fn glob_cycles_terminate_and_long_chains_hit_the_cap() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let mut files: Vec<(String, String)> = vec![
            (
                "src/cyc_a.rs".to_string(),
                "pub use crate::cyc_b::*;\n".to_string(),
            ),
            (
                "src/cyc_b.rs".to_string(),
                "pub use crate::cyc_a::*;\n".to_string(),
            ),
        ];
        let mut lib = String::from("pub mod cyc_a;\npub mod cyc_b;\n");
        let chain = GLOB_REEXPORT_MAX_ROUNDS + 4;
        for i in 0..chain {
            lib.push_str(&format!("pub mod m{i};\n"));
            let body = if i + 1 == chain {
                "pub struct Deep;\n".to_string()
            } else {
                format!("pub use crate::m{}::*;\n", i + 1)
            };
            files.push((format!("src/m{i}.rs"), body));
        }
        files.push(("src/lib.rs".to_string(), lib));
        let borrowed: Vec<(&str, &str)> = files
            .iter()
            .map(|(rel, body)| (rel.as_str(), body.as_str()))
            .collect();
        glob_crate(root, &borrowed);

        assert_eq!(
            resolve_glob_reexported_item(&root.join("src/cyc_a.rs"), "Anything", Some(root)),
            GlobReexportOutcome::NotFound
        );
        assert_eq!(
            resolve_glob_reexported_item(&root.join("src/m0.rs"), "Deep", Some(root)),
            GlobReexportOutcome::CapReached,
            "a chain longer than the round cap stays unresolved, not zeroed"
        );
        // One branch out of budget must not discard what already converged:
        // a facade close to the item still resolves it.
        let near = format!("src/m{}.rs", chain - 4);
        match resolve_glob_reexported_item(&root.join(near), "Deep", Some(root)) {
            GlobReexportOutcome::Resolved(path) => {
                let last = format!("src/m{}.rs", chain - 1);
                assert!(path.ends_with(&last), "got {}", path.display())
            }
            other => panic!("expected Resolved, got {other:?}"),
        }
    }

    #[test]
    fn path_dependency_outside_scan_root_stays_unresolved() {
        // Named semantic delta of the resolver: the `canonical_abs`
        // fallback was removed from the Rust resolver, so files that live
        // outside the scan root are no longer resolution targets. This test
        // is the falsifier: if someone reintroduces out-of-root resolution,
        // it fails and the delta has to be renegotiated, not reintroduced
        // silently.
        let dir = TempDir::new().unwrap();
        let ws = dir.path().join("ws");
        let external = dir.path().join("external");
        fs::create_dir_all(ws.join("src")).unwrap();
        fs::create_dir_all(external.join("src")).unwrap();
        fs::write(
            ws.join("Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nhelper = { path = \"../external\" }\n",
        )
        .unwrap();
        fs::write(ws.join("src/lib.rs"), "use helper::util;\n").unwrap();
        fs::write(
            external.join("Cargo.toml"),
            "[package]\nname = \"helper\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::write(external.join("src/lib.rs"), "pub mod util;\n").unwrap();
        fs::write(external.join("src/util.rs"), "pub fn run() {}\n").unwrap();

        let file = ws.join("src/lib.rs");
        let crate_root = ws.join("src");
        // Scan root is `ws`: the dependency's files sit outside it and must
        // not resolve, neither through the cross-crate path dependency walk...
        assert_eq!(
            resolve_cross_crate_import("helper::util", &file, &crate_root, &ws),
            None,
            "a path dependency outside the scan root must stay unresolved"
        );
        // ...nor through the full import resolver.
        assert_eq!(
            resolve_rust_import("helper::util", &file, &crate_root, &ws),
            None,
            "the import resolver must not escape the scan root"
        );
        // Control: widen the scan root to the common parent and the very same
        // layout resolves, proving the refusal above is the root boundary.
        let resolved = resolve_cross_crate_import("helper::util", &file, &crate_root, dir.path())
            .expect("the same dependency resolves once the scan root contains it");
        assert!(resolved.ends_with("external/src/util.rs"), "got {resolved}");
    }

    #[test]
    fn inherited_target_dependency_alias_follows_glob_chain() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        for folder in ["app/src", "other/src"] {
            fs::create_dir_all(root.join(folder)).unwrap();
        }
        for (path, content) in [
            (
                "Cargo.toml",
                "[workspace]\nmembers=['app']\n[workspace.dependencies]\nwire={path='other',package='real-name'}",
            ),
            (
                "app/Cargo.toml",
                "[package]\nname='app'\n[target.'cfg(unix)'.dependencies]\nwire.workspace=true",
            ),
            ("app/src/lib.rs", "pub use wire::Thing;"),
            ("other/Cargo.toml", "[package]\nname='real-name'"),
            ("other/src/lib.rs", "pub mod api;\npub use api::*;"),
            ("other/src/api.rs", "pub struct Thing;"),
        ] {
            fs::write(root.join(path), content).unwrap();
        }
        let lib = resolve_cross_crate_import(
            "wire::Thing",
            &root.join("app/src/lib.rs"),
            &root.join("app/src"),
            root,
        )
        .unwrap();
        assert_eq!(lib, "other/src/lib.rs");
        assert_eq!(
            resolve_rust_reexport_targets(&lib, &["Thing".into()], root),
            vec!["other/src/api.rs"]
        );
        assert!(
            resolve_rust_import(
                "mod::path:../../Cargo.toml",
                &root.join("app/src/lib.rs"),
                &root.join("app/src"),
                &root.join("app")
            )
            .is_none()
        );
    }

    #[test]
    fn cross_crate_reexport_consumers_visible() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();

        // Workspace manifest
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/crate_a\", \"crates/crate_b\"]\n",
        )
        .unwrap();

        // Crate A
        let crate_a_dir = root.join("crates/crate_a");
        fs::create_dir_all(crate_a_dir.join("src")).unwrap();
        fs::write(
            crate_a_dir.join("Cargo.toml"),
            "[package]\nname = \"crate-a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\nname = \"crate_a\"\npath = \"src/lib.rs\"\n",
        )
        .unwrap();
        fs::write(
            crate_a_dir.join("src/lib.rs"),
            "pub mod internal;\npub use internal::ExportedType;\n",
        )
        .unwrap();
        fs::write(
            crate_a_dir.join("src/internal.rs"),
            "pub struct ExportedType;\n",
        )
        .unwrap();

        // Crate B
        let crate_b_dir = root.join("crates/crate_b");
        fs::create_dir_all(crate_b_dir.join("src")).unwrap();
        fs::write(
            crate_b_dir.join("Cargo.toml"),
            "[package]\nname = \"crate-b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\nname = \"crate_b\"\npath = \"src/lib.rs\"\n\n[dependencies]\ncrate_a = { path = \"../crate_a\" }\n",
        )
        .unwrap();
        fs::write(
            crate_b_dir.join("src/lib.rs"),
            "pub use crate_a::ExportedType;\n",
        )
        .unwrap();

        let file_b = crate_b_dir.join("src/lib.rs");
        let crate_b_root = crate_b_dir.join("src");

        // 1. Direct cross-crate re-export resolution
        let resolved = resolve_rust_import("crate_a::ExportedType", &file_b, &crate_b_root, root);
        assert!(resolved.is_some(), "Expected cross-crate import to resolve");
        let resolved_path = resolved.unwrap();
        assert!(
            resolved_path.contains("crates/crate_a/src/lib.rs"),
            "Expected resolved path to point to crate_a lib.rs, got: {resolved_path}"
        );

        // 2. Direct submodule resolution across crates
        let resolved_sub = resolve_rust_import(
            "crate_a::internal::ExportedType",
            &file_b,
            &crate_b_root,
            root,
        );
        assert!(
            resolved_sub.is_some(),
            "Expected submodule import to resolve"
        );
        let resolved_sub_path = resolved_sub.unwrap();
        assert!(
            resolved_sub_path.contains("crates/crate_a/src/internal.rs"),
            "Expected resolved path to point to internal.rs, got: {resolved_sub_path}"
        );

        // 3. Impact analysis: re-export in crate A consumed in crate B -> impact B->A visible
        use crate::impact::{ImpactOptions, analyze_impact};
        use crate::snapshot::{GraphEdge, Snapshot};

        let mut snapshot = Snapshot::new(vec!["crates".to_string()]);
        let internal_path = "crates/crate_a/src/internal.rs";
        let lib_a_path = "crates/crate_a/src/lib.rs";
        let lib_b_path = "crates/crate_b/src/lib.rs";

        // Edge 1: lib_a reexports internal
        snapshot.edges.push(GraphEdge {
            from: lib_a_path.to_string(),
            to: internal_path.to_string(),
            label: "reexport".to_string(),
        });
        // Edge 2: lib_b consumes lib_a reexport
        snapshot.edges.push(GraphEdge {
            from: lib_b_path.to_string(),
            to: resolved_path.clone(),
            label: "reexport".to_string(),
        });

        let impact_internal = analyze_impact(&snapshot, internal_path, &ImpactOptions::default());
        assert!(
            impact_internal
                .direct_consumers
                .iter()
                .any(|c| c.file == lib_a_path),
            "Crate A lib.rs must be a direct consumer of internal.rs"
        );
        assert!(
            impact_internal
                .transitive_consumers
                .iter()
                .any(|c| c.file == lib_b_path),
            "Crate B lib.rs must be a transitive consumer of internal.rs via re-export chain"
        );

        let impact_lib_a = analyze_impact(&snapshot, lib_a_path, &ImpactOptions::default());
        assert!(
            impact_lib_a
                .direct_consumers
                .iter()
                .any(|c| c.file == lib_b_path),
            "Crate B lib.rs must be visible as a direct consumer of crate A lib.rs"
        );
    }

    #[test]
    fn path_dependency_resolves_without_workspace_membership() {
        // Crate A depends on Crate B via `path = "../b"`, but there is NO
        // `[workspace]` manifest at all (wezterm-style: some crates are wired
        // together purely through path deps, never registered as workspace
        // members anywhere).
        let dir = TempDir::new().unwrap();
        let root = dir.path();

        let crate_a_dir = root.join("crates/a");
        fs::create_dir_all(crate_a_dir.join("src")).unwrap();
        fs::write(
            crate_a_dir.join("Cargo.toml"),
            "[package]\nname = \"a\"\n\n[dependencies]\nb = { path = \"../b\" }\n",
        )
        .unwrap();
        fs::write(crate_a_dir.join("src/lib.rs"), "use b::Thing;").unwrap();

        let crate_b_dir = root.join("crates/b");
        fs::create_dir_all(crate_b_dir.join("src")).unwrap();
        fs::write(crate_b_dir.join("Cargo.toml"), "[package]\nname = \"b\"\n").unwrap();
        fs::write(crate_b_dir.join("src/lib.rs"), "pub struct Thing;").unwrap();

        let file_a = crate_a_dir.join("src/lib.rs");
        let crate_a_root = crate_a_dir.join("src");

        let resolved = resolve_rust_import("b::Thing", &file_a, &crate_a_root, root);
        assert!(
            resolved.is_some(),
            "expected path-dependency crate b to resolve without being a workspace member"
        );
        let resolved_path = resolved.unwrap();
        assert!(
            resolved_path.ends_with("crates/b/src/lib.rs"),
            "expected resolution to crates/b/src/lib.rs, got: {resolved_path}"
        );
    }

    #[test]
    fn dependency_name_never_falls_back_to_coincidental_local_file() {
        // `rmp` is declared as a REGISTRY dependency (no path — this is not a
        // path-dep scenario), and an unrelated local file `rmp.rs` happens
        // to share the name. `use rmp::Serializer;` must not coincidentally
        // resolve to that local file: there is no `mod rmp;` anywhere
        // bringing it into the module tree, so it is not actually reachable
        // as `crate::rmp` — the bare `use rmp::...` can only mean the crate.
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"test\"\n\n[dependencies]\nrmp = \"0.8\"\n",
        )
        .unwrap();
        fs::write(root.join("src/lib.rs"), "fn main() {}").unwrap();
        // Unrelated local file that merely shares the dependency's name.
        fs::write(root.join("src/rmp.rs"), "pub struct Serializer;").unwrap();

        let file = root.join("src/lib.rs");
        let crate_root = root.join("src");
        let resolved = resolve_rust_import("rmp::Serializer", &file, &crate_root, root);
        assert!(
            resolved.is_none(),
            "expected `use rmp::Serializer` to stay unresolved-external, got: {resolved:?}"
        );
    }

    #[test]
    fn local_module_with_matching_mod_declaration_still_resolves() {
        // Sanity check for the gate above: a *genuine* local module that
        // happens to share a dependency's name (declared via `mod rmp;`)
        // must still resolve locally — the gate only refuses the
        // coincidental, undeclared case.
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"test\"\n\n[dependencies]\nrmp = \"0.8\"\n",
        )
        .unwrap();
        fs::write(root.join("src/lib.rs"), "mod rmp;").unwrap();
        fs::write(root.join("src/rmp.rs"), "pub struct Serializer;").unwrap();

        let file = root.join("src/lib.rs");
        let crate_root = root.join("src");
        let resolved = resolve_rust_import("rmp::Serializer", &file, &crate_root, root);
        assert!(
            resolved.is_some(),
            "expected a genuinely mod-declared local `rmp` to still resolve"
        );
    }

    #[test]
    fn ts_nodenext_js_specifier_resolves_to_ts_tsx_mts_and_cts_sources() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/schema.ts"), "export type Row = {};").unwrap();
        fs::write(root.join("src/view.tsx"), "export const View = () => null;").unwrap();
        fs::write(root.join("src/esm.mts"), "export const x = 1;").unwrap();
        fs::write(root.join("src/cjs.cts"), "export const y = 2;").unwrap();
        fs::write(root.join("src/real.js"), "export const real = true;").unwrap();
        fs::write(root.join("src/real.ts"), "export const shadow = false;").unwrap();

        let exts: HashSet<String> = ["ts", "tsx", "js", "mjs", "cjs", "mts", "cts"]
            .into_iter()
            .map(String::from)
            .collect();

        assert_eq!(
            resolve_with_extensions_hint(root.join("src/schema.js"), root, Some(&exts), Some("ts"))
                .as_deref(),
            Some("src/schema.ts")
        );
        assert_eq!(
            resolve_with_extensions_hint(root.join("src/view.js"), root, Some(&exts), Some("ts"))
                .as_deref(),
            Some("src/view.tsx")
        );
        assert_eq!(
            resolve_with_extensions_hint(root.join("src/esm.mjs"), root, Some(&exts), Some("ts"))
                .as_deref(),
            Some("src/esm.mts")
        );
        assert_eq!(
            resolve_with_extensions_hint(root.join("src/cjs.cjs"), root, Some(&exts), Some("ts"))
                .as_deref(),
            Some("src/cjs.cts")
        );
        // Existing `.js` file on disk continues to win over `.ts` fallback.
        assert_eq!(
            resolve_with_extensions_hint(root.join("src/real.js"), root, Some(&exts), Some("ts"))
                .as_deref(),
            Some("src/real.js")
        );
    }
}
