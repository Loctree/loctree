//! Subsystem twins: deterministic, zero-model successor to `crowd`.
//!
//! A *subsystem twin group* is a set of modules (or env vars) that carry the
//! same domain vocabulary **and** sit in the same structural neighbourhood,
//! while *not* being layers of one pipeline:
//!
//! ```text
//! [memory] 4 members
//!   services/a/memory_governor.py   services/b/memory_arbiter.py
//!   services/c/resource_guard.py    services/d/memory_guard.py
//!   why: shared env MEMORY_LIMIT_GB x4, shared import psutil x4
//! ```
//!
//! # Contracts
//!
//! * **Buckets are not transitive.** A token may belong to several buckets
//!   (`session` is in both the auth bucket and the visit bucket). Candidates are
//!   generated *per bucket*; groups are built *per bucket*; nothing ever merges
//!   groups across buckets. A unit joins only the bucket(s) where its tokens
//!   score highest (ties keep at most [`MAX_TIED_BUCKETS`]), so `auth/session.rs`
//!   is an auth unit and `visit/session_view.tsx` is a visit unit.
//! * **Two signals.** A pair is a twin pair only when (1) lexical — same bucket
//!   — and (2) structural — a shared env var / IPC command / HTTP route / event,
//!   or at least two shared imports, or a shared parent directory plus one
//!   shared import. Either signal alone is silent.
//! * **Layers are not twins (C10).** Two members connected by a directed
//!   import / call / boundary path of at most [`REACH_DEPTH`] hops, in either
//!   direction, are collaborating layers (`apple_live_session.rs ->
//!   speech_anchor.rs`, `Settings.tsx -> mlx-image.ts -> mlx.rs`). A shared
//!   *third* neighbour is evidence for twinhood; a path between the two is the
//!   opposite. The check is applied when groups are assembled, so a hub that
//!   imports four parallel implementations does not make them layers of each
//!   other — only reachability between two *members* does.
//! * **Linear-logarithmic.** One pass builds the token index. Per bucket, an
//!   inverted index maps each neighbour to the members that carry it;
//!   neighbours carried by more than [`MAX_NEIGHBOR_FANOUT`] members are
//!   non-discriminating and dropped, so pair expansion costs at most
//!   `MAX_NEIGHBOR_FANOUT^2 / 2` comparisons *per neighbour* — linear in the
//!   total neighbour incidences, never an all-pairs matrix. Groups are capped
//!   at [`MAX_GROUP_MEMBERS`]; buckets above [`MAX_BUCKET_MEMBERS`] are
//!   reported as capped instead of scored. [`TwinStats`] exposes the counters
//!   so the bound is testable.
//!
//! Everything is offline and deterministic: sorted containers, no clock, no
//! randomness, no network.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use serde::{Deserialize, Serialize};

use crate::config::SemanticTwinsConfig;
use crate::impact::{CrossBoundaryEdge, bridge_edges_from_snapshot, is_declaration_edge};
use crate::snapshot::Snapshot;
use crate::types::{ImportEntry, ImportResolutionKind};

/// Buckets with more members than this are reported as capped, not scored.
pub const MAX_BUCKET_MEMBERS: usize = 400;
/// A neighbour carried by more members of one bucket than this is
/// non-discriminating (a logger, a shared types file) and is dropped.
pub const MAX_NEIGHBOR_FANOUT: usize = 12;
/// Upper bound on one reported group; keeps component merging linear.
pub const MAX_GROUP_MEMBERS: usize = 16;
/// A unit with an equal best score in several buckets joins at most this many.
pub const MAX_TIED_BUCKETS: usize = 3;
/// Hops followed when deciding that two members are layers of one pipeline.
pub const REACH_DEPTH: usize = 3;
/// Visit bound for one reachability walk.
const REACH_VISIT_CAP: usize = 512;
/// Default number of groups printed.
pub const DEFAULT_GROUP_LIMIT: usize = 25;
/// Default text budget (the brief: `< 20 KB` default stdout).
const TEXT_SOFT_BYTES: usize = 20_000;
const TEXT_HARD_BYTES: usize = 32_000;

/// Built-in domain buckets. Tokens are matched after lowercase + camelCase
/// split + plural strip, as unigrams or underscore-joined bigrams
/// (`api_key`). A token may appear in several buckets on purpose; see the
/// module contract. Config adds buckets, it never edits this table.
pub const BUILTIN_BUCKETS: &[(&str, &[&str])] = &[
    (
        "speech",
        &[
            "speech",
            "voice",
            "audio",
            "dictation",
            "whisper",
            "stt",
            "tts",
            "asr",
            "utterance",
            "transcript",
            "transcription",
        ],
    ),
    (
        "auth",
        &[
            "auth",
            "authentication",
            "authorization",
            "login",
            "signin",
            "oauth",
            "session",
            "security",
            "api_key",
            "apikey",
            "hmac",
            "credential",
        ],
    ),
    (
        "memory",
        &[
            "memory", "resource", "governor", "arbiter", "guard", "quota",
        ],
    ),
    ("patient", &["patient", "pet", "animal"]),
    ("owner", &["owner", "client"]),
    ("visit", &["session", "visit", "consultation", "record"]),
    ("recording", &["recording", "capture", "media", "audio"]),
    ("model", &["model", "checkpoint", "weights"]),
    (
        "render",
        &[
            "render",
            "generate",
            "generation",
            "generator",
            "create",
            "imagine",
        ],
    ),
    (
        "health",
        &[
            "health",
            "healthcheck",
            "monitor",
            "probe",
            "heartbeat",
            "liveness",
            "readiness",
            "watchdog",
        ],
    ),
    (
        "routing",
        &[
            "routing", "router", "route", "fallback", "provider", "balancer",
        ],
    ),
    (
        "conversation",
        &["conversation", "chat", "dialogue", "thread", "message"],
    ),
];

/// Directory names that carry no domain meaning.
const DIR_STOPWORDS: &[&str] = &[
    "src",
    "lib",
    "app",
    "apps",
    "crates",
    "packages",
    "pkg",
    "source",
    "sources",
    "internal",
    "main",
    "java",
    "kotlin",
    "swift",
    "python",
    "rust",
    "node_modules",
    "dist",
    "build",
];

/// External packages too common to be evidence of a shared neighbourhood.
const EXTERNAL_STOPWORDS: &[&str] = &[
    "std",
    "core",
    "alloc",
    "crate",
    "self",
    "super",
    "os",
    "sys",
    "re",
    "json",
    "typing",
    "logging",
    "collections",
    "time",
    "datetime",
    "pathlib",
    "abc",
    "dataclasses",
    "enum",
    "functools",
    "itertools",
    "asyncio",
    "subprocess",
    "serde",
    "serde_json",
    "anyhow",
    "react",
    "Foundation",
    "SwiftUI",
    "UIKit",
    "AppKit",
    "Combine",
    "Swift",
];

/// Languages that count as modules.
const CODE_LANGUAGES: &[&str] = &[
    "rs", "ts", "tsx", "js", "jsx", "mjs", "py", "swift", "kotlin", "kt", "go", "dart", "zig", "c",
    "cpp", "objc", "java", "svelte", "astro",
];

/// Options for [`detect_subsystem_twins`].
#[derive(Debug, Clone)]
pub struct SubsystemTwinsOptions {
    /// Include test modules as members.
    pub include_tests: bool,
    /// Groups returned; `None` returns every group.
    pub limit: Option<usize>,
}

impl Default for SubsystemTwinsOptions {
    fn default() -> Self {
        Self {
            include_tests: false,
            limit: Some(DEFAULT_GROUP_LIMIT),
        }
    }
}

/// One member of a group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubsystemMember {
    /// Repository-relative path (modules) or variable name (env vars).
    pub name: String,
    /// `module` or `env`.
    pub kind: String,
    /// Bucket vocabulary this member matched on.
    pub matched: Vec<String>,
}

/// A neighbour shared by several members of a group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubsystemEvidence {
    /// `env`, `endpoint`, `shared reader`, `import` or `parent`.
    pub kind: String,
    pub value: String,
    /// Members of the group that carry it.
    pub members: usize,
}

/// A reported twin group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubsystemGroup {
    /// Bucket name; `config:<name>` / `alias:<name>` for project buckets.
    pub bucket: String,
    pub members: Vec<SubsystemMember>,
    pub evidence: Vec<SubsystemEvidence>,
    pub score: usize,
    /// One line naming why the group was reported.
    pub reason: String,
}

/// Counters that make the complexity bound testable.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TwinStats {
    /// Modules and env vars considered.
    pub units: usize,
    /// Buckets that had at least two members.
    pub buckets_scored: usize,
    /// Candidate pair evaluations (bounded by neighbour incidences, not by `n^2`).
    pub pair_comparisons: usize,
    /// Nodes visited by the layer-reachability walks.
    pub reach_visits: usize,
    /// Pairs / merges refused because the members are layers of one pipeline.
    pub layer_vetoes: usize,
    /// Merges refused because the group would exceed [`MAX_GROUP_MEMBERS`].
    pub size_refusals: usize,
}

/// Result of [`detect_subsystem_twins`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubsystemTwinsResult {
    pub groups: Vec<SubsystemGroup>,
    /// Groups found but not returned because of `limit`.
    pub omitted_groups: usize,
    /// Buckets skipped because they exceeded the member cap (name, members).
    pub capped_buckets: Vec<(String, usize)>,
    pub stats: TwinStats,
    pub notes: Vec<String>,
}

// --- tokens -----------------------------------------------------------------

/// Lowercase words of `text`, split on non-alphanumerics and camelCase
/// boundaries (`HTTPServer` -> `http`, `server`; `a1bus` stays whole).
fn split_words(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut out: Vec<String> = Vec::new();
    let mut current = String::new();
    for (index, &ch) in chars.iter().enumerate() {
        if !ch.is_alphanumeric() {
            if !current.is_empty() {
                out.push(std::mem::take(&mut current));
            }
            continue;
        }
        if !current.is_empty() {
            let prev = chars[index - 1];
            let next_lower = chars.get(index + 1).is_some_and(|next| next.is_lowercase());
            let boundary = (prev.is_lowercase() && ch.is_uppercase())
                || (prev.is_uppercase() && ch.is_uppercase() && next_lower);
            if boundary {
                out.push(std::mem::take(&mut current));
            }
        }
        current.extend(ch.to_lowercase());
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

/// Strip a plural `s` (`keys` -> `key`) without touching `status`, `access`, `axis`.
fn singular(word: String) -> String {
    let long_enough = word.chars().count() > 3;
    if long_enough
        && word.ends_with('s')
        && !word.ends_with("ss")
        && !word.ends_with("us")
        && !word.ends_with("is")
    {
        return word[..word.len() - 1].to_string();
    }
    word
}

fn normalized_words(text: &str) -> Vec<String> {
    split_words(text).into_iter().map(singular).collect()
}

/// Canonical form of a vocabulary entry: normalized words joined by `_`.
fn normalize_entry(entry: &str) -> String {
    normalized_words(entry).join("_")
}

fn bump(map: &mut BTreeMap<String, u32>, key: String, weight: u32) {
    let slot = map.entry(key).or_insert(0);
    if *slot < weight {
        *slot = weight;
    }
}

/// Weighted token set of a module path, plus the set of tokens that come from
/// the file stem itself. Stem words weigh 2, the directory that directly holds
/// the file weighs 2, farther directories 1; stem bigrams and the whole joined
/// stem are added. A bucket match made only by directories is weaker evidence
/// (see the group rule in `detect_subsystem_twins`).
fn path_tokens(path: &str) -> (BTreeMap<String, u32>, BTreeSet<String>) {
    let mut out: BTreeMap<String, u32> = BTreeMap::new();
    let mut own: BTreeSet<String> = BTreeSet::new();
    let unified = path.replace('\\', "/");
    let mut parts: Vec<&str> = unified.split('/').filter(|part| !part.is_empty()).collect();
    let file = parts.pop().unwrap_or("");
    let stem = file.rsplit_once('.').map_or(file, |(stem, _)| stem);
    let meaningful: Vec<&str> = parts
        .into_iter()
        .filter(|dir| !DIR_STOPWORDS.contains(&dir.to_ascii_lowercase().as_str()))
        .collect();
    for (index, dir) in meaningful.iter().enumerate() {
        // The directory that directly holds the file names its domain.
        let weight = if index + 1 == meaningful.len() { 2 } else { 1 };
        for word in normalized_words(dir) {
            bump(&mut out, word, weight);
        }
    }
    let stem_words = normalized_words(stem);
    for word in &stem_words {
        bump(&mut out, word.clone(), 2);
        own.insert(word.clone());
    }
    for pair in stem_words.windows(2) {
        let joined = format!("{}_{}", pair[0], pair[1]);
        bump(&mut out, joined.clone(), 2);
        own.insert(joined);
    }
    if stem_words.len() > 2 {
        let joined = stem_words.join("_");
        bump(&mut out, joined.clone(), 2);
        own.insert(joined);
    }
    (out, own)
}

/// Weighted token set of an env var name; every word weighs 2.
fn env_tokens(name: &str) -> BTreeMap<String, u32> {
    let mut out: BTreeMap<String, u32> = BTreeMap::new();
    let words = normalized_words(name);
    for word in &words {
        bump(&mut out, word.clone(), 2);
    }
    for pair in words.windows(2) {
        bump(&mut out, format!("{}_{}", pair[0], pair[1]), 2);
    }
    if words.len() > 2 {
        bump(&mut out, words.join("_"), 2);
    }
    out
}

// --- buckets ----------------------------------------------------------------

struct Bucket {
    name: String,
    vocab: HashSet<String>,
}

/// Built-in buckets first (table order), then config buckets (sorted by
/// name), then alias buckets (config order). A config name that collides with
/// a built-in one stays a separate `config:` bucket.
fn build_buckets(config: &SemanticTwinsConfig) -> Vec<Bucket> {
    let mut buckets: Vec<Bucket> = Vec::new();
    for (name, entries) in BUILTIN_BUCKETS {
        buckets.push(Bucket {
            name: (*name).to_string(),
            vocab: entries.iter().map(|entry| normalize_entry(entry)).collect(),
        });
    }
    for (name, entries) in &config.synonyms {
        let vocab: HashSet<String> = entries
            .iter()
            .map(|entry| normalize_entry(entry))
            .filter(|entry| !entry.is_empty())
            .collect();
        if vocab.is_empty() {
            continue;
        }
        buckets.push(Bucket {
            name: format!("config:{name}"),
            vocab,
        });
    }
    for group in &config.aliases {
        let vocab: HashSet<String> = group
            .iter()
            .map(|entry| normalize_entry(entry))
            .filter(|entry| !entry.is_empty())
            .collect();
        if vocab.len() < 2 {
            continue;
        }
        let mut sorted: Vec<&String> = vocab.iter().collect();
        sorted.sort();
        let label = sorted
            .first()
            .map_or_else(String::new, |first| (*first).clone());
        buckets.push(Bucket {
            name: format!("alias:{label}"),
            vocab,
        });
    }
    buckets
}

// --- units ------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum NeighborKind {
    Env,
    Endpoint,
    Reader,
    Import,
    Parent,
}

impl NeighborKind {
    fn label(self) -> &'static str {
        match self {
            Self::Env => "env",
            Self::Endpoint => "endpoint",
            Self::Reader => "shared reader",
            Self::Import => "import",
            Self::Parent => "parent",
        }
    }

    fn is_strong(self) -> bool {
        matches!(self, Self::Env | Self::Endpoint | Self::Reader)
    }

    fn weight(self) -> usize {
        match self {
            Self::Env | Self::Endpoint | Self::Reader => 3,
            Self::Import | Self::Parent => 1,
        }
    }
}

struct Unit {
    name: String,
    is_env: bool,
    tokens: BTreeMap<String, u32>,
    /// Tokens that come from the unit's own name (file stem / env var), not its directories.
    stem_tokens: BTreeSet<String>,
    neighbors: BTreeSet<(NeighborKind, String)>,
}

fn clean_path(path: &str) -> String {
    path.trim_start_matches("./").replace('\\', "/")
}

fn parent_dir(path: &str) -> Option<String> {
    path.rsplit_once('/')
        .map(|(dir, _)| dir.to_string())
        .filter(|dir| !dir.is_empty())
}

/// Neighbour key for one import, or `None` when it carries no evidence
/// (declarations, stdlib, ubiquitous packages, unresolved relative paths).
fn import_neighbor(import: &ImportEntry, own: &str) -> Option<String> {
    if import.is_mod_declaration {
        return None;
    }
    if let Some(resolved) = import.resolved_path.as_deref() {
        let resolved = clean_path(resolved);
        if resolved == own {
            return None;
        }
        return Some(format!("local:{resolved}"));
    }
    if import.resolution == ImportResolutionKind::Stdlib {
        return None;
    }
    let source = import.source.trim();
    if source.is_empty() || source.starts_with('.') {
        return None;
    }
    let root = if source.starts_with('@') {
        let mut segments = source.split('/');
        match (segments.next(), segments.next()) {
            (Some(scope), Some(name)) => format!("{scope}/{name}"),
            _ => source.to_string(),
        }
    } else {
        source
            .split(['/', ':', '.'])
            .next()
            .unwrap_or(source)
            .to_string()
    };
    if root.is_empty() || EXTERNAL_STOPWORDS.contains(&root.as_str()) {
        return None;
    }
    Some(format!("external:{root}"))
}

fn collect_units(
    snapshot: &Snapshot,
    include_tests: bool,
    edge_neighbors: &HashMap<String, Vec<String>>,
) -> Vec<Unit> {
    let mut env_by_file: HashMap<String, BTreeSet<String>> = HashMap::new();
    let mut env_readers: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    if let Some(facts) = snapshot.semantic_facts.as_ref() {
        for contract in &facts.env_contracts {
            if contract.name == "<dynamic>"
                || (contract.name.starts_with('<') && contract.name.ends_with('>'))
            {
                continue;
            }
            for file in &contract.used_in_files {
                let file = clean_path(file);
                env_by_file
                    .entry(file.clone())
                    .or_default()
                    .insert(contract.name.clone());
                env_readers
                    .entry(contract.name.clone())
                    .or_default()
                    .insert(file);
            }
        }
    }

    let mut units: Vec<Unit> = Vec::new();
    for file in &snapshot.files {
        let language_ok = CODE_LANGUAGES.contains(&file.language.as_str());
        let kind_ok = !matches!(
            file.kind.as_str(),
            "doc" | "config" | "workflow" | "locale" | "resource" | "style"
        );
        let path = clean_path(&file.path);
        let test = file.is_test || crate::analyzer::classify::is_test_file(&path);
        if !language_ok || !kind_ok || file.is_generated || file.ignored || (test && !include_tests)
        {
            continue;
        }
        let mut neighbors: BTreeSet<(NeighborKind, String)> = BTreeSet::new();
        for import in &file.imports {
            if let Some(key) = import_neighbor(import, &path) {
                neighbors.insert((NeighborKind::Import, key));
            }
        }
        if let Some(names) = env_by_file.get(&path) {
            for name in names {
                neighbors.insert((NeighborKind::Env, name.clone()));
            }
        }
        for handler in &file.command_handlers {
            let name = handler.exposed_name.as_deref().unwrap_or(&handler.name);
            neighbors.insert((NeighborKind::Endpoint, format!("ipc:{name}")));
        }
        for call in &file.command_calls {
            let name = call.exposed_name.as_deref().unwrap_or(&call.name);
            neighbors.insert((NeighborKind::Endpoint, format!("ipc:{name}")));
        }
        for route in &file.routes {
            if let Some(route_path) = route.path.as_deref() {
                neighbors.insert((NeighborKind::Endpoint, format!("http:{route_path}")));
            }
        }
        for event in file.event_emits.iter().chain(file.event_listens.iter()) {
            neighbors.insert((NeighborKind::Endpoint, format!("event:{}", event.name)));
        }
        if let Some(dir) = parent_dir(&path) {
            neighbors.insert((NeighborKind::Parent, dir));
        }
        if let Some(targets) = edge_neighbors.get(&path) {
            for target in targets {
                if *target != path {
                    neighbors.insert((NeighborKind::Import, format!("local:{target}")));
                }
            }
        }
        let (tokens, stem_tokens) = path_tokens(&path);
        units.push(Unit {
            tokens,
            stem_tokens,
            name: path,
            is_env: false,
            neighbors,
        });
    }

    for (name, readers) in &env_readers {
        let mut neighbors: BTreeSet<(NeighborKind, String)> = BTreeSet::new();
        for reader in readers {
            neighbors.insert((NeighborKind::Reader, reader.clone()));
            if let Some(dir) = parent_dir(reader) {
                neighbors.insert((NeighborKind::Parent, dir));
            }
        }
        let tokens = env_tokens(name);
        let stem_tokens: BTreeSet<String> = tokens.keys().cloned().collect();
        units.push(Unit {
            tokens,
            stem_tokens,
            name: name.clone(),
            is_env: true,
            neighbors,
        });
    }
    units
}

/// Out-neighbours of every file over all non-declaration edges, heuristic
/// `implicit_symbol` coupling included: Swift modules share one namespace and
/// carry almost no explicit imports, so the implicit edges are the only
/// shared-dependency evidence they have. Evidence only; never used for the
/// layer veto below.
fn build_edge_neighbors(snapshot: &Snapshot) -> HashMap<String, Vec<String>> {
    let mut out: HashMap<String, Vec<String>> = HashMap::new();
    for edge in &snapshot.edges {
        if is_declaration_edge(&edge.label) {
            continue;
        }
        let from = clean_path(&edge.from);
        let to = clean_path(&edge.to);
        if from != to {
            out.entry(from).or_default().push(to);
        }
    }
    for targets in out.values_mut() {
        targets.sort();
        targets.dedup();
    }
    out
}

// --- layer graph ------------------------------------------------------------

/// Directed file graph used for the layer veto: snapshot import / call /
/// re-export edges (never `mod` declarations or heuristic symbol edges) plus
/// boundary edges consumer -> provider.
fn build_out_graph(
    snapshot: &Snapshot,
    boundary: &[CrossBoundaryEdge],
) -> HashMap<String, Vec<String>> {
    let mut out: HashMap<String, Vec<String>> = HashMap::new();
    for edge in &snapshot.edges {
        if edge.is_implicit_symbol() {
            continue;
        }
        let from = clean_path(&edge.from);
        let to = clean_path(&edge.to);
        if from != to {
            out.entry(from).or_default().push(to);
        }
    }
    for edge in boundary {
        let from = clean_path(&edge.from_file);
        let to = clean_path(&edge.to_file);
        if from != to {
            out.entry(from).or_default().push(to);
        }
    }
    for targets in out.values_mut() {
        targets.sort();
        targets.dedup();
    }
    out
}

/// Files reachable from `start` in at most [`REACH_DEPTH`] hops; `visits`
/// accumulates the work done.
fn reachable_from(
    graph: &HashMap<String, Vec<String>>,
    start: &str,
    visits: &mut usize,
) -> HashSet<String> {
    let mut seen: HashSet<String> = HashSet::new();
    seen.insert(start.to_string());
    let mut queue: VecDeque<(String, usize)> = VecDeque::new();
    queue.push_back((start.to_string(), 0));
    let mut budget = REACH_VISIT_CAP;
    while let Some((current, depth)) = queue.pop_front() {
        if depth >= REACH_DEPTH {
            continue;
        }
        let Some(next) = graph.get(&current) else {
            continue;
        };
        for target in next {
            if budget == 0 {
                return seen;
            }
            budget -= 1;
            *visits += 1;
            if seen.insert(target.clone()) {
                queue.push_back((target.clone(), depth + 1));
            }
        }
    }
    seen
}

// --- detection --------------------------------------------------------------

#[derive(Default)]
struct PairEvidence {
    strong: Vec<(NeighborKind, String)>,
    imports: Vec<String>,
    parent: bool,
}

impl PairEvidence {
    fn accepted(&self) -> bool {
        !self.strong.is_empty()
            || self.imports.len() >= 2
            || (self.parent && !self.imports.is_empty())
    }

    fn rank(&self) -> (usize, usize) {
        (self.strong.len(), self.imports.len())
    }
}

/// Same-app sibling route handlers living in the same `routers/` or `routes/`
/// directory (e.g. `api-router/app/routers/{artifacts,llm,ocr,pdf,stt,tts}.py`)
/// are modular feature routers mounted by one app, not split-brain duplicates —
/// unless they actually share a duplicate HTTP endpoint.
fn shares_http_endpoint(left: &Unit, right: &Unit) -> bool {
    left.neighbors.iter().any(|(kind, val)| {
        *kind == NeighborKind::Endpoint
            && val.starts_with("http:")
            && right.neighbors.iter().any(|r| r.0 == *kind && r.1 == *val)
    })
}

fn same_app_sibling_routers_units(left: &Unit, right: &Unit) -> bool {
    if left.is_env || right.is_env {
        return false;
    }
    let Some(ldir) = parent_dir(&left.name) else {
        return false;
    };
    let Some(rdir) = parent_dir(&right.name) else {
        return false;
    };
    if ldir != rdir {
        return false;
    }
    let in_router_dir = ldir == "routers"
        || ldir.ends_with("/routers")
        || ldir == "routes"
        || ldir.ends_with("/routes");
    in_router_dir && !shares_http_endpoint(left, right)
}

fn same_app_sibling_routers(left: &Unit, right: &Unit, evidence: &PairEvidence) -> bool {
    if evidence
        .strong
        .iter()
        .any(|(kind, val)| *kind == NeighborKind::Endpoint && val.starts_with("http:"))
    {
        return false;
    }
    same_app_sibling_routers_units(left, right)
}

/// Merge the components of `a` and `b` unless that would build an oversized
/// group, put two layers of one pipeline in the same group, or transitively
/// merge two same-app sibling route handlers.
fn try_union(
    a: usize,
    b: usize,
    comps: &mut Vec<Vec<usize>>,
    comp_of: &mut HashMap<usize, usize>,
    layered: &dyn Fn(usize, usize) -> bool,
    sibling_router_veto: &dyn Fn(usize, usize) -> bool,
    stats: &mut TwinStats,
) {
    let ca = match comp_of.get(&a) {
        Some(&index) => index,
        None => {
            comps.push(vec![a]);
            comp_of.insert(a, comps.len() - 1);
            comps.len() - 1
        }
    };
    let cb = match comp_of.get(&b) {
        Some(&index) => index,
        None => {
            comps.push(vec![b]);
            comp_of.insert(b, comps.len() - 1);
            comps.len() - 1
        }
    };
    if ca == cb {
        return;
    }
    if comps[ca].len() + comps[cb].len() > MAX_GROUP_MEMBERS {
        stats.size_refusals += 1;
        return;
    }
    for &left in &comps[ca] {
        for &right in &comps[cb] {
            if layered(left, right) {
                stats.layer_vetoes += 1;
                return;
            }
            if sibling_router_veto(left, right) {
                return;
            }
        }
    }
    let moved = std::mem::take(&mut comps[cb]);
    for &member in &moved {
        comp_of.insert(member, ca);
    }
    comps[ca].extend(moved);
}

fn strip_prefix_label(key: &str) -> &str {
    key.split_once(':').map_or(key, |(_, rest)| rest)
}

/// Detect subsystem twin groups.
///
/// `boundary` are cross-language edges (Band 4 extractors); the Tauri
/// bridges and dispatch edges already in the snapshot are merged in, so a UI
/// caller and the handler it invokes are layers, never twins.
pub fn detect_subsystem_twins(
    snapshot: &Snapshot,
    config: &SemanticTwinsConfig,
    boundary: &[CrossBoundaryEdge],
    options: &SubsystemTwinsOptions,
) -> SubsystemTwinsResult {
    let mut stats = TwinStats::default();
    let mut notes: Vec<String> = Vec::new();
    let edge_neighbors = build_edge_neighbors(snapshot);
    let units = collect_units(snapshot, options.include_tests, &edge_neighbors);
    stats.units = units.len();
    let buckets = build_buckets(config);
    let bucket_cap = config.max_bucket_members.unwrap_or(MAX_BUCKET_MEMBERS);

    if snapshot.semantic_facts.is_none() {
        notes.push(
            "snapshot has no semantic facts: env-var evidence is unavailable, only imports, IPC/HTTP endpoints and parent directories can corroborate a vocabulary match"
                .to_string(),
        );
    }

    // token -> buckets that list it
    let mut token_buckets: HashMap<&str, Vec<usize>> = HashMap::new();
    for (index, bucket) in buckets.iter().enumerate() {
        for token in &bucket.vocab {
            token_buckets.entry(token.as_str()).or_default().push(index);
        }
    }

    // unit -> its best bucket(s)
    let mut members: Vec<Vec<(usize, Vec<String>)>> = vec![Vec::new(); buckets.len()];
    for (unit_id, unit) in units.iter().enumerate() {
        let mut scores: BTreeMap<usize, (u32, Vec<String>)> = BTreeMap::new();
        for (token, weight) in &unit.tokens {
            if let Some(indexes) = token_buckets.get(token.as_str()) {
                for &bucket in indexes {
                    let slot = scores.entry(bucket).or_insert_with(|| (0, Vec::new()));
                    slot.0 += *weight;
                    slot.1.push(token.clone());
                }
            }
        }
        let best = scores.values().map(|(score, _)| *score).max().unwrap_or(0);
        if best < 2 {
            continue;
        }
        let mut joined = 0usize;
        for (bucket, (score, matched)) in scores {
            if score == best && joined < MAX_TIED_BUCKETS {
                members[bucket].push((unit_id, matched));
                joined += 1;
            }
        }
    }

    // Own copy so the snapshot's bridges merge in without touching the caller's slice.
    let mut merged_boundary: Vec<CrossBoundaryEdge> = boundary.to_vec();
    merged_boundary.extend(bridge_edges_from_snapshot(snapshot));
    let graph = build_out_graph(snapshot, &merged_boundary);
    let file_unit: HashMap<&str, usize> = units
        .iter()
        .enumerate()
        .filter(|(_, unit)| !unit.is_env)
        .map(|(index, unit)| (unit.name.as_str(), index))
        .collect();

    let mut groups: Vec<SubsystemGroup> = Vec::new();
    let mut capped_buckets: Vec<(String, usize)> = Vec::new();
    for (bucket_index, bucket_members) in members.iter().enumerate() {
        if bucket_members.len() < 2 {
            continue;
        }
        let bucket = &buckets[bucket_index];
        if bucket_members.len() > bucket_cap {
            capped_buckets.push((bucket.name.clone(), bucket_members.len()));
            continue;
        }
        stats.buckets_scored += 1;
        let matched_by_unit: HashMap<usize, &Vec<String>> = bucket_members
            .iter()
            .map(|(unit_id, matched)| (*unit_id, matched))
            .collect();

        // neighbour -> members (inverted index over this bucket only)
        let mut by_neighbor: BTreeMap<(NeighborKind, String), Vec<usize>> = BTreeMap::new();
        for (unit_id, _) in bucket_members {
            for neighbor in &units[*unit_id].neighbors {
                by_neighbor
                    .entry(neighbor.clone())
                    .or_default()
                    .push(*unit_id);
            }
        }
        let mut pairs: BTreeMap<(usize, usize), PairEvidence> = BTreeMap::new();
        for ((kind, value), carriers) in &by_neighbor {
            if carriers.len() < 2 || carriers.len() > MAX_NEIGHBOR_FANOUT {
                continue;
            }
            for (offset, &left) in carriers.iter().enumerate() {
                for &right in &carriers[offset + 1..] {
                    stats.pair_comparisons += 1;
                    // Env units and modules never share a neighbour key, but
                    // never pair across kinds regardless.
                    if units[left].is_env != units[right].is_env {
                        continue;
                    }
                    let key = if left < right {
                        (left, right)
                    } else {
                        (right, left)
                    };
                    let evidence = pairs.entry(key).or_default();
                    match kind {
                        NeighborKind::Import => evidence.imports.push(value.clone()),
                        NeighborKind::Parent => evidence.parent = true,
                        other => evidence.strong.push((*other, value.clone())),
                    }
                }
            }
        }

        let mut accepted: Vec<((usize, usize), (usize, usize))> = pairs
            .iter()
            .filter(|((left, right), evidence)| {
                evidence.accepted()
                    && !same_app_sibling_routers(&units[*left], &units[*right], evidence)
            })
            .map(|(pair, evidence)| (*pair, evidence.rank()))
            .collect();
        accepted.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        if accepted.is_empty() {
            continue;
        }

        // Layer reachability, only for members that appear in an accepted pair.
        let mut involved: BTreeSet<usize> = BTreeSet::new();
        for ((left, right), _) in &accepted {
            involved.insert(*left);
            involved.insert(*right);
        }
        let member_ids: HashSet<usize> = bucket_members.iter().map(|(id, _)| *id).collect();
        let mut reach: HashMap<usize, HashSet<usize>> = HashMap::new();
        for &unit_id in &involved {
            let unit = &units[unit_id];
            if unit.is_env {
                continue;
            }
            let reached = reachable_from(&graph, &unit.name, &mut stats.reach_visits);
            let hits: HashSet<usize> = reached
                .iter()
                .filter_map(|file| file_unit.get(file.as_str()).copied())
                .filter(|id| *id != unit_id && member_ids.contains(id))
                .collect();
            reach.insert(unit_id, hits);
        }
        let layered = |left: usize, right: usize| -> bool {
            reach.get(&left).is_some_and(|set| set.contains(&right))
                || reach.get(&right).is_some_and(|set| set.contains(&left))
        };
        let sibling_router_veto = |left: usize, right: usize| -> bool {
            same_app_sibling_routers_units(&units[left], &units[right])
        };

        let mut comps: Vec<Vec<usize>> = Vec::new();
        let mut comp_of: HashMap<usize, usize> = HashMap::new();
        for ((left, right), _) in &accepted {
            try_union(
                *left,
                *right,
                &mut comps,
                &mut comp_of,
                &layered,
                &sibling_router_veto,
                &mut stats,
            );
        }

        for mut component in comps {
            if component.len() < 2 {
                continue;
            }
            component.sort_by(|a, b| units[*a].name.cmp(&units[*b].name));
            let mut counts: BTreeMap<(NeighborKind, String), usize> = BTreeMap::new();
            for &unit_id in &component {
                for neighbor in &units[unit_id].neighbors {
                    *counts.entry(neighbor.clone()).or_insert(0) += 1;
                }
            }
            let mut evidence: Vec<(NeighborKind, String, usize)> = counts
                .into_iter()
                .filter(|(_, count)| *count >= 2)
                .map(|((kind, value), count)| (kind, value, count))
                .collect();
            evidence.sort_by(|a, b| {
                a.0.cmp(&b.0)
                    .then_with(|| b.2.cmp(&a.2))
                    .then_with(|| a.1.cmp(&b.1))
            });
            let strong = evidence
                .iter()
                .filter(|(kind, _, _)| kind.is_strong())
                .count();
            let imports = evidence
                .iter()
                .filter(|(kind, _, _)| *kind == NeighborKind::Import)
                .count();
            let parent_only = evidence
                .iter()
                .all(|(kind, _, _)| *kind == NeighborKind::Parent);
            if parent_only || (strong == 0 && imports == 0) {
                continue;
            }
            // A vocabulary match made only by directory names (`generation/`)
            // names a domain, not a duplicated implementation: it needs a
            // strong shared neighbour (env var, endpoint) before it is a twin.
            let any_stem_hit = component.iter().any(|&unit_id| {
                matched_by_unit.get(&unit_id).is_some_and(|tokens| {
                    tokens
                        .iter()
                        .any(|token| units[unit_id].stem_tokens.contains(token))
                })
            });
            if !any_stem_hit && strong == 0 {
                continue;
            }
            let score: usize = evidence
                .iter()
                .map(|(kind, _, count)| kind.weight() * count)
                .sum();
            let group_members: Vec<SubsystemMember> = component
                .iter()
                .map(|&unit_id| {
                    let unit = &units[unit_id];
                    let mut matched = matched_by_unit
                        .get(&unit_id)
                        .map(|tokens| (*tokens).clone())
                        .unwrap_or_default();
                    matched.sort();
                    matched.dedup();
                    SubsystemMember {
                        name: unit.name.clone(),
                        kind: if unit.is_env { "env" } else { "module" }.to_string(),
                        matched,
                    }
                })
                .collect();
            let shown: Vec<String> = evidence
                .iter()
                .take(4)
                .map(|(kind, value, count)| {
                    format!("{} {} x{}", kind.label(), strip_prefix_label(value), count)
                })
                .collect();
            let reason = format!(
                "bucket `{}`; {}",
                bucket.name,
                if shown.is_empty() {
                    "no shared neighbour".to_string()
                } else {
                    shown.join(", ")
                }
            );
            groups.push(SubsystemGroup {
                bucket: bucket.name.clone(),
                members: group_members,
                evidence: evidence
                    .into_iter()
                    .map(|(kind, value, count)| SubsystemEvidence {
                        kind: kind.label().to_string(),
                        value: strip_prefix_label(&value).to_string(),
                        members: count,
                    })
                    .collect(),
                score,
                reason,
            });
        }
    }

    groups.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| a.bucket.cmp(&b.bucket))
            .then_with(|| {
                let left = a.members.first().map(|m| m.name.as_str()).unwrap_or("");
                let right = b.members.first().map(|m| m.name.as_str()).unwrap_or("");
                left.cmp(right)
            })
    });
    let total = groups.len();
    if let Some(limit) = options.limit {
        groups.truncate(limit);
    }
    let omitted_groups = total - groups.len();
    for (name, size) in &capped_buckets {
        notes.push(format!(
            "bucket `{name}` has {size} members (cap {bucket_cap}); skipped, not scored"
        ));
    }
    SubsystemTwinsResult {
        groups,
        omitted_groups,
        capped_buckets,
        stats,
        notes,
    }
}

/// Human-readable report within the `< 20 KB` default budget.
pub fn format_subsystem_twins_text(result: &SubsystemTwinsResult) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "Subsystem twins: {} group(s) over {} unit(s), {} bucket(s) scored\n",
        result.groups.len() + result.omitted_groups,
        result.stats.units,
        result.stats.buckets_scored
    ));
    out.push_str(
        "  rule: same domain bucket AND shared neighbourhood; modules joined by a call/import path are layers, not twins\n\n",
    );
    if result.groups.is_empty() {
        out.push_str("  (no split-brain candidates)\n");
    }
    for group in &result.groups {
        out.push_str(&format!(
            "[{}] {} members, score {}\n",
            group.bucket,
            group.members.len(),
            group.score
        ));
        for member in &group.members {
            out.push_str(&format!("  - {} ({})\n", member.name, member.kind));
        }
        out.push_str(&format!("  why: {}\n\n", group.reason));
    }
    if let Some(tail) = crate::output_budget::more_tail(
        result.omitted_groups,
        "groups",
        "pass --limit <N> or --all",
    ) {
        out.push_str(&tail);
        out.push('\n');
    }
    for note in &result.notes {
        out.push_str(&format!("note: {note}\n"));
    }
    crate::output_budget::cap_to(&out, TEXT_SOFT_BYTES, TEXT_HARD_BYTES)
}
