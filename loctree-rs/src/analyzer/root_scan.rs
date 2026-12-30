use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::thread;

use globset::GlobSet;
use serde_json::json;

use crate::args::ParsedArgs;
use crate::fs_utils::{GitIgnoreChecker, ScanCandidates, gather_files_with_candidates};
use crate::snapshot::Snapshot;
use crate::types::{
    ColorMode, ExportIndex, FileAnalysis, ImportEntry, ImportKind, Options, OutputMode, PayloadMap,
};

use super::classify::is_dev_file;
use super::link_inputs::{self, LinkInputCheck, LinkInputs};
use super::resolvers::{
    ExtractedResolverConfig, TsPathResolver, resolve_js_relative, resolve_python_absolute,
    resolve_python_relative, resolve_rust_import,
};
use super::scan::{
    AnalyzeContext, analyze_file_unbound, bind_rust_and_cargo, file_content_hash_within_root,
    matches_focus, resolve_event_constants_across_files, strip_excluded,
};
use super::{DupLocation, DupSeverity, RankedDup, coverage::CommandUsage, twins};

pub struct ScanConfig<'a> {
    pub roots: &'a [PathBuf],
    pub parsed: &'a ParsedArgs,
    pub extensions: Option<HashSet<String>>,
    pub focus_set: &'a Option<GlobSet>,
    pub exclude_set: &'a Option<GlobSet>,
    pub ignore_exact: HashSet<String>,
    pub ignore_prefixes: Vec<String>,
    pub py_stdlib: &'a HashSet<String>,
    /// Cached file analyses from previous snapshot for incremental scanning
    pub cached_analyses: Option<&'a HashMap<String, crate::types::FileAnalysis>>,
    /// Force collection of graph edges (for Init mode snapshots)
    pub collect_edges: bool,
    /// Custom Tauri command macros from .loctree/config.toml
    pub custom_command_macros: &'a [String],
    /// Command detection exclusions (DOM/invoke/invalid) from config
    pub command_detection: crate::analyzer::ast_js::CommandDetectionConfig,
}

#[derive(Clone)]
pub struct RootContext {
    pub root_path: PathBuf,
    pub options: Options,
    pub analyses: Vec<FileAnalysis>,
    pub export_index: ExportIndex,
    pub dynamic_summary: Vec<(String, Vec<String>)>,
    pub cascades: Vec<(String, String)>,
    pub filtered_ranked: Vec<RankedDup>,
    pub graph_edges: Vec<(String, String, String)>,
    pub loc_map: HashMap<String, usize>,
    pub languages: HashSet<String>,
    pub tsconfig_summary: serde_json::Value,
    pub calls_with_generics: Vec<serde_json::Value>,
    pub renamed_handlers: Vec<serde_json::Value>,
    pub barrels: Vec<BarrelInfo>,
}

impl Default for RootContext {
    fn default() -> Self {
        Self {
            root_path: PathBuf::new(),
            options: Options::default(),
            analyses: Vec::new(),
            export_index: HashMap::new(),
            dynamic_summary: Vec::new(),
            cascades: Vec::new(),
            filtered_ranked: Vec::new(),
            graph_edges: Vec::new(),
            loc_map: HashMap::new(),
            languages: HashSet::new(),
            tsconfig_summary: serde_json::json!({}),
            calls_with_generics: Vec::new(),
            renamed_handlers: Vec::new(),
            barrels: Vec::new(),
        }
    }
}

#[derive(Clone)]
pub struct BarrelInfo {
    pub path: String,
    pub module_id: String,
    pub reexport_count: usize,
    pub target_count: usize,
    pub mixed: bool,
    pub targets: Vec<String>,
}

#[derive(Clone)]
pub struct ScanResults {
    pub contexts: Vec<RootContext>,
    pub global_fe_commands: CommandUsage,
    pub global_be_commands: CommandUsage,
    pub global_fe_payloads: PayloadMap,
    pub global_be_payloads: PayloadMap,
    pub global_analyses: Vec<FileAnalysis>,
    /// Extracted TypeScript resolver configuration for caching in snapshot
    pub ts_resolver_config: Option<ExtractedResolverConfig>,
    /// Python root paths for caching in snapshot
    pub py_roots: Vec<String>,
}

/// Result from scanning a single root (used for parallel processing)
struct SingleRootResult {
    context: RootContext,
    fe_commands: CommandUsage,
    be_commands: CommandUsage,
    fe_payloads: PayloadMap,
    be_payloads: PayloadMap,
    analyses: Vec<FileAnalysis>,
    /// Extracted TS resolver config (if tsconfig found in this root)
    ts_resolver_config: Option<ExtractedResolverConfig>,
    /// Python roots used for this root scan
    py_roots: Vec<String>,
}

/// Maximum number of roots to scan in parallel (bounded parallelism)
const MAX_PARALLEL_ROOTS: usize = 4;

/// True for a Makefile recipe line naming a script path (`$(PY) tools/x.py`):
/// the dispatch class, labelled `call` whichever pass resolved it.
pub(crate) fn is_makefile_recipe_ref(path: &str, import: &ImportEntry) -> bool {
    let file_name = std::path::Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    crate::analyzer::makefile::is_makefile_name(file_name)
        && crate::analyzer::makefile::is_recipe_script_source(&import.source)
}

/// Project known import semantics into the shared snapshot edge vocabulary.
/// Type edges remain dependencies for navigation; runtime cycle consumers
/// exclude them through `find_cycles_with_lazy`.
pub(crate) fn import_edge_label(import: &ImportEntry) -> &'static str {
    if import.is_mod_declaration {
        "mod"
    } else if import.is_type_checking || import.kind == ImportKind::Type {
        "type_import"
    } else if import.is_lazy {
        "lazy_import"
    } else {
        match import.kind {
            ImportKind::Static | ImportKind::SideEffect => "import",
            ImportKind::Dynamic => "dynamic_import",
            ImportKind::Type => unreachable!("type imports handled before lazy imports"),
        }
    }
}

pub fn scan_roots(cfg: ScanConfig<'_>) -> io::Result<ScanResults> {
    scan_roots_with_cache(cfg, None)
}

/// Watch-owned, pre-finalization analyses, keyed by canonical root and file.
/// Never seed this from a persisted snapshot: cross-file reduction mutates facts.
pub(crate) type RawAnalysisCache = Mutex<HashMap<(PathBuf, PathBuf), FileAnalysis>>;

/// Candidate paths seen by the scan itself, plus races discovered while
/// opening source files. A separate walk cannot prove what this scan saw.
#[derive(Default)]
pub(crate) struct ScanObservation {
    pub(crate) inventory: Mutex<HashMap<PathBuf, Vec<PathBuf>>>,
    pub(crate) link_inputs: Mutex<HashMap<PathBuf, LinkInputs>>,
    pub(crate) source_disappeared: std::sync::atomic::AtomicBool,
}

pub(crate) fn scan_roots_with_cache(
    cfg: ScanConfig<'_>,
    raw_cache: Option<&RawAnalysisCache>,
) -> io::Result<ScanResults> {
    scan_roots_observing(cfg, raw_cache, None)
}

pub(crate) fn scan_roots_observing(
    cfg: ScanConfig<'_>,
    raw_cache: Option<&RawAnalysisCache>,
    observation: Option<&ScanObservation>,
) -> io::Result<ScanResults> {
    // For single root, skip parallelization overhead
    if cfg.roots.len() <= 1 {
        return scan_roots_sequential(cfg, raw_cache, observation);
    }

    // Parallel scanning with bounded concurrency
    let results: Mutex<Vec<SingleRootResult>> = Mutex::new(Vec::new());
    let errors: Mutex<Vec<(PathBuf, io::Error)>> = Mutex::new(Vec::new());

    thread::scope(|s| {
        // Process roots in chunks for bounded parallelism
        for chunk in cfg.roots.chunks(MAX_PARALLEL_ROOTS) {
            let cfg = &cfg;
            let handles: Vec<_> = chunk
                .iter()
                .map(|root_path| {
                    s.spawn(move || scan_single_root(root_path, cfg, raw_cache, observation))
                })
                .collect();

            for (handle, root_path) in handles.into_iter().zip(chunk.iter()) {
                match handle.join() {
                    Ok(Ok(result)) => {
                        let mut guard = match results.lock() {
                            Ok(g) => g,
                            Err(poisoned) => {
                                eprintln!(
                                    "[loctree][warn] result mutex poisoned; salvaging partial data"
                                );
                                poisoned.into_inner()
                            }
                        };
                        guard.push(result);
                    }
                    Ok(Err(e)) => {
                        let mut guard = match errors.lock() {
                            Ok(g) => g,
                            Err(poisoned) => {
                                eprintln!(
                                    "[loctree][warn] error mutex poisoned; salvaging partial errors"
                                );
                                poisoned.into_inner()
                            }
                        };
                        guard.push((root_path.clone(), e));
                    }
                    Err(_) => {
                        let mut guard = match errors.lock() {
                            Ok(g) => g,
                            Err(poisoned) => {
                                eprintln!(
                                    "[loctree][warn] error mutex poisoned; salvaging partial errors"
                                );
                                poisoned.into_inner()
                            }
                        };
                        guard.push((root_path.clone(), io::Error::other("thread panic")));
                    }
                }
            }
        }
    });

    // Check for errors
    let errors = match errors.into_inner() {
        Ok(v) => v,
        Err(poisoned) => {
            eprintln!(
                "[loctree][warn] error mutex poisoned during unwrap; returning partial errors"
            );
            poisoned.into_inner()
        }
    };
    if !errors.is_empty() {
        let first_err = errors.into_iter().next().unwrap();
        return Err(io::Error::new(
            first_err.1.kind(),
            format!("Error scanning {}: {}", first_err.0.display(), first_err.1),
        ));
    }

    // Merge results from all roots
    let all_results = match results.into_inner() {
        Ok(v) => v,
        Err(poisoned) => {
            eprintln!(
                "[loctree][warn] result mutex poisoned during unwrap; returning partial results"
            );
            poisoned.into_inner()
        }
    };
    let mut contexts: Vec<RootContext> = Vec::new();
    let mut global_fe_commands: CommandUsage = HashMap::new();
    let mut global_be_commands: CommandUsage = HashMap::new();
    let mut global_fe_payloads: PayloadMap = HashMap::new();
    let mut global_be_payloads: PayloadMap = HashMap::new();
    let mut global_analyses: Vec<FileAnalysis> = Vec::new();
    let mut ts_resolver_config: Option<ExtractedResolverConfig> = None;
    let mut all_py_roots: Vec<String> = Vec::new();

    for result in all_results {
        contexts.push(result.context);
        for (name, entries) in result.fe_commands {
            global_fe_commands.entry(name).or_default().extend(entries);
        }
        for (name, entries) in result.be_commands {
            global_be_commands.entry(name).or_default().extend(entries);
        }
        for (name, entries) in result.fe_payloads {
            global_fe_payloads.entry(name).or_default().extend(entries);
        }
        for (name, entries) in result.be_payloads {
            global_be_payloads.entry(name).or_default().extend(entries);
        }
        global_analyses.extend(result.analyses);

        // Use first non-None ts_resolver_config (typically from project root)
        if ts_resolver_config.is_none() && result.ts_resolver_config.is_some() {
            ts_resolver_config = result.ts_resolver_config;
        }
        all_py_roots.extend(result.py_roots);
    }

    // Deduplicate py_roots
    all_py_roots.sort();
    all_py_roots.dedup();

    Ok(ScanResults {
        contexts,
        global_fe_commands,
        global_be_commands,
        global_fe_payloads,
        global_be_payloads,
        global_analyses,
        ts_resolver_config,
        py_roots: all_py_roots,
    })
}

/// Wrapper edges use root-relative keys. Resolve them before reducing usage
/// and before overlapping paths from independent roots can meet.
fn propagate_ipc_flows(root: &Path, analyses: &mut [FileAnalysis]) {
    let read = |rel: &str| link_inputs::read_to_string_within(root, &root.join(rel)).ok();
    let report = crate::analyzer::ast_js::dataflow::propagate_ipc_calls(analyses, &read);
    if report.files_read > 0 {
        eprintln!(
            "loct: ipc propagation: {} files read, {} calls resolved, {} events resolved",
            report.files_read, report.resolved_calls, report.resolved_events
        );
    }
}

/// Sequential scanning (original implementation, used for single root)
fn scan_roots_sequential(
    cfg: ScanConfig<'_>,
    raw_cache: Option<&RawAnalysisCache>,
    observation: Option<&ScanObservation>,
) -> io::Result<ScanResults> {
    let mut contexts: Vec<RootContext> = Vec::new();
    let mut global_fe_commands: CommandUsage = HashMap::new();
    let mut global_be_commands: CommandUsage = HashMap::new();
    let mut global_fe_payloads: PayloadMap = HashMap::new();
    let mut global_be_payloads: PayloadMap = HashMap::new();
    let mut global_analyses: Vec<FileAnalysis> = Vec::new();
    let mut ts_resolver_config: Option<ExtractedResolverConfig> = None;
    let mut all_py_roots: Vec<String> = Vec::new();

    for root_path in cfg.roots.iter() {
        let result = scan_single_root(root_path, &cfg, raw_cache, observation)?;

        contexts.push(result.context);
        for (name, entries) in result.fe_commands {
            global_fe_commands.entry(name).or_default().extend(entries);
        }
        for (name, entries) in result.be_commands {
            global_be_commands.entry(name).or_default().extend(entries);
        }
        for (name, entries) in result.fe_payloads {
            global_fe_payloads.entry(name).or_default().extend(entries);
        }
        for (name, entries) in result.be_payloads {
            global_be_payloads.entry(name).or_default().extend(entries);
        }
        global_analyses.extend(result.analyses);

        // Use first non-None ts_resolver_config (typically from project root)
        if ts_resolver_config.is_none() && result.ts_resolver_config.is_some() {
            ts_resolver_config = result.ts_resolver_config;
        }
        all_py_roots.extend(result.py_roots);
    }

    // Deduplicate py_roots
    all_py_roots.sort();
    all_py_roots.dedup();

    Ok(ScanResults {
        contexts,
        global_fe_commands,
        global_be_commands,
        global_fe_payloads,
        global_be_payloads,
        global_analyses,
        ts_resolver_config,
        py_roots: all_py_roots,
    })
}

/// True when `path` is matched by an [`IgnoreMatchers`] set (literal-prefix
/// path OR glob). Mirrors the `.loctignore` half of `fs_utils::should_ignore`,
/// used only to TAG files in `--include-ignored` override mode.
fn path_matches_ignore(matchers: &crate::fs_utils::IgnoreMatchers, path: &std::path::Path) -> bool {
    if matchers
        .ignore_paths
        .iter()
        .any(|ignored| path.starts_with(ignored))
    {
        return true;
    }
    if let Some(globs) = &matchers.ignore_globs
        && globs.is_match(path)
    {
        return true;
    }
    false
}

fn scan_file_options(
    root: &Path,
    parsed: &crate::args::ParsedArgs,
    extensions: Option<HashSet<String>>,
) -> Options {
    let ignore_matchers = crate::fs_utils::build_ignore_matchers(&parsed.ignore_patterns, root);
    // Ensure core language extensions are always included even if user provided a custom list.
    // The trailing text-resource group (properties/xml/svg/txt) is the
    // literal-truth guarantee: detect-narrowed universes (e.g. Cargo root →
    // rs+toml) must still index the resources rg matches, or
    // `find --literal/--regex` under-reports on auto-detected repos.
    let extensions = extensions.map(|mut set| {
        for lang_ext in [
            "go",
            "dart",
            "sh",
            "bash",
            "zsh",
            "fish",
            "mk",
            "make",
            "zig",
            "zon",
            "toml",
            "md",
            "markdown",
            "mdx",
            "json",
            "jsonc",
            "yaml",
            "yml",
            "swift",
            "kt",
            "kts",
            "css",
            "scss",
            "sass",
            "less",
            "html",
            "htm",
            "m",
            "mm",
            "c",
            "cc",
            "cpp",
            "cxx",
            "h",
            "hpp",
            "properties",
            "xml",
            "svg",
            "txt",
            "kdl",
            "snap",
            "sha256",
            "template",
            "sql",
        ] {
            set.insert(lang_ext.to_string());
        }
        set
    });

    Options {
        extensions,
        ignore_paths: ignore_matchers.ignore_paths,
        ignore_globs: ignore_matchers.ignore_globs,
        // --scan-all should ignore gitignore and include everything
        use_gitignore: parsed.use_gitignore && !parsed.scan_all,
        max_depth: parsed.max_depth,
        color: parsed.color,
        output: parsed.output,
        summary: parsed.summary,
        summary_limit: parsed.summary_limit,
        summary_only: parsed.summary_only,
        show_hidden: parsed.show_hidden,
        show_ignored: false, // Only used in tree mode
        loc_threshold: parsed.loc_threshold,
        analyze_limit: parsed.analyze_limit,
        report_path: parsed.report_path.clone(),
        serve: parsed.serve,
        editor_cmd: parsed.editor_cmd.clone(),
        max_graph_nodes: parsed.max_graph_nodes,
        max_graph_edges: parsed.max_graph_edges,
        verbose: parsed.verbose,
        scan_all: parsed.scan_all,
        symbol: parsed.symbol.clone(),
        impact: parsed.impact.clone(),
        find_artifacts: false, // Only used in tree mode
    }
}

pub(crate) fn scan_file_inventory(
    root: &Path,
    parsed: &crate::args::ParsedArgs,
) -> io::Result<Vec<PathBuf>> {
    let options = scan_file_options(
        root,
        parsed,
        parsed
            .extensions
            .clone()
            .or_else(|| Some(super::runner::default_analyzer_exts())),
    );
    let checker = options
        .use_gitignore
        .then(|| GitIgnoreChecker::new(root))
        .flatten();
    let mut paths = crate::fs_utils::gather_file_inventory(root, &options, checker.as_ref())?;
    paths.retain(|path| !crate::fs_utils::is_private_source(path));
    Ok(paths)
}

pub(crate) fn restore_parse_projection(file: &mut FileAnalysis) {
    // Snapshot rows carry the final graph projection. Restore source-local
    // classification and import candidates before applying today's reductions.
    (file.kind, file.is_test, _) = super::classify::file_kind(&file.path);
    file.semantic_facts_ref = None;
    if let Some(inputs) = &mut file.scan_reuse {
        for (index, resolution, target) in inputs.import_overrides.drain(..) {
            if let Some(import) = file.imports.get_mut(index) {
                import.resolution = resolution;
                import.resolved_path = target;
            }
        }
        if let Some(calls) = inputs.command_calls.take() {
            file.command_calls = calls;
        }
        if let Some(events) = inputs.event_emits.take() {
            file.event_emits = events;
        }
        if let Some(events) = inputs.event_listens.take() {
            file.event_listens = events;
        }
    }
}

/// Scan a single root directory and return results
fn scan_single_root(
    root_path: &std::path::Path,
    cfg: &ScanConfig<'_>,
    raw_cache: Option<&RawAnalysisCache>,
    observation: Option<&ScanObservation>,
) -> io::Result<SingleRootResult> {
    // In `--include-ignored` override mode, `.loctignore` patterns are kept out
    // of `ignore_patterns` (so those files are gathered). We build them into a
    // separate matcher here purely to TAG each gathered file as `ignored`.
    let loctignore_override = if cfg.parsed.include_ignored {
        Some(crate::fs_utils::build_ignore_matchers(
            &cfg.parsed.loctignore_override_patterns,
            root_path,
        ))
    } else {
        None
    };
    let root_canon = root_path
        .canonicalize()
        .unwrap_or_else(|_| root_path.to_path_buf());

    let options = scan_file_options(root_path, cfg.parsed, cfg.extensions.clone());

    if options.verbose {
        eprintln!("[loctree][debug] analyzing root {}", root_path.display());
    }

    let git_checker = if options.use_gitignore {
        GitIgnoreChecker::new(root_path)
    } else {
        None
    };

    // Each root owns the resolver memo and its project receipt, including
    // when several roots scan in parallel.
    let _resolver_cache = super::resolvers::enter_rust_resolver_scan_scope();
    let project_inputs = link_inputs::ProjectCapture::begin(&root_canon);
    let (root_resolver, root_ts_inputs) =
        link_inputs::capture(|| TsPathResolver::from_tsconfig(&root_canon));
    let root_ts_key = root_ts_inputs
        .relative_to(&root_canon, root_path)
        .context_key();
    let py_roots = build_py_roots(&root_canon, &cfg.parsed.py_roots);
    let py_key = python_roots_key(&root_canon, &py_roots);
    // The first line of a file without an extension can name any language.
    let script_key = format!("{root_ts_key}{py_key}");

    // Extract resolver config for caching in snapshot
    let extracted_ts_config = root_resolver.as_ref().map(|r| r.extract_config());
    let py_roots_strings: Vec<String> = py_roots
        .iter()
        .map(|p| p.to_string_lossy().to_string())
        .collect();

    let mut files = Vec::new();
    let mut visited = HashSet::new();
    let mut candidates = ScanCandidates::default();
    gather_files_with_candidates(
        root_path,
        &options,
        0,
        git_checker.as_ref(),
        &mut visited,
        &mut files,
        observation.map(|_| &mut candidates),
    )?;
    files.retain(|path| !crate::fs_utils::is_private_source(path));
    if let Some(observation) = observation {
        candidates
            .paths
            .retain(|path| !crate::fs_utils::is_private_source(path));
        if candidates.disappeared {
            observation
                .source_disappeared
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
        observation
            .inventory
            .lock()
            .map_err(|_| io::Error::other("scan inventory mutex poisoned"))?
            .insert(root_canon.clone(), candidates.paths);
    }

    if let (Some(focus), Some(exclude)) = (cfg.focus_set, cfg.exclude_set) {
        let mut overlapping = Vec::new();
        for path in &files {
            let canon = path.canonicalize().unwrap_or_else(|_| path.clone());
            if focus.is_match(&canon) && exclude.is_match(&canon) {
                overlapping.push(canon.display().to_string());
                if overlapping.len() >= 5 {
                    break;
                }
            }
        }
        if !overlapping.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "--focus and --exclude-report overlap on: {}",
                    overlapping.join(", ")
                ),
            ));
        }
    }

    let mut analyses = Vec::new();
    let mut export_index: ExportIndex = HashMap::new();
    let mut reexport_edges: Vec<(String, Option<String>)> = Vec::new();
    let mut dynamic_summary: Vec<(String, Vec<String>)> = Vec::new();
    let mut fe_commands: CommandUsage = HashMap::new();
    let mut be_commands: CommandUsage = HashMap::new();
    let mut fe_payloads: PayloadMap = HashMap::new();
    let mut be_payloads: PayloadMap = HashMap::new();
    let mut graph_edges: Vec<(String, String, String)> = Vec::new();
    let mut loc_map: HashMap<String, usize> = HashMap::new();
    let mut languages: HashSet<String> = HashSet::new();
    let mut barrels: Vec<BarrelInfo> = Vec::new();

    let mut cached_hits = 0usize;
    let mut fresh_scans = 0usize;

    // One resolver and specifier cache per package, even when two siblings
    // use the same alias. Discover from source parents so extension-filtered
    // scans need not index the config itself.
    let uses_tsconfig = |file: &Path| {
        matches!(
            file.extension().and_then(|e| e.to_str()),
            Some(
                "js" | "jsx"
                    | "ts"
                    | "tsx"
                    | "mjs"
                    | "cjs"
                    | "mts"
                    | "cts"
                    | "vue"
                    | "svelte"
                    | "astro"
                    | "html"
                    | "htm"
                    | "css"
            )
        )
    };
    let mut scoped = HashMap::new();
    for file in files.iter().filter(|file| uses_tsconfig(file)) {
        for dir in file.ancestors().skip(1) {
            if dir == root_canon || !dir.starts_with(&root_canon) || scoped.contains_key(dir) {
                break;
            }
            let (resolver, inputs) = link_inputs::capture(|| {
                let config = dir.join("tsconfig.json");
                (link_inputs::is_file(&config) && !link_inputs::is_symlink(&config))
                    .then(|| TsPathResolver::from_config_path(&root_canon, &config))
                    .flatten()
            });
            let key = resolver
                .as_ref()
                .map(|_| inputs.relative_to(&root_canon, root_path).context_key());
            scoped.insert(dir.to_path_buf(), resolver.zip(key));
        }
    }

    let mut check = LinkInputCheck::default();
    for file in files {
        let ext = file
            .extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or_default();
        let scoped_resolver = uses_tsconfig(&file)
            .then(|| {
                file.ancestors()
                    .skip(1)
                    .find_map(|dir| scoped.get(dir).and_then(Option::as_ref))
            })
            .flatten();
        let (ts_resolver, context) = match scoped_resolver {
            Some((resolver, key)) => (Some(resolver), key.as_str()),
            None if ext.eq_ignore_ascii_case("py") => (root_resolver.as_ref(), py_key.as_str()),
            None if ext.eq_ignore_ascii_case("rs") => (None, ""),
            None if ext.is_empty() => (root_resolver.as_ref(), script_key.as_str()),
            None => (root_resolver.as_ref(), root_ts_key.as_str()),
        };
        let analyze_ctx = AnalyzeContext {
            root_canon: &root_canon,
            extensions: options.extensions.as_ref(),
            ts_resolver,
            py_roots: &py_roots,
            py_stdlib: cfg.py_stdlib,
            symbol: options.symbol.as_deref(),
            custom_command_macros: cfg.custom_command_macros,
            command_cfg: &cfg.command_detection,
        };

        // Stat metadata rejects obvious misses cheaply. Whole-second mtime
        // and size cannot prove equality: editors can replace same-size source
        // multiple times inside one second (or preserve an older timestamp).
        let metadata = std::fs::metadata(&file).ok();
        let current_mtime = metadata
            .as_ref()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let current_size = metadata.as_ref().map(|m| m.len()).unwrap_or(0);

        // Compute relative path for cache lookup
        let rel_path = file
            .strip_prefix(&root_canon)
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|_| file.to_string_lossy().to_string())
            .replace('\\', "/");

        let cache_key = (root_canon.clone(), file.clone());
        let cached_raw = raw_cache.and_then(|cache| {
            cache
                .lock()
                .ok()
                .and_then(|cache| cache.get(&cache_key).cloned())
        });
        let cached = cached_raw
            .as_ref()
            .or_else(|| cfg.cached_analyses.and_then(|cache| cache.get(&rel_path)));
        let reusable = match cached {
            Some(cached)
                if !cached.content_hash.is_empty()
                    && cached.mtime > 0
                    && cached.mtime == current_mtime
                    && cached.size == current_size
                    && cached.scan_reuse.as_ref().is_some_and(|inputs| {
                        inputs.context_key.as_deref() == Some(context)
                            && check.matches(&root_canon, &inputs.parse)
                    }) =>
            {
                match file_content_hash_within_root(&root_canon, &file) {
                    Ok(hash) => (hash == cached.content_hash).then_some(cached),
                    Err(error)
                        if error.kind() == io::ErrorKind::NotFound && observation.is_some() =>
                    {
                        // A file can reappear before the parser opens it.
                        None
                    }
                    Err(error) => return Err(error),
                }
            }
            _ => None,
        };
        let mut analysis = if let Some(cached) = reusable {
            cached_hits += 1;
            let mut analysis = cached.clone();
            restore_parse_projection(&mut analysis);
            analysis
        } else {
            fresh_scans += 1;
            let (result, probes) =
                link_inputs::capture_isolated(|| analyze_file_unbound(&file, &analyze_ctx));
            match result {
                Ok(mut a) => {
                    a.mtime = current_mtime;
                    // The parser can also consume dependencies outside the
                    // indexed path set (for example py.typed).
                    if let Some(inputs) = &mut a.scan_reuse {
                        inputs.parse = probes.relative_to(&root_canon, root_path);
                        inputs.context_key = Some(context.to_owned());
                    }
                    // SQLite diet: strip minified/vendored megablob symbol
                    // tables once, here, so memory and the stores agree.
                    crate::snapshot_diet::diet_analysis(&root_canon, &file, &mut a, true);
                    a
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound && observation.is_some() => {
                    if let Some(observation) = observation {
                        observation
                            .source_disappeared
                            .store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    continue;
                }
                Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                    // Skip binary files or invalid UTF-8
                    continue;
                }
                Err(e) => return Err(e),
            }
        };
        if let Some(cache) = raw_cache {
            cache
                .lock()
                .map_err(|_| io::Error::other("raw analysis cache poisoned"))?
                .insert(cache_key, analysis.clone());
        }
        let abs_for_match = root_canon.join(&analysis.path);
        bind_rust_and_cargo(&mut analysis, &abs_for_match, &analyze_ctx);
        // Tag `.loctignore`-excluded files surfaced by `--include-ignored`.
        // Always reset (cache reuse must not carry a stale flag): only the
        // override matcher can set it true.
        analysis.ignored = loctignore_override
            .as_ref()
            .map(|m| path_matches_ignore(m, &abs_for_match))
            .unwrap_or(false);
        loc_map.insert(analysis.path.clone(), analysis.loc);
        // Exclude test fixtures from export index to avoid false positive duplicates
        let is_test_fixture = super::classify::should_exclude_from_reports(&analysis.path);
        if !is_test_fixture {
            for exp in &analysis.exports {
                if analysis.language == "make" {
                    continue;
                }
                if analysis.language == "shell" && exp.kind != "function" {
                    continue;
                }
                if exp.kind == "reexport" {
                    continue;
                }
                if exp.export_type == "default" {
                    continue;
                }
                let name_lc = exp.name.to_lowercase();
                let is_decl = [".d.ts", ".d.tsx", ".d.mts", ".d.cts"]
                    .iter()
                    .any(|ext| analysis.path.ends_with(ext));
                if is_decl && name_lc == "default" {
                    continue;
                }
                let ignored = cfg.ignore_exact.contains(&name_lc)
                    || cfg.ignore_prefixes.iter().any(|p| name_lc.starts_with(p));
                if ignored {
                    continue;
                }
                export_index
                    .entry(exp.name.clone())
                    .or_default()
                    .push(analysis.path.clone());
            }
        }
        for re in &analysis.reexports {
            // Re-export edges are useful for cycle detection and barrel awareness.
            // If the parser didn't resolve the target, try to resolve it here using the same
            // resolution logic as imports (relative or tsconfig alias).
            let mut resolved_target = re.resolved.clone();
            if resolved_target.is_none() {
                let spec = &re.source;
                let ext = file
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|s| s.to_lowercase())
                    .unwrap_or_else(|| analysis.language.clone());
                resolved_target = if spec.starts_with('.') {
                    resolve_js_relative(&file, root_path, spec, options.extensions.as_ref())
                } else if matches!(
                    ext.as_str(),
                    "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "svelte" | "vue" | "astro"
                ) {
                    ts_resolver.and_then(|r| r.resolve(spec, options.extensions.as_ref()))
                } else if ext == "rs" {
                    // this match had no "rs" arm, so Rust `pub use
                    // crate::a::Foo;` reexports (`re.resolved` is already
                    // `None` from the parser — see rust/mod.rs) fell straight
                    // through to `None` forever. Reuse the same Rust import
                    // resolver the import loop below already calls; it
                    // already strips trailing item/brace segments down to the
                    // owning module file.
                    let crate_root = super::resolvers::find_rust_crate_root(&file)
                        .unwrap_or_else(|| root_path.to_path_buf());
                    resolve_rust_import(spec, &file, &crate_root, root_path)
                } else {
                    None
                };
            }

            reexport_edges.push((analysis.path.clone(), resolved_target.clone()));
            let collect_edges = cfg.collect_edges
                || (cfg.parsed.graph && options.report_path.is_some())
                || options.impact.is_some();
            if collect_edges && let Some(target) = &resolved_target {
                graph_edges.push((
                    analysis.path.clone(),
                    target.clone(),
                    "reexport".to_string(),
                ));
                if file.extension().and_then(|e| e.to_str()) == Some("rs") {
                    let mut re_symbols: Vec<String> = match &re.kind {
                        crate::types::ReexportKind::Named(pairs) => {
                            pairs.iter().map(|(orig, _)| orig.clone()).collect()
                        }
                        crate::types::ReexportKind::Star => Vec::new(),
                    };
                    if re_symbols.is_empty()
                        && !matches!(re.kind, crate::types::ReexportKind::Star)
                        && let Some(last) = re.source.rsplit("::").next()
                    {
                        let trimmed = last
                            .split_once(" as ")
                            .map(|(s, _)| s)
                            .unwrap_or(last)
                            .trim();
                        if !trimmed.is_empty() && !trimmed.starts_with('{') && trimmed != "*" {
                            re_symbols.push(trimmed.to_string());
                        }
                    }
                    for def_target in super::resolvers::resolve_rust_reexport_targets(
                        target,
                        &re_symbols,
                        root_path,
                    ) {
                        if def_target != analysis.path {
                            graph_edges.push((
                                analysis.path.clone(),
                                def_target,
                                "reexport".to_string(),
                            ));
                        }
                    }
                    let crate_root = super::resolvers::find_rust_crate_root(&file)
                        .unwrap_or_else(|| root_path.to_path_buf());
                    for hop in super::resolvers::rust_reexport_module_hops(
                        &re.source,
                        &file,
                        &crate_root,
                        root_path,
                    ) {
                        if hop != analysis.path
                            && !graph_edges
                                .iter()
                                .any(|(from, to, _)| from == &analysis.path && to == &hop)
                        {
                            graph_edges.push((analysis.path.clone(), hop, "reexport".to_string()));
                        }
                    }
                }
            }
        }
        if !analysis.dynamic_imports.is_empty() {
            dynamic_summary.push((analysis.path.clone(), analysis.dynamic_imports.clone()));
        }
        let should_collect_edges = cfg.collect_edges
            || (cfg.parsed.graph && options.report_path.is_some())
            || options.impact.is_some();
        if should_collect_edges {
            let ext = file
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_lowercase())
                .unwrap_or_else(|| analysis.language.clone());
            for imp in &analysis.imports {
                let resolved = imp.resolved_path.clone().or_else(|| match ext.as_str() {
                    "py" => {
                        if imp.source.starts_with('.') {
                            resolve_python_relative(
                                &imp.source,
                                &file,
                                root_path,
                                options.extensions.as_ref(),
                            )
                        } else {
                            resolve_python_absolute(
                                &imp.source,
                                &py_roots,
                                root_path,
                                options.extensions.as_ref(),
                            )
                        }
                    }
                    "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "css" | "svelte" | "vue"
                    | "astro" => {
                        if imp.source.starts_with('.') {
                            resolve_js_relative(
                                &file,
                                root_path,
                                &imp.source,
                                options.extensions.as_ref(),
                            )
                        } else {
                            ts_resolver
                                .and_then(|r| r.resolve(&imp.source, options.extensions.as_ref()))
                        }
                    }
                    "rs" => {
                        let crate_root = super::resolvers::find_rust_crate_root(&file)
                            .unwrap_or_else(|| root_path.to_path_buf());
                        let spec = if (imp.source == "super" || imp.source.ends_with("::super"))
                            && imp.raw_path.contains('{')
                        {
                            &imp.raw_path
                        } else {
                            &imp.source
                        };
                        resolve_rust_import(spec, &file, &crate_root, root_path)
                    }
                    _ => None,
                });
                if let Some(target) = resolved {
                    // A Makefile recipe script ref is a dispatch fact, not an
                    // include. The classifier below labels it `call` on a fresh scan and
                    // persists the resolution; the cached analysis must
                    // re-derive the same label on an incremental scan, or
                    // `loct diff` reports every recipe edge as removed+added.
                    let label = if is_makefile_recipe_ref(&analysis.path, imp) {
                        "call"
                    } else {
                        import_edge_label(imp)
                    };
                    // Use full paths for edges (slice module needs exact paths)
                    // Note: normalize_module_id strips /index suffix which breaks slice lookups
                    graph_edges.push((analysis.path.clone(), target.clone(), label.to_string()));
                    if ext == "rs" {
                        let mut imp_symbols: Vec<String> =
                            imp.symbols.iter().map(|s| s.name.clone()).collect();
                        if imp_symbols.is_empty()
                            && !imp.raw_path.contains('{')
                            && let Some(last) = imp.raw_path.rsplit("::").next()
                        {
                            let trimmed = last
                                .split_once(" as ")
                                .map(|(s, _)| s)
                                .unwrap_or(last)
                                .trim();
                            if !trimmed.is_empty() && trimmed != "*" && trimmed != "self" {
                                imp_symbols.push(trimmed.to_string());
                            }
                        }
                        for def_target in super::resolvers::resolve_rust_reexport_targets(
                            &target,
                            &imp_symbols,
                            root_path,
                        ) {
                            if def_target != analysis.path {
                                graph_edges.push((
                                    analysis.path.clone(),
                                    def_target,
                                    label.to_string(),
                                ));
                            }
                        }
                        let crate_root = super::resolvers::find_rust_crate_root(&file)
                            .unwrap_or_else(|| root_path.to_path_buf());
                        let hop_spec = if (imp.source == "super" || imp.source.ends_with("::super"))
                            && imp.raw_path.contains('{')
                        {
                            imp.raw_path.as_str()
                        } else {
                            imp.source.as_str()
                        };
                        for hop in super::resolvers::rust_reexport_module_hops(
                            hop_spec,
                            &file,
                            &crate_root,
                            root_path,
                        ) {
                            if hop != analysis.path
                                && !graph_edges
                                    .iter()
                                    .any(|(from, to, _)| from == &analysis.path && to == &hop)
                            {
                                graph_edges.push((analysis.path.clone(), hop, label.to_string()));
                            }
                        }
                    }
                }
            }
        }
        languages.insert(analysis.language.clone());
        analyses.push(analysis);
    }

    propagate_ipc_flows(&root_canon, &mut analyses);
    for analysis in &analyses {
        let is_excluded_for_commands = cfg
            .exclude_set
            .as_ref()
            .map(|set| {
                let abs_for_match = root_canon.join(&analysis.path);
                let canon = abs_for_match
                    .canonicalize()
                    .unwrap_or_else(|_| abs_for_match.clone());
                set.is_match(&canon)
            })
            .unwrap_or(false);

        // Exclude test fixtures from command analysis to avoid false positives
        let is_test_fixture = super::classify::should_exclude_from_reports(&analysis.path);
        if !is_excluded_for_commands && !is_test_fixture {
            for call in &analysis.command_calls {
                if call.name.contains('.') {
                    // VSCode-style command IDs (e.g. "loctree.analyzeImpact") are not Tauri invokes.
                    continue;
                }
                let mut key = call.name.clone();
                if let Some(stripped) = key.strip_suffix("_command") {
                    key = stripped.to_string();
                } else if let Some(stripped) = key.strip_suffix("_cmd") {
                    key = stripped.to_string();
                }
                fe_commands.entry(key.clone()).or_default().push((
                    analysis.path.clone(),
                    call.line,
                    call.name.clone(),
                ));
                fe_payloads.entry(key).or_default().push((
                    analysis.path.clone(),
                    call.line,
                    call.payload.clone(),
                ));
            }
            for handler in &analysis.command_handlers {
                let mut key = handler
                    .exposed_name
                    .as_ref()
                    .unwrap_or(&handler.name)
                    .clone();
                if let Some(stripped) = key.strip_suffix("_command") {
                    key = stripped.to_string();
                } else if let Some(stripped) = key.strip_suffix("_cmd") {
                    key = stripped.to_string();
                }
                be_payloads.entry(key.clone()).or_default().push((
                    analysis.path.clone(),
                    handler.line,
                    handler.payload.clone(),
                ));
                be_commands.entry(key).or_default().push((
                    analysis.path.clone(),
                    handler.line,
                    handler.name.clone(),
                ));
            }
        }
    }

    let mut barrel_map: HashMap<String, BarrelInfo> = HashMap::new();
    for analysis in &analyses {
        if analysis.reexports.is_empty() {
            continue;
        }
        if !is_index_like(&analysis.path) {
            continue;
        }

        let mut targets: Vec<String> = analysis
            .reexports
            .iter()
            .filter_map(|r| r.resolved.clone().or_else(|| Some(r.source.clone())))
            .map(|t| normalize_module_id(&t).as_key())
            .collect();
        targets.sort();
        targets.dedup();

        let module_id = normalize_module_id(&analysis.path).as_key();
        let entry = barrel_map.entry(module_id.clone()).or_insert(BarrelInfo {
            path: analysis.path.clone(),
            module_id,
            reexport_count: 0,
            target_count: 0,
            mixed: false,
            targets: Vec::new(),
        });

        entry.reexport_count += analysis.reexports.len();
        let has_own_defs = analysis.exports.iter().any(|e| e.kind != "reexport");
        entry.mixed |= has_own_defs;
        entry.targets.extend(targets);
    }
    for (_, mut info) in barrel_map {
        info.targets.sort();
        info.targets.dedup();
        info.target_count = info.targets.len();
        barrels.push(info);
    }
    barrels.sort_by(|a, b| a.path.cmp(&b.path));

    let duplicate_exports: Vec<_> = export_index
        .iter()
        .filter(|(_, files)| files.len() > 1)
        .map(|(name, files)| (name.clone(), files.clone()))
        .collect();

    let reexport_files: HashSet<String> = analyses
        .iter()
        .filter(|a| !a.reexports.is_empty())
        .map(|a| a.path.clone())
        .collect();

    resolve_event_constants_across_files(&mut analyses);

    // (audit): a C-family quote-include is `Local` only when its
    // lexically joined target actually exists in the scanned universe.
    // parse_includes_resolved has no root to probe, so the existence check
    // happens here, against the indexed file set: a missing header (or a
    // path assembled from stray `..` segments) downgrades to `Unknown`, and
    // its already-pushed edge is dropped rather than pointing at a phantom
    // node.
    {
        const C_FAMILY_EXTS: &[&str] = &[
            ".c", ".h", ".cc", ".cpp", ".cxx", ".hpp", ".hxx", ".hh", ".m", ".mm",
        ];
        let is_c_family = |path: &str| C_FAMILY_EXTS.iter().any(|ext| path.ends_with(ext));
        let indexed: HashSet<String> = analyses.iter().map(|a| a.path.clone()).collect();
        let mut phantom_edges: HashSet<(String, String)> = HashSet::new();
        for analysis in &mut analyses {
            if !is_c_family(&analysis.path) {
                continue;
            }
            for (index, import) in analysis.imports.iter_mut().enumerate() {
                if import.resolution == crate::types::ImportResolutionKind::Local
                    && let Some(path) = import.resolved_path.clone()
                    && !indexed.contains(&path)
                {
                    if let Some(inputs) = &mut analysis.scan_reuse {
                        inputs.import_overrides.push((
                            index,
                            import.resolution,
                            import.resolved_path.clone(),
                        ));
                    }
                    import.resolution = crate::types::ImportResolutionKind::Unknown;
                    import.resolved_path = None;
                    phantom_edges.insert((analysis.path.clone(), path));
                }
            }
        }
        if !phantom_edges.is_empty() {
            graph_edges
                .retain(|(from, to, _)| !phantom_edges.contains(&(from.clone(), to.clone())));
        }
    }

    // (post-audit): a Makefile recipe line naming an explicit script path
    // (`$(PY) tools/probe.py`) is a dispatch fact — the honest replacement
    // for the bare-name call synthesis removed as fabrication. The
    // parser records candidates as `Dynamic`+`Unknown`; here each one is
    // verified against the scanned universe (parity) before it earns a
    // `Local` resolution and a `call` edge.
    {
        let indexed: HashSet<String> = analyses.iter().map(|a| a.path.clone()).collect();
        let collect_edges = cfg.collect_edges
            || (cfg.parsed.graph && options.report_path.is_some())
            || options.impact.is_some();
        let mut edge_pairs: HashSet<(String, String)> = graph_edges
            .iter()
            .map(|(from, to, _)| (from.clone(), to.clone()))
            .collect();
        let mut dispatch_edges: Vec<(String, String, String)> = Vec::new();
        for analysis in &mut analyses {
            let file_name = std::path::Path::new(&analysis.path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("");
            if !crate::analyzer::makefile::is_makefile_name(file_name) {
                continue;
            }
            let dir = std::path::Path::new(&analysis.path)
                .parent()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_default();
            for (index, import) in analysis.imports.iter_mut().enumerate() {
                if import.resolved_path.is_some()
                    || !crate::analyzer::makefile::is_recipe_script_source(&import.source)
                {
                    continue;
                }
                let Some(target) =
                    crate::analyzer::makefile::join_recipe_path(&dir, &import.source)
                else {
                    continue;
                };
                if target == analysis.path || !indexed.contains(&target) {
                    continue;
                }
                if let Some(inputs) = &mut analysis.scan_reuse {
                    inputs
                        .import_overrides
                        .push((index, import.resolution, None));
                }
                import.resolution = crate::types::ImportResolutionKind::Local;
                import.resolved_path = Some(target.clone());
                if collect_edges && edge_pairs.insert((analysis.path.clone(), target.clone())) {
                    dispatch_edges.push((analysis.path.clone(), target, "call".to_string()));
                }
            }
        }
        graph_edges.extend(dispatch_edges);
    }

    // Establish implicit graph edges for languages like Swift that rely on global namespace symbols.
    if cfg.collect_edges
        || (cfg.parsed.graph && options.report_path.is_some())
        || options.impact.is_some()
    {
        let implicit_symbol_exports: HashSet<(String, String)> = analyses
            .iter()
            .flat_map(|analysis| {
                analysis
                    .exports
                    .iter()
                    .filter(|export| is_implicit_symbol_export(export))
                    .map(|export| (export.name.clone(), analysis.path.clone()))
            })
            .collect();
        // path -> language lookup so a bare-name usage can only ever
        // resolve to a same-language exporter. Without this, a Swift bare
        // `Foundation` usage could match a same-named `class Foundation`
        // that happens to live in a Python file elsewhere in the repo (probe
        // evidence: vetcoders_install.py gained 26 unrelated Swift
        // "consumers"). Both the exporter-count guard below and the final
        // per-target check use this so cross-language name collisions can
        // neither inflate the "unambiguous" count nor slip through as a
        // target.
        let path_language: HashMap<&str, &str> = analyses
            .iter()
            .map(|analysis| (analysis.path.as_str(), analysis.language.as_str()))
            .collect();
        let mut implicit_exporter_count: HashMap<(&str, &str), usize> = HashMap::new();
        for (name, path) in &implicit_symbol_exports {
            if let Some(lang) = path_language.get(path.as_str()) {
                *implicit_exporter_count
                    .entry((name.as_str(), *lang))
                    .or_default() += 1;
            }
        }
        let mut implicit_edges = HashSet::new();
        for analysis in &analyses {
            if analysis.language == "swift" {
                // Distinct names, not the bounded `symbol_usages` list. A
                // name that first appears after the stored cap still gets
                // an edge. Sorted so edge order does not follow HashSet.
                let mut names: Vec<&str> = analysis
                    .symbol_usage_names
                    .iter()
                    .map(String::as_str)
                    .collect();
                names.sort_unstable();
                for name in names {
                    // Bare usages of stdlib/framework-shadowed names (Error,
                    // State, Task, ...) resolve to the framework symbol, never
                    // to a repo file that happens to export the same name.
                    if crate::analyzer::swift::is_swift_shadowed_stdlib_name(name) {
                        continue;
                    }
                    if implicit_exporter_count
                        .get(&(name, analysis.language.as_str()))
                        .copied()
                        .unwrap_or(0)
                        != 1
                    {
                        continue;
                    }
                    if let Some(target_files) = export_index.get(name) {
                        for target in target_files {
                            if target != &analysis.path
                                && path_language.get(target.as_str())
                                    == Some(&analysis.language.as_str())
                                && implicit_symbol_exports
                                    .contains(&(name.to_string(), target.clone()))
                                && implicit_edges.insert((analysis.path.clone(), target.clone()))
                            {
                                graph_edges.push((
                                    analysis.path.clone(),
                                    target.clone(),
                                    crate::snapshot::IMPLICIT_SYMBOL_EDGE_LABEL.to_string(),
                                ));
                            }
                        }
                    }
                }
            }
        }
    }

    // Qualified Rust calls can bypass `use`. Require an actual callee
    // leaf and its module/type owner; global name uniqueness is not identity.
    if cfg.collect_edges
        || (cfg.parsed.graph && options.report_path.is_some())
        || options.impact.is_some()
    {
        // Owned (not borrowed) pairs: `graph_edges` is mutated further down in
        // this same block, so this snapshot must not keep it borrowed.
        let existing_edge_pairs: HashSet<(String, String)> = graph_edges
            .iter()
            .map(|(from, to, _)| (from.clone(), to.clone()))
            .collect();
        let rust_files: HashMap<&str, &FileAnalysis> = analyses
            .iter()
            .filter(|a| a.language == "rs")
            .map(|a| (a.path.as_str(), a))
            .collect();
        let mut rust_call_edges: HashSet<(String, String)> = HashSet::new();
        for analysis in rust_files.values() {
            let Some(inputs) = &analysis.scan_reuse else {
                continue;
            };
            let mut seen_calls = HashSet::new();
            for (path, scope) in inputs.qualified_calls.calls() {
                if !seen_calls.insert((path, scope)) {
                    continue;
                }
                let Some(target) = rust_call_targets(
                    path,
                    inputs.qualified_calls.visible_imports(scope),
                    analysis,
                    &rust_files,
                    &root_canon,
                ) else {
                    continue;
                };
                if target == analysis.path
                    || existing_edge_pairs.contains(&(analysis.path.clone(), target.clone()))
                {
                    continue;
                }
                if rust_call_edges.insert((analysis.path.clone(), target.clone())) {
                    graph_edges.push((analysis.path.clone(), target, "call".to_string()));
                }
            }
        }
        for analysis in rust_files.values() {
            let file = root_canon.join(&analysis.path);
            let crate_root =
                super::resolvers::find_rust_crate_root(&file).unwrap_or_else(|| root_canon.clone());
            for imp in &analysis.imports {
                if !imp.symbols.iter().any(|s| s.name == "*") {
                    continue;
                }
                let segs: Vec<&str> = imp.source.split("::").map(str::trim).collect();
                if segs.is_empty() || !segs.iter().all(|s| *s == "super") {
                    continue;
                }
                let mut parent_mod = Some(file.clone());
                for _ in 0..segs.len() {
                    parent_mod = parent_mod.as_deref().and_then(|f| {
                        super::resolvers::find_declaring_parent_module(f, &crate_root)
                    });
                }
                let Some(parent_file) = parent_mod else {
                    continue;
                };
                let Ok(rel) = parent_file.strip_prefix(&root_canon) else {
                    continue;
                };
                let parent_rel = rel.to_string_lossy().replace('\\', "/");
                if parent_rel == analysis.path
                    || existing_edge_pairs.contains(&(analysis.path.clone(), parent_rel.clone()))
                {
                    continue;
                }
                // A `mod` declaration is a route, not an item the glob hands to
                // the child: a call through that name already resolves to the
                // module's own file. Counting it would put the parent back as
                // an import target for every `#[path]`/`mod` sibling call.
                let parent_defines_items = rust_files.get(parent_rel.as_str()).is_some_and(|pa| {
                    !pa.exports.is_empty()
                        || pa
                            .local_symbols
                            .iter()
                            .any(|symbol| symbol.kind != "module")
                });
                let resolved_via_call = rust_call_edges
                    .iter()
                    .any(|(from, _)| from == &analysis.path);
                if (parent_defines_items || !resolved_via_call)
                    && rust_call_edges.insert((analysis.path.clone(), parent_rel.clone()))
                {
                    graph_edges.push((analysis.path.clone(), parent_rel, "import".to_string()));
                }
            }
        }
    }

    let mut cascades = Vec::new();
    for (from, resolved) in &reexport_edges {
        if let Some(target) = resolved
            && reexport_files.contains(target)
        {
            cascades.push((from.clone(), target.clone()));
        }
    }

    // Build lookup map for export line numbers: (file_path, export_name) -> line
    let export_lines: std::collections::HashMap<(String, String), Option<usize>> = analyses
        .iter()
        .flat_map(|a| {
            a.exports
                .iter()
                .map(|e| ((a.path.clone(), e.name.clone()), e.line))
        })
        .collect();

    let mut ranked_dups: Vec<RankedDup> = Vec::new();
    for (name, files) in &duplicate_exports {
        let files = dedupe_file_list(files);
        if files.len() <= 1 {
            continue;
        }

        // Skip generic method names that are expected to be duplicated across different types
        if is_generic_method(name) {
            continue;
        }

        let all_rs = files.iter().all(|f| f.ends_with(".rs"));
        let all_d_ts = files.iter().all(|f| {
            f.ends_with(".d.ts")
                || f.ends_with(".d.tsx")
                || f.ends_with(".d.mts")
                || f.ends_with(".d.cts")
        });
        // Keep the old filter for backward compatibility (though now redundant)
        if (name == "new" && all_rs) || (name == "default" && all_d_ts) {
            continue;
        }
        let dev_count = files.iter().filter(|f| is_dev_file(f)).count();
        let prod_count = files.len().saturating_sub(dev_count);
        let score = prod_count * 2 + dev_count;
        let canonical = files
            .iter()
            .find(|f| !is_dev_file(f))
            .cloned()
            .unwrap_or_else(|| files[0].clone());
        let canonical_line = export_lines
            .get(&(canonical.clone(), name.clone()))
            .copied()
            .flatten();
        let locations: Vec<DupLocation> = files
            .iter()
            .map(|f| DupLocation {
                file: f.clone(),
                line: export_lines
                    .get(&(f.clone(), name.clone()))
                    .copied()
                    .flatten(),
            })
            .collect();
        let mut refactors: Vec<String> =
            files.iter().filter(|f| *f != &canonical).cloned().collect();
        refactors.sort();

        // Extract packages for severity
        let packages: Vec<String> = files
            .iter()
            .map(|f| extract_package(f))
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let cross_lang = is_cross_lang(&files);
        let (severity, reason) = compute_severity(name, &files, &packages);

        ranked_dups.push(RankedDup {
            name: name.clone(),
            files: files.clone(),
            locations,
            score,
            prod_count,
            dev_count,
            canonical,
            canonical_line,
            refactors,
            severity,
            is_cross_lang: cross_lang,
            packages,
            reason,
        });
    }
    ranked_dups.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then(b.files.len().cmp(&a.files.len()))
    });

    let mut filtered_ranked: Vec<RankedDup> = Vec::new();
    for dup in ranked_dups.into_iter() {
        let kept_files = strip_excluded(&dup.files, cfg.exclude_set);
        if kept_files.len() <= 1 {
            continue;
        }
        if !matches_focus(&kept_files, cfg.focus_set) {
            continue;
        }
        let canonical = if kept_files.contains(&dup.canonical) {
            dup.canonical.clone()
        } else {
            kept_files
                .iter()
                .find(|f| !is_dev_file(f))
                .cloned()
                .unwrap_or_else(|| kept_files[0].clone())
        };
        let dev_count = kept_files.iter().filter(|f| is_dev_file(f)).count();
        let prod_count = kept_files.len().saturating_sub(dev_count);
        let score = prod_count * 2 + dev_count;
        // Filter locations to only kept files
        let locations: Vec<DupLocation> = dup
            .locations
            .into_iter()
            .filter(|loc| kept_files.contains(&loc.file))
            .collect();
        let canonical_line = locations
            .iter()
            .find(|loc| loc.file == canonical)
            .and_then(|loc| loc.line);
        let mut refactors: Vec<String> = kept_files
            .iter()
            .filter(|f| *f != &canonical)
            .cloned()
            .collect();
        refactors.sort();

        // Recompute severity for filtered files
        let packages: Vec<String> = kept_files
            .iter()
            .map(|f| extract_package(f))
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let cross_lang = is_cross_lang(&kept_files);
        let (severity, reason) = compute_severity(&dup.name, &kept_files, &packages);

        filtered_ranked.push(RankedDup {
            name: dup.name,
            files: kept_files,
            locations,
            score,
            prod_count,
            dev_count,
            canonical,
            canonical_line,
            refactors,
            severity,
            is_cross_lang: cross_lang,
            packages,
            reason,
        });
    }
    // Sort by severity (descending), then by score
    filtered_ranked.sort_by(|a, b| {
        let sev_cmp = (b.severity as u8).cmp(&(a.severity as u8));
        if sev_cmp != std::cmp::Ordering::Equal {
            sev_cmp
        } else {
            b.score
                .cmp(&a.score)
                .then(b.files.len().cmp(&a.files.len()))
        }
    });

    let tsconfig_summary = super::tsconfig::summarize_tsconfig(root_path, &analyses);

    // Log incremental scan stats if verbose
    if options.verbose && (cfg.cached_analyses.is_some() || raw_cache.is_some()) {
        let total = cached_hits + fresh_scans;
        eprintln!(
            "[loctree][incremental] {} cached, {} fresh ({} total files)",
            cached_hits, fresh_scans, total
        );
    }

    let mut calls_with_generics = Vec::new();
    for analysis in &analyses {
        for call in &analysis.command_calls {
            if let Some(gt) = &call.generic_type {
                calls_with_generics.push(json!({
                    "name": call.name,
                    "path": analysis.path,
                    "line": call.line,
                    "genericType": gt,
                }));
            }
        }
    }

    let mut renamed_handlers = Vec::new();
    for analysis in &analyses {
        for handler in &analysis.command_handlers {
            if let Some(exposed) = &handler.exposed_name
                && exposed != &handler.name
            {
                renamed_handlers.push(json!({
                    "path": analysis.path,
                    "line": handler.line,
                    "name": handler.name,
                    "exposedName": exposed,
                }));
            }
        }
    }

    let context = RootContext {
        root_path: root_path.to_path_buf(),
        options,
        analyses: analyses.clone(),
        export_index,
        dynamic_summary,
        cascades,
        filtered_ranked,
        graph_edges,
        loc_map,
        languages,
        tsconfig_summary,
        calls_with_generics,
        renamed_handlers,
        barrels,
    };

    let inputs = project_inputs.finish().relative_to(&root_canon, root_path);
    if let Some(observation) = observation {
        observation
            .link_inputs
            .lock()
            .map_err(|_| io::Error::other("scan inputs mutex poisoned"))?
            .insert(root_canon, inputs);
    }

    Ok(SingleRootResult {
        context,
        fe_commands,
        be_commands,
        fe_payloads,
        be_payloads,
        analyses,
        ts_resolver_config: extracted_ts_config,
        py_roots: py_roots_strings,
    })
}

fn is_index_like(path: &str) -> bool {
    let lowered = path.to_lowercase();
    lowered.ends_with("/index.ts")
        || lowered.ends_with("/index.tsx")
        || lowered.ends_with("/index.js")
        || lowered.ends_with("/index.jsx")
        || lowered.ends_with("/index.mjs")
        || lowered.ends_with("/index.cjs")
        || lowered.ends_with("/index.rs")
        || lowered.ends_with("/index.svelte")
        || lowered.ends_with("/index.vue")
        || lowered.ends_with("/index.astro")
}

/// Normalized module identifier with language context
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct NormalizedModule {
    /// Path without extension and /index suffix
    pub path: String,
    /// Language/extension identifier (ts, tsx, js, jsx, mjs, cjs, rs, py, css)
    pub lang: String,
}

impl NormalizedModule {
    /// Format as string for use as map key: "{path}:{lang}"
    pub fn as_key(&self) -> String {
        format!("{}:{}", self.path, self.lang)
    }

    /// Parse from key string created by as_key()
    pub fn from_key(key: &str) -> Option<Self> {
        let parts: Vec<&str> = key.rsplitn(2, ':').collect();
        if parts.len() == 2 {
            Some(NormalizedModule {
                path: parts[1].to_string(),
                lang: parts[0].to_string(),
            })
        } else {
            None
        }
    }
}

/// Normalize module identifier preserving language context
///
/// - TS/JS family (`ts`, `tsx`, `js`, `jsx`, `mjs`, `cjs`) collapses to `ts`
///   to reduce FP noise across extensions and barrels.
/// - Cross-language collisions (e.g., `.rs` vs `.ts`) are still prevented.
/// - `/index` suffix is stripped so `foo/index.ts` -> `foo:ts`.
///
/// Returns a NormalizedModule with separate path and language fields.
pub(crate) fn normalize_module_id(path: &str) -> NormalizedModule {
    let mut p = path.replace('\\', "/");
    let mut lang = String::new();

    // Extract language family from extension (collapse TS/JS variants)
    for ext in [
        ".ts", ".tsx", ".js", ".jsx", ".mjs", ".cjs", ".rs", ".py", ".css", ".svelte", ".vue",
        ".astro",
    ] {
        if let Some(stripped) = p.strip_suffix(ext) {
            p = stripped.to_string();
            lang = match ext {
                ".ts" | ".tsx" | ".js" | ".jsx" | ".mjs" | ".cjs" | ".svelte" | ".vue"
                | ".astro" => "ts".to_string(),
                ".rs" => "rs".to_string(),
                ".py" => "py".to_string(),
                ".css" => "css".to_string(),
                _ => ext.trim_start_matches('.').to_string(),
            };
            break;
        }
    }

    // Strip /index suffix
    if let Some(stripped) = p.strip_suffix("/index") {
        p = stripped.to_string();
    }

    NormalizedModule { path: p, lang }
}

/// Build ScanResults from a loaded Snapshot (scan once, analyze many)
pub fn scan_results_from_snapshot(snapshot: &Snapshot) -> ScanResults {
    let mut global_fe_commands: CommandUsage = HashMap::new();
    let mut global_be_commands: CommandUsage = HashMap::new();
    let mut global_fe_payloads: PayloadMap = HashMap::new();
    let mut global_be_payloads: PayloadMap = HashMap::new();

    // Build command maps from FileAnalysis
    for analysis in &snapshot.files {
        // Frontend commands (invoke calls)
        for call in &analysis.command_calls {
            let mut key = call.name.clone();
            if let Some(stripped) = key.strip_suffix("_command") {
                key = stripped.to_string();
            }
            global_fe_commands.entry(key.clone()).or_default().push((
                analysis.path.clone(),
                call.line,
                call.name.clone(),
            ));

            // Track payload types if present
            if let Some(payload) = &call.payload {
                global_fe_payloads.entry(key).or_default().push((
                    analysis.path.clone(),
                    call.line,
                    Some(payload.clone()),
                ));
            }
        }

        // Backend handlers (#[tauri::command])
        for handler in &analysis.command_handlers {
            let mut key = handler
                .exposed_name
                .as_ref()
                .unwrap_or(&handler.name)
                .clone();
            if let Some(stripped) = key.strip_suffix("_command") {
                key = stripped.to_string();
            }
            global_be_commands.entry(key.clone()).or_default().push((
                analysis.path.clone(),
                handler.line,
                handler.name.clone(),
            ));

            // Track return types if present
            if let Some(ret) = &handler.payload {
                global_be_payloads.entry(key).or_default().push((
                    analysis.path.clone(),
                    handler.line,
                    Some(ret.clone()),
                ));
            }
        }
    }

    // Build minimal RootContext for each root in snapshot
    let mut contexts = Vec::new();

    // If only one root, all files belong to it (paths are relative in snapshot)
    let single_root = snapshot.metadata.roots.len() == 1;

    for root_str in &snapshot.metadata.roots {
        let root_path = PathBuf::from(root_str);

        // Filter analyses for this root
        // Note: snapshot paths are relative, so for single root we take all files
        let root_analyses: Vec<FileAnalysis> = if single_root {
            snapshot.files.clone()
        } else {
            snapshot
                .files
                .iter()
                .filter(|a| a.path.starts_with(root_str) || root_str == ".")
                .cloned()
                .collect()
        };

        // Build export index
        let mut export_index: ExportIndex = HashMap::new();
        for analysis in &root_analyses {
            for export in &analysis.exports {
                // Skip re-exports - they're not duplicate definitions
                if export.kind == "reexport" {
                    continue;
                }
                export_index
                    .entry(export.name.clone())
                    .or_default()
                    .push(analysis.path.clone());
            }
        }

        // Build LOC map
        let loc_map: HashMap<String, usize> = root_analyses
            .iter()
            .map(|a| (a.path.clone(), a.loc))
            .collect();

        // Build dynamic summary
        let dynamic_summary: Vec<(String, Vec<String>)> = root_analyses
            .iter()
            .filter(|a| !a.dynamic_imports.is_empty())
            .map(|a| (a.path.clone(), a.dynamic_imports.clone()))
            .collect();

        // Build graph edges from snapshot
        // Note: For single root, all edges belong to it (paths in snapshot are relative)
        let graph_edges: Vec<(String, String, String)> = if single_root {
            snapshot
                .edges
                .iter()
                .map(|e| (e.from.clone(), e.to.clone(), e.label.clone()))
                .collect()
        } else {
            snapshot
                .edges
                .iter()
                .filter(|e| e.from.starts_with(root_str) || root_str == ".")
                .map(|e| (e.from.clone(), e.to.clone(), e.label.clone()))
                .collect()
        };

        // Detect languages
        let languages: HashSet<String> = root_analyses.iter().map(|a| a.language.clone()).collect();

        // Calculate ranked duplicates
        let ignore_exact: HashSet<String> = twins::GENERIC_METHOD_NAMES
            .iter()
            .map(|s| s.to_string())
            .collect();
        let filtered_ranked = rank_duplicates(&export_index, &root_analyses, &ignore_exact, &[]);

        // Build cascades (re-export chains)
        let cascades = build_cascades(&root_analyses);

        // Build barrel info
        let barrels: Vec<BarrelInfo> = snapshot
            .barrels
            .iter()
            .filter(|b| b.path.starts_with(root_str) || root_str == ".")
            .map(|b| BarrelInfo {
                path: b.path.clone(),
                module_id: b.module_id.clone(),
                reexport_count: b.reexport_count,
                target_count: b.targets.len(),
                mixed: false, // Can't determine from snapshot
                targets: b.targets.clone(),
            })
            .collect();

        contexts.push(RootContext {
            root_path,
            options: Options {
                extensions: None,
                ignore_paths: vec![],
                ignore_globs: None,
                use_gitignore: false,
                max_depth: None,
                color: ColorMode::Auto,
                output: OutputMode::Human,
                summary: false,
                summary_limit: 5,
                summary_only: false,
                show_hidden: false,
                show_ignored: false,
                loc_threshold: 1000,
                analyze_limit: 0,
                report_path: None,
                serve: false,
                editor_cmd: None,
                max_graph_nodes: None,
                max_graph_edges: None,
                verbose: false,
                scan_all: false,
                symbol: None,
                impact: None,
                find_artifacts: false,
            },
            analyses: root_analyses,
            export_index,
            dynamic_summary,
            cascades,
            filtered_ranked,
            graph_edges,
            loc_map,
            languages,
            tsconfig_summary: json!({}),
            calls_with_generics: vec![],
            renamed_handlers: vec![],
            barrels,
        });
    }

    // Extract cached resolver config from snapshot metadata
    let ts_resolver_config =
        snapshot
            .metadata
            .resolver_config
            .as_ref()
            .map(|rc| ExtractedResolverConfig {
                ts_paths: rc.ts_paths.clone(),
                ts_base_url: rc.ts_base_url.clone(),
            });

    let py_roots = snapshot
        .metadata
        .resolver_config
        .as_ref()
        .map(|rc| rc.py_roots.clone())
        .unwrap_or_default();

    ScanResults {
        contexts,
        global_fe_commands,
        global_be_commands,
        global_fe_payloads,
        global_be_payloads,
        global_analyses: snapshot.files.clone(),
        ts_resolver_config,
        py_roots,
    }
}

// ============================================================================
// Duplicate severity detection helpers
// ============================================================================

/// Known DTO type names that are expected to be duplicated across Rust↔TS
const DTO_WHITELIST: &[&str] = &[
    "visit",
    "task",
    "chatmessage",
    "attachment",
    "patient",
    "message",
    "user",
    "config",
    "settings",
    "response",
    "request",
    "error",
    "result",
    "event",
    "state",
    "status",
    "payload",
    "data",
];

/// System constants expected across languages
const SYSTEM_CONSTANTS: &[&str] = &["touch_id", "keychain", "app_name", "version", "default"];

/// Generic method/function names that should be excluded from duplicate detection.
/// These are common patterns across different types/structs and not actual duplicates.
const GENERIC_METHOD_NAMES: &[&str] = &[
    "new",     // Constructor pattern (Rust, Python __new__, etc.)
    "default", // Default trait implementation
    "from",    // From trait / factory pattern
    "into",    // Into trait / conversion
    "clone",   // Clone trait
    "process", // Too generic - processing logic
    "load",    // Too generic - loading data
    "save",    // Too generic - saving data
    "run",     // Too generic - execution
    "init",    // Too generic - initialization
    "build",   // Builder pattern
    "execute", // Too generic - execution
    "handle",  // Too generic - event handling
    "create",  // Too generic - factory pattern
    "update",  // Too generic - mutation
    "delete",  // Too generic - removal
    "get",     // Too generic - getter
    "set",     // Too generic - setter
];

/// Check if a name is a generic method that should be excluded from duplicate detection
fn is_generic_method(name: &str) -> bool {
    GENERIC_METHOD_NAMES.contains(&name)
}

/// Detect language family from file path
fn detect_language(path: &str) -> &'static str {
    let ext = path.rsplit('.').next().unwrap_or("");
    match ext {
        "rs" => "rust",
        "ts" | "tsx" | "js" | "jsx" | "mjs" | "mts" | "astro" => "typescript",
        "py" | "pyi" => "python",
        "css" | "scss" | "less" => "css",
        _ => "unknown",
    }
}

/// Extract package/directory context from path
fn extract_package(path: &str) -> String {
    // Extract first meaningful directory after src/ or src-tauri/
    let parts: Vec<&str> = path.split('/').collect();

    // Find src or src-tauri, take next directory
    for (i, part) in parts.iter().enumerate() {
        if (*part == "src" || *part == "src-tauri") && i + 1 < parts.len() {
            return parts[i + 1].to_string();
        }
    }

    // Fallback: use parent directory
    parts
        .iter()
        .rev()
        .nth(1)
        .map(|s| s.to_string())
        .unwrap_or_else(|| "root".to_string())
}

/// Extract crate/npm package root from path
/// Returns the crate name or package directory (e.g., "rmcp_mux", "rmcp_memex", "loctree-rs")
fn extract_crate_root(path: &str) -> String {
    let parts: Vec<&str> = path.split('/').collect();

    // For monorepo structures like:
    // - "rmcp_mux/src/..." -> "rmcp_mux"
    // - "loctree-rs/src/..." -> "loctree-rs"
    // - "packages/frontend/src/..." -> "packages/frontend"

    // Take first meaningful directory component
    if parts.is_empty() {
        return "root".to_string();
    }

    // Skip leading . or empty parts
    for part in &parts {
        if !part.is_empty() && *part != "." && *part != ".." {
            return part.to_string();
        }
    }

    "root".to_string()
}

/// True when an export is eligible to act as an implicit (module-scope)
/// symbol target: a type-like declaration with an uppercase name. Shared with
/// `query::query_who_imports`, which must apply the same eligibility when
/// verifying implicit edges against real symbol usages.
pub fn is_implicit_symbol_export(export: &crate::types::ExportSymbol) -> bool {
    matches!(
        export.kind.as_str(),
        "class"
            | "struct"
            | "enum"
            | "protocol"
            | "actor"
            | "trait"
            | "type"
            | "union"
            | "interface"
    ) && export
        .name
        .chars()
        .next()
        .is_some_and(|ch| ch.is_ascii_uppercase())
        // `private` / `fileprivate` are invisible outside the declaring file,
        // including when a nested type only inherits that access. Counting
        // them turns the one visible declaration of the name into "ambiguous".
        && !matches!(export.access.as_str(), "private" | "fileprivate")
}

/// Check if symbol name matches DTO whitelist
fn is_whitelisted_dto(name: &str) -> bool {
    let lc = name.to_lowercase();
    DTO_WHITELIST.iter().any(|dto| lc.contains(dto))
        || SYSTEM_CONSTANTS.iter().any(|c| lc.contains(c))
}

/// Check if files span multiple languages
fn is_cross_lang(files: &[String]) -> bool {
    let langs: HashSet<_> = files.iter().map(|f| detect_language(f)).collect();
    langs.len() > 1
}

/// Check if path is in src-tauri (backend)
fn is_backend_path(path: &str) -> bool {
    path.contains("src-tauri") || path.contains("src-rs") || path.ends_with(".rs")
}

/// Config file patterns that export "default" or common utilities
const CONFIG_PATTERNS: &[&str] = &[
    "eslint",
    "vite.config",
    "vitest.config",
    "playwright.config",
    "postcss.config",
    "tailwind.config",
    "jest.config",
    "webpack.config",
    "rollup.config",
    "babel.config",
    "tsconfig",
    ".d.ts",
];

/// Check if file is a config file (expected to have default exports)
fn is_config_file(path: &str) -> bool {
    let lower = path.to_lowercase();
    CONFIG_PATTERNS.iter().any(|p| lower.contains(p))
}

/// Compute severity for a duplicate export
fn compute_severity(name: &str, files: &[String], packages: &[String]) -> (DupSeverity, String) {
    let cross_lang = is_cross_lang(files);
    let whitelisted = is_whitelisted_dto(name);
    let is_generic = is_generic_method(name);

    if is_cli_or_script_duplicate_idiom(name, files) {
        return (
            DupSeverity::ReExportOrGeneric,
            format!("CLI/script runtime idiom: {}", name),
        );
    }

    if is_shell_or_make_duplicate_idiom(name, files) {
        return (
            DupSeverity::ReExportOrGeneric,
            format!("Shell/Make runtime idiom: {}", name),
        );
    }

    // Count config files
    let config_count = files.iter().filter(|f| is_config_file(f)).count();
    let all_config = config_count == files.len();
    let mostly_config = files.len() > 1 && config_count as f64 / files.len() as f64 > 0.5;

    // Severity 0: Config file exports (default, new, etc.)
    // These are expected to be duplicated across config files
    if all_config || (mostly_config && (name == "default" || is_generic)) {
        return (
            DupSeverity::CrossLangExpected,
            "Config file export".to_string(),
        );
    }

    // Severity 1: Generic methods (new, from, clone, etc.) - usually OK
    // These are common patterns and not real duplicates
    if is_generic {
        return (
            DupSeverity::ReExportOrGeneric,
            format!("Generic method/pattern: {}", name),
        );
    }

    // Check for src-tauri vs src split (expected for Tauri apps)
    let has_backend = files.iter().any(|f| is_backend_path(f));
    let has_frontend = files.iter().any(|f| !is_backend_path(f));
    let fe_be_split = has_backend && has_frontend;

    // Severity 0: Cross-language expected duplicates
    if cross_lang && (whitelisted || fe_be_split) {
        return (
            DupSeverity::CrossLangExpected,
            format!(
                "Cross-lang DTO ({})",
                if whitelisted {
                    "whitelisted"
                } else {
                    "FE↔BE"
                }
            ),
        );
    }

    // HIGHEST SEVERITY 4: Cross-crate duplicates (REAL ISSUES!)
    // Same symbol name in DIFFERENT crates/packages
    // Example: HostKind enum defined in both rmcp_mux and rmcp_memex
    let crate_roots: HashSet<String> = files.iter().map(|f| extract_crate_root(f)).collect();
    let cross_crate = crate_roots.len() > 1;

    if cross_crate {
        let crate_list: Vec<String> = crate_roots.iter().cloned().collect();
        return (
            DupSeverity::CrossCrate,
            format!("Cross-crate duplicate in: {}", crate_list.join(", ")),
        );
    }

    // Severity 3: Cross-module duplicates (same crate, different modules)
    // e.g., Attachment in icons/ vs hooks/
    if packages.len() >= 3 {
        return (
            DupSeverity::CrossModule,
            format!("Symbol in {} different modules", packages.len()),
        );
    }

    // Check for potentially conflicting contexts
    let contexts: Vec<_> = packages.iter().map(|p| p.to_lowercase()).collect();
    let has_ui = contexts
        .iter()
        .any(|c| c.contains("icon") || c.contains("component") || c.contains("ui"));
    let has_logic = contexts.iter().any(|c| {
        c.contains("hook")
            || c.contains("service")
            || c.contains("util")
            || c.contains("context")
            || c.contains("store")
    });
    if has_ui && has_logic && !whitelisted {
        return (
            DupSeverity::CrossModule,
            "UI vs logic context mismatch".to_string(),
        );
    }

    // Severity 1: Same-package or expected structure
    (
        DupSeverity::SamePackage,
        if cross_lang {
            "Cross-lang (not whitelisted)".to_string()
        } else {
            "Same language duplicate".to_string()
        },
    )
}

fn is_shell_or_make_duplicate_idiom(name: &str, files: &[String]) -> bool {
    const SHELL_MAKE_IDIOMS: &[&str] = &[
        ".PHONY", "PATH", "usage", "die", "cleanup", "info", "warn", "error", "debug", "help",
        "install", "build", "test", "clean",
    ];

    if !SHELL_MAKE_IDIOMS.contains(&name) {
        return false;
    }

    files.iter().all(|file| {
        let lower = file.to_ascii_lowercase();
        lower == "makefile"
            || lower.ends_with("/makefile")
            || lower.ends_with(".mk")
            || lower.ends_with(".make")
            || lower.ends_with(".sh")
            || lower.ends_with(".bash")
            || lower.ends_with(".zsh")
            || lower.ends_with(".fish")
    })
}

fn is_cli_or_script_duplicate_idiom(name: &str, files: &[String]) -> bool {
    const CLI_SCRIPT_IDIOMS: &[&str] = &[
        "main", "usage", "die", "cleanup", "info", "warn", "error", "debug", "help",
    ];

    CLI_SCRIPT_IDIOMS.contains(&name) && files.iter().all(|file| is_script_like_path(file))
}

fn is_script_like_path(file: &str) -> bool {
    let lower = file.to_ascii_lowercase();
    lower == "install.sh"
        || lower.ends_with("/install.sh")
        || lower.starts_with("scripts/")
        || lower.contains("/scripts/")
        || lower.starts_with("tools/")
        || lower.starts_with("skills/")
        || lower.ends_with(".sh")
        || lower.ends_with(".bash")
        || lower.ends_with(".zsh")
        || lower.ends_with(".fish")
        || lower.ends_with(".py")
        || lower.ends_with(".js")
        || lower.ends_with(".mjs")
}

fn dedupe_file_list(files: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    files
        .iter()
        .filter(|file| seen.insert((*file).clone()))
        .cloned()
        .collect()
}

/// Rank duplicates by severity (helper for snapshot conversion)
pub(crate) fn rank_duplicates(
    export_index: &ExportIndex,
    analyses: &[FileAnalysis],
    ignore_exact: &HashSet<String>,
    ignore_prefixes: &[String],
) -> Vec<RankedDup> {
    use super::classify::is_dev_file;

    // Build lookup map for export line numbers
    let export_lines: std::collections::HashMap<(String, String), Option<usize>> = analyses
        .iter()
        .flat_map(|a| {
            a.exports
                .iter()
                .map(|e| ((a.path.clone(), e.name.clone()), e.line))
        })
        .collect();

    let mut ranked = Vec::new();
    for (name, files) in export_index {
        let files = dedupe_file_list(files);
        if files.len() <= 1 {
            continue;
        }
        let lc = name.to_lowercase();
        if ignore_exact.contains(&lc) {
            continue;
        }
        if ignore_prefixes.iter().any(|p| lc.starts_with(p)) {
            continue;
        }

        let mut prod_count = 0;
        let mut dev_count = 0;
        for f in &files {
            if is_dev_file(f) {
                dev_count += 1;
            } else {
                prod_count += 1;
            }
        }

        // Skip if all are dev files
        if prod_count == 0 {
            continue;
        }

        let score = files.len() + prod_count;
        let canonical = files.first().cloned().unwrap_or_default();
        let canonical_line = export_lines
            .get(&(canonical.clone(), name.clone()))
            .copied()
            .flatten();

        // Build locations with line numbers
        let locations: Vec<DupLocation> = files
            .iter()
            .map(|f| DupLocation {
                file: f.clone(),
                line: export_lines
                    .get(&(f.clone(), name.clone()))
                    .copied()
                    .flatten(),
            })
            .collect();

        // Refactor targets = all files except canonical
        let refactors: Vec<String> = files.iter().filter(|f| *f != &canonical).cloned().collect();

        // Extract unique packages for severity calculation
        let packages: Vec<String> = files
            .iter()
            .map(|f| extract_package(f))
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();

        // Compute severity and reason
        let cross_lang = is_cross_lang(&files);
        let (severity, reason) = compute_severity(name, &files, &packages);

        ranked.push(RankedDup {
            name: name.clone(),
            score,
            files: files.clone(),
            locations,
            prod_count,
            dev_count,
            canonical,
            canonical_line,
            refactors,
            severity,
            is_cross_lang: cross_lang,
            packages,
            reason,
        });
    }

    // Sort by severity (descending), then by score
    ranked.sort_by(|a, b| {
        let sev_cmp = (b.severity as u8).cmp(&(a.severity as u8));
        if sev_cmp != std::cmp::Ordering::Equal {
            sev_cmp
        } else {
            b.score.cmp(&a.score)
        }
    });
    ranked
}

pub(super) fn python_service_roots(root: &Path) -> Vec<PathBuf> {
    link_inputs::entries(root)
        .into_iter()
        .flatten()
        .map(|entry| entry.path())
        .filter(|dir| {
            dir.is_dir()
                && ["pyproject.toml", "setup.py", "setup.cfg", "app/__init__.py"]
                    .iter()
                    .any(|marker| dir.join(marker).exists())
        })
        .collect()
}

fn python_roots_key(root: &Path, roots: &[PathBuf]) -> String {
    use sha2::{Digest, Sha256};

    let mut hash = Sha256::new();
    for path in roots {
        hash.update(
            path.strip_prefix(root)
                .unwrap_or(path)
                .as_os_str()
                .as_encoded_bytes(),
        );
        hash.update([0]);
    }
    crate::snapshot::sha256_hex(hash.finalize())
}

pub(crate) fn build_py_roots(root_canon: &Path, extra_roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();

    // Always include project root
    let root_canon =
        link_inputs::canonicalize(root_canon).unwrap_or_else(|_| root_canon.to_path_buf());
    roots.push(root_canon.clone());

    // Common src/ layout
    let src = root_canon.join("src");
    if link_inputs::is_dir(&src) {
        roots.push(link_inputs::canonicalize(&src).unwrap_or(src));
    }

    // Common nested service layout, e.g. repo/api-router/app where imports use
    // `app.*` from files under the service directory.
    let services = python_service_roots(&root_canon);
    link_inputs::observe_python_services(&root_canon, &services);
    roots.extend(
        services
            .into_iter()
            .map(|path| link_inputs::canonicalize(&path).unwrap_or(path)),
    );

    // Discover from pyproject.toml (poetry/setuptools)
    let pyproject = root_canon.join("pyproject.toml");
    if link_inputs::exists(&pyproject)
        && let Ok(text) = link_inputs::read_source_file(&pyproject)
        && let Ok(val) = text.parse::<toml::Table>()
    {
        // tool.poetry.packages = [{ include = "...", from = "src" }]
        if let Some(packages) = val
            .get("tool")
            .and_then(|t| t.get("poetry"))
            .and_then(|p| p.get("packages"))
            .and_then(|p| p.as_array())
        {
            for pkg in packages {
                if let Some(include) = pkg.get("include").and_then(|i| i.as_str()) {
                    let from = pkg.get("from").and_then(|f| f.as_str());
                    let base = from
                        .map(|f| root_canon.join(f))
                        .unwrap_or_else(|| root_canon.clone());
                    let candidate = base.join(include);
                    if link_inputs::exists(&candidate) {
                        roots.push(link_inputs::canonicalize(&candidate).unwrap_or(candidate));
                    }
                }
            }
        }

        // tool.setuptools.packages.find.where = ["src", ...]
        if let Some(where_arr) = val
            .get("tool")
            .and_then(|t| t.get("setuptools"))
            .and_then(|s| s.get("packages"))
            .and_then(|p| p.get("find"))
            .and_then(|f| f.get("where"))
            .and_then(|w| w.as_array())
        {
            for entry in where_arr {
                if let Some(path_str) = entry.as_str() {
                    let candidate = root_canon.join(path_str);
                    if link_inputs::exists(&candidate) {
                        roots.push(link_inputs::canonicalize(&candidate).unwrap_or(candidate));
                    }
                }
            }
        }
    }

    // User-provided overrides
    for extra in extra_roots {
        let candidate = if extra.is_absolute() {
            extra.clone()
        } else {
            root_canon.join(extra)
        };
        if link_inputs::exists(&candidate) {
            roots.push(link_inputs::canonicalize(&candidate).unwrap_or(candidate));
        } else {
            eprintln!(
                "[loctree][warn] --py-root '{}' not found under {}; skipping",
                extra.display(),
                root_canon.display()
            );
        }
    }

    roots.sort();
    roots.dedup();
    roots
}

/// Resolve only the source identities supported by the Rust import/module
/// resolver and definition facts. Its tolerant import fallback is not enough:
/// the entire namespace and (for associated calls) receiver must also agree.
fn rust_call_targets<'a>(
    call: &[String],
    visible_imports: impl Iterator<Item = &'a str> + Clone,
    caller: &FileAnalysis,
    files: &HashMap<&str, &FileAnalysis>,
    root: &Path,
) -> Option<String> {
    use super::resolvers::{
        find_declaring_parent_module, find_rust_crate_root, get_file_mod_declarations,
        has_local_mod_declaration, is_declared_external_dependency, resolve_cross_crate_import,
        resolve_exact_rust_module_path, rust_module_parts_for_file,
    };

    fn module_parts(file: &Path, crate_root: &Path) -> Option<Vec<String>> {
        if let Some(parts) = rust_module_parts_for_file(file, crate_root) {
            return Some(parts);
        }
        let relative = file.strip_prefix(crate_root).ok()?;
        let mut parts: Vec<String> = relative
            .parent()?
            .iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        let stem = relative.file_stem()?.to_str()?;
        if !matches!(stem, "lib" | "main" | "mod") {
            parts.push(stem.to_string());
        }
        Some(parts)
    }

    let file = root.join(&caller.path);
    let crate_root =
        find_rust_crate_root(&file).unwrap_or_else(|| file.parent().unwrap_or(root).to_path_buf());
    let head = call.first()?;
    let mut aliases = Vec::new();
    for import in visible_imports.clone() {
        if let Some((prefix, body)) = super::rust::split_use_prefix_and_braces(import) {
            for (source_path, _original, alias) in super::rust::expand_use_brace_paths(prefix, body)
            {
                if alias != head.as_str() {
                    continue;
                }
                let mut path: Vec<String> = source_path
                    .split("::")
                    .filter(|s| !s.is_empty() && *s != "self")
                    .map(|s| s.trim().to_string())
                    .collect();
                path.extend_from_slice(&call[1..]);
                aliases.push(path);
            }
        } else {
            if import.ends_with("::*") {
                continue;
            }
            let (source, alias) = import
                .split_once(" as ")
                .map(|(source, alias)| (source.trim(), alias.trim()))
                .unwrap_or_else(|| (import, import.rsplit("::").next().unwrap_or(import)));
            if alias != head.as_str() {
                continue;
            }
            let mut path: Vec<String> = source.split("::").map(|s| s.trim().to_string()).collect();
            path.extend_from_slice(&call[1..]);
            aliases.push(path);
        }
    }
    if aliases.is_empty() {
        for import in visible_imports {
            let trimmed = import.trim();
            let Some(prefix) = trimmed.strip_suffix("::*") else {
                continue;
            };
            let segs: Vec<&str> = prefix.split("::").map(str::trim).collect();
            if segs.is_empty() || !segs.iter().all(|s| *s == "super") {
                continue;
            }
            let mut parent_mod = Some(file.clone());
            for _ in 0..segs.len() {
                parent_mod = parent_mod
                    .as_deref()
                    .and_then(|f| find_declaring_parent_module(f, &crate_root));
            }
            let Some(parent_mod_file) = parent_mod else {
                continue;
            };
            let decls = get_file_mod_declarations(&parent_mod_file);
            if decls.declared_names.contains(head) {
                let mut path: Vec<String> = segs.iter().map(|s| (*s).to_string()).collect();
                path.extend_from_slice(call);
                aliases.push(path);
            } else if let Some(imp_src) = decls.use_imports.get(head) {
                let imp_parts: Vec<String> = imp_src
                    .split("::")
                    .filter(|s| !s.is_empty() && *s != "self")
                    .map(|s| s.trim().to_string())
                    .collect();
                if imp_parts.is_empty() {
                    continue;
                }
                let mut path = if imp_parts[0] == "crate" {
                    imp_parts
                } else if imp_parts[0] == "self" {
                    let mut p = vec!["crate".to_string()];
                    if let Some(pp) = module_parts(&parent_mod_file, &crate_root) {
                        p.extend(pp);
                    }
                    p.extend_from_slice(&imp_parts[1..]);
                    p
                } else if imp_parts[0] == "super" {
                    let mut pp = module_parts(&parent_mod_file, &crate_root).unwrap_or_default();
                    let mut idx = 0;
                    while idx < imp_parts.len() && imp_parts[idx] == "super" {
                        let _ = pp.pop();
                        idx += 1;
                    }
                    let mut p = vec!["crate".to_string()];
                    p.extend(pp);
                    p.extend_from_slice(&imp_parts[idx..]);
                    p
                } else if decls.declared_names.contains(&imp_parts[0]) {
                    let mut p = vec!["crate".to_string()];
                    if let Some(pp) = module_parts(&parent_mod_file, &crate_root) {
                        p.extend(pp);
                    }
                    p.extend(imp_parts);
                    p
                } else {
                    imp_parts
                };
                path.extend_from_slice(&call[1..]);
                aliases.push(path);
            }
        }
    }
    aliases.sort();
    aliases.dedup();
    let path = match aliases.len() {
        0 => call,
        1 => &aliases[0],
        _ => return None,
    };
    let head = path.first()?.as_str();
    let mut owner_root = crate_root.clone();
    let mut namespace = module_parts(&file, &crate_root)?;
    let mut tail = path;
    match head {
        "crate" => {
            namespace.clear();
            tail = &path[1..];
        }
        "self" => tail = &path[1..],
        "super" => {
            while tail.first().is_some_and(|s| s == "super") {
                namespace.pop()?;
                tail = &tail[1..];
            }
        }
        "std" | "core" | "alloc" | "Self" => return None,
        _ if is_declared_external_dependency(head, &crate_root, root) => {
            let entry = resolve_cross_crate_import(head, &file, &crate_root, root)?;
            let entry_abs = root.join(&entry);
            owner_root = find_rust_crate_root(&entry_abs)
                .or_else(|| entry_abs.parent().map(Path::to_path_buf))?;
            namespace.clear();
            tail = &path[1..];
        }
        _ if !has_local_mod_declaration(head, &crate_root) => {
            if let Some(entry) = resolve_cross_crate_import(head, &file, &crate_root, root) {
                let entry_abs = root.join(&entry);
                owner_root = find_rust_crate_root(&entry_abs)
                    .or_else(|| entry_abs.parent().map(Path::to_path_buf))?;
                namespace.clear();
                tail = &path[1..];
            }
        }
        _ => {}
    }
    namespace.extend_from_slice(tail);
    let leaf = namespace.pop()?;
    let source = format!(
        "crate::{}",
        namespace
            .iter()
            .chain(std::iter::once(&leaf))
            .cloned()
            .collect::<Vec<_>>()
            .join("::")
    );
    let target = resolve_rust_import(&source, &file, &owner_root, root).or_else(|| {
        // Root-level functions/types have no module segment for the import
        // resolver to consume. Only accept an indexed crate entry surface.
        let entries: Vec<_> = ["lib.rs", "main.rs"]
            .iter()
            .filter_map(|name| {
                owner_root
                    .join(name)
                    .strip_prefix(root)
                    .ok()
                    .map(|p| p.to_string_lossy().replace('\\', "/"))
            })
            .filter(|p| files.contains_key(p.as_str()))
            .collect();
        (entries.len() == 1).then(|| entries[0].clone())
    })?;
    let definition = files.get(target.as_str())?;
    let target_namespace = module_parts(&root.join(&target), &owner_root)?;
    let namespace_matches_target = |ns: &[String]| -> bool {
        if ns == target_namespace.as_slice() {
            return true;
        }
        if ns.is_empty() {
            return false;
        }
        resolve_exact_rust_module_path(&ns.join("::"), &owner_root, root)
            .is_some_and(|resolved| resolved == target)
    };
    if namespace_matches_target(&namespace) {
        let functions: Vec<_> = definition
            .exports
            .iter()
            .filter(|export| {
                export.name == leaf
                    && export.kind == "function"
                    && !definition
                        .impl_methods
                        .iter()
                        .any(|method| method.line == export.line)
            })
            .collect();
        return (functions.len() == 1).then_some(target);
    }
    let receiver = namespace.pop()?;
    if !namespace_matches_target(&namespace) {
        return None;
    }
    let defines_receiver = definition
        .exports
        .iter()
        .any(|e| e.name == receiver && matches!(e.kind.as_str(), "struct" | "enum" | "type"))
        || definition
            .local_symbols
            .iter()
            .any(|s| s.name == receiver && matches!(s.kind.as_str(), "struct" | "enum" | "type"));
    let methods: Vec<_> = definition
        .impl_methods
        .iter()
        .filter(|method| {
            method.name == leaf && method.qualifier == receiver && method.trait_qualifier.is_none()
        })
        .collect();
    (defines_receiver && methods.len() == 1).then_some(target)
}

fn build_cascades(analyses: &[FileAnalysis]) -> Vec<(String, String)> {
    let mut cascades = Vec::new();
    for analysis in analyses {
        for reexport in &analysis.reexports {
            if !reexport.source.is_empty() {
                cascades.push((analysis.path.clone(), reexport.source.clone()));
            }
        }
    }
    cascades
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_same_second_source(path: &Path, source: &str, milliseconds: u64) {
        let modified = std::time::UNIX_EPOCH
            + std::time::Duration::from_secs(1_700_000_000)
            + std::time::Duration::from_millis(milliseconds);
        std::fs::write(path, source).expect("source fixture");
        std::fs::File::open(path)
            .expect("source file")
            .set_modified(modified)
            .expect("set subsecond timestamp");
        assert_eq!(
            std::fs::metadata(path)
                .expect("metadata")
                .modified()
                .expect("mtime")
                .duration_since(std::time::UNIX_EPOCH)
                .expect("epoch")
                .as_secs(),
            1_700_000_000
        );
    }

    #[test]
    fn acquire_reparses_same_second_same_size_source_edits() {
        use crate::snapshot::{
            AcquireOptions, SnapshotReusePolicy, SnapshotRootStrategy, acquire_snapshot,
        };
        let (_cache, _guard) = crate::snapshot::test_env::isolated_cache();
        let project = tempfile::tempdir().expect("project");
        let root = project.path().canonicalize().expect("root");
        let source = root.join("entry.ts");
        let before = "export function alpha() {}\n";
        let after = "export function bravo() {}\n";
        assert_eq!(before.len(), after.len());
        write_same_second_source(&source, before, 100);
        let repo = git2::Repository::init(&root).expect("repository");
        let mut index = repo.index().expect("index");
        index.add_path(Path::new("entry.ts")).expect("track source");
        index.write().expect("persist index");
        let tree = repo
            .find_tree(index.write_tree().expect("tree id"))
            .expect("tree");
        let signature =
            git2::Signature::now("Loctree test", "test@example.invalid").expect("signature");
        repo.commit(Some("HEAD"), &signature, &signature, "fixture", &tree, &[])
            .expect("commit fixture");
        let options = AcquireOptions {
            strategy: SnapshotRootStrategy::Exact,
            quiet: true,
            ..Default::default()
        };
        let first = acquire_snapshot(
            std::slice::from_ref(&root),
            SnapshotReusePolicy::Strict,
            &options,
        )
        .expect("initial acquisition");
        let first_file = first
            .files
            .iter()
            .find(|file| file.path == "entry.ts")
            .expect("initial source facts");
        assert!(
            first_file
                .exports
                .iter()
                .any(|export| export.name == "alpha")
        );
        assert!(!first_file.content_hash.is_empty());
        write_same_second_source(&source, after, 200);
        assert!(
            repo.status_file(Path::new("entry.ts"))
                .expect("source status")
                .contains(git2::Status::WT_MODIFIED)
        );
        assert!(
            !first
                .reuse_fence_matches(&root)
                .expect("exact content fence"),
            "Git's whole-second stat cache cannot certify equal source bytes"
        );
        let second = acquire_snapshot(
            std::slice::from_ref(&root),
            SnapshotReusePolicy::Strict,
            &options,
        )
        .expect("changed acquisition");
        let second_file = second
            .files
            .iter()
            .find(|file| file.path == "entry.ts")
            .expect("changed source facts");
        assert_eq!(
            first_file.mtime, second_file.mtime,
            "whole-second stat remains identical"
        );
        assert_eq!(first_file.size, second_file.size, "size remains identical");
        assert_ne!(first_file.content_hash, second_file.content_hash);
        assert!(
            second_file
                .exports
                .iter()
                .any(|export| export.name == "bravo"),
            "new bytes must produce new exported symbols"
        );
        assert!(
            !second_file
                .exports
                .iter()
                .any(|export| export.name == "alpha")
        );
    }

    #[test]
    fn wrapper_usage_is_collected_per_root_before_merge() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let roots = [
            a.path().canonicalize().unwrap(),
            b.path().canonicalize().unwrap(),
        ];
        for (root, name) in roots.iter().zip(["first_job", "second_job"]) {
            std::fs::write(root.join("ipc.ts"), "import { invoke as run } from '@tauri-apps/api/core'; export const forward = (x:string) => run(x);").unwrap();
            std::fs::write(
                root.join("ui.ts"),
                format!("import {{ forward }} from './ipc'; forward('{name}');"),
            )
            .unwrap();
        }
        let parsed = crate::snapshot::unified_scan_args(&roots[0], false);
        for count in [1, 2] {
            let result = scan_roots(ScanConfig {
                roots: &roots[..count],
                parsed: &parsed,
                extensions: Some(crate::analyzer::runner::default_analyzer_exts()),
                focus_set: &None,
                exclude_set: &None,
                ignore_exact: HashSet::new(),
                ignore_prefixes: Vec::new(),
                py_stdlib: &HashSet::new(),
                cached_analyses: None,
                collect_edges: true,
                custom_command_macros: &[],
                command_detection: Default::default(),
            })
            .unwrap();
            for name in &["first_job", "second_job"][..count] {
                assert_eq!(result.global_fe_commands[*name].len(), 1);
                assert_eq!(result.global_fe_payloads[*name].len(), 1);
                assert_eq!(
                    result
                        .global_analyses
                        .iter()
                        .flat_map(|a| &a.command_calls)
                        .filter(|c| c.name == *name)
                        .count(),
                    1
                );
            }
        }
    }

    #[test]
    fn raw_cache_requires_content_hash_even_when_stat_metadata_matches() {
        let project = tempfile::tempdir().expect("project");
        let root = project.path().canonicalize().expect("root");
        git2::Repository::init(&root).expect("isolated repository");
        let source = root.join("entry.ts");
        write_same_second_source(&source, "export function alpha() {}\n", 100);
        let roots = vec![root.clone()];
        let parsed = crate::snapshot::unified_scan_args(&root, false);
        let py_stdlib = HashSet::new();
        let focus = None;
        let exclude = None;
        let configuration = || ScanConfig {
            roots: &roots,
            parsed: &parsed,
            extensions: parsed.extensions.clone(),
            focus_set: &focus,
            exclude_set: &exclude,
            ignore_exact: HashSet::new(),
            ignore_prefixes: Vec::new(),
            py_stdlib: &py_stdlib,
            cached_analyses: None,
            collect_edges: true,
            custom_command_macros: &[],
            command_detection: Default::default(),
        };
        let raw = RawAnalysisCache::default();
        let first = scan_roots_with_cache(configuration(), Some(&raw)).expect("initial raw scan");
        assert!(
            first
                .global_analyses
                .iter()
                .any(|file| file.exports.iter().any(|export| export.name == "alpha"))
        );
        write_same_second_source(&source, "export function bravo() {}\n", 200);
        let changed = scan_roots_with_cache(configuration(), Some(&raw)).expect("changed raw scan");
        assert!(
            changed
                .global_analyses
                .iter()
                .any(|file| file.exports.iter().any(|export| export.name == "bravo"))
        );
        // Unknown legacy provenance must never certify fabricated cached facts.
        for cached in raw.lock().expect("raw cache").values_mut() {
            cached.content_hash.clear();
            for export in &mut cached.exports {
                export.name = "obsolete".into();
            }
        }
        let repaired =
            scan_roots_with_cache(configuration(), Some(&raw)).expect("unknown hash reparsed");
        assert!(
            repaired
                .global_analyses
                .iter()
                .any(|file| file.exports.iter().any(|export| export.name == "bravo"))
        );
        assert!(
            !repaired
                .global_analyses
                .iter()
                .any(|file| file.exports.iter().any(|export| export.name == "obsolete"))
        );
    }

    #[test]
    fn path_qualified_gate_requires_a_call_leaf() {
        assert_eq!(
            super::super::rust::qualified_calls("crate::diff::analyze(ctx)")
                .calls()
                .map(|(path, _)| path.to_vec())
                .collect::<Vec<_>>(),
            vec![vec!["crate", "diff", "analyze"]]
        );
        for non_call in [
            "let widget = 1;",
            "analyze(ctx)",
            "use crate::diff::analyze;",
            "let _: crate::diff::analyze;",
            "#[crate::diff::analyze(ctx)]",
            "// crate::diff::analyze(ctx)",
            "\"crate::diff::analyze(ctx)\"",
        ] {
            assert!(
                super::super::rust::qualified_calls(non_call).is_empty(),
                "{non_call}"
            );
        }
    }

    #[test]
    fn qualified_call_paths_preserve_namespace_and_receiver() {
        assert_eq!(
            super::super::rust::qualified_calls(
                "crate :: diff :: analyze::<Vec<u8>>() ; platform::Worker::run();\ncrate::diff::\nanalyze();"
            ).calls().map(|(path, _)| path.to_vec()).collect::<Vec<_>>(),
            vec![
                vec!["crate", "diff", "analyze"],
                vec!["platform", "Worker", "run"],
                vec!["crate", "diff", "analyze"]
            ]
        );
    }
    use tempfile::tempdir;

    #[test]
    fn test_normalize_module_id_preserves_language() {
        // Test that different languages with same base path get different normalized IDs (except TS/JS family)
        let rust_module = normalize_module_id("src/utils.rs");
        let ts_module = normalize_module_id("src/utils.ts");
        let tsx_module = normalize_module_id("src/utils.tsx");

        assert_eq!(rust_module.path, "src/utils");
        assert_eq!(rust_module.lang, "rs");

        assert_eq!(ts_module.path, "src/utils");
        assert_eq!(ts_module.lang, "ts");

        assert_eq!(tsx_module.path, "src/utils");
        assert_eq!(tsx_module.lang, "ts");

        // Keys should be different across languages, but TS/JS family collapses
        assert_ne!(rust_module.as_key(), ts_module.as_key());
        assert_ne!(rust_module.as_key(), tsx_module.as_key());
        assert_eq!(ts_module.as_key(), tsx_module.as_key());
    }

    #[test]
    fn detects_common_python_roots_and_pyproject() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();
        let root_canon = root.canonicalize().unwrap();

        // src layout
        std::fs::create_dir_all(root.join("src/app")).unwrap();
        // setuptools style
        std::fs::create_dir_all(root.join("services")).unwrap();
        // poetry package from "src"
        let pyproject = r#"
[tool.poetry]
name = "example"
version = "0.1.0"
packages = [
    { include = "app", from = "src" }
]

[tool.setuptools.packages.find]
where = ["services"]
"#;
        std::fs::write(root.join("pyproject.toml"), pyproject).unwrap();
        // extra user provided
        let extra_dir = root.join("custom");
        std::fs::create_dir_all(&extra_dir).unwrap();
        let extra_dir_canon = extra_dir.canonicalize().unwrap();

        let roots = build_py_roots(root, &[PathBuf::from("custom"), PathBuf::from("missing")]);

        assert!(roots.contains(&root_canon));
        assert!(roots.contains(&root_canon.join("src")));
        assert!(roots.contains(&root_canon.join("src/app")));
        assert!(roots.contains(&root_canon.join("services")));
        assert!(roots.contains(&extra_dir_canon));
    }

    #[test]
    fn detects_nested_python_service_roots() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();
        let root_canon = root.canonicalize().unwrap();

        std::fs::create_dir_all(root.join("api-router/app")).unwrap();
        std::fs::write(root.join("api-router/app/__init__.py"), "").unwrap();

        let roots = build_py_roots(root, &[]);

        assert!(roots.contains(&root_canon));
        assert!(roots.contains(&root_canon.join("api-router")));
    }

    #[test]
    fn test_normalize_module_id_index_files() {
        // Test that index files are normalized but preserve language
        let ts_index = normalize_module_id("src/components/index.ts");
        let rs_index = normalize_module_id("src/components/index.rs");

        assert_eq!(ts_index.path, "src/components");
        assert_eq!(ts_index.lang, "ts");

        assert_eq!(rs_index.path, "src/components");
        assert_eq!(rs_index.lang, "rs");

        // Should not collide
        assert_ne!(ts_index.as_key(), rs_index.as_key());
        assert_eq!(ts_index.as_key(), "src/components:ts");
        assert_eq!(rs_index.as_key(), "src/components:rs");
    }

    #[test]
    fn test_normalize_module_id_cross_language_collision() {
        // This is the core bug fix - ensure foo.rs and foo.ts don't collide
        let rust_file = normalize_module_id("src/foo.rs");
        let ts_file = normalize_module_id("src/foo.ts");
        let ts_index = normalize_module_id("src/foo/index.ts");

        // All have same base path
        assert_eq!(rust_file.path, "src/foo");
        assert_eq!(ts_file.path, "src/foo");
        assert_eq!(ts_index.path, "src/foo");

        // But different languages
        assert_eq!(rust_file.lang, "rs");
        assert_eq!(ts_file.lang, "ts");
        assert_eq!(ts_index.lang, "ts");

        // Keys should prevent collisions
        assert_eq!(rust_file.as_key(), "src/foo:rs");
        assert_eq!(ts_file.as_key(), "src/foo:ts");
        assert_eq!(ts_index.as_key(), "src/foo:ts");

        // Rust and TS files should NOT match
        assert_ne!(rust_file.as_key(), ts_file.as_key());

        // TS file and TS index SHOULD match (same language, same normalized path)
        assert_eq!(ts_file.as_key(), ts_index.as_key());
    }

    #[test]
    fn test_normalized_module_from_key() {
        let module = NormalizedModule {
            path: "src/utils".to_string(),
            lang: "ts".to_string(),
        };

        let key = module.as_key();
        assert_eq!(key, "src/utils:ts");

        let parsed = NormalizedModule::from_key(&key).unwrap();
        assert_eq!(parsed.path, "src/utils");
        assert_eq!(parsed.lang, "ts");
        assert_eq!(parsed, module);
    }

    #[test]
    fn test_normalized_module_various_extensions() {
        // Test all supported extensions
        let extensions = vec![
            ("file.ts", "ts"),
            ("file.tsx", "ts"),
            ("file.js", "ts"),
            ("file.jsx", "ts"),
            ("file.mjs", "ts"),
            ("file.cjs", "ts"),
            ("file.rs", "rs"),
            ("file.py", "py"),
            ("file.css", "css"),
            ("file.svelte", "ts"),
            ("file.vue", "ts"),
            ("file.astro", "ts"),
        ];

        for (input, expected_lang) in extensions {
            let module = normalize_module_id(input);
            assert_eq!(module.path, "file", "Failed for {}", input);
            assert_eq!(module.lang, expected_lang, "Failed for {}", input);
        }
    }

    #[test]
    fn test_normalized_module_windows_paths() {
        // Test Windows-style paths are normalized
        let module = normalize_module_id("src\\utils\\helpers.ts");
        assert_eq!(module.path, "src/utils/helpers");
        assert_eq!(module.lang, "ts");
        assert_eq!(module.as_key(), "src/utils/helpers:ts");
    }

    #[test]
    fn test_normalized_module_from_key_round_trip() {
        // Test round-trip conversion between module and key
        let test_cases = vec![
            ("src/utils:ts", "src/utils", "ts"),
            ("components/Button:ts", "components/Button", "ts"),
            ("lib/helpers:ts", "lib/helpers", "ts"),
            ("core:rs", "core", "rs"),
        ];

        for (key, expected_path, expected_lang) in test_cases {
            let module = NormalizedModule::from_key(key).unwrap();
            assert_eq!(module.path, expected_path);
            assert_eq!(module.lang, expected_lang);
            assert_eq!(module.as_key(), key);
        }
    }

    #[test]
    fn test_normalized_module_from_key_invalid() {
        // Test that invalid keys return None
        assert!(NormalizedModule::from_key("invalid_key_without_colon").is_none());
        assert!(NormalizedModule::from_key("").is_none());
    }

    #[test]
    fn test_shell_duplicate_idioms_are_informational() {
        let files = vec!["Makefile".to_string(), "scripts/install.mk".to_string()];
        let packages = files
            .iter()
            .map(|file| extract_package(file))
            .collect::<Vec<_>>();

        let (severity, reason) = compute_severity("usage", &files, &packages);

        assert_eq!(severity, DupSeverity::ReExportOrGeneric);
        assert!(reason.contains("Shell/Make runtime idiom"));
    }

    #[test]
    fn test_cli_script_duplicate_idioms_are_informational() {
        let files = vec![
            "scripts/build_marketplace_bundle.py".to_string(),
            "tools/scripts/github/repo-transfer.py".to_string(),
        ];
        let packages = files
            .iter()
            .map(|file| extract_package(file))
            .collect::<Vec<_>>();

        let (severity, reason) = compute_severity("main", &files, &packages);

        assert_eq!(severity, DupSeverity::ReExportOrGeneric);
        assert!(reason.contains("CLI/script runtime idiom"));
    }

    #[test]
    fn test_normalized_module_hash_and_eq() {
        // Test that NormalizedModule can be used in HashSet/HashMap
        use std::collections::HashSet;

        let mut set = HashSet::new();

        let mod1 = normalize_module_id("src/utils.ts");
        let mod2 = normalize_module_id("src/utils.ts");
        let mod3 = normalize_module_id("src/utils.rs");

        set.insert(mod1.clone());

        // Same module shouldn't be inserted twice
        assert!(set.contains(&mod2));
        assert_eq!(set.len(), 1);

        // Different language should be different
        set.insert(mod3.clone());
        assert_eq!(set.len(), 2);
    }

    #[test]
    fn test_is_index_like_vue_files() {
        // Test that Vue index files are recognized
        assert!(is_index_like("src/components/index.vue"));
        assert!(is_index_like("components/index.vue"));
        assert!(is_index_like("/absolute/path/index.vue"));

        // Test case insensitivity
        assert!(is_index_like("src/components/INDEX.VUE"));

        // Non-index Vue files should return false
        assert!(!is_index_like("src/components/Button.vue"));
        assert!(!is_index_like("src/App.vue"));

        // Other index files should still work
        assert!(is_index_like("src/index.ts"));
        assert!(is_index_like("src/index.js"));
        assert!(is_index_like("src/index.svelte"));
        assert!(is_index_like("src/pages/index.astro"));
    }
}
