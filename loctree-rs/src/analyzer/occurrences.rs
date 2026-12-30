//! Literal occurrence truth layer.
//!
//! `loct occurrences <ident>` answers a single, narrow question with zero
//! fuzz: **where does this exact identifier literally appear in the source?**
//!
//! Unlike `find` (which works off the AST/tagmap and can omit local variables
//! buried inside a large function body) this scanner walks raw file bytes and
//! reports every identifier-boundary match. "Not found" here means *not found*
//! — there are no fuzzy suggestions promoted as primary results, because a
//! suggestion is not evidence.
//!
//! The exampleapp `utterance_id` failure class is the canonical motivation: a
//! `let mut utterance_id` plus later `utterance_id += 1` increments living
//! inside a 400-line function were invisible to `find`/`tagmap`. The literal
//! scanner sees them because it does not depend on symbol extraction.

use std::borrow::Cow;

use serde::{Deserialize, Serialize};
use strsim::levenshtein;

use crate::snapshot::Snapshot;
use crate::types::{FileAnalysis, ImportEntry, ReexportKind};

mod reporting;
mod summary;

use summary::{
    conflict_marker_anchor_hint, hit_shape, role_summary, scope_classification_counts,
    suggested_next,
};

/// C: entity-first grouping for the default (non-`--literal`) CLI summary.
/// Re-exported here because `summary` is a private submodule of this one;
/// `cli::dispatch::handlers::occurrences` reaches these through this path.
pub use summary::{GroupedEntity, group_by_entity};

/// Local, single-line classification of what an occurrence *looks like*.
///
/// This is **not** dataflow and never claims to be. It reads only the one line
/// the identifier sits on and answers a conservative "what does this site look
/// like?". Two complementary axes share this one enum:
///
/// * **Rust role shapes** (`definition_like` / `mutation_like` /
///   `field_emit_like`) — the original conservative dataflow hints, proven
///   against a `let` binding, an assignment operator, and a struct-literal field
///   shorthand. The `_like` suffix is load-bearing: it says "looks like", not
///   "is". An agent reading `mutation_like` must treat it as a cheap local
///   signal, not a verified interprocedural mutation.
/// * **Token-type shapes** (`css_property` / `class_token` / `custom_property` /
///   `comment` / `string_literal` / `data_attribute` / `identifier`) —
///   language-aware lexical classification so a literal hit on a CSS/TS token is
///   labelled by *what kind of token* it is, not left as a blanket `unknown`.
///
/// [`OccurrenceKind::Unknown`] is now an **honest fallback only**: it fires when
/// the single-line context cannot prove any role and the matched text is not a
/// clean identifier token — never as the silent default it used to be for every
/// non-Rust hit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum OccurrenceKind {
    /// `let [mut] <ident> ...` — a binding / initialization site (Rust role).
    DefinitionLike,
    /// Rust `use` / `pub use` binding site.
    ImportLike,
    /// `<ident> <assign-op> ...` — `=` / `+=` / `-=` / … assignment (Rust role).
    /// Excludes `==` (comparison) and `=>` (match arm).
    MutationLike,
    /// `<ident>` as a struct-literal field shorthand: `Type { <ident>, .. }`,
    /// with the enclosing `{` on the **same line** (Rust role).
    FieldEmitLike,
    /// A CSS declaration property name, e.g. `backdrop-filter:` (the token sits
    /// immediately before a `:` declaration colon).
    CssProperty,
    /// A class/selector token: a CSS class selector (`.token`) or a
    /// utility/Tailwind class inside a `class=`/`className=` attribute string.
    ClassToken,
    /// A CSS custom property / variable, e.g. `--token` or `var(--token)`.
    CustomProperty,
    /// The occurrence sits inside a `//`/`#` line comment or a `/* … */` block
    /// comment (single-line lexical view).
    Comment,
    /// The occurrence sits inside a string/template literal.
    StringLiteral,
    /// An HTML/JSX `data-*` attribute name, e.g. `data-token`.
    DataAttribute,
    /// A bare identifier token in code that matches none of the more specific
    /// shapes above. The honest "it's an identifier read/use" label that
    /// replaces the old blanket `unknown` for ordinary code hits.
    Identifier,
    /// Honest fallback: the single-line context cannot prove any role and the
    /// matched text is not a clean identifier token.
    #[default]
    Unknown,
}

impl OccurrenceKind {
    /// Stable lowercase label, byte-for-byte identical to the serialized JSON
    /// value. Reused for human CLI output so the two surfaces never drift.
    pub fn as_str(&self) -> &'static str {
        match self {
            OccurrenceKind::DefinitionLike => "definition_like",
            OccurrenceKind::ImportLike => "import_like",
            OccurrenceKind::MutationLike => "mutation_like",
            OccurrenceKind::FieldEmitLike => "field_emit_like",
            OccurrenceKind::CssProperty => "css_property",
            OccurrenceKind::ClassToken => "class_token",
            OccurrenceKind::CustomProperty => "custom_property",
            OccurrenceKind::Comment => "comment",
            OccurrenceKind::StringLiteral => "string_literal",
            OccurrenceKind::DataAttribute => "data_attribute",
            OccurrenceKind::Identifier => "identifier",
            OccurrenceKind::Unknown => "unknown",
        }
    }
}

/// Query-level shape for a literal scan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum QueryKind {
    Empty,
    Identifier,
    Phrase,
    Symbolic,
}

/// Exact matching strategy used for this literal scan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchMode {
    IdentifierBoundary,
    WholeTokenBoundary,
    FixedString,
    /// Union of two or more exact-literal patterns (multi-arg or `A|B` form).
    /// Each pattern is scanned with normal literal rules; results are merged.
    /// This is **not** regex — it exists so agents stop grepping for OR.
    MultiLiteral,
    /// Free regex over raw file text (no identifier boundary). Used by
    /// `find --regex` / the pattern-scan surface for security/privacy audits.
    Regex,
}

impl MatchMode {
    /// Coarse agent-facing interpretation: `fixed_string`, `multi_literal`, or `regex`.
    ///
    /// Identifier/whole-token scans are still exact-string truth; they collapse
    /// to `fixed_string` so a zero-hit receipt has three named buckets, not five.
    pub fn interpreted_as(self) -> &'static str {
        match self {
            MatchMode::MultiLiteral => "multi_literal",
            MatchMode::Regex => "regex",
            MatchMode::IdentifierBoundary
            | MatchMode::WholeTokenBoundary
            | MatchMode::FixedString => "fixed_string",
        }
    }
}

/// Agent-readable role derived from [`OccurrenceKind`].
///
/// This is deliberately coarser than `occurrence_kind`: agents need a compact
/// "what should I do with this hit?" label, while `occurrence_kind` preserves
/// the exact local lexical evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchRole {
    Definition,
    LocalBinding,
    Import,
    Mutation,
    FieldEmission,
    StyleProperty,
    ClassToken,
    StyleVariable,
    Comment,
    StringLiteral,
    DataAttribute,
    Reference,
    Unknown,
}

impl MatchRole {
    pub fn from_occurrence_kind(kind: OccurrenceKind) -> Self {
        match kind {
            OccurrenceKind::DefinitionLike => MatchRole::LocalBinding,
            OccurrenceKind::ImportLike => MatchRole::Import,
            OccurrenceKind::MutationLike => MatchRole::Mutation,
            OccurrenceKind::FieldEmitLike => MatchRole::FieldEmission,
            OccurrenceKind::CssProperty => MatchRole::StyleProperty,
            OccurrenceKind::ClassToken => MatchRole::ClassToken,
            OccurrenceKind::CustomProperty => MatchRole::StyleVariable,
            OccurrenceKind::Comment => MatchRole::Comment,
            OccurrenceKind::StringLiteral => MatchRole::StringLiteral,
            OccurrenceKind::DataAttribute => MatchRole::DataAttribute,
            OccurrenceKind::Identifier => MatchRole::Reference,
            OccurrenceKind::Unknown => MatchRole::Unknown,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            MatchRole::Definition => "definition",
            MatchRole::LocalBinding => "local_binding",
            MatchRole::Import => "import",
            MatchRole::Mutation => "mutation",
            MatchRole::FieldEmission => "field_emission",
            MatchRole::StyleProperty => "style_property",
            MatchRole::ClassToken => "class_token",
            MatchRole::StyleVariable => "style_variable",
            MatchRole::Comment => "comment",
            MatchRole::StringLiteral => "string_literal",
            MatchRole::DataAttribute => "data_attribute",
            MatchRole::Reference => "reference",
            MatchRole::Unknown => "unknown",
        }
    }
}

/// Confidence for the local role classification, not for the literal match
/// itself. Literal matches are exact; this field says how strong the local role
/// inference is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchConfidence {
    High,
    Medium,
    Low,
}

impl MatchConfidence {
    pub fn from_occurrence_kind(kind: OccurrenceKind) -> Self {
        match kind {
            OccurrenceKind::Unknown => MatchConfidence::Low,
            OccurrenceKind::Identifier => MatchConfidence::Medium,
            _ => MatchConfidence::High,
        }
    }
}

fn match_confidence(kind: OccurrenceKind, role: MatchRole) -> MatchConfidence {
    if matches!(role, MatchRole::Import | MatchRole::LocalBinding)
        || (role == MatchRole::Definition && kind == OccurrenceKind::Identifier)
    {
        MatchConfidence::High
    } else {
        MatchConfidence::from_occurrence_kind(kind)
    }
}

/// Coarse file-scope bucket for agent triage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ScopeClassification {
    Production,
    Test,
    Docs,
    Config,
    Generated,
    Unknown,
}

impl ScopeClassification {
    pub fn as_str(&self) -> &'static str {
        match self {
            ScopeClassification::Production => "production",
            ScopeClassification::Test => "test",
            ScopeClassification::Docs => "docs",
            ScopeClassification::Config => "config",
            ScopeClassification::Generated => "generated",
            ScopeClassification::Unknown => "unknown",
        }
    }
}

/// Aggregated file-scope counts for the current result set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ScopeClassificationCount {
    pub scope_classification: ScopeClassification,
    pub count: usize,
}

/// A suggested next command for turning literal evidence into structural
/// context. Suggestions are hints only; they never substitute for the literal
/// match result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SuggestedNext {
    pub command: String,
    pub reason: String,
}

/// Symbol-table hint surfaced only when literal occurrences are absent.
///
/// These are prefix/substring/fuzzy matches against known symbols, not evidence
/// that the queried identifier exists. Keeping them on a separate field
/// preserves the core literal contract while giving agents an immediate
/// typo/rename lead.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NearMatch {
    pub symbol: String,
    pub file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    pub kind: String,
    pub match_kind: &'static str,
    pub source: &'static str,
}

/// Definition-vs-callsite roll-up over the whole result set.
///
/// Agents asking "is this symbol mostly *defined* here or mostly *used* here?"
/// should not have to walk every occurrence to find out. This compact rollup
/// answers it in one glance, bucketing by [`MatchRole`]:
///
/// * `definitions` — true symbol-definition sites (`MatchRole::Definition`).
/// * `callsites` — every site that *touches* the symbol without being its
///   top-level definition: references, mutations, field emissions, and local
///   bindings. This is the "where is it used / written?" bucket.
/// * `imports` — `use`/`import` binding sites.
/// * `non_code` — comments, string literals, data attributes (evidence that is
///   present in text but is not executable code touching the symbol).
/// * `other` — style/class/variable tokens and honest `unknown` fallbacks.
///
/// Counts are computed over the FULL occurrence set, before any `count_only`
/// slimming or pagination, so the rollup stays truthful even on a shortened
/// page. Additive: the field is `Option`, omitted entirely when there are no
/// hits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RoleSummary {
    /// True symbol-definition sites.
    pub definitions: usize,
    /// Reference / mutation / field-emission / local-binding sites, summed.
    /// Kept as the historical total; `references` / `mutations` /
    /// `field_emissions` / `local_bindings` below are the same count split by
    /// occurrence kind so a kwarg/struct-field-shorthand hit or a local
    /// binding is never mistaken for an actual call site.
    pub callsites: usize,
    /// `MatchRole::Reference` sites — the actual read/call sites.
    #[serde(default)]
    pub references: usize,
    /// `MatchRole::Mutation` sites (`x = …`, `x += …`, …).
    #[serde(default)]
    pub mutations: usize,
    /// `MatchRole::FieldEmission` sites (struct-literal field shorthand) — not
    /// a call, even though the prior undifferentiated bucket counted it as one.
    #[serde(default)]
    pub field_emissions: usize,
    /// `MatchRole::LocalBinding` sites — a local `let` rebinding, not a call.
    #[serde(default)]
    pub local_bindings: usize,
    /// Import / `use` binding sites.
    pub imports: usize,
    /// Comment / string-literal / data-attribute sites (text, not live code).
    pub non_code: usize,
    /// Style / class / variable tokens and honest `unknown` fallbacks.
    pub other: usize,
    /// Files that carry at least one definition-role hit, in first-seen order.
    /// This is the "go look here for the definition" pointer for an agent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub definition_files: Vec<String>,
}

/// Importer/consumer context for one file that carries literal hits.
///
/// Lifts a flat hit list into blast-radius awareness: for each file where the
/// query literally appears, who imports that file (consumers — the impact
/// surface) and what that file imports (its dependencies). Built from the
/// snapshot's canonical import edges, the same source `loct slice`/`impact`
/// read, so the two surfaces never drift. Additive and token-thrifty: emitted
/// only when the snapshot proves at least one edge for the file, and each list
/// is capped (`truncated` marks when it was).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileContext {
    /// File path (as stored in the snapshot, relative to project root).
    pub file: String,
    /// Coarse bucket for this file.
    pub scope_classification: ScopeClassification,
    /// Number of literal occurrences in this file (full set, pre-pagination).
    pub hits: usize,
    /// Files that import this file — its consumers / blast radius. Capped.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub imported_by: Vec<String>,
    /// Files this file imports — its dependencies. Capped.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub imports: Vec<String>,
    /// `true` when `imported_by`/`imports` were truncated for token economy.
    #[serde(default, skip_serializing_if = "is_false")]
    pub truncated: bool,
}

/// Symbol anchor attached to a literal occurrence when the snapshot can prove it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SymbolAnchor {
    pub name: String,
    pub file: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    pub kind: String,
    pub symbol_id: String,
}

/// Proven graph facts about the enclosing symbol / file of one literal hit.
///
/// Built only from snapshot edges and the symbol table — never guessed. When a
/// language has no export/local coverage for the hit, this field is omitted
/// rather than filled with `SemanticGuess` filler.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EnclosingFacts {
    /// Number of snapshot import edges pointing at the hit's FILE (file-level
    /// fan-in). This is a file fact, not a symbol fact: a 4-importer file can
    /// still export a symbol nobody calls — see `symbol_usages` for that.
    pub fan_in: usize,
    /// True when the enclosing symbol is a snapshot export (not merely local).
    pub exported: bool,
    /// Kind of the enclosing symbol when known (`func`, `var`, `class`, …).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol_kind: Option<String>,
    /// Number of occurrences in the CURRENT hit set (this query's scan) that
    /// resolve to the same `resolved_definition.symbol_id` as this occurrence,
    /// excluding the definition site itself. This is the symbol-scoped usage
    /// count `fan_in` is not: a file can have fan-in 4 while the specific
    /// exported symbol has zero callers.
    pub symbol_usages: usize,
    /// Authority of these facts. Edge fan-in is `repo_verified`; export membership
    /// is `loctree_derived` from the analyzer symbol table.
    pub authority: &'static str,
}

/// Distribution shape of a literal hit set — what the role rollup *means*.
///
/// Labels degrade to `unknown` when roles are too sparse or mixed to claim a
/// clean pattern. Authority is `loctree_derived` only when at least one
/// definition role was proven by the symbol table (high-confidence definition);
/// pure lexical patterns stay `semantic_guess`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HitShape {
    /// Compact shape label: `single_writer`, `read_only`, `definition_only`,
    /// `test_only`, `mixed`, `reference_only`, or `unknown`.
    pub label: &'static str,
    pub definitions: usize,
    /// Mutation / field-emission sites.
    pub writers: usize,
    /// Reference / local-binding sites.
    pub readers: usize,
    /// Authority of the shape claim.
    pub authority: &'static str,
    /// One-line agent-facing note when the shape is informative.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Verdict that this query's name resolves to more than one distinct,
/// unconnected definition — i.e. these are different entities that happen to
/// share a name, not one symbol the resolver failed to pin down.
///
/// `None` (the field is omitted from [`OccurrenceResults`]) whenever fewer
/// than two distinct files define the name, or whenever every candidate file
/// is connected to another by a snapshot import edge — that shape reads more
/// like a re-export chain than unrelated namesakes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NamesakesVerdict {
    /// Total number of distinct definition sites sharing this name.
    pub distinct_definitions: usize,
    /// Files that define the name, sorted and deduplicated.
    pub files: Vec<String>,
    /// Fixed, honest framing — never a per-instance guess at *why* they diverged.
    pub note: &'static str,
}

/// 1-based point in a literal occurrence range.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct OccurrencePoint {
    /// 1-based line number.
    pub line: usize,
    /// 1-based column offset. For range ends, this is exclusive.
    pub column: usize,
}

/// 1-based, single-line range for one literal occurrence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct OccurrenceRange {
    /// Inclusive start point.
    pub start: OccurrencePoint,
    /// Exclusive end point.
    pub end: OccurrencePoint,
}

/// A single literal occurrence of the searched identifier.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LiteralOccurrence {
    /// File path (as stored in the snapshot, relative to project root).
    pub file: String,
    /// 1-based line number.
    pub line: usize,
    /// 1-based column (char offset) where the identifier starts.
    pub column: usize,
    /// 1-based single-line range for this exact match. `end.column` is
    /// exclusive, matching editor/LSP selection semantics while preserving the
    /// existing human `line`/`column` fields.
    pub range: OccurrenceRange,
    /// The exact text matched (always equal to the query for identifier search).
    pub matched_text: String,
    /// Compute before clipping context, so long lines rank correctly too.
    #[serde(skip)]
    pub(crate) partial_identifier: bool,
    /// The full source line, trimmed of trailing newline, for human context.
    pub context: String,
    /// Provenance marker. Always `"literal"` — never a fuzzy/semantic guess.
    pub source: &'static str,
    /// Conservative single-line classification of this site. See
    /// [`OccurrenceKind`]. Never a dataflow claim — `unknown` when unproven.
    pub occurrence_kind: OccurrenceKind,
    /// Compact agent-facing role derived conservatively from
    /// [`occurrence_kind`](Self::occurrence_kind).
    pub match_role: MatchRole,
    /// Confidence in `match_role`, not in the literal match itself.
    pub confidence: MatchConfidence,
    /// Coarse bucket for where this match sits in the repository.
    pub scope_classification: ScopeClassification,
    /// Nearest enclosing function/symbol, or file-level fallback when this hit is
    /// outside a symbol body (for example imports at module top level).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enclosing_symbol: Option<SymbolAnchor>,
    /// Definition this occurrence resolves to when the snapshot can prove one.
    /// Local bindings are intentionally not promoted to symbol definitions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_definition: Option<SymbolAnchor>,
    /// Same-named definitions in the repo. This is how literal hits stay
    /// rg-complete while still exposing twin ambiguity explicitly.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub definition_candidates: Vec<SymbolAnchor>,
    /// Snapshot-proven graph facts for the enclosing symbol/file. Omitted when
    /// enrichment did not run or the snapshot has nothing to say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enclosing_facts: Option<EnclosingFacts>,
    /// True when this hit lives in a file normally excluded by `.loctignore`,
    /// surfaced only because the read ran with `--include-ignored`. Set during
    /// snapshot enrichment; `false` on default (clean-universe) reads.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ignored: bool,
    /// Short, snapshot-proven label joined from an existing `FileAnalysis`
    /// record whose line matches this occurrence (a route decorator, a log
    /// call's level, an event emit/listen, a Tauri command invocation) or a
    /// coarse file-level fact (test file, dynamic-import target) when no
    /// line-exact record applies. `None` when enrichment did not run or no
    /// record joined. Additive — never a guess, always read verbatim off the
    /// snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub semantic_label: Option<String>,
}

/// A per-file occurrence count, emitted by the `group_by_file` rollup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileCount {
    /// File path (as stored in the snapshot, relative to project root).
    pub file: String,
    /// Number of literal occurrences in this file.
    pub count: usize,
    /// Coarse bucket for this file.
    pub scope_classification: ScopeClassification,
}

/// Metadata for a deliberately paged occurrence list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OccurrencePage {
    /// Zero-based offset into the full occurrence set.
    pub offset: usize,
    /// Maximum number of occurrences requested for this page.
    pub limit: usize,
    /// Number of occurrences actually returned in this page.
    pub returned: usize,
    /// Whether more occurrences exist after this page.
    pub has_more: bool,
    /// Offset to request for the next page. Omitted on the final page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<usize>,
}

/// Whether one file class participates in the indexed result universe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UniverseInclusion {
    Included,
    Excluded,
    Conditional,
}

/// Accounting for one required universe class.
///
/// `files=None` is deliberate: snapshots currently do not retain Git's
/// tracked-vs-untracked origin. Returning an invented zero would turn an
/// implementation gap into a false completeness claim.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UniverseSlice {
    pub inclusion: UniverseInclusion,
    pub files: Option<usize>,
    pub note: String,
}

/// One explicit boundary outside the indexed universe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UniverseExclusion {
    pub kind: String,
    pub files: Option<usize>,
    pub reason: String,
    /// capped sample of excluded paths (scan-root-relative).
    /// Truncated by construction - when `files` exceeds `sample.len()` the
    /// sample is only the first N paths; `reason` says so.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sample: Vec<String>,
}

impl UniverseExclusion {
    pub fn is_read_failure(&self) -> bool {
        matches!(self.kind.as_str(), "unreadable" | "unreadable_or_non_utf8")
    }
}

/// Machine-readable declaration of the file universe behind a result.
///
/// This is intentionally additive to the legacy `scope` counters. Every
/// required class is always present, even when its count is unknown, so a
/// consumer can distinguish "zero" from "the snapshot cannot prove it".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexedUniverse {
    pub indexed_files: usize,
    pub scanned_files: usize,
    pub scan_complete: bool,
    pub tracked: UniverseSlice,
    pub untracked: UniverseSlice,
    pub ignored: UniverseSlice,
    pub generated: UniverseSlice,
    pub fixtures: UniverseSlice,
    pub exclusions: Vec<UniverseExclusion>,
}

/// count `git ls-files` at `root`, or `None` for a non-git directory or
/// any git failure — never a guessed zero. Kept as a thin, separately callable
/// wrapper around `git` specifically so [`IndexedUniverse::from_analyses`] can
/// inject the count in tests instead of spawning a process.
fn git_tracked_file_count(root: &std::path::Path) -> Option<usize> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .arg("ls-files")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    Some(text.lines().filter(|line| !line.is_empty()).count())
}

impl Default for IndexedUniverse {
    fn default() -> Self {
        Self::from_counts(
            0,
            0,
            crate::analyzer::classify::ArtifactFenceStats::default(),
            0,
        )
    }
}

impl IndexedUniverse {
    fn from_counts(
        indexed_files: usize,
        scanned_files: usize,
        stats: crate::analyzer::classify::ArtifactFenceStats,
        ignored_files: usize,
    ) -> Self {
        Self::from_counts_with_diagnostics(indexed_files, scanned_files, stats, ignored_files, None)
    }

    /// when the gather walk recorded scan diagnostics, the
    /// permanent `outside_snapshot` boundary gets a real count and each
    /// exclusion reason becomes a named exclusion with a capped path sample -
    /// instead of `files: None` for a class the scan actually counted.
    fn from_counts_with_diagnostics(
        indexed_files: usize,
        scanned_files: usize,
        stats: crate::analyzer::classify::ArtifactFenceStats,
        ignored_files: usize,
        scan_diagnostics: Option<&crate::fs_utils::GatherDiagnostics>,
    ) -> Self {
        let unreadable = indexed_files.saturating_sub(scanned_files);
        let mut exclusions = match scan_diagnostics {
            Some(diag) if !diag.is_empty() => {
                let mut exclusions = vec![UniverseExclusion {
                    kind: "outside_snapshot".to_string(),
                    files: Some(diag.total()),
                    reason: "paths excluded during the scan walk; per-reason counts and path samples are listed in sibling exclusions".to_string(),
                    sample: Vec::new(),
                }];
                for bucket in &diag.buckets {
                    let mut reason = bucket.reason.describe().to_string();
                    let sample_len = bucket.sample.len().min(crate::fs_utils::GATHER_SAMPLE_CAP);
                    if bucket.count > sample_len {
                        reason.push_str(&format!(
                            "; sample truncated to first {} of {} paths",
                            sample_len,
                            bucket.count
                        ));
                    }
                    exclusions.push(UniverseExclusion {
                        kind: bucket.reason.as_str().to_string(),
                        files: Some(bucket.count),
                        reason,
                        sample: bucket.sample[..sample_len].to_vec(),
                    });
                }
                exclusions
            }
            _ => vec![UniverseExclusion {
                kind: "outside_snapshot".to_string(),
                files: None,
                reason: "ignored, unsupported, heavy build, or otherwise unindexed paths are outside this result; the snapshot does not retain their count".to_string(),
                sample: Vec::new(),
            }],
        };
        if unreadable > 0 {
            exclusions.push(UniverseExclusion {
                kind: "unreadable_or_non_utf8".to_string(),
                files: Some(unreadable),
                reason: "indexed paths whose bytes could not be scanned as UTF-8 text".to_string(),
                sample: Vec::new(),
            });
        }

        Self {
            indexed_files,
            scanned_files,
            scan_complete: indexed_files == scanned_files,
            tracked: UniverseSlice {
                inclusion: UniverseInclusion::Conditional,
                files: None,
                note: "included when present in the snapshot; tracked origin is not retained"
                    .to_string(),
            },
            untracked: UniverseSlice {
                inclusion: UniverseInclusion::Conditional,
                files: None,
                note: "included when present in the snapshot; untracked origin is not retained"
                    .to_string(),
            },
            ignored: UniverseSlice {
                inclusion: if ignored_files > 0 {
                    UniverseInclusion::Conditional
                } else {
                    UniverseInclusion::Excluded
                },
                files: Some(ignored_files),
                note: if ignored_files > 0 {
                    "ephemeral include-ignored paths present and marked; other ignored paths remain outside the snapshot"
                } else {
                    "excluded by default; use include-ignored to build an ephemeral superset"
                }
                .to_string(),
            },
            generated: UniverseSlice {
                inclusion: UniverseInclusion::Included,
                files: Some(stats.generated),
                note: "indexed generated paths are scanned and flagged, not silently dropped"
                    .to_string(),
            },
            fixtures: UniverseSlice {
                inclusion: UniverseInclusion::Included,
                files: Some(stats.fixtures),
                note: "indexed fixture paths are scanned and flagged, not silently dropped"
                    .to_string(),
            },
            exclusions,
        }
    }

    /// Build accounting from a structural snapshot and an optional file scope.
    pub fn from_snapshot(snapshot: &Snapshot, scope: FileScope<'_>, scanned_files: usize) -> Self {
        let mut stats = crate::analyzer::classify::ArtifactFenceStats::default();
        let mut indexed_files = 0;
        let mut ignored_files = 0;
        for file in snapshot
            .files
            .iter()
            .filter(|file| scope.matches(&file.path))
        {
            indexed_files += 1;
            if file.ignored {
                ignored_files += 1;
            }
            let class = crate::analyzer::classify::artifact_class(&file.path, None);
            if file.is_generated && class == crate::analyzer::classify::ArtifactClass::Product {
                stats.record(crate::analyzer::classify::ArtifactClass::Generated);
            } else {
                stats.record(class);
            }
        }
        let mut universe = Self::from_counts_with_diagnostics(
            indexed_files,
            scanned_files.min(indexed_files),
            stats,
            ignored_files,
            snapshot.scan_diagnostics.as_ref(),
        );
        if scope.file.is_some() {
            universe.exclusions.retain_mut(|entry| {
                if entry.kind != "nested_repo" {
                    return true;
                }
                entry.sample.retain(|path| scope.matches(path));
                entry.files = Some(entry.sample.len());
                !entry.sample.is_empty()
            });
        }
        universe
    }

    /// Build accounting for analyzer-backed discovery results.
    ///
    /// Discovery operates on the acquired snapshot's `FileAnalysis` rows, so
    /// every row is both indexed and scanned. Git tracked/untracked origin is
    /// still intentionally unknown; [`Self::from_counts`] preserves that
    /// distinction instead of inventing zeros.
    pub fn from_analyses(analyses: &[FileAnalysis], root: Option<&std::path::Path>) -> Self {
        // The tracked-file denominator must come from the SELECTED project's
        // root, never the process cwd: an MCP server or a `--root` CLI call
        // runs with a foreign cwd, and counting that repo's files poisons the
        // coverage ratio. No root, no denominator — `None` keeps
        // the honest "unknown" instead of a confidently wrong number.
        let tracked = root.and_then(git_tracked_file_count);
        Self::from_analyses_with_tracked(analyses, tracked)
    }

    /// testable core of [`Self::from_analyses`].
    ///
    /// `indexed_files`/`scanned_files` were both `analyses.len()`, making the
    /// coverage ratio tautologically 100% and hiding any dot-dir or otherwise
    /// silently-excluded file from the accounting entirely. `tracked` (when
    /// known) makes that gap visible: when it exceeds the scanned count, the
    /// accounting stops claiming full coverage instead of asserting it by
    /// construction.
    ///
    /// `tracked` is an injected parameter rather than a `git` call made here
    /// so this can be unit tested without spawning a process — see
    /// [`Self::from_analyses`] for the real (git-backed) caller.
    pub(crate) fn from_analyses_with_tracked(
        analyses: &[FileAnalysis],
        tracked: Option<usize>,
    ) -> Self {
        let mut stats = crate::analyzer::classify::ArtifactFenceStats::default();
        let mut ignored_files = 0;
        for file in analyses {
            if file.ignored {
                ignored_files += 1;
            }
            let class = crate::analyzer::classify::artifact_class(&file.path, None);
            if file.is_generated && class == crate::analyzer::classify::ArtifactClass::Product {
                stats.record(crate::analyzer::classify::ArtifactClass::Generated);
            } else {
                stats.record(class);
            }
        }
        let mut universe = Self::from_counts(analyses.len(), analyses.len(), stats, ignored_files);
        if let Some(tracked_count) = tracked {
            let scanned = analyses.len();
            universe.tracked = UniverseSlice {
                inclusion: UniverseInclusion::Included,
                files: Some(tracked_count),
                note: "git ls-files count at the scan root".to_string(),
            };
            if tracked_count > scanned {
                // Honest gap: git tracks more files than were scanned/indexed.
                // `scan_complete` must stop claiming full coverage, and the
                // shortfall must be a named, counted exclusion — not a
                // silently dropped delta.
                universe.scan_complete = false;
                universe.exclusions.push(UniverseExclusion {
                    kind: "tracked_not_scanned".to_string(),
                    files: Some(tracked_count - scanned),
                    reason: format!(
                        "git tracks {tracked_count} files at the scan root but only {scanned} were scanned/indexed"
                    ),
                    sample: Vec::new(),
                });
            }
        }
        universe
    }

    /// Overlay untracked accounting without pretending those files are indexed.
    ///
    /// `scan_complete` stays an indexed-universe claim: extra untracked scans
    /// increase `scanned_files` but do not flip completeness false.
    ///
    /// `sample` names the untracked paths (capped by the
    /// caller) instead of throwing the already-enumerated list away.
    pub fn declare_untracked(
        &mut self,
        count: usize,
        included: bool,
        scanned: usize,
        sample: Vec<String>,
    ) {
        self.untracked = UniverseSlice {
            inclusion: if included {
                UniverseInclusion::Included
            } else if count == 0 {
                UniverseInclusion::Excluded
            } else {
                UniverseInclusion::Conditional
            },
            files: Some(count),
            note: if included {
                "scanned in-memory via --include-untracked; snapshot was not mutated".to_string()
            } else if count == 0 {
                "no untracked source files outside the snapshot".to_string()
            } else {
                "present on disk but not scanned; pass --include-untracked".to_string()
            },
        };
        // Do not fold untracked scans into `scanned_files`: that field (and
        // `scan_complete`) is an indexed-universe claim. Overlay hits live in
        // `untracked` so coverage still distinguishes the two.
        let _ = scanned;
        if !included
            && count > 0
            && !self
                .exclusions
                .iter()
                .any(|entry| entry.kind == "untracked")
        {
            let reason = if sample.is_empty() || sample.len() >= count {
                "untracked source files exist; pass --include-untracked to scan them without a full rescan".to_string()
            } else {
                format!(
                    "untracked source files exist; pass --include-untracked to scan them without a full rescan; sample truncated to first {} of {} paths",
                    sample.len(),
                    count
                )
            };
            self.exclusions.push(UniverseExclusion {
                kind: "untracked".to_string(),
                files: Some(count),
                reason,
                sample,
            });
        }
    }

    /// Compact human line mirroring the JSON contract without hiding unknowns.
    pub fn summary_line(&self) -> String {
        format!(
            "universe: indexed={}, scanned={}, tracked={}, untracked={}, ignored={}, generated={}, fixtures={}, exclusions={}{}",
            self.indexed_files,
            self.scanned_files,
            Self::optional_count(self.tracked.files),
            Self::optional_count(self.untracked.files),
            self.ignored.files.unwrap_or(0),
            self.generated.files.unwrap_or(0),
            self.fixtures.files.unwrap_or(0),
            self.exclusions.len(),
            if self.scan_complete {
                ""
            } else {
                "; coverage incomplete"
            }
        )
    }

    pub fn searched_complete(&self) -> bool {
        self.scanned_files > 0 && self.scan_complete
    }

    /// Describe the concrete text coverage gaps without repeating aggregate
    /// categories. The snapshot can omit files beyond the named examples.
    pub fn text_coverage_notes(&self) -> Vec<String> {
        let details = |failed: bool| {
            self.exclusions
                .iter()
                .filter(|entry| entry.is_read_failure() == failed)
                .filter_map(|entry| {
                    let count = entry.files.filter(|&count| count > 0)?;
                    let label = match entry.kind.as_str() {
                        "outside_snapshot" | "tracked_not_scanned" => return None,
                        "nested_repo" => {
                            let noun = if count == 1 {
                                "repository"
                            } else {
                                "repositories"
                            };
                            let paths = entry
                                .sample
                                .iter()
                                .take(3)
                                .map(|name| sanitize_context(name))
                                .collect::<Vec<_>>()
                                .join(", ");
                            return Some(if paths.is_empty() {
                                format!("{count} nested {noun}")
                            } else {
                                format!("{count} nested {noun} ({paths})")
                            });
                        }
                        "private" => "private",
                        "gitignore" | "gitignored" | "ignore_rule" => "ignored",
                        "binary" => "binary",
                        "unreadable" | "unreadable_or_non_utf8" => "",
                        "excluded" => "excluded by scan rules",
                        "too_large" => "over 2 MiB",
                        "non_regular" => "non-regular",
                        "untracked" => "untracked",
                        "not_indexed" => "unindexed",
                        _ => return None,
                    };
                    let noun = if count == 1 { "file" } else { "files" };
                    let mut part = if label.is_empty() {
                        format!("{count} {noun}")
                    } else {
                        format!("{count} {label} {noun}")
                    };
                    if !entry.sample.is_empty() {
                        let names = entry
                            .sample
                            .iter()
                            .map(|name| sanitize_context(name))
                            .collect::<Vec<_>>()
                            .join(", ");
                        part.push_str(&format!(" ({names})"));
                    }
                    Some(part)
                })
                .collect::<Vec<_>>()
                .join("; ")
        };
        let mut notes = Vec::new();
        let failures = details(true);
        if !failures.is_empty() {
            notes.push(format!("Could not read: {failures}"));
        }
        let omissions = details(false);
        if !omissions.is_empty() {
            notes.push(format!("Not searched on purpose: {omissions}"));
        }
        notes
    }

    fn optional_count(files: Option<usize>) -> String {
        files
            .map(|n| n.to_string())
            .unwrap_or_else(|| "unknown".to_string())
    }

    /// True when any exclusion boundary is declared (including the permanent
    /// `outside_snapshot` gap for unindexed/ignored/unsupported paths).
    ///
    /// Absolute whole-repo "not found" claims are unsafe when this is true:
    /// absence is only proven for the scanned/indexed universe.
    pub fn has_exclusion_boundary(&self) -> bool {
        !self.exclusions.is_empty()
    }

    /// Human-readable exclusion list: `outside_snapshot, unreadable_or_non_utf8(1)`.
    /// exclusions carrying a path sample are marked with a
    /// concise `e.g. <first path>` mention - never the full list.
    pub fn exclusion_kinds_summary(&self) -> String {
        self.exclusions
            .iter()
            .map(|entry| {
                let base = match entry.files {
                    Some(n) => format!("{}({})", entry.kind, n),
                    None => entry.kind.clone(),
                };
                match entry.sample.first() {
                    Some(first) => format!("{base}, e.g. {first}"),
                    None => base,
                }
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// one concise human mention of named exclusion samples
    /// (up to 3 paths across all exclusions, `+N more` beyond), for the
    /// coverage line. `None` when no exclusion carries a sample.
    pub fn exclusion_sample_note(&self) -> Option<String> {
        let mut parts: Vec<String> = Vec::new();
        let mut extra = 0usize;
        for entry in &self.exclusions {
            for path in &entry.sample {
                if parts.len() < 3 {
                    parts.push(format!("{} ({})", path, entry.kind));
                } else {
                    extra += 1;
                }
            }
        }
        if parts.is_empty() {
            return None;
        }
        let mut note = format!("excluded sample: {}", parts.join(", "));
        if extra > 0 {
            note.push_str(&format!(", +{extra} more"));
        }
        Some(note)
    }

    /// Compact caveat appended to zero-hit human output when exclusions exist.
    ///
    /// Returns `None` only when there is no exclusion boundary (absolute
    /// absence could still be claimed for the scanned surface).
    pub fn absence_exclusion_caveat(&self) -> Option<String> {
        if !self.has_exclusion_boundary() {
            return None;
        }
        let kinds = self.exclusion_kinds_summary();
        let n = self.exclusions.len();
        Some(format!(
            "absence trustworthy for scanned universe; {n} exclusion boundary(ies): {kinds} — unindexed/ignored/unsupported paths may still match"
        ))
    }
}

/// Aggregated literal-occurrence result for one identifier query.
///
/// New fields (`total`, `by_file`, `slim`, `page`) are **additive** and
/// serialized conservatively: `by_file`, `slim`, and `page` only appear when the
/// caller opts in, so existing consumers (context-atlas, suppressions, other
/// agents) see the same shape they always have. `total` is the occurrence count
/// *before* any slim suppression or page slicing — reliable even when
/// `occurrences` is intentionally shortened.
/// Detailed scope statistics.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LiteralScopeStats {
    pub files_in_universe: usize,
    pub files_scanned: usize,
    pub vendored: usize,
    pub fixtures: usize,
    pub generated: usize,
    pub templates: usize,
}

/// Resolution receipt for an explicitly requested file scope.
///
/// A selector is authoritative when it resolves to exactly one indexed snapshot
/// path, **or** to one or more snapshot paths under a directory / path prefix.
/// `indexed` remains separate from `resolved` so an ambiguous basename reports
/// that indexed candidates exist without silently searching all of them or
/// laundering the ambiguity into a polished zero.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileScopeResolution {
    pub requested: String,
    pub normalized: String,
    pub resolved: bool,
    pub indexed: bool,
    pub status: &'static str,
    pub matched_paths: Vec<String>,
}

impl FileScopeResolution {
    /// Only a resolved individual file can prove absence within its selector.
    /// A directory can also contain paths that the scan excluded.
    pub fn is_single_file(&self) -> bool {
        self.resolved
            && matches!(self.matched_paths.as_slice(), [path]
                if !path.strip_prefix(self.normalized.as_str()).is_some_and(|suffix| suffix.starts_with('/')))
    }

    /// Resolve a CLI/MCP selector against the canonical paths stored in the
    /// snapshot. Directories and path prefixes expand to every indexed file
    /// under them. Full relative paths and unique suffixes win for a single
    /// file; a unique extensionless basename (for example
    /// `adapter_brute_force`) is accepted as the final compatibility form.
    /// Unresolved and ambiguous basename selectors stay fail-loud.
    pub fn resolve<'a, I>(requested: &str, snapshot_paths: I) -> Self
    where
        I: IntoIterator<Item = &'a str>,
    {
        let normalized = normalize_scope_path(requested);
        let paths = snapshot_paths
            .into_iter()
            .map(normalize_scope_path)
            .collect::<Vec<_>>();

        let mut prefix_paths = paths
            .iter()
            .filter(|path| scope_selects_as_prefix(&normalized, path))
            .cloned()
            .collect::<Vec<_>>();
        prefix_paths.sort();
        prefix_paths.dedup();

        let mut matched_paths = if !prefix_paths.is_empty() {
            prefix_paths
        } else {
            let mut exact_or_suffix = paths
                .iter()
                .filter(|path| {
                    **path == normalized
                        || path.ends_with(&format!("/{normalized}"))
                        || normalized.ends_with(&format!("/{path}"))
                })
                .cloned()
                .collect::<Vec<_>>();

            if exact_or_suffix.is_empty()
                && !normalized.is_empty()
                && !normalized.contains('/')
                && !normalized.contains('.')
            {
                exact_or_suffix = paths
                    .iter()
                    .filter(|path| {
                        path.rsplit('/').next().is_some_and(|filename| {
                            filename.rsplit_once('.').map_or(filename, |(stem, _)| stem)
                                == normalized
                        })
                    })
                    .cloned()
                    .collect();
            }
            exact_or_suffix
        };

        matched_paths.sort();
        matched_paths.dedup();
        let prefix_family = !matched_paths.is_empty()
            && matched_paths
                .iter()
                .all(|path| scope_selects_as_prefix(&normalized, path));
        let (resolved, status) = match matched_paths.len() {
            0 => (false, "unresolved"),
            1 => (true, "resolved"),
            _ if prefix_family => (true, "resolved"),
            _ => (false, "ambiguous"),
        };

        Self {
            requested: requested.to_string(),
            normalized,
            resolved,
            indexed: !matched_paths.is_empty(),
            status,
            matched_paths,
        }
    }

    /// Convert a resolution receipt into the scanner's path scope.
    ///
    /// A resolved directory/prefix uses the selector itself so
    /// [`path_matches_scope`] keeps every expanded snapshot file. Unresolved
    /// or ambiguous selectors intentionally match no path.
    pub fn scan_scope(&self) -> FileScope<'_> {
        let file = if !self.resolved {
            Some("")
        } else if self.matched_paths.len() > 1 {
            Some(self.normalized.as_str())
        } else {
            self.matched_paths.first().map(String::as_str)
        };
        FileScope { file }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct OccurrenceResults {
    /// The identifier that was searched for.
    pub query: String,
    /// Coarse shape of the query string (`identifier`, `phrase`, `symbolic`,
    /// or `empty`).
    pub query_kind: QueryKind,
    /// Exact literal matching strategy used for this query.
    pub match_mode: MatchMode,
    /// Every literal occurrence found, in (file, line, column) order.
    ///
    /// Emptied (but the file/total counters preserved) when `slim`/`count_only`
    /// is requested, so an agent can ask "how many / where" without paying the
    /// token cost of the full list.
    pub occurrences: Vec<LiteralOccurrence>,
    /// Number of distinct files containing at least one occurrence.
    pub files_matched: usize,
    /// Total number of occurrences found, independent of `slim` truncation.
    pub total: usize,
    /// Number of occurrence rows actually emitted after shaping.
    pub emitted: usize,
    /// Zero-based offset applied to the emitted list.
    pub offset: usize,
    /// True whenever `emitted < total` (pagination or slim/count-only output).
    pub truncated: bool,
    /// Per-file occurrence rollup. `Some` only when `group_by_file` is requested.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub by_file: Option<Vec<FileCount>>,
    /// `true` when the full `occurrences` list was intentionally suppressed for
    /// token economy (`count_only`/`slim`). Distinguishes "empty because slim"
    /// from "empty because not found".
    #[serde(skip_serializing_if = "is_false")]
    pub slim: bool,
    /// Page metadata. `Some` only when the caller requested `limit`/`offset`
    /// pagination for the occurrence list.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page: Option<OccurrencePage>,
    /// Unique matching file paths, one entry per file (`--paths-only`, the
    /// grep `-l` shape). `Some` only when paths-only shaping ran; then the
    /// occurrence list is suppressed (`slim`) while `total`/`files_matched`
    /// and the coverage accounting stay intact. Additive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files: Option<Vec<String>>,
    /// Page metadata over `files` (not occurrences) when `--paths-only` ran
    /// with `limit`/`offset`. Additive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files_page: Option<OccurrencePage>,
    /// Provenance marker for the whole result set. Always `"literal"`.
    pub source: &'static str,
    /// Coverage line: "scanned 723 of 767 indexed files; artifact-flagged: generated(28), …"
    #[serde(default)]
    pub coverage_line: String,
    /// Detailed scope statistics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<LiteralScopeStats>,
    /// Number of occurrences skipped in generated / minified artifact files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generated_skipped: Option<usize>,
    /// Hits removed by the opt-in test filter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tests_skipped: Option<usize>,
    /// Required universe declaration. Unlike legacy `scope`, this names
    /// tracked/untracked/ignored policy and every known exclusion boundary.
    pub universe: IndexedUniverse,
    /// Explicit receipt for `--file`, omitted for repository-wide queries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_scope: Option<FileScopeResolution>,
    /// Counts by coarse file-scope bucket for the result set.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scope_classifications: Vec<ScopeClassificationCount>,
    /// Next structural commands an agent can run after reading this literal
    /// result. These remain suggestions, not evidence.
    pub suggested_next: Vec<SuggestedNext>,
    /// Prefix/substring symbol-table hints when the literal result set is empty.
    /// These are never primary matches and are omitted when exact occurrences
    /// exist or no nearby symbol names are known.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub near_matches: Vec<NearMatch>,
    /// Definition-vs-callsite roll-up for the whole result set. `Some` whenever
    /// there is at least one hit; omitted on a not-found result. Additive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role_summary: Option<RoleSummary>,
    /// Per-file importer/consumer context for files carrying hits. Populated by
    /// [`enrich_with_snapshot`] from the snapshot's import edges; empty when no
    /// snapshot enrichment ran or no edges were proven. Additive.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub file_context: Vec<FileContext>,
    /// Distribution shape of the hit set (single-writer, read-only, …).
    /// Populated whenever there is at least one hit. Additive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hit_shape: Option<HitShape>,
    /// Set when this query's name resolves to more than one distinct,
    /// unconnected definition — separate entities sharing a name, not one
    /// ambiguous symbol. Populated by [`enrich_with_snapshot`]; `None` when no
    /// snapshot enrichment ran or the candidates do not qualify. Additive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namesakes: Option<NamesakesVerdict>,
}

/// Expand agent multi-pattern forms into individual exact-literal patterns.
///
/// Forms accepted:
/// - multiple strings → each is one pattern
/// - a single string with unescaped `|` and two or more non-empty segments →
///   split into OR of exact literals (per-term). A metacharacter in a term
///   (`.` in `foo.bar`, `(` in `init(`) is that term's exact text, not a
///   veto of the split. Real regex OR is `--regex`.
///
///
/// Escaped `\|` keeps the pipe inside a segment.
pub fn expand_literal_patterns(raw_queries: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for raw in raw_queries {
        let q = raw.trim();
        if q.is_empty() {
            continue;
        }
        if q.contains('|') && looks_like_multi_literal_or(q) {
            for part in split_unescaped_pipes(q) {
                let p = part.trim();
                if !p.is_empty() {
                    push_unique_pattern(&mut out, p);
                }
            }
        } else {
            push_unique_pattern(&mut out, q);
        }
    }
    out
}

/// Grep-muscle-memory trap: `loct find --literal needle .` treats `.` as a
/// second exact-literal pattern (every period in the tree) instead of cwd.
///
/// A single-query `'.'` stays legal (the caller asked to search for a dot).
/// Two-or-more positionals with a bare `.` is the path-as-pattern override.
pub fn positional_dot_query_error(raw_queries: &[String]) -> Option<&'static str> {
    if raw_queries.len() >= 2 && raw_queries.iter().any(|q| q == ".") {
        Some(
            "positional '.' looks like a scan root (grep-style), not a literal query. \
             Omit it, or pass `--root .`. To search for a literal dot, use a single quoted query.",
        )
    } else {
        None
    }
}

fn looks_like_multi_literal_or(q: &str) -> bool {
    split_unescaped_pipes(q)
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .count()
        >= 2
}

/// Split on `|` that is not preceded by an odd number of backslashes.
fn split_unescaped_pipes(q: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut chars = q.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if chars.peek() == Some(&'|') {
                chars.next();
                cur.push('|');
            } else {
                cur.push('\\');
            }
            continue;
        }
        if c == '|' {
            parts.push(std::mem::take(&mut cur));
            continue;
        }
        cur.push(c);
    }
    parts.push(cur);
    parts
}

fn push_unique_pattern(out: &mut Vec<String>, pattern: &str) {
    if !out.iter().any(|p| p == pattern) {
        out.push(pattern.to_string());
    }
}

/// Merge multiple single-pattern literal scans into one result set.
///
/// Occurrences are unioned and sorted by (file, line, column, matched_text).
/// Exact duplicates (same location + same matched text) are collapsed.
/// Callers should still run `apply_report` for paging/slim after merge.
pub fn merge_occurrence_results(
    display_query: &str,
    parts: Vec<OccurrenceResults>,
) -> OccurrenceResults {
    if parts.is_empty() {
        return scan_files_with(
            std::iter::empty::<(&str, &str)>(),
            display_query,
            ScanOptions::default(),
        );
    }
    if parts.len() == 1 {
        let mut only = parts.into_iter().next().expect("len checked");
        only.query = display_query.to_string();
        return only;
    }

    let mut occurrences = Vec::new();
    let mut coverage_line = String::new();
    let mut universe = parts[0].universe.clone();
    let mut scope = parts[0].scope.clone();
    let mut near_matches = Vec::new();
    let mut file_scope = parts[0].file_scope.clone();
    let mut generated_skipped: Option<usize> = None;

    for part in parts {
        if coverage_line.is_empty() && !part.coverage_line.is_empty() {
            coverage_line = part.coverage_line.clone();
        }
        if let Some(n) = part.generated_skipped {
            *generated_skipped.get_or_insert(0) += n;
        }
        // Prefer the richest universe declaration.
        if part.universe.indexed_files >= universe.indexed_files {
            universe = part.universe.clone();
        }
        if scope.is_none() {
            scope = part.scope.clone();
        }
        if file_scope.is_none() {
            file_scope = part.file_scope.clone();
        }
        occurrences.extend(part.occurrences);
        near_matches.extend(part.near_matches);
    }

    occurrences.sort_by(|a, b| {
        a.file
            .cmp(&b.file)
            .then(a.line.cmp(&b.line))
            .then(a.column.cmp(&b.column))
            .then(a.matched_text.cmp(&b.matched_text))
    });
    occurrences.dedup_by(|a, b| {
        a.file == b.file
            && a.line == b.line
            && a.column == b.column
            && a.matched_text == b.matched_text
    });

    let files_matched = {
        let mut seen = std::collections::BTreeSet::new();
        for occ in &occurrences {
            seen.insert(occ.file.clone());
        }
        seen.len()
    };
    let total = occurrences.len();

    // Drop near-matches when we have real hits (same contract as single scan).
    if total > 0 {
        near_matches.clear();
    } else {
        near_matches.sort_by(|a, b| a.symbol.cmp(&b.symbol).then(a.file.cmp(&b.file)));
        near_matches.dedup_by(|a, b| a.symbol == b.symbol && a.file == b.file);
    }

    let scope_classifications = scope_classification_counts(&occurrences);
    let suggested_next = suggested_next(display_query, &occurrences);
    let role = role_summary(&occurrences);
    let shape = hit_shape(&occurrences);

    let mut res = OccurrenceResults {
        query: display_query.to_string(),
        query_kind: query_kind(display_query),
        match_mode: MatchMode::MultiLiteral,
        occurrences,
        files_matched,
        total,
        emitted: total,
        offset: 0,
        truncated: false,
        by_file: None,
        slim: false,
        page: None,
        files: None,
        files_page: None,
        source: "literal",
        coverage_line,
        scope,
        generated_skipped,
        tests_skipped: None,
        universe,
        file_scope,
        scope_classifications,
        suggested_next,
        near_matches,
        role_summary: role,
        file_context: Vec::new(),
        hit_shape: shape,
        namesakes: None,
    };
    if res.generated_skipped.is_some() {
        res.refresh_coverage_line();
    }
    res
}

/// Scan one or more exact-literal patterns and merge into a single result set.
///
/// Shared by CLI, MCP, and LSP so multi-pattern OR (`A|B` / multi-arg) never
/// forks a second scanner. Single-pattern calls stay identical to
/// [`scan_files_with_scope`].
pub fn scan_files_multi_literal(
    files: &[(&str, &str)],
    patterns: &[String],
    opts: ScanOptions,
    scope: FileScope<'_>,
) -> OccurrenceResults {
    if patterns.is_empty() {
        return scan_files_with_scope(files.iter().copied(), "", opts, scope);
    }
    if patterns.len() == 1 {
        return scan_files_with_scope(files.iter().copied(), patterns[0].as_str(), opts, scope);
    }
    let parts: Vec<OccurrenceResults> = patterns
        .iter()
        .map(|pattern| scan_files_with_scope(files.iter().copied(), pattern.as_str(), opts, scope))
        .collect();
    merge_occurrence_results(&patterns.join("|"), parts)
}

/// Expand a raw agent query (pipe OR and/or multi-arg) then scan with
/// [`scan_files_multi_literal`].
pub fn scan_files_for_literal_query(
    files: &[(&str, &str)],
    raw_query: &str,
    opts: ScanOptions,
    scope: FileScope<'_>,
) -> OccurrenceResults {
    let patterns = expand_literal_patterns(&[raw_query.to_string()]);
    if patterns.is_empty() {
        return scan_files_with_scope(files.iter().copied(), raw_query.trim(), opts, scope);
    }
    scan_files_multi_literal(files, &patterns, opts, scope)
}

impl OccurrenceResults {
    /// Exclude test hits before pagination or memory lookup. Coverage still
    /// reports the bytes scanned, while every hit rollup uses the kept set.
    pub fn exclude_test_hits(&mut self, snapshot: &Snapshot) {
        let test_files: std::collections::HashSet<_> = snapshot
            .files
            .iter()
            .filter(|file| is_search_test_file(file))
            .map(|file| file.path.as_str())
            .collect();
        let before = self.occurrences.len();
        self.occurrences.retain(|hit| {
            hit.scope_classification != ScopeClassification::Test
                && !test_files.contains(hit.file.as_str())
        });
        self.total = self.occurrences.len();
        self.emitted = self.total;
        self.tests_skipped = Some(before - self.total);
        let mut files = std::collections::HashMap::new();
        for hit in &self.occurrences {
            *files.entry(hit.file.as_str()).or_insert(0) += 1;
        }
        self.files_matched = files.len();
        self.file_context.retain_mut(|context| {
            let Some(&hits) = files.get(context.file.as_str()) else {
                return false;
            };
            context.hits = hits;
            context
                .imports
                .retain(|path| !test_files.contains(path.as_str()));
            context
                .imported_by
                .retain(|path| !test_files.contains(path.as_str()));
            true
        });
        self.scope_classifications = scope_classification_counts(&self.occurrences);
        self.role_summary = role_summary(&self.occurrences);
        self.hit_shape = hit_shape(&self.occurrences);
        self.suggested_next = suggested_next(&self.query, &self.occurrences);
        self.near_matches
            .retain(|hit| !test_files.contains(hit.file.as_str()));
        self.refresh_coverage_line();
    }

    /// Rebuild hit counters after a caller retains `occurrences`.
    pub fn sync_hit_rollups(&mut self) {
        let mut files = std::collections::HashMap::<&str, usize>::new();
        for hit in &self.occurrences {
            *files.entry(hit.file.as_str()).or_insert(0) += 1;
        }
        self.files_matched = files.len();
        self.total = self.occurrences.len();
        self.emitted = self.total;
        self.truncated = false;
        self.file_context.retain_mut(|context| {
            let Some(&hits) = files.get(context.file.as_str()) else {
                return false;
            };
            context.hits = hits;
            true
        });
        self.scope_classifications = scope_classification_counts(&self.occurrences);
        self.role_summary = role_summary(&self.occurrences);
        self.hit_shape = hit_shape(&self.occurrences);
        self.suggested_next = suggested_next(&self.query, &self.occurrences);
    }

    /// Replace iterator-local accounting with the owning snapshot universe.
    /// Call after reading snapshot files so unreadable/non-UTF8 paths become an
    /// explicit exclusion instead of disappearing from the denominator.
    pub fn declare_snapshot_universe(&mut self, snapshot: &Snapshot, scope: FileScope<'_>) {
        let scanned_files = self.scope.as_ref().map_or(0, |stats| stats.files_scanned);
        self.universe = IndexedUniverse::from_snapshot(snapshot, scope, scanned_files);
        self.refresh_coverage_line();
    }

    /// Receipt for a zero in a completed text search.
    pub fn text_zero_summary(&self) -> String {
        let scanned = self.universe.scanned_files;
        let indexed = self.universe.indexed_files;
        let noun = if indexed == 1 { "file" } else { "files" };
        let scope = if scanned == indexed {
            "scanned"
        } else {
            "indexed"
        };
        let mut summary = format!("No matches in {scanned} of {indexed} {scope} {noun}.");
        let notes = self.universe.text_coverage_notes();
        if !notes.is_empty() {
            summary.push(' ');
            summary.push_str(&notes.join(". "));
            summary.push('.');
        }
        summary
    }

    /// Overlay untracked accounting after [`Self::declare_snapshot_universe`].
    ///
    /// Rebuilds the coverage line so `untracked=N` is visible without flipping
    /// indexed `scan_complete`. `sample` names the untracked
    /// paths (capped by the caller) instead of discarding the list.
    pub fn declare_untracked_overlay(
        &mut self,
        count: usize,
        included: bool,
        scanned: usize,
        sample: Vec<String>,
    ) {
        self.universe
            .declare_untracked(count, included, scanned, sample);
        self.refresh_coverage_line();
        if !included && count > 0 && self.total == 0 {
            let hint = SuggestedNext {
                command: "loct find --literal <query> --include-untracked".to_string(),
                reason: "untracked source files exist outside the snapshot; scan them in-memory without a full rescan".to_string(),
            };
            if !self
                .suggested_next
                .iter()
                .any(|next| next.command.contains("--include-untracked"))
            {
                self.suggested_next.insert(0, hint);
            }
        }
    }

    pub fn refresh_coverage_line(&mut self) {
        let mut skipped_part = self
            .generated_skipped
            .map(|n| format!("; generated_skipped: {n}"))
            .unwrap_or_default();
        if let Some(n) = self.tests_skipped {
            skipped_part.push_str(&format!("; tests_skipped: {n}"));
        }
        if let Some(stats) = &mut self.scope {
            stats.files_in_universe = self.universe.indexed_files;
            stats.files_scanned = self.universe.scanned_files;
            stats.fixtures = self.universe.fixtures.files.unwrap_or(0);
            stats.generated = self.universe.generated.files.unwrap_or(0);
            let artifacts = crate::analyzer::classify::ArtifactFenceStats {
                vendored: stats.vendored,
                fixtures: stats.fixtures,
                generated: stats.generated,
                templates: stats.templates,
            };
            let sample_note = self.universe.exclusion_sample_note();
            self.coverage_line = format!(
                "{}{}; {}",
                coverage_line_for_with_note(
                    stats.files_scanned,
                    stats.files_in_universe,
                    &artifacts,
                    sample_note.as_deref(),
                ),
                skipped_part,
                self.universe.summary_line()
            );
        } else {
            self.coverage_line = format!("{}{}", self.universe.summary_line(), skipped_part);
        }
    }
}

/// Determine whether a file path or content represents a generated or minified artifact.
pub fn is_generated_or_minified_file(path: &str, content: Option<&str>) -> bool {
    if scope_classification(path, content) == ScopeClassification::Generated {
        return true;
    }
    let class = crate::analyzer::classify::artifact_class(path, content);
    matches!(
        class,
        crate::analyzer::classify::ArtifactClass::Generated
            | crate::analyzer::classify::ArtifactClass::Vendored
    )
}

#[inline]
fn is_false(b: &bool) -> bool {
    !*b
}

/// Identifier-boundary control for the literal scan.
///
/// Default (`whole_token = false`) preserves the historical behavior exactly:
/// `[A-Za-z0-9_]` are identifier-internal, so `backdrop` still matches inside
/// the hyphenated CSS token `--sample-z-overlay-backdrop`. Opt-in
/// `whole_token = true` additionally treats `-` as token-internal, so the same
/// query no longer lights up `overlay-backdrop` / `--sample-z-overlay-backdrop`
/// — the z-index noise the literal layer used to drag in.
#[derive(Debug, Clone, Copy, Default)]
pub struct ScanOptions {
    /// Treat `-` as part of the token (tighter boundary). Opt-in, no default
    /// regression.
    pub whole_token: bool,
    /// Exclude generated and minified artifact files from results. Opt-in.
    pub no_generated: bool,
}

/// Output-shaping controls applied *after* scanning, shared by every surface so
/// CLI and MCP stay byte-for-byte at parity.
#[derive(Debug, Clone, Copy, Default)]
pub struct ReportOptions {
    /// Attach a per-file occurrence rollup (`by_file`).
    pub group_by_file: bool,
    /// Suppress the full `occurrences` list, keeping only counters (`slim`).
    pub count_only: bool,
    /// Zero-based occurrence offset for paged output.
    pub offset: usize,
    /// Maximum number of occurrences to return in the current page.
    pub limit: Option<usize>,
}

/// Optional exact file/path scope for literal scans.
///
/// This is deliberately path-only, not a search system. It lets `find --literal
/// --file`, LSP/MCP `file=...`, and tests feed the same already-selected file
/// set into the exact occurrence scanner.
#[derive(Debug, Clone, Copy, Default)]
pub struct FileScope<'a> {
    /// Relative path/prefix to keep, e.g. `src/app.css` or `src/cli`. Leading
    /// `./` and platform separators are normalized. A file matches when it is
    /// exactly this path, ends with `/<scope>`, or lives under that directory
    /// path prefix.
    pub file: Option<&'a str>,
}

impl FileScope<'_> {
    pub fn matches(&self, path: &str) -> bool {
        let Some(file) = self.file else {
            return true;
        };
        path_matches_scope(path, file)
    }
}

/// Rust/C-family identifier character test: `[A-Za-z0-9_]`.
///
/// We treat `_` and ASCII alphanumerics as identifier-internal. Anything else
/// (operators, whitespace, punctuation, `.`, `:`) is a boundary. This is what
/// makes the match a *token* match rather than a naive substring: searching
/// `id` must not light up `utterance_id`, `valid`, or `id_map`.
#[inline]
fn is_ident_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// Boundary test under a given [`ScanOptions`]. With `whole_token`, `-` also
/// counts as token-internal, so a query like `backdrop` no longer matches
/// inside `overlay-backdrop` / `--sample-z-overlay-backdrop`.
#[inline]
fn is_boundary_char(c: char, whole_token: bool) -> bool {
    is_ident_char(c) || (whole_token && c == '-')
}

#[inline]
fn is_boundary_byte(b: u8, whole_token: bool) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || (whole_token && b == b'-')
}

fn uses_token_boundaries(query: &str, whole_token: bool) -> bool {
    !query.is_empty()
        && query
            .chars()
            .all(|c| is_ident_char(c) || (whole_token && c == '-'))
}

fn query_kind(query: &str) -> QueryKind {
    if query.is_empty() {
        QueryKind::Empty
    } else if is_identifier(query) {
        QueryKind::Identifier
    } else if query.chars().any(char::is_whitespace) {
        QueryKind::Phrase
    } else {
        QueryKind::Symbolic
    }
}

fn match_mode(query: &str, whole_token: bool) -> MatchMode {
    if uses_token_boundaries(query, whole_token) {
        if whole_token {
            MatchMode::WholeTokenBoundary
        } else {
            MatchMode::IdentifierBoundary
        }
    } else {
        MatchMode::FixedString
    }
}

fn occurrences_in_ascii_line(line: &str, needle: &str, whole_token: bool) -> Vec<usize> {
    let line_bytes = line.as_bytes();
    let needle_bytes = needle.as_bytes();
    let n = line_bytes.len();
    let m = needle_bytes.len();
    if m == 0 {
        return Vec::new();
    }

    let boundary_aware = uses_token_boundaries(needle, whole_token);
    let mut cols = Vec::new();
    if m <= n {
        let mut start = 0usize;
        while start + m <= n {
            if line_bytes[start..start + m] == needle_bytes[..] {
                let left_ok = !boundary_aware
                    || start == 0
                    || !is_boundary_byte(line_bytes[start - 1], whole_token);
                let right_ok = !boundary_aware
                    || start + m == n
                    || !is_boundary_byte(line_bytes[start + m], whole_token);
                if left_ok && right_ok {
                    cols.push(start + 1); // ASCII byte offset == char column.
                    start += m;
                    continue;
                }
            }
            start += 1;
        }
    }
    append_numeric_underscore_columns(line, needle, whole_token, &mut cols);
    cols
}

/// Find every literal occurrence of `ident` within a single line.
///
/// Returns 1-based column offsets (counted in `char`s, not bytes) at which a
/// match begins. Identifier-like queries stay boundary-delimited, so searching
/// `id` does not light up `utterance_id`. Phrase and punctuation queries are
/// fixed-string literals, so `snapshot fresh` behaves like raw filesystem
/// literal search instead of an identifier lookup.
///
/// This is the default-boundary entry point (`whole_token = false`), kept stable
/// for every existing caller. Use [`occurrences_in_line_with`] for tighter
/// `whole_token` boundaries.
pub fn occurrences_in_line(line: &str, ident: &str) -> Vec<usize> {
    occurrences_in_line_with(line, ident, false)
}

/// [`occurrences_in_line`] with explicit token-boundary control. When
/// `whole_token` is set, hyphenated neighbors are treated as the same token for
/// token-like queries, so `backdrop` only fires on a free-standing token.
pub fn occurrences_in_line_with(line: &str, needle: &str, whole_token: bool) -> Vec<usize> {
    if needle.is_empty() {
        return Vec::new();
    }

    if line.is_ascii() && needle.is_ascii() {
        return occurrences_in_ascii_line(line, needle, whole_token);
    }

    // Work on chars so column numbers are stable for non-ASCII source lines.
    let line_chars: Vec<char> = line.chars().collect();
    let needle_chars: Vec<char> = needle.chars().collect();
    let n = line_chars.len();
    let m = needle_chars.len();
    let mut cols = Vec::new();
    if m > 0 && m <= n {
        let boundary_aware = uses_token_boundaries(needle, whole_token);
        let mut start = 0usize;
        while start + m <= n {
            if line_chars[start..start + m] == needle_chars[..] {
                let left_ok = !boundary_aware
                    || start == 0
                    || !is_boundary_char(line_chars[start - 1], whole_token);
                let right_ok = !boundary_aware
                    || start + m == n
                    || !is_boundary_char(line_chars[start + m], whole_token);
                if left_ok && right_ok {
                    cols.push(start + 1); // 1-based column
                    start += m;
                    continue;
                }
            }
            start += 1;
        }
    }
    append_numeric_underscore_columns(line, needle, whole_token, &mut cols);
    cols
}

/// `510_464` and `510464` are the same numeric literal.
///
/// A maximal `[0-9_]+` span matches when both sides contain a digit and their
/// digit folds are equal. Identifier boundaries still apply, so `id` does not
/// match `utterance_id` and `a510464` does not match `510464`.
fn append_numeric_underscore_columns(
    line: &str,
    needle: &str,
    whole_token: bool,
    cols: &mut Vec<usize>,
) {
    if !is_numeric_literal_token(needle) {
        return;
    }
    let folded: String = needle.chars().filter(|ch| ch.is_ascii_digit()).collect();
    let chars: Vec<char> = line.chars().collect();
    let mut index = 0;
    while index < chars.len() {
        if chars[index].is_ascii_digit() || chars[index] == '_' {
            let start = index;
            index += 1;
            while index < chars.len() && (chars[index].is_ascii_digit() || chars[index] == '_') {
                index += 1;
            }
            let span_digits: String = chars[start..index]
                .iter()
                .filter(|ch| ch.is_ascii_digit())
                .collect();
            if span_digits.is_empty() || span_digits != folded {
                continue;
            }
            let left_ok = start == 0 || !is_boundary_char(chars[start - 1], whole_token);
            let right_ok = index == chars.len() || !is_boundary_char(chars[index], whole_token);
            if left_ok && right_ok {
                let column = start + 1;
                if !cols.contains(&column) {
                    cols.push(column);
                }
            }
        } else {
            index += 1;
        }
    }
    cols.sort_unstable();
}

fn is_numeric_literal_token(text: &str) -> bool {
    !text.is_empty()
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'_')
        && text.bytes().any(|byte| byte.is_ascii_digit())
}

fn occurrence_range(line: usize, column: usize, matched_text: &str) -> OccurrenceRange {
    OccurrenceRange {
        start: OccurrencePoint { line, column },
        end: OccurrencePoint {
            line,
            column: column + matched_text.chars().count(),
        },
    }
}

/// Locally classify one occurrence by its single-line lexical neighborhood.
///
/// `col_1based` is the column [`occurrences_in_line`] reports — the 1-based
/// `char` offset where `ident` begins on `line`. The function reads only this
/// one line; it never looks at sibling lines, the AST, or types. Three proven
/// Rust shapes are recognized, in priority order:
///
/// 1. `let [mut] <ident>` → [`OccurrenceKind::DefinitionLike`]. Checked first so
///    that `let x = 0` reads as a definition, not a mutation, even though `=`
///    follows the name.
/// 2. `<ident> <assign-op>` → [`OccurrenceKind::MutationLike`].
/// 3. struct-literal field shorthand (`Type { <ident>, .. }`, opening `{` on the
///    same line) → [`OccurrenceKind::FieldEmitLike`].
///
/// Anything else stays [`OccurrenceKind::Unknown`].
pub fn classify_occurrence(line: &str, ident: &str, col_1based: usize) -> OccurrenceKind {
    let chars: Vec<char> = line.chars().collect();
    let start = col_1based.saturating_sub(1);
    let ident_len = ident.chars().count();
    if ident_len == 0 || start + ident_len > chars.len() {
        return OccurrenceKind::Unknown;
    }

    let prefix: String = chars[..start].iter().collect();
    let suffix: String = chars[start + ident_len..].iter().collect();
    let pre = prefix.trim_end();
    let suf = suffix.trim_start();

    // 1. `let [mut] <ident>` binding.
    if prefix_is_let_binding(pre) {
        return OccurrenceKind::DefinitionLike;
    }

    // 2. `<ident> <assign-op>` assignment / compound assignment.
    if suffix_is_assignment(suf) {
        return OccurrenceKind::MutationLike;
    }

    // 3. struct-literal field shorthand. The innermost still-open delimiter on
    //    this line must be `{` (a struct literal / block, not a call's `(`), the
    //    name carries no `: value` (bare shorthand), and it is terminated by `,`
    //    or `}`. Multiline literals whose `{` is on a previous line stay
    //    `unknown` — we never guess past the current line.
    //
    // An enum declaration (`enum Status { Ready }`) uses the same braces.
    // The variant is a definition, not a field emission. Construction
    // (`Status::Ready`, `Ready {`) is classified later.
    if !line_opens_enum(line)
        && innermost_open_delim(pre) == Some('{')
        && (suf.is_empty() || suf.starts_with(',') || suf.starts_with('}'))
    {
        return OccurrenceKind::FieldEmitLike;
    }

    OccurrenceKind::Unknown
}

/// True when the whitespace-delimited token(s) immediately before the identifier
/// are `let` or `let mut` — a binding introducer.
fn prefix_is_let_binding(pre: &str) -> bool {
    let mut toks = pre.split_whitespace().rev();
    match toks.next() {
        Some("let") => true,
        Some("mut") => toks.next() == Some("let"),
        _ => false,
    }
}

/// True when `suf` (already left-trimmed) begins with an assignment operator.
/// Recognizes `=` and the compound operators, while rejecting `==` (equality)
/// and `=>` (match arm) which are not mutations.
fn suffix_is_assignment(suf: &str) -> bool {
    const COMPOUND: [&str; 10] = ["<<=", ">>=", "+=", "-=", "*=", "/=", "%=", "&=", "|=", "^="];
    if COMPOUND.iter().any(|op| suf.starts_with(op)) {
        return true;
    }
    let mut cs = suf.chars();
    if cs.next() == Some('=') {
        // Bare `=` assignment, but not `==` or `=>`.
        return !matches!(cs.next(), Some('=') | Some('>'));
    }
    false
}

/// Return the innermost still-open bracket delimiter after scanning `pre`
/// (`(`, `[`, or `{`), or `None` if every opener on this line was closed. Used
/// to tell a struct literal's `{` apart from a call's `(`.
fn innermost_open_delim(pre: &str) -> Option<char> {
    let mut stack: Vec<char> = Vec::new();
    for c in pre.chars() {
        match c {
            '(' | '[' | '{' => stack.push(c),
            ')' if stack.last() == Some(&'(') => {
                stack.pop();
            }
            ']' if stack.last() == Some(&'[') => {
                stack.pop();
            }
            '}' if stack.last() == Some(&'{') => {
                stack.pop();
            }
            _ => {}
        }
    }
    stack.last().copied()
}

/// The slice of language families the token-type classifier reasons about.
///
/// Everything outside these families falls into [`TokenLang::Other`], where we
/// still recognize comments / strings / identifiers but skip language-specific
/// shapes (CSS properties, JSX `data-*`, Rust roles).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenLang {
    Rust,
    /// TS/TSX/JS/JSX and friends.
    Ts,
    /// CSS/SCSS/SASS/LESS.
    Css,
    /// Swift declarations use `let`/`var` as introducers, not Rust local bindings.
    Swift,
    Other,
}

/// Map a snapshot path to a [`TokenLang`] by file extension.
fn lang_of_path(path: &str) -> TokenLang {
    let ext = path
        .rsplit('/')
        .next()
        .and_then(|name| name.rsplit_once('.').map(|(_, e)| e))
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "rs" => TokenLang::Rust,
        "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" => TokenLang::Ts,
        "css" | "scss" | "sass" | "less" => TokenLang::Css,
        "swift" => TokenLang::Swift,
        _ => TokenLang::Other,
    }
}

/// Hand-authored source-language extensions. Used as the `production` fallback
/// for files that match no test/docs/config/generated convention. Kept broad
/// across the languages loctree indexes so non-Rust/TS sources (Python, Go,
/// Ruby, JVM, native, scripting, …) get an honest `production` bucket instead
/// of collapsing into `unknown`. Anything outside this set stays `unknown` so
/// the bucket remains a truthful signal, never a guess.
pub(crate) fn is_source_extension(ext: &str) -> bool {
    matches!(
        ext,
        // Rust + web (already `production` under the prior TokenLang match).
        "rs" | "ts"
            | "tsx"
            | "js"
            | "jsx"
            | "mjs"
            | "cjs"
            | "css"
            | "scss"
            | "sass"
            | "less"
            | "vue"
            | "svelte"
            | "astro"
            // Python.
            | "py"
            | "pyi"
            | "pyx"
            // Go / Ruby / PHP.
            | "go"
            | "rb"
            | "rake"
            | "php"
            // JVM family.
            | "java"
            | "kt"
            | "kts"
            | "scala"
            | "groovy"
            | "clj"
            | "cljs"
            // Native.
            | "c"
            | "h"
            | "cc"
            | "cpp"
            | "cxx"
            | "hpp"
            | "hh"
            | "m"
            | "mm"
            // .NET / Swift / functional / systems.
            | "cs"
            | "fs"
            | "swift"
            | "dart"
            | "lua"
            | "ex"
            | "exs"
            | "erl"
            | "hs"
            | "ml"
            | "mli"
            | "nim"
            | "zig"
            | "jl"
            // Shell / scripting — hand-authored runtime logic.
            | "sh"
            | "bash"
            | "zsh"
            | "fish"
            | "ps1"
            // Schema / query that carries runtime logic.
            | "sql"
            | "graphql"
            | "gql"
            | "proto"
    )
}

/// File-level test scope for discovery and raw match filtering. The path
/// check also handles snapshots built before the Swift conventions changed.
pub fn is_search_test_file(file: &FileAnalysis) -> bool {
    file.is_test || is_search_test_path(&file.path)
}

pub fn is_search_test_path(path: &str) -> bool {
    scope_classification(path, None) == ScopeClassification::Test
}

pub fn search_files(
    files: &[FileAnalysis],
    exclude_tests: bool,
) -> std::borrow::Cow<'_, [FileAnalysis]> {
    if exclude_tests {
        std::borrow::Cow::Owned(
            files
                .iter()
                .filter(|file| !is_search_test_file(file))
                .cloned()
                .collect(),
        )
    } else {
        std::borrow::Cow::Borrowed(files)
    }
}

pub(crate) fn scope_classification(path: &str, content: Option<&str>) -> ScopeClassification {
    let lower = path.replace('\\', "/").to_ascii_lowercase();
    let file = lower.rsplit('/').next().unwrap_or(lower.as_str());
    let ext = file.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    // Slash-prefixed copy so a leading path segment (repo-root `tests/`,
    // `build/`, `dist/`, `docs/`, `.github/`, …) matches the same `/segment/`
    // checks as a nested one. Python/JS repos very commonly place these at the
    // repo root, where the bare `contains("/tests/")` form would miss them.
    let slashed = format!("/{lower}");

    if slashed.contains("/dist/")
        || slashed.contains("/build/")
        || slashed.contains("/target/")
        || slashed.contains("/generated/")
        || slashed.contains("/gen/")
        || slashed.contains("/__pycache__/")
        || slashed.contains("/node_modules/")
        || slashed.contains(".egg-info/")
        || file.contains(".gen.")
        || file.contains(".generated.")
        || file.ends_with(".min.js")
        || file.ends_with(".min.css")
        || file.ends_with(".pyc")
        || file.ends_with("_pb2.py")
        || file.ends_with("_pb2.pyi")
    {
        return ScopeClassification::Generated;
    }
    if slashed.contains("/docs/")
        || file == "readme.md"
        || file == "changelog.md"
        || file.ends_with(".md")
        || file.ends_with(".mdx")
        || file.ends_with(".rst")
    {
        return ScopeClassification::Docs;
    }
    if crate::analyzer::classify::is_swift_test_path(path)
        || slashed.contains("/test/")
        || slashed.contains("/tests/")
        || slashed.contains("/__tests__/")
        || slashed.contains("/fixtures/")
        || file.contains(".test.")
        || file.contains(".spec.")
        || file.ends_with("_test.rs")
        // Python (pytest/unittest) — `test_*.py`, `*_test.py`, `conftest.py`.
        || file == "conftest.py"
        || file.ends_with("_test.py")
        || (file.starts_with("test_") && file.ends_with(".py"))
        // Go / Ruby unit conventions.
        || file.ends_with("_test.go")
        || file.ends_with("_test.rb")
        || file.ends_with("_spec.rb")
    {
        return ScopeClassification::Test;
    }
    if slashed.contains("/.github/")
        || slashed.contains("/.loctree/")
        || file.starts_with('.')
        || matches!(
            file,
            "cargo.toml"
                | "cargo.lock"
                | "package.json"
                | "pnpm-lock.yaml"
                | "yarn.lock"
                | "package-lock.json"
                | "tsconfig.json"
                | "vite.config.ts"
                | "makefile"
                // Python project / build metadata.
                | "setup.py"
                | "setup.cfg"
                | "tox.ini"
                | "pipfile"
                | "pipfile.lock"
                | "poetry.lock"
                | "manifest.in"
                | "dockerfile"
        )
        || file.ends_with(".toml")
        || file.ends_with(".yaml")
        || file.ends_with(".yml")
        || file.ends_with(".json")
        || file.ends_with(".lock")
        || file.ends_with(".ini")
        || file.ends_with(".cfg")
        || (file.starts_with("requirements") && file.ends_with(".txt"))
    {
        return ScopeClassification::Config;
    }

    // Production fallback is language-aware: any recognized source extension is
    // `production`; genuinely unrecognized kinds stay `unknown` so the bucket
    // never overclaims. This is what keeps Python/Go/JVM/native sources from
    // collapsing into `unknown` the way the prior Rust/TS/CSS-only match did.
    if is_source_extension(ext) {
        return ScopeClassification::Production;
    }

    // Extensionless scripts (`bin/theme`, first line `#!/usr/bin/env bash`)
    // still carry a real source language; shebang-sniff before the honest
    // Unknown default rather than losing them to a blank extension.
    if ext.is_empty()
        && let Some(text) = content
        && let Some(first_line) = text.lines().next()
        && let Some(sniffed) = crate::fs_utils::shebang_source_extension(first_line)
        && is_source_extension(sniffed)
    {
        return ScopeClassification::Production;
    }

    ScopeClassification::Unknown
}

/// Lexical state of a prefix string at the point the identifier begins.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lex {
    Code,
    Str,
    LineComment,
    BlockComment,
}

/// Walk `prefix` (everything on the line *before* the identifier) and report the
/// lexical state at its end. A tiny single-line lexer — it tracks string and
/// comment regions so a hit inside `// …`, `/* … */`, or `"…"` is recognized
/// without the AST. `line_comment` enables `//` line comments (off for CSS).
fn lex_state(prefix: &str, line_comment: bool) -> Lex {
    let chars: Vec<char> = prefix.chars().collect();
    let mut state = Lex::Code;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match state {
            Lex::Code => {
                if line_comment && c == '/' && chars.get(i + 1) == Some(&'/') {
                    state = Lex::LineComment;
                    i += 2;
                    continue;
                }
                if c == '/' && chars.get(i + 1) == Some(&'*') {
                    state = Lex::BlockComment;
                    i += 2;
                    continue;
                }
                if c == '"' || c == '\'' || c == '`' {
                    state = Lex::Str;
                }
            }
            Lex::Str => {
                if c == '\\' {
                    i += 2;
                    continue;
                }
                // Any closing quote returns to code; good enough for single-line
                // classification (we never need to track *which* quote opened).
                if c == '"' || c == '\'' || c == '`' {
                    state = Lex::Code;
                }
            }
            Lex::BlockComment => {
                if c == '*' && chars.get(i + 1) == Some(&'/') {
                    state = Lex::Code;
                    i += 2;
                    continue;
                }
            }
            Lex::LineComment => {}
        }
        i += 1;
    }
    state
}

/// True when `s` is a clean identifier token (`[A-Za-z0-9_]+`, not all digits).
/// Used to decide whether the honest fallback is `identifier` or `unknown`.
fn is_identifier(s: &str) -> bool {
    !s.is_empty() && s.chars().all(is_ident_char) && !s.chars().all(|c| c.is_ascii_digit())
}

/// CSS-specific token shapes, given the prefix/suffix around the match.
fn classify_css(prefix: &str, suffix: &str) -> Option<OccurrenceKind> {
    // Trailing run of `[-A-Za-z0-9_]` is the hyphenated lead glued to our token.
    let lead: String = prefix
        .chars()
        .rev()
        .take_while(|c| is_ident_char(*c) || *c == '-')
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let before_lead = prefix[..prefix.len() - lead.len()].chars().next_back();

    // `--token` / `var(--token)` / inside a `--…-token` custom-property name.
    if lead.starts_with("--") || prefix.ends_with("--") {
        return Some(OccurrenceKind::CustomProperty);
    }
    // `.token` / `.overlay-token` selector.
    if before_lead == Some('.') {
        return Some(OccurrenceKind::ClassToken);
    }
    // `token:` declaration property (value side stays identifier).
    if suffix.trim_start().starts_with(':') {
        return Some(OccurrenceKind::CssProperty);
    }
    None
}

/// Language-aware single-line classification of one literal occurrence.
///
/// Priority: comment → string → language-specific shapes → identifier fallback.
/// Rust additionally consults the conservative role classifier
/// ([`classify_occurrence`]) before falling back to `identifier`. `unknown` is
/// reserved for the genuinely unclassifiable (e.g. a hyphen/dot query that is
/// not a clean identifier and matches no language shape).
fn classify_token(lang: TokenLang, line: &str, ident: &str, col_1based: usize) -> OccurrenceKind {
    let chars: Vec<char> = line.chars().collect();
    let start = col_1based.saturating_sub(1);
    let ident_len = ident.chars().count();
    if ident_len == 0 || start + ident_len > chars.len() {
        return OccurrenceKind::Unknown;
    }
    let prefix: String = chars[..start].iter().collect();
    let suffix: String = chars[start + ident_len..].iter().collect();

    let line_comment = !matches!(lang, TokenLang::Css);
    match lex_state(&prefix, line_comment) {
        Lex::LineComment | Lex::BlockComment => return OccurrenceKind::Comment,
        Lex::Str => {
            // A class/utility token inside a `class=`/`className=` attribute is a
            // class_token (Tailwind/utility); any other string hit is a string
            // literal.
            if matches!(lang, TokenLang::Ts) && prefix.contains("class") {
                return OccurrenceKind::ClassToken;
            }
            return OccurrenceKind::StringLiteral;
        }
        Lex::Code => {}
    }

    match lang {
        TokenLang::Css => {
            if ident.starts_with("--") {
                return OccurrenceKind::CustomProperty;
            }
            if let Some(kind) = classify_css(&prefix, &suffix) {
                return kind;
            }
        }
        TokenLang::Ts => {
            if prefix.ends_with("data-") {
                return OccurrenceKind::DataAttribute;
            }
            // TS/JS share the same line-local let/assignment/field shapes as Rust.
            let role = classify_occurrence(line, ident, col_1based);
            if role != OccurrenceKind::Unknown {
                return role;
            }
        }
        TokenLang::Swift => {
            // `let` is a declaration in Swift. Returning DefinitionLike would
            // collapse it to LocalBinding before the introducer check.
            let role = classify_occurrence(line, ident, col_1based);
            if role != OccurrenceKind::Unknown && role != OccurrenceKind::DefinitionLike {
                return role;
            }
        }
        TokenLang::Rust | TokenLang::Other => {
            // Mutation (`x = …`) and `let` binding shapes are language-agnostic
            // single-line facts. Swift/Go/Python/etc. land in `Other` — without
            // this branch, `client.flag = false` stays a plain identifier and
            // the hit set never surfaces a writer.
            let role = classify_occurrence(line, ident, col_1based);
            if role != OccurrenceKind::Unknown {
                return role;
            }
        }
    }

    if is_identifier(ident) {
        OccurrenceKind::Identifier
    } else {
        OccurrenceKind::Unknown
    }
}

fn rust_import_line_flags(text: &str) -> Vec<bool> {
    let mut flags = Vec::new();
    let mut in_use = false;
    for raw_line in text.lines() {
        let trimmed = raw_line.trim_start();
        let starts_use = trimmed.starts_with("use ") || trimmed.starts_with("pub use ");
        if starts_use {
            in_use = true;
        }
        flags.push(in_use);
        if in_use && trimmed.contains(';') {
            in_use = false;
        }
    }
    flags
}

fn derive_match_role(
    lang: TokenLang,
    occurrence_kind: OccurrenceKind,
    line: &str,
    ident: &str,
    col_1based: usize,
) -> MatchRole {
    if occurrence_kind != OccurrenceKind::Identifier {
        return MatchRole::from_occurrence_kind(occurrence_kind);
    }

    let chars: Vec<char> = line.chars().collect();
    let start = col_1based.saturating_sub(1);
    let ident_len = ident.chars().count();
    if ident_len == 0 || start + ident_len > chars.len() {
        return MatchRole::Reference;
    }

    let prefix: String = chars[..start].iter().collect();
    if hit_is_construction(lang, line, ident, col_1based) {
        return MatchRole::Reference;
    }
    if line_opens_enum(line) {
        return MatchRole::Definition;
    }
    let previous_token = prefix
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .rfind(|token| !token.is_empty());

    // The introducer names *this* identifier only when nothing assigns between
    // them. `const AFTER_F1: fn() = target_symbol` (and the same shape split
    // so `fn() = target_symbol` shares a line) has `fn` as the previous
    // token, but the `=` means `target_symbol` is the initializer value, not
    // a definition. A nested `fn target_symbol()` stays a definition: that
    // `=` sits before `fn`, not after it. The binding name (`AFTER_F1`,
    // `const target_symbol: u8 = 1`, `fn target_symbol`) has no `=` between
    // the introducer and the name.
    //
    // Which words count is per language family ([`declaration_introducer`]).
    // Snapshot enrichment may still upgrade an export on this exact line.
    if previous_token.is_some_and(|token| declaration_introducer(lang, token))
        && !equals_after_last_token(&prefix)
    {
        MatchRole::Definition
    } else {
        MatchRole::Reference
    }
}

/// Declaration introducers that name the next identifier, by language family.
///
/// Lexical only. `fn` introduces a function in Rust and in [`TokenLang::Other`]
/// (Zig and any extension this classifier does not split out). In the TS/JS
/// family `fn` is an ordinary identifier: `{ fn: targetSymbol }` is a property
/// value, and the function introducer is `function`.
fn declaration_introducer(lang: TokenLang, token: &str) -> bool {
    match lang {
        TokenLang::Ts => token == "function" || shared_introducer_except_fn(token),
        TokenLang::Swift => {
            matches!(token, "let" | "typealias" | "init" | "fn")
                || shared_introducer_except_fn(token)
        }
        TokenLang::Rust | TokenLang::Css | TokenLang::Other => {
            token == "fn" || shared_introducer_except_fn(token)
        }
    }
}

/// A line that declares an enum. Variant names on that line are definitions.
fn line_opens_enum(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with("enum ")
        || trimmed.starts_with("pub enum ")
        || trimmed.starts_with("pub(crate) enum ")
        || trimmed.starts_with("pub(super) enum ")
}

/// `Status::Ready` and statement-level `Ready {` / `Ready(` are uses.
/// `struct Foo {` stays a definition because the previous token is an introducer.
/// `::` wins even on an enum declaration line (`enum Status { Ready(Status::Inner) }`).
fn hit_is_construction(lang: TokenLang, line: &str, ident: &str, col_1based: usize) -> bool {
    let chars: Vec<char> = line.chars().collect();
    let start = col_1based.saturating_sub(1);
    let ident_len = ident.chars().count();
    if ident_len == 0 || start + ident_len > chars.len() {
        return false;
    }
    let prefix: String = chars[..start].iter().collect();
    let suffix: String = chars[start + ident_len..].iter().collect();
    if prefix.trim_end().ends_with("::") {
        return true;
    }
    if line_opens_enum(line) {
        return false;
    }
    let suffix = suffix.trim_start();
    if suffix.starts_with('{') || suffix.starts_with('(') {
        let previous_token = prefix
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .rfind(|token| !token.is_empty());
        return !previous_token.is_some_and(|token| declaration_introducer(lang, token));
    }
    false
}

/// Introducers shared by every family. `fn` and `function` are family-specific
/// and live in [`declaration_introducer`].
fn shared_introducer_except_fn(token: &str) -> bool {
    matches!(
        token,
        "struct"
            | "enum"
            | "trait"
            | "type"
            | "mod"
            | "const"
            | "static"
            | "class"
            | "func"
            | "protocol"
            | "extension"
            | "actor"
            | "interface"
            | "def"
            | "var" // Swift/TS property & binding introducer
    )
}

/// True when `=` occurs after the last identifier token in `prefix`.
///
/// That token is the declaration introducer [`derive_match_role`] just
/// matched. An `=` in the gap means the identifier under test is on the
/// right-hand side of an initializer (`const`/`static`/`let`, including a
/// type like `fn()` on the same line as the value), not the name being
/// introduced.
fn equals_after_last_token(prefix: &str) -> bool {
    let chars: Vec<char> = prefix.chars().collect();
    let mut end = chars.len();
    while end > 0 && !(chars[end - 1].is_ascii_alphanumeric() || chars[end - 1] == '_') {
        end -= 1;
    }
    chars[end..].contains(&'=')
}

/// Scan a single file's text for literal identifier occurrences (default
/// boundary). Thin wrapper over [`scan_text_with`].
/// Coverage line for literal/regex scans. Since the artifact fence
/// classifies instead of excluding, so the line reports `artifact-flagged:`
/// buckets — deliberately NOT the shared `excluded:` summary shape, which
/// still means real exclusion in diff/watch/analysis fences.
///
fn coverage_line_for(
    files_scanned: usize,
    files_in_universe: usize,
    stats: &crate::analyzer::classify::ArtifactFenceStats,
) -> String {
    coverage_line_for_with_note(files_scanned, files_in_universe, stats, None)
}

/// `sample_note` appends a concise named-exclusion mention
/// (from [`IndexedUniverse::exclusion_sample_note`]) - never a full list.
fn coverage_line_for_with_note(
    files_scanned: usize,
    files_in_universe: usize,
    stats: &crate::analyzer::classify::ArtifactFenceStats,
    sample_note: Option<&str>,
) -> String {
    let mut line = format!("scanned {files_scanned} of {files_in_universe} indexed files");
    let mut parts = Vec::new();
    if stats.vendored > 0 {
        parts.push(format!("vendored({})", stats.vendored));
    }
    if stats.fixtures > 0 {
        parts.push(format!("fixtures({})", stats.fixtures));
    }
    if stats.generated > 0 {
        parts.push(format!("generated({})", stats.generated));
    }
    if stats.templates > 0 {
        parts.push(format!("templates({})", stats.templates));
    }
    if !parts.is_empty() {
        line.push_str("; artifact-flagged: ");
        line.push_str(&parts.join(", "));
    }
    if let Some(note) = sample_note {
        line.push_str("; ");
        line.push_str(note);
    }
    line
}

/// Longest context line emitted verbatim. Anything longer (minified bundles,
/// generated one-liners — now scanned instead of fenced out) is windowed
/// around the match so one vendored hit cannot balloon the payload.
const MAX_CONTEXT_CHARS: usize = 240;
/// Chars kept on each side of the match when a long line is windowed.
const CONTEXT_WINDOW_CHARS: usize = 100;

/// Stand-in for a codepoint that must never reach a terminal verbatim and has
/// no dedicated visible glyph of its own.
const SANITIZED_REPLACEMENT: char = '\u{FFFD}';

/// Does this codepoint reprogram (or reorder) the reader's terminal when a
/// match excerpt is printed?
const fn is_terminal_hostile(c: char) -> bool {
    matches!(
        c,
        '\u{0}'..='\u{1F}'          // C0 controls (incl. SO 0x0E, ESC 0x1B)
            | '\u{7F}'              // DEL
            | '\u{80}'..='\u{9F}'   // C1 controls (incl. the 1-char CSI U+009B)
            | '\u{200E}'            // LRM
            | '\u{200F}'            // RLM
            | '\u{202A}'..='\u{202E}' // bidi embeddings/overrides
            | '\u{2066}'..='\u{2069}' // bidi isolates
    )
}

/// Make a file-content excerpt safe to *print*.
///
/// A match excerpt is quoted file content, not a command — so it is rendered,
/// never executed. The failure this closes: a `find --regex` hit inside a
/// terminal-capture fixture carried a raw Shift-Out (`0x0E`), which switched
/// the reading pane into the DEC Special Graphics charset for the rest of the
/// session; everything after the excerpt rendered as box-drawing runes.
///
/// Mapping (each replacement is exactly one char, so windowing stays bounded):
///
/// * C0 controls `0x00..=0x1F` → Unicode Control Pictures `U+2400 + code`
///   (`0x0E` → `␎`, `0x1B` → `␛`). A snippet is single-line by construction,
///   so a tab here is decoration, not layout.
/// * `DEL` (`0x7F`) → `␡` (U+2421).
/// * C1 controls `U+0080..=U+009F` → U+FFFD (no Control Pictures glyphs exist).
/// * Bidi direction controls → U+FFFD. Trojan-Source hygiene: they can make a
///   printed excerpt read in a different order than the bytes on disk, which
///   would turn this very audit surface into a lie.
///
/// [`LiteralOccurrence::matched_text`] and `range` stay RAW truth — JSON
/// escapes control characters itself, and machine consumers must keep the
/// real bytes. Only the human-facing `context` is rewritten.
pub fn sanitize_context(text: &str) -> Cow<'_, str> {
    if !text.chars().any(is_terminal_hostile) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\u{0}'..='\u{1F}' => {
                out.push(char::from_u32(0x2400 + c as u32).unwrap_or(SANITIZED_REPLACEMENT));
            }
            '\u{7F}' => out.push('\u{2421}'),
            other if is_terminal_hostile(other) => out.push(SANITIZED_REPLACEMENT),
            other => out.push(other),
        }
    }
    Cow::Owned(out)
}

/// Trimmed context line, windowed around the match when the raw line exceeds
/// [`MAX_CONTEXT_CHARS`]. `col` is the 1-based char column of the match start.
///
/// This is the single choke point for human-facing excerpt text: every
/// occurrence's `context` (literal scan and regex scan alike) is built here,
/// so [`sanitize_context`] applied here covers both paths.
fn context_snippet(raw_line: &str, col: usize, match_chars: usize) -> String {
    let trimmed = raw_line.trim_end();
    let total = trimmed.chars().count();
    if total <= MAX_CONTEXT_CHARS {
        return sanitize_context(trimmed).into_owned();
    }
    let match_start = col.saturating_sub(1);
    let start = match_start.saturating_sub(CONTEXT_WINDOW_CHARS);
    let end = (match_start + match_chars + CONTEXT_WINDOW_CHARS).min(total);
    let window: String = trimmed.chars().skip(start).take(end - start).collect();
    let window = sanitize_context(&window);
    let prefix = if start > 0 { "…" } else { "" };
    let suffix = if end < total { "…" } else { "" };
    format!("{prefix}{window}{suffix}")
}

pub fn scan_text(path: &str, text: &str, ident: &str) -> Vec<LiteralOccurrence> {
    scan_text_with(path, text, ident, ScanOptions::default())
}

/// [`scan_text`] with explicit [`ScanOptions`]. Occurrence classification is
/// language-aware, derived from `path`'s extension.
pub fn scan_text_with(
    path: &str,
    text: &str,
    ident: &str,
    opts: ScanOptions,
) -> Vec<LiteralOccurrence> {
    // A file without the exact bytes cannot have a literal hit. Avoid walking
    // all its lines or building Rust import spans for each term in an OR query.
    if ident.is_empty() || !text.contains(ident) {
        return Vec::new();
    }
    let lang = lang_of_path(path);
    let scope_classification = scope_classification(path, Some(text));
    let rust_import_lines = (lang == TokenLang::Rust).then(|| rust_import_line_flags(text));
    let mut out = Vec::new();
    for (idx, raw_line) in text.lines().enumerate() {
        for col in occurrences_in_line_with(raw_line, ident, opts.whole_token) {
            let line = idx + 1;
            let mut occurrence_kind = classify_token(lang, raw_line, ident, col);
            if rust_import_lines
                .as_ref()
                .and_then(|flags| flags.get(idx))
                .copied()
                .unwrap_or(false)
            {
                occurrence_kind = OccurrenceKind::ImportLike;
            }
            let match_role = derive_match_role(lang, occurrence_kind, raw_line, ident, col);
            out.push(LiteralOccurrence {
                file: path.to_string(),
                line,
                column: col,
                range: occurrence_range(line, col, ident),
                matched_text: ident.to_string(),
                context: context_snippet(raw_line, col, ident.chars().count()),
                source: "literal",
                partial_identifier: false,
                occurrence_kind,
                match_role,
                confidence: match_confidence(occurrence_kind, match_role),
                scope_classification,
                enclosing_symbol: None,
                resolved_definition: None,
                definition_candidates: Vec::new(),
                enclosing_facts: None,
                ignored: false,
                semantic_label: None,
            });
        }
    }
    reclassify_source_roles(path, text, &mut out);
    out
}

/// Reuse the shared source AST for import and declaration boundaries that a
/// single line cannot prove. Only hit-bearing files are parsed; error spans
/// retain a qualified lexical fallback instead of claiming a definition or field.
fn reclassify_source_roles(path: &str, text: &str, occurrences: &mut [LiteralOccurrence]) {
    if occurrences.is_empty() {
        return;
    }
    static PARSERS: std::sync::LazyLock<loctree_ast::Parsers> =
        std::sync::LazyLock::new(loctree_ast::Parsers::new_default);
    let Ok(parsed) = PARSERS.parse_path(std::path::Path::new(path), text.as_bytes()) else {
        return;
    };
    let mut offset = 0;
    let lines: Vec<_> = text
        .split_inclusive('\n')
        .map(|line| {
            let start = offset;
            offset += line.len();
            (start, line)
        })
        .collect();
    for occ in occurrences {
        if matches!(
            occ.occurrence_kind,
            OccurrenceKind::ClassToken
                | OccurrenceKind::CssProperty
                | OccurrenceKind::CustomProperty
                | OccurrenceKind::DataAttribute
        ) {
            continue;
        }
        let Some((offset, line)) = lines.get(occ.line.saturating_sub(1)) else {
            continue;
        };
        let Some((column, _)) = line.char_indices().nth(occ.column.saturating_sub(1)) else {
            continue;
        };
        let start = offset + column;
        let end = start + occ.matched_text.len();
        let Some(leaf) = parsed
            .tree
            .root_node()
            .descendant_for_byte_range(start, end)
        else {
            continue;
        };
        let exact_identifier = matches!(leaf.kind(), "identifier" | "type_identifier")
            && leaf.byte_range() == (start..end);
        let mut node = Some(leaf);
        let mut proven_kind = None;
        while let Some(current) = node {
            match current.kind() {
                "comment" => {
                    proven_kind = Some(OccurrenceKind::Comment);
                    break;
                }
                "string_fragment" | "string_content" | "string" => {
                    proven_kind = Some(OccurrenceKind::StringLiteral);
                    break;
                }
                "ERROR" => {
                    proven_kind = Some(OccurrenceKind::Identifier);
                    break;
                }
                "import_statement" | "import_from_statement" => {
                    proven_kind = Some(if exact_identifier && !current.has_error() {
                        OccurrenceKind::ImportLike
                    } else {
                        OccurrenceKind::Identifier
                    });
                    break;
                }
                "type_annotation" => {
                    proven_kind = Some(OccurrenceKind::Identifier);
                    break;
                }
                "type_alias_declaration"
                    if !current.has_error()
                        && current
                            .child_by_field_name("name")
                            .is_some_and(|name| name.byte_range() == (start..end)) =>
                {
                    occ.occurrence_kind = OccurrenceKind::Identifier;
                    occ.match_role = MatchRole::Definition;
                    occ.confidence = MatchConfidence::High;
                    break;
                }
                // Expressions inside interpolated strings are still code.
                "interpolation" | "template_substitution" => break,
                _ => node = current.parent(),
            }
        }
        if let Some(kind) = proven_kind {
            occ.occurrence_kind = kind;
            occ.match_role = MatchRole::from_occurrence_kind(kind);
            occ.confidence = match_confidence(kind, occ.match_role);
        }
    }
}

/// Scan a set of (path, content) pairs for literal occurrences of `ident`
/// (default boundary). Thin wrapper over [`scan_files_with`].
///
/// Results are sorted by `(file, line, column)` for deterministic output.
pub fn scan_files<'a, I>(files: I, ident: &str) -> OccurrenceResults
where
    I: IntoIterator<Item = (&'a str, &'a str)>,
{
    scan_files_with(files, ident, ScanOptions::default())
}

/// [`scan_files`] with explicit [`ScanOptions`] (e.g. `whole_token`). The
/// returned [`OccurrenceResults`] always carries the full occurrence list and
/// `total`; call [`OccurrenceResults::apply_report`] afterwards for
/// `group_by_file` / `count_only` shaping.
pub fn scan_files_with<'a, I>(files: I, ident: &str, opts: ScanOptions) -> OccurrenceResults
where
    I: IntoIterator<Item = (&'a str, &'a str)>,
{
    scan_files_with_scope(files, ident, opts, FileScope::default())
}

/// [`scan_files_with`] with an optional exact file/path scope. The scanner
/// stays literal-only; file scoping only selects which snapshot paths are fed
/// into it.
pub fn scan_files_with_scope<'a, I>(
    files: I,
    ident: &str,
    opts: ScanOptions,
    scope: FileScope<'_>,
) -> OccurrenceResults
where
    I: IntoIterator<Item = (&'a str, &'a str)>,
{
    let mut occurrences = Vec::new();
    let mut files_scanned = 0;
    let mut stats = crate::analyzer::classify::ArtifactFenceStats::default();
    let mut generated_skipped = 0;

    for (path, content) in files {
        if !scope.matches(path) {
            continue;
        }
        // Literal truth: artifact-classed files (fixtures, vendored, generated,
        // templates) are SCANNED like everything else — skipping them made
        // `--literal` under-report versus rg while still claiming trustworthy
        // absence (scorecard correctness loss). The class tally survives
        // as accounting so the coverage line still tells the noise story.
        let class = crate::analyzer::classify::artifact_class(path, Some(content));
        if class.is_artifact() {
            stats.record(class);
        }
        files_scanned += 1;
        let is_gen = opts.no_generated && is_generated_or_minified_file(path, Some(content));
        let hits = scan_text_with(path, content, ident, opts);
        if is_gen {
            generated_skipped += hits.len();
        } else {
            occurrences.extend(hits);
        }
    }
    occurrences.sort_by(|a, b| {
        a.file
            .cmp(&b.file)
            .then(a.line.cmp(&b.line))
            .then(a.column.cmp(&b.column))
    });

    let mut seen = std::collections::BTreeSet::new();
    for occ in &occurrences {
        seen.insert(occ.file.clone());
    }

    let files_in_universe = files_scanned;
    let universe = IndexedUniverse::from_counts(files_in_universe, files_scanned, stats, 0);
    let skipped_part = if opts.no_generated {
        format!("; generated_skipped: {generated_skipped}")
    } else {
        String::new()
    };
    let coverage_line = format!(
        "{}{}; {}",
        coverage_line_for(files_scanned, files_in_universe, &stats),
        skipped_part,
        universe.summary_line()
    );

    let total = occurrences.len();
    let scope_classifications = scope_classification_counts(&occurrences);
    let suggested_next = suggested_next(ident, &occurrences);
    let role = role_summary(&occurrences);
    let shape = hit_shape(&occurrences);
    OccurrenceResults {
        query: ident.to_string(),
        query_kind: query_kind(ident),
        match_mode: match_mode(ident, opts.whole_token),
        files_matched: seen.len(),
        total,
        emitted: total,
        offset: 0,
        truncated: false,
        occurrences,
        by_file: None,
        slim: false,
        page: None,
        files: None,
        files_page: None,
        source: "literal",
        coverage_line,
        scope: Some(LiteralScopeStats {
            files_in_universe,
            files_scanned,
            vendored: stats.vendored,
            fixtures: stats.fixtures,
            generated: stats.generated,
            templates: stats.templates,
        }),
        generated_skipped: if opts.no_generated {
            Some(generated_skipped)
        } else {
            None
        },
        tests_skipped: None,
        universe,
        file_scope: None,
        scope_classifications,
        suggested_next,
        near_matches: Vec::new(),
        role_summary: role,
        file_context: Vec::new(),
        hit_shape: shape,
        namesakes: None,
    }
}

/// Scan a single file's text for regex matches. Each non-overlapping match on a
/// line becomes one occurrence; `matched_text` is the ACTUAL matched substring
/// (not the pattern). The context label (`comment` / `string_literal` / `code`)
/// is derived exactly like the literal scanner so a privacy/secret audit can
/// tell a live hit from a commented-out one. Line-based, like the literal scan —
/// patterns do not match across newlines.
pub fn scan_text_regex(path: &str, text: &str, re: &regex::Regex) -> Vec<LiteralOccurrence> {
    let lang = lang_of_path(path);
    let scope_classification = scope_classification(path, Some(text));
    let mut out = Vec::new();
    for (idx, raw_line) in text.lines().enumerate() {
        for m in re.find_iter(raw_line) {
            let line = idx + 1;
            // 1-based char column where the match starts.
            let col = raw_line[..m.start()].chars().count() + 1;
            let matched = m.as_str();
            if matched.is_empty() {
                continue; // never emit zero-width matches (e.g. `a*` on empty span)
            }
            let occurrence_kind = classify_token(lang, raw_line, matched, col);
            let match_role = derive_match_role(lang, occurrence_kind, raw_line, matched, col);
            out.push(LiteralOccurrence {
                file: path.to_string(),
                line,
                column: col,
                range: occurrence_range(line, col, matched),
                matched_text: matched.to_string(),
                context: context_snippet(raw_line, col, matched.chars().count()),
                source: "regex",
                partial_identifier: raw_line[..m.start()]
                    .chars()
                    .next_back()
                    .is_some_and(is_ident_char)
                    || raw_line[m.end()..]
                        .chars()
                        .next()
                        .is_some_and(is_ident_char),
                occurrence_kind,
                match_role,
                confidence: match_confidence(occurrence_kind, match_role),
                scope_classification,
                enclosing_symbol: None,
                resolved_definition: None,
                definition_candidates: Vec::new(),
                enclosing_facts: None,
                ignored: false,
                semantic_label: None,
            });
        }
    }
    reclassify_source_roles(path, text, &mut out);
    out
}

/// Scan a set of (path, content) pairs for regex matches, sharing the artifact
/// fence + coverage accounting of [`scan_files_with_scope`]. This is what lets a
/// `find --regex` privacy/secret audit report "scanned N of M files; excluded:
/// generated(…)" — the accounting the raw `grep`/`sed` fallback could never give.
/// Unlike literal mode, a successfully-compiled-and-run pattern makes absence
/// trustworthy: the pattern WAS evaluated as a pattern.
pub fn scan_files_with_regex<'a, I>(
    files: I,
    re: &regex::Regex,
    scope: FileScope<'_>,
) -> OccurrenceResults
where
    I: IntoIterator<Item = (&'a str, &'a str)>,
{
    scan_files_with_regex_opts(files, re, scope, ScanOptions::default())
}

pub fn scan_files_with_regex_opts<'a, I>(
    files: I,
    re: &regex::Regex,
    scope: FileScope<'_>,
    opts: ScanOptions,
) -> OccurrenceResults
where
    I: IntoIterator<Item = (&'a str, &'a str)>,
{
    let mut occurrences = Vec::new();
    let mut files_scanned = 0;
    let mut stats = crate::analyzer::classify::ArtifactFenceStats::default();
    let mut generated_skipped = 0;

    for (path, content) in files {
        if !scope.matches(path) {
            continue;
        }
        // Same truth contract as the literal scan: artifact-classed files are
        // scanned and only tallied, never skipped — `regex_trust.absence_trustworthy`
        // is a lie if 180 fixture files were silently left out.
        let class = crate::analyzer::classify::artifact_class(path, Some(content));
        if class.is_artifact() {
            stats.record(class);
        }
        files_scanned += 1;
        let is_gen = opts.no_generated && is_generated_or_minified_file(path, Some(content));
        let hits = scan_text_regex(path, content, re);
        if is_gen {
            generated_skipped += hits.len();
        } else {
            occurrences.extend(hits);
        }
    }
    occurrences.sort_by(|a, b| {
        a.file
            .cmp(&b.file)
            .then(a.line.cmp(&b.line))
            .then(a.column.cmp(&b.column))
    });

    let mut seen = std::collections::BTreeSet::new();
    for occ in &occurrences {
        seen.insert(occ.file.clone());
    }

    let files_in_universe = files_scanned;
    let universe = IndexedUniverse::from_counts(files_in_universe, files_scanned, stats, 0);
    let skipped_part = if opts.no_generated {
        format!("; generated_skipped: {generated_skipped}")
    } else {
        String::new()
    };
    let coverage_line = format!(
        "{}{}; {}",
        coverage_line_for(files_scanned, files_in_universe, &stats),
        skipped_part,
        universe.summary_line()
    );

    let pattern = re.as_str().to_string();
    let total = occurrences.len();
    let scope_classifications = scope_classification_counts(&occurrences);
    let mut suggested_next = suggested_next(&pattern, &occurrences);
    // Anchor advice rides at the FRONT: an unanchored conflict-marker sweep is
    // dominated by banner-line noise, so the shape fix outranks the generic
    // "now go slice the first hit" moves.
    if let Some(hint) = conflict_marker_anchor_hint(&pattern) {
        suggested_next.insert(0, hint);
    }
    let role = role_summary(&occurrences);
    let shape = hit_shape(&occurrences);
    OccurrenceResults {
        query: pattern,
        query_kind: QueryKind::Symbolic,
        match_mode: MatchMode::Regex,
        files_matched: seen.len(),
        total,
        emitted: total,
        offset: 0,
        truncated: false,
        occurrences,
        by_file: None,
        slim: false,
        page: None,
        files: None,
        files_page: None,
        source: "regex",
        coverage_line,
        scope: Some(LiteralScopeStats {
            files_in_universe,
            files_scanned,
            vendored: stats.vendored,
            fixtures: stats.fixtures,
            generated: stats.generated,
            templates: stats.templates,
        }),
        generated_skipped: if opts.no_generated {
            Some(generated_skipped)
        } else {
            None
        },
        tests_skipped: None,
        universe,
        file_scope: None,
        scope_classifications,
        suggested_next,
        near_matches: Vec::new(),
        role_summary: role,
        file_context: Vec::new(),
        hit_shape: shape,
        namesakes: None,
    }
}

/// Add AST/snapshot awareness to literal results without changing the literal
/// occurrence set.
///
/// Also reclassifies [`LiteralOccurrence::match_role`] when the snapshot symbol
/// table proves a definition (or local binding) at the hit's exact file+line.
/// Text heuristics remain the scan-time fallback; the symbol table wins when
/// present. Languages without symbol coverage keep the lexical role (never
/// invent a definition).
pub fn enrich_with_snapshot(results: &mut OccurrenceResults, snapshot: &Snapshot) {
    if results.occurrences.is_empty() && results.generated_skipped.is_none() {
        return;
    }

    if results.generated_skipped.is_some() {
        let snapshot_generated: std::collections::HashSet<&str> = snapshot
            .files
            .iter()
            .filter(|f| f.is_generated)
            .map(|f| f.path.as_str())
            .collect();
        if !snapshot_generated.is_empty() {
            let mut kept = Vec::new();
            let mut newly_skipped = 0;
            for occ in results.occurrences.drain(..) {
                if snapshot_generated.contains(occ.file.as_str()) {
                    newly_skipped += 1;
                } else {
                    kept.push(occ);
                }
            }
            if newly_skipped > 0 {
                if let Some(ref mut n) = results.generated_skipped {
                    *n += newly_skipped;
                }
                results.occurrences = kept;
                results.total = results.occurrences.len();
                results.emitted = results.total;
                let mut seen = std::collections::BTreeSet::new();
                for occ in &results.occurrences {
                    seen.insert(occ.file.clone());
                }
                results.files_matched = seen.len();
                results.refresh_coverage_line();
            } else {
                results.occurrences = kept;
            }
        }
    }

    if results.occurrences.is_empty() || results.query.is_empty() {
        return;
    }

    let ignored_files: std::collections::HashSet<&str> = snapshot
        .files
        .iter()
        .filter(|f| f.ignored)
        .map(|f| f.path.as_str())
        .collect();
    let files_by_path: std::collections::HashMap<&str, &FileAnalysis> = snapshot
        .files
        .iter()
        .map(|file| (file.path.as_str(), file))
        .collect();

    let fan_in = file_fan_in(snapshot);
    let mut index = SnapshotOccurrenceIndex::new(snapshot, &results.query, &results.occurrences);
    // read-back cache of `#[cfg(test)]`-gated inline module line ranges,
    // keyed by file. Populated lazily (disk read) only for Rust production
    // hits, since that is the only shape this can affect.
    let mut cfg_test_ranges_cache: std::collections::HashMap<String, Vec<(usize, usize)>> =
        std::collections::HashMap::new();
    // Occurrence paths are root-relative; resolving them against the process
    // cwd only works when the caller happens to sit in the scanned repo. The
    // snapshot knows its own roots — use them.
    let snapshot_roots: Vec<std::path::PathBuf> = snapshot
        .metadata
        .roots
        .iter()
        .map(std::path::PathBuf::from)
        .collect();
    // One entry per file, not per hit: binding reads the file and resolves
    // every symbol in it, so a file with K hits was bound K times.
    let mut span_files: Vec<String> = results
        .occurrences
        .iter()
        .map(|occ| occ.file.clone())
        .collect();
    span_files.sort_unstable();
    span_files.dedup();
    index.bind_proven_spans(&span_files, &snapshot_roots);
    for occ in &mut results.occurrences {
        occ.definition_candidates = index.definition_candidates.clone();
        // Symbol-table role first so resolve_occurrence sees the corrected role.
        index.reclassify_role(occ);
        occ.enclosing_symbol = index.enclosing_symbol(occ);
        occ.resolved_definition = index.resolve_occurrence(occ);
        occ.ignored = !ignored_files.is_empty() && ignored_files.contains(occ.file.as_str());
        occ.semantic_label = files_by_path
            .get(occ.file.as_str())
            .and_then(|file| semantic_label_for(file, occ));

        // A file the snapshot already proved to be a test module (declared
        // only as `#[cfg(test)] mod name;` by its parent, promoted by
        // `promote_cfg_test_only_modules`) is test-scoped even though its own
        // path reads as production.
        if occ.scope_classification == ScopeClassification::Production
            && files_by_path
                .get(occ.file.as_str())
                .is_some_and(|file| file.is_test)
        {
            occ.scope_classification = ScopeClassification::Test;
        }

        // a hit lexically inside an inline `#[cfg(test)] mod tests { .. }`
        // is test-scoped even though the file it lives in is production.
        if occ.scope_classification == ScopeClassification::Production && occ.file.ends_with(".rs")
        {
            let ranges = cfg_test_ranges_cache
                .entry(occ.file.clone())
                .or_insert_with(|| {
                    let path = std::path::Path::new(&occ.file);
                    let content = if path.is_absolute() {
                        crate::fs_utils::read_source_file(path).ok()
                    } else {
                        snapshot_roots
                            .iter()
                            .map(|root| root.join(path))
                            .find(|candidate| candidate.is_file())
                            .and_then(|candidate| crate::fs_utils::read_source_file(candidate).ok())
                            // Rootless fixture snapshots keep the old cwd
                            // behavior as a last resort.
                            .or_else(|| crate::fs_utils::read_source_file(path).ok())
                    };
                    content
                        .map(|content| cfg_test_line_ranges(&content))
                        .unwrap_or_default()
                });
            if ranges
                .iter()
                .any(|(start, end)| occ.line >= *start && occ.line <= *end)
            {
                occ.scope_classification = ScopeClassification::Test;
            }
        }
    }

    // symbol-scoped usage counts, computed AFTER every occurrence's
    // `resolved_definition` is settled — a definition site does not count as
    // its own usage, so an unused export reads 0, not the file's fan-in.
    let mut symbol_usage_counts: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    for occ in &results.occurrences {
        if occ.match_role == MatchRole::Definition {
            continue;
        }
        if let Some(def) = occ.resolved_definition.as_ref() {
            *symbol_usage_counts
                .entry(def.symbol_id.clone())
                .or_default() += 1;
        }
    }
    for occ in &mut results.occurrences {
        occ.enclosing_facts = enclosing_facts_for(occ, &fan_in, &symbol_usage_counts);
    }

    // Role- and scope-dependent rollups must refresh after symbol-table and
    // test-scope reclassification, or the summary contradicts its own hits.
    results.scope_classifications = scope_classification_counts(&results.occurrences);
    results.role_summary = role_summary(&results.occurrences);
    results.hit_shape = hit_shape(&results.occurrences);
    results.file_context = file_contexts(snapshot, &results.occurrences);
    results.suggested_next = suggested_next(&results.query, &results.occurrences);
    results.namesakes = index.namesakes();
}

/// a short, snapshot-proven label joined from an existing
/// `FileAnalysis` record whose line matches `occ`, or a coarse file-level
/// fact when no line-exact record applies. Every branch reads a field the
/// analyzer already extracted — never a guess.
fn semantic_label_for(file: &FileAnalysis, occ: &LiteralOccurrence) -> Option<String> {
    if let Some(route) = file.routes.iter().find(|route| route.line == occ.line) {
        return Some(match &route.path {
            Some(path) => format!("route:{} {}", route.method, path),
            None => format!("route:{}", route.method),
        });
    }
    if let Some(log) = file.log_messages.iter().find(|log| log.line == occ.line) {
        return Some(format!("log:{:?}", log.level).to_ascii_lowercase());
    }
    if let Some(event) = file
        .event_emits
        .iter()
        .chain(file.event_listens.iter())
        .find(|event| event.line == occ.line)
    {
        return Some(format!("event:{} {}", event.kind, event.name));
    }
    if let Some(command) = file
        .command_calls
        .iter()
        .find(|command| command.line == occ.line)
    {
        return Some(format!("command:{}", command.name));
    }
    if file
        .dynamic_imports
        .iter()
        .any(|target| target.contains(occ.matched_text.as_str()))
    {
        return Some("dynamic_import".to_string());
    }
    if file.is_test {
        return Some("test_file".to_string());
    }
    None
}

/// Count import-edge fan-in per file from the snapshot graph.
///
/// `implicit_symbol` edges (Swift module-scope guesses) are excluded so
/// enclosing_facts fan-in matches hub/metrics truth — never
/// report module-cluster size as "fan-in".
fn file_fan_in(snapshot: &Snapshot) -> std::collections::HashMap<String, usize> {
    let mut fan_in: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for edge in &snapshot.edges {
        if edge.is_implicit_symbol() {
            continue;
        }
        *fan_in.entry(edge.to.clone()).or_default() += 1;
    }
    fan_in
}

fn enclosing_facts_for(
    occ: &LiteralOccurrence,
    fan_in: &std::collections::HashMap<String, usize>,
    symbol_usage_counts: &std::collections::HashMap<String, usize>,
) -> Option<EnclosingFacts> {
    let enclosing = occ.enclosing_symbol.as_ref()?;
    // File-level fallback anchors are not structural insight.
    if enclosing.kind == "file" {
        return None;
    }
    let exported = occ.definition_candidates.iter().any(|def| {
        def.file == enclosing.file
            && def.name == enclosing.name
            && (def.line.is_none() || def.line == enclosing.line)
    }) || occ
        .resolved_definition
        .as_ref()
        .is_some_and(|def| def.symbol_id == enclosing.symbol_id)
        || (occ.match_role == MatchRole::Definition
            && enclosing.name == occ.matched_text
            && enclosing.line == Some(occ.line));
    // file fan-in is not evidence about THIS symbol's usage — a
    // 4-importer file can still export a symbol nobody calls.
    let symbol_usages = occ
        .resolved_definition
        .as_ref()
        .and_then(|def| symbol_usage_counts.get(&def.symbol_id).copied())
        .unwrap_or(0);
    Some(EnclosingFacts {
        fan_in: fan_in.get(&occ.file).copied().unwrap_or(0),
        exported,
        symbol_kind: Some(enclosing.kind.clone()),
        symbol_usages,
        authority: "loctree_derived",
    })
}

/// 1-indexed inclusive line ranges of `#[cfg(test)]`-gated inline modules
/// (`#[cfg(test)] mod tests { .. }`) in Rust source text.
///
/// As in the Rust preprocessor, walk one character at a time. This function
/// records line spans instead of stripped content. External module
/// declarations (`#[cfg(test)] mod foo;`) carry no body lines and are not
/// included.
pub(crate) fn cfg_test_line_ranges(content: &str) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut chars = content.chars().peekable();
    let mut in_cfg_test_attr = false;
    let mut attr_start_line = 0usize;
    let mut line = 1usize;

    while let Some(ch) = chars.next() {
        if ch == '#' && chars.peek() == Some(&'[') {
            let start_line = line;
            let mut attr = String::from("#");
            for next in chars.by_ref() {
                attr.push(next);
                if next == '\n' {
                    line += 1;
                }
                if next == ']' {
                    break;
                }
            }

            let attr_inner = attr.trim();
            if attr_inner.starts_with("#[cfg(test)")
                || (attr_inner.starts_with("#[cfg(all(") && attr_inner.contains("test"))
            {
                in_cfg_test_attr = true;
                attr_start_line = start_line;
            }
            continue;
        }

        if ch == '\n' {
            line += 1;
        }

        if in_cfg_test_attr {
            if ch.is_whitespace() {
                continue;
            }

            if ch == 'm' {
                let mut keyword = String::from("m");
                while let Some(&next) = chars.peek() {
                    if next.is_alphabetic() || next == '_' {
                        keyword.push(chars.next().unwrap());
                    } else {
                        break;
                    }
                }

                if keyword == "mod" {
                    let mut found_body = false;
                    for next in chars.by_ref() {
                        if next == '\n' {
                            line += 1;
                        }
                        if next == ';' {
                            break;
                        }
                        if next == '{' {
                            found_body = true;
                            let mut depth = 1;
                            for inner in chars.by_ref() {
                                if inner == '\n' {
                                    line += 1;
                                }
                                match inner {
                                    '{' => depth += 1,
                                    '}' => {
                                        depth -= 1;
                                        if depth == 0 {
                                            break;
                                        }
                                    }
                                    _ => {}
                                }
                            }
                            break;
                        }
                    }
                    if found_body {
                        ranges.push((attr_start_line, line));
                    }
                }
            }
            in_cfg_test_attr = false;
            continue;
        }
    }

    ranges
}

pub fn attach_near_matches(results: &mut OccurrenceResults, analyses: &[FileAnalysis]) {
    if results.total == 0 {
        results.near_matches = near_symbol_matches(&results.query, analyses);
    }
}

const MAX_NEAR_MATCHES: usize = 8;

pub fn near_symbol_matches(query: &str, analyses: &[FileAnalysis]) -> Vec<NearMatch> {
    let query = query.trim();
    if query.is_empty() {
        return Vec::new();
    }
    let query_lower = query.to_ascii_lowercase();
    let mut matches = Vec::new();
    let mut seen = std::collections::BTreeSet::new();

    for analysis in analyses {
        for export in &analysis.exports {
            push_near_match(
                &mut matches,
                &mut seen,
                &query_lower,
                &export.name,
                &analysis.path,
                export.line,
                &export.kind,
            );
        }
        for local in &analysis.local_symbols {
            push_near_match(
                &mut matches,
                &mut seen,
                &query_lower,
                &local.name,
                &analysis.path,
                local.line,
                &local.kind,
            );
        }
    }

    matches.sort_by(|a, b| {
        match_rank(a.match_kind)
            .cmp(&match_rank(b.match_kind))
            .then(a.symbol.len().cmp(&b.symbol.len()))
            .then(a.symbol.cmp(&b.symbol))
            .then(a.file.cmp(&b.file))
            .then(a.line.cmp(&b.line))
    });
    matches.truncate(MAX_NEAR_MATCHES);
    matches
}

fn push_near_match(
    matches: &mut Vec<NearMatch>,
    seen: &mut std::collections::BTreeSet<(String, String, Option<usize>, String)>,
    query_lower: &str,
    symbol: &str,
    file: &str,
    line: Option<usize>,
    kind: &str,
) {
    let symbol_lower = symbol.to_ascii_lowercase();
    if symbol_lower == query_lower {
        return;
    }
    let match_kind = if symbol_lower.starts_with(query_lower) {
        "prefix"
    } else if symbol_lower.contains(query_lower) {
        "substring"
    } else if is_fuzzy_near_match(query_lower, &symbol_lower) {
        "fuzzy"
    } else {
        return;
    };
    let key = (symbol.to_string(), file.to_string(), line, kind.to_string());
    if !seen.insert(key) {
        return;
    }
    matches.push(NearMatch {
        symbol: symbol.to_string(),
        file: file.to_string(),
        line,
        kind: kind.to_string(),
        match_kind,
        source: "symbol_table",
    });
}

fn match_rank(kind: &str) -> u8 {
    match kind {
        "prefix" => 0,
        "substring" => 1,
        "fuzzy" => 2,
        _ => 3,
    }
}

fn is_fuzzy_near_match(query_lower: &str, symbol_lower: &str) -> bool {
    if query_lower.len() < 4 {
        return false;
    }
    let distance = levenshtein(query_lower, symbol_lower);
    let max_distance = if query_lower.len() >= 12 { 3 } else { 2 };
    distance > 0 && distance <= max_distance
}

/// Build per-file importer/consumer context from the snapshot's canonical import
/// edges. Every hit-carrying file is emitted — files without a proven edge
/// (docs, resources, scan-only surfaces) still contribute hit count and scope
/// classification, which is real context for a prose/doc query (lift
/// loss: prose hits lived only in edge-less files, so `file_context` came back
/// empty). Both consumer and dependency lists are emitted in full without
/// silent truncation. The edge graph here is the exact same `snapshot.edges`
/// adjacency `loct slice`/`impact` read, so the literal surface never disagrees
/// with the structural one.
fn file_contexts(snapshot: &Snapshot, occurrences: &[LiteralOccurrence]) -> Vec<FileContext> {
    // Forward (dependencies) and reverse (consumers) adjacency, keyed by a
    // normalized path so `./`-prefixed and back-slashed edge paths still match
    // the occurrence file paths.
    let norm = |p: &str| p.trim_start_matches("./").replace('\\', "/");
    let files_by_norm_path: std::collections::HashMap<String, &FileAnalysis> = snapshot
        .files
        .iter()
        .map(|fa| (norm(&fa.path), fa))
        .collect();

    // Hit-carrying files in first-seen order, with per-file counts + file-level scope.
    // An individual occurrence inside an inline `#[cfg(test)] mod tests { .. }`
    // carries `occ.scope_classification == Test`, while the file itself stays
    // `Production` unless path conventions or `FileAnalysis.is_test` classify
    // the whole file as test-scoped.
    let mut order: Vec<String> = Vec::new();
    let mut hits: std::collections::HashMap<String, (usize, ScopeClassification)> =
        std::collections::HashMap::new();
    for occ in occurrences {
        let entry = hits.entry(occ.file.clone()).or_insert_with(|| {
            order.push(occ.file.clone());
            let key = norm(&occ.file);
            let mut file_scope = scope_classification(&occ.file, None);
            if file_scope == ScopeClassification::Production
                && files_by_norm_path.get(&key).is_some_and(|fa| fa.is_test)
            {
                file_scope = ScopeClassification::Test;
            } else if file_scope == ScopeClassification::Unknown
                && occ.scope_classification == ScopeClassification::Production
            {
                file_scope = ScopeClassification::Production;
            }
            (0, file_scope)
        });
        entry.0 += 1;
    }

    let mut imported_by: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
    let mut imports: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
    for edge in &snapshot.edges {
        imported_by
            .entry(norm(&edge.to))
            .or_default()
            .push(edge.from.clone());
        imports
            .entry(norm(&edge.from))
            .or_default()
            .push(edge.to.clone());
    }

    let mut out = Vec::new();
    for file in order {
        let key = norm(&file);
        let (hit_count, scope) = hits
            .get(&file)
            .copied()
            .unwrap_or((0, ScopeClassification::Unknown));
        let mut consumers = imported_by.get(&key).cloned().unwrap_or_default();
        let mut deps = imports.get(&key).cloned().unwrap_or_default();
        consumers.sort();
        consumers.dedup();
        deps.sort();
        deps.dedup();
        out.push(FileContext {
            file,
            scope_classification: scope,
            hits: hit_count,
            imported_by: consumers,
            imports: deps,
            truncated: false,
        });
    }
    out
}

struct SnapshotOccurrenceIndex {
    query: String,
    definition_candidates: Vec<SymbolAnchor>,
    local_bindings: std::collections::HashMap<String, Vec<SymbolAnchor>>,
    imports: std::collections::HashMap<String, SymbolAnchor>,
    import_sites:
        std::collections::HashMap<String, std::collections::BTreeMap<usize, Option<SymbolAnchor>>>,
    enclosing: std::collections::HashMap<String, Vec<SymbolAnchor>>,
    /// Proven inclusive end line for each enclosing symbol, parallel to
    /// `enclosing`. Missing or unproven extents own only the declaration line.
    span_ends: std::collections::HashMap<String, Vec<Option<usize>>>,
    /// `FileAnalysis::language` per snapshot path. Used to gate the global
    /// same-name-uniqueness fallback in [`Self::resolve_occurrence`] so a
    /// shell `x=` never resolves to a same-named Python definition just
    /// because it happens to be the only one in the snapshot.
    languages: std::collections::HashMap<String, String>,
    /// Forward import-edge targets per file (`from` -> set of `to`), mirroring
    /// [`file_fan_in`]'s source but keyed the other direction. Used by the
    /// same fallback gate: a proven edge from the occurrence's file to the
    /// candidate's file is enough to trust the fallback even across languages.
    edge_targets: std::collections::HashMap<String, std::collections::HashSet<String>>,
    /// `(occurrence_file, qualifier_identifier) -> target_file` for path-qualified
    /// call sites (`diff::analyze(x)` in a file with `mod diff;`). Built once
    /// from the queried sites' imports (including Rust `mod` declarations) via
    /// [`rust_import_target_path`] so [`Self::qualified_definition`] can narrow
    /// `definition_candidates` to the qualifier's own module before falling
    /// back to global same-name uniqueness.
    qualifier_targets: std::collections::HashMap<(String, String), String>,
}

/// A Swift computed property (`var body: some View {`) owns a brace body even
/// though its symbol kind is `var`. Only the declaration-line shape counts: a
/// type annotation and an opening brace with no `=` initializer before it.
/// Stored properties (`var count: Int = 0`, `var f: () -> Void = {}`) never
/// qualify, so they cannot swallow the members that follow them.
fn swift_computed_property_at(lines: Option<&[&str]>, line: usize) -> bool {
    let Some(text) = lines.and_then(|lines| lines.get(line.checked_sub(1)?).copied()) else {
        return false;
    };
    let Some(after_var) = text
        .match_indices("var")
        .find(|(at, _)| {
            let before = text[..*at].chars().next_back();
            let after = text[at + 3..].chars().next();
            !before.is_some_and(|c| c.is_alphanumeric() || c == '_')
                && after.is_some_and(char::is_whitespace)
        })
        .map(|(at, _)| &text[at + 3..])
    else {
        return false;
    };
    let Some(brace) = after_var.find('{') else {
        return false;
    };
    let head = &after_var[..brace];
    head.contains(':') && !head.contains('=')
}

fn symbol_owns_body(kind: &str) -> bool {
    matches!(
        kind,
        "function"
            | "func"
            | "method"
            | "class"
            | "struct"
            | "enum"
            | "trait"
            | "impl"
            | "interface"
            | "module"
            | "type"
            | "component"
            | "closure"
    )
}

impl SnapshotOccurrenceIndex {
    fn new(snapshot: &Snapshot, query: &str, occurrences: &[LiteralOccurrence]) -> Self {
        let mut definition_candidates = Vec::new();
        let mut enclosing: std::collections::HashMap<String, Vec<SymbolAnchor>> =
            std::collections::HashMap::new();

        for file in &snapshot.files {
            let mut file_symbols = Vec::new();
            for export in &file.exports {
                let anchor = SymbolAnchor {
                    name: export.name.clone(),
                    file: file.path.clone(),
                    line: export.line,
                    kind: export.kind.clone(),
                    symbol_id: crate::types::SymbolIdV1::from_parts(&file.path, &export.name)
                        .as_str()
                        .to_string(),
                };
                if export.name == query {
                    definition_candidates.push(anchor.clone());
                }
                // A Rust `pub use` has a navigation anchor, but introduces
                // no lexical scope that can enclose hits on the directive.
                if export.kind != "reexport" || !file.path.ends_with(".rs") {
                    file_symbols.push(anchor);
                }
            }
            for local in &file.local_symbols {
                let anchor = SymbolAnchor {
                    name: local.name.clone(),
                    file: file.path.clone(),
                    line: local.line,
                    kind: local.kind.clone(),
                    symbol_id: format!(
                        "{}::local::{}::{}",
                        file.path,
                        local.name,
                        local.line.unwrap_or(0)
                    ),
                };
                file_symbols.push(anchor);
            }
            file_symbols.sort_by(|a, b| a.line.cmp(&b.line).then_with(|| a.name.cmp(&b.name)));
            enclosing.insert(file.path.clone(), file_symbols);
        }

        definition_candidates.sort_by(|a, b| {
            a.file
                .cmp(&b.file)
                .then_with(|| a.line.cmp(&b.line))
                .then_with(|| a.kind.cmp(&b.kind))
        });
        definition_candidates
            .dedup_by(|a, b| a.file == b.file && a.line == b.line && a.name == b.name);

        let mut local_bindings: std::collections::HashMap<String, Vec<SymbolAnchor>> =
            std::collections::HashMap::new();
        for occ in occurrences {
            if occ.match_role == MatchRole::LocalBinding {
                // The lexical scanner initially buckets private declaration
                // shapes as bindings too. Do not let an indexed private item
                // create a fictitious `let` shadow for every later reference.
                if derive_match_role(
                    lang_of_path(&occ.file),
                    OccurrenceKind::Identifier,
                    &occ.context,
                    &occ.matched_text,
                    occ.column,
                ) == MatchRole::Definition
                    && enclosing.get(&occ.file).is_some_and(|symbols| {
                        symbols.iter().any(|symbol| {
                            symbol.name == query
                                && symbol.line == Some(occ.line)
                                && local_item_definition(&symbol.kind)
                        })
                    })
                {
                    continue;
                }
                local_bindings
                    .entry(occ.file.clone())
                    .or_default()
                    .push(SymbolAnchor {
                        name: occ.matched_text.clone(),
                        file: occ.file.clone(),
                        line: Some(occ.line),
                        kind: "local_binding".to_string(),
                        symbol_id: format!(
                            "{}::local::{}::{}:{}",
                            occ.file, occ.matched_text, occ.line, occ.column
                        ),
                    });
            }
        }
        for bindings in local_bindings.values_mut() {
            bindings.sort_by(|a, b| {
                a.line
                    .cmp(&b.line)
                    .then_with(|| a.symbol_id.cmp(&b.symbol_id))
            });
        }

        let mut queried_qualifiers: std::collections::HashMap<
            &str,
            std::collections::HashSet<String>,
        > = std::collections::HashMap::new();
        for occ in occurrences {
            if let Some(column) = context_match_column(&occ.context, occ.column, &occ.matched_text)
                && let Some(qualifier) = qualifier_before(&occ.context, column)
            {
                queried_qualifiers
                    .entry(occ.file.as_str())
                    .or_default()
                    .insert(qualifier);
            }
        }
        let mut imports = std::collections::HashMap::new();
        let mut import_sites: std::collections::HashMap<
            String,
            std::collections::BTreeMap<usize, Option<SymbolAnchor>>,
        > = std::collections::HashMap::new();
        let mut qualifier_targets: std::collections::HashMap<(String, String), String> =
            std::collections::HashMap::new();
        for file in &snapshot.files {
            for import in &file.imports {
                // Resolve only qualifiers this query can consume, not every
                // import in the snapshot through the Rust module fallback.
                if let Some(qualifiers) = queried_qualifiers.get(file.path.as_str())
                    && import.symbols.iter().any(|symbol| {
                        qualifiers.contains(symbol.alias.as_deref().unwrap_or(&symbol.name))
                    })
                    && let Some(target_path) = rust_import_target_path(snapshot, &file.path, import)
                {
                    for symbol in &import.symbols {
                        if !qualifiers.contains(symbol.alias.as_deref().unwrap_or(&symbol.name)) {
                            continue;
                        }
                        let qualifier = symbol.alias.clone().unwrap_or_else(|| symbol.name.clone());
                        qualifier_targets
                            .entry((file.path.clone(), qualifier))
                            .or_insert_with(|| target_path.clone());
                    }
                }

                let definition = import_mentions(import, query)
                    .then(|| resolve_import_definition(snapshot, file, import, query))
                    .flatten();
                if let Some(line) = import.line {
                    // A proven import hit belongs to its own declaration, not
                    // the first same-name import elsewhere in the file. Keep
                    // unresolved declarations as barriers; same-line clauses
                    // cannot be distinguished by snapshot line facts alone.
                    import_sites
                        .entry(file.path.clone())
                        .or_default()
                        .entry(line)
                        .and_modify(|site| *site = None)
                        .or_insert_with(|| definition.clone());
                }
                if let Some(def) = definition {
                    imports.entry(file.path.clone()).or_insert(def);
                }
            }
        }

        let languages: std::collections::HashMap<String, String> = snapshot
            .files
            .iter()
            .map(|file| (file.path.clone(), file.language.clone()))
            .collect();

        let mut edge_targets: std::collections::HashMap<String, std::collections::HashSet<String>> =
            std::collections::HashMap::new();
        for edge in &snapshot.edges {
            edge_targets
                .entry(edge.from.clone())
                .or_default()
                .insert(edge.to.clone());
        }

        Self {
            query: query.to_string(),
            definition_candidates,
            local_bindings,
            imports,
            import_sites,
            enclosing,
            languages,
            edge_targets,
            qualifier_targets,
            span_ends: std::collections::HashMap::new(),
        }
    }

    fn bind_proven_spans(&mut self, files: &[String], roots: &[std::path::PathBuf]) {
        for file in files {
            // Many literal hits share a file. Bind its frozen source generation
            // once for this query instead of re-parsing every body per hit.
            if self.span_ends.contains_key(file) {
                continue;
            }
            let Some(symbols) = self.enclosing.get(file) else {
                continue;
            };
            let path = std::path::Path::new(file);
            let content = if path.is_absolute() {
                crate::fs_utils::read_source_file(path).ok()
            } else {
                roots
                    .iter()
                    .map(|root| root.join(path))
                    .find(|candidate| candidate.is_file())
                    .and_then(|candidate| crate::fs_utils::read_source_file(candidate).ok())
                    .or_else(|| crate::fs_utils::read_source_file(path).ok())
            };
            let language = std::path::Path::new(file)
                .extension()
                .and_then(|ext| ext.to_str())
                .unwrap_or("");
            // Split once per file. Every symbol below indexes into these
            // lines; re-splitting per symbol cost symbols × lines.
            let lines: Option<Vec<&str>> =
                content.as_deref().map(|source| source.lines().collect());
            let ends = symbols
                .iter()
                .map(|symbol| {
                    let start = symbol.line?;
                    if !symbol_owns_body(&symbol.kind)
                        && !(language == "swift"
                            && symbol.kind == "var"
                            && swift_computed_property_at(lines.as_deref(), start))
                    {
                        return Some(start);
                    }
                    lines
                        .as_deref()
                        .and_then(|lines| crate::body::proven_body_end_line(lines, start, language))
                        .or(Some(start))
                })
                .collect();
            self.span_ends.insert(file.clone(), ends);
        }
    }

    fn enclosing_symbol(&self, occ: &LiteralOccurrence) -> Option<SymbolAnchor> {
        let symbols = self.enclosing.get(&occ.file);
        let ends = self.span_ends.get(&occ.file);
        let mut best: Option<(usize, SymbolAnchor)> = None;
        if let Some(symbols) = symbols {
            for (index, symbol) in symbols.iter().enumerate() {
                let Some(start) = symbol.line else {
                    continue;
                };
                if start > occ.line {
                    continue;
                }
                let end = ends
                    .and_then(|ends| ends.get(index).copied())
                    .flatten()
                    .unwrap_or(start);
                if occ.line > end {
                    continue;
                }
                let span = end.saturating_sub(start);
                if best.as_ref().is_none_or(|(best_span, _)| span < *best_span) {
                    best = Some((span, symbol.clone()));
                }
            }
        }
        best.map(|(_, symbol)| symbol).or_else(|| {
            Some(SymbolAnchor {
                name: occ.file.clone(),
                file: occ.file.clone(),
                line: None,
                kind: "file".to_string(),
                symbol_id: occ.file.clone(),
            })
        })
    }

    fn resolve_occurrence(&self, occ: &LiteralOccurrence) -> Option<SymbolAnchor> {
        match occ.match_role {
            MatchRole::Definition => self
                .definition_candidates
                .iter()
                .find(|def| def.file == occ.file && def.line == Some(occ.line))
                .cloned()
                .or_else(|| {
                    // Line numbers can drift one off in rare extractors; fall
                    // back to same-file unique definition when proven.
                    self.definition_at_file(&occ.file)
                })
                .or_else(|| {
                    self.local_symbol_at_line(&occ.file, occ.line)
                        .filter(|symbol| local_item_definition(&symbol.kind))
                        .cloned()
                }),
            MatchRole::LocalBinding => None,
            MatchRole::Import => self
                .import_sites
                .get(&occ.file)
                .and_then(|sites| sites.range(..=occ.line).next_back())
                .map(|(_, definition)| definition.clone())
                .unwrap_or_else(|| self.imports.get(&occ.file).cloned()),
            MatchRole::Reference | MatchRole::Mutation | MatchRole::FieldEmission => self
                .qualified_definition(occ)
                .or_else(|| self.local_binding_before(occ))
                .or_else(|| self.imports.get(&occ.file).cloned())
                .or_else(|| self.definition_at_file(&occ.file))
                .or_else(|| {
                    // Snapshot-wide uniqueness is not evidence on its own: a
                    // shell `runtime_root=` and a Python `def runtime_root`
                    // are unrelated just because they share a name — and a
                    // Python kwarg `runtime_root=...` in an unrelated file is
                    // equally unrelated even though the language matches.
                    // Only trust the sole candidate over a proven import/edge,
                    // or same language when the hit actually LOOKS like a call
                    // of that name.
                    (self.definition_candidates.len() == 1)
                        .then(|| self.definition_candidates.first().cloned())
                        .flatten()
                        .filter(|def| {
                            self.has_edge(&occ.file, &def.file)
                                || (self.same_language(&occ.file, &def.file)
                                    && occ.context.contains(&format!("{}(", occ.matched_text)))
                        })
                }),
            _ => None,
        }
    }

    /// do the occurrence's file and the candidate's file share a
    /// known language, per the snapshot's own `FileAnalysis::language`?
    /// `false` whenever either side's language is unknown to the snapshot —
    /// absence of proof is not proof of a match.
    fn same_language(&self, occ_file: &str, candidate_file: &str) -> bool {
        match (
            self.languages.get(occ_file),
            self.languages.get(candidate_file),
        ) {
            (Some(a), Some(b)) => !a.is_empty() && a == b,
            _ => false,
        }
    }

    /// is there a proven snapshot import edge from `from` to `to`?
    fn has_edge(&self, from: &str, to: &str) -> bool {
        self.edge_targets
            .get(from)
            .is_some_and(|targets| targets.contains(to))
    }

    /// resolve a path-qualified call/reference (`diff::analyze(x)`) by
    /// reading the `<qualifier>::` prefix straight off the occurrence's own
    /// line, mapping that qualifier to the file it names (via
    /// `qualifier_targets`, built from the occurrence file's own imports —
    /// including Rust `mod` declarations), and narrowing
    /// `definition_candidates` to that one file before any snapshot-wide
    /// fallback runs. `None` when there is no qualifier, the qualifier is not
    /// one of this file's imports, or the target file does not carry exactly
    /// one matching definition.
    fn qualified_definition(&self, occ: &LiteralOccurrence) -> Option<SymbolAnchor> {
        let column = context_match_column(&occ.context, occ.column, &occ.matched_text)?;
        let qualifier = qualifier_before(&occ.context, column)?;
        let target_path = self.qualifier_targets.get(&(occ.file.clone(), qualifier))?;
        let mut matches = self
            .definition_candidates
            .iter()
            .filter(|def| &def.file == target_path && def.name == self.query);
        let first = matches.next()?.clone();
        if matches.next().is_none() {
            Some(first)
        } else {
            // More than one same-name definition in the qualifier's own
            // target file — refuse to pick, same discipline as
            // `definition_at_file`.
            None
        }
    }

    /// when this query's name resolves to more than one distinct,
    /// unconnected definition, that is not resolver ambiguity — those are
    /// separate entities. `None` when fewer than two distinct files define
    /// the name, or when any two candidate files are joined by a proven
    /// import edge (more likely a re-export chain than true namesakes).
    fn namesakes(&self) -> Option<NamesakesVerdict> {
        let mut files: Vec<String> = self
            .definition_candidates
            .iter()
            .map(|def| def.file.clone())
            .collect();
        files.sort();
        files.dedup();
        if files.len() < 2 {
            return None;
        }
        // One connected pair must not veto the verdict for the whole set:
        // prview's 4 `analyze` definitions include a mod.rs->diff.rs edge,
        // yet the other two files are still separate entities. Group the
        // candidate files by proven edges (either direction) and fire when
        // at least two unconnected groups remain.
        let mut group: Vec<usize> = (0..files.len()).collect();
        fn root(group: &mut [usize], mut i: usize) -> usize {
            while group[i] != i {
                group[i] = group[group[i]];
                i = group[i];
            }
            i
        }
        for a in 0..files.len() {
            for b in (a + 1)..files.len() {
                if self.has_edge(&files[a], &files[b]) || self.has_edge(&files[b], &files[a]) {
                    let (ra, rb) = (root(&mut group, a), root(&mut group, b));
                    group[ra] = rb;
                }
            }
        }
        let mut components: Vec<usize> = (0..files.len()).map(|i| root(&mut group, i)).collect();
        components.sort_unstable();
        components.dedup();
        if components.len() < 2 {
            return None;
        }
        Some(NamesakesVerdict {
            distinct_definitions: self.definition_candidates.len(),
            files,
            note: "same name resolves to distinct, unconnected definitions across files — separate entities, not one ambiguous symbol",
        })
    }

    /// When the snapshot symbol table proves this hit *is* the definition
    /// (export or local symbol of the query at this file+line), upgrade
    /// `match_role` so role_summary / hit_shape stop lying.
    ///
    /// Non-code and import roles stay untouched — those are already
    /// high-confidence lexical facts.
    fn reclassify_role(&self, occ: &mut LiteralOccurrence) {
        if matches!(
            occ.match_role,
            MatchRole::Comment
                | MatchRole::StringLiteral
                | MatchRole::DataAttribute
                | MatchRole::StyleProperty
                | MatchRole::ClassToken
                | MatchRole::StyleVariable
                | MatchRole::Import
        ) {
            return;
        }

        if hit_is_construction(
            lang_of_path(&occ.file),
            &occ.context,
            &occ.matched_text,
            occ.column,
        ) {
            if !matches!(
                occ.match_role,
                MatchRole::Mutation | MatchRole::FieldEmission
            ) {
                occ.match_role = MatchRole::Reference;
            }
            return;
        }

        // Exact definition site from the export table.
        if let Some(def) = self.definition_at_line(&occ.file, occ.line) {
            occ.match_role = MatchRole::Definition;
            occ.confidence = MatchConfidence::High;
            // Keep occurrence_kind lexical; role is the agent-facing claim.
            let _ = def;
            return;
        }

        // Local (non-export) symbol table entry at this line.
        if let Some(symbol) = self.local_symbol_at_line(&occ.file, occ.line) {
            // Don't demote a proven mutation on the same line.
            if matches!(
                occ.match_role,
                MatchRole::Mutation | MatchRole::FieldEmission
            ) {
                return;
            }
            // Private items are still definitions. Visibility is not a
            // binding kind: demoting `struct Request` to LocalBinding erased
            // its definition from find's role summary and entity navigation.
            if local_item_definition(&symbol.kind) {
                // A one-line private function can contain its own call.
                // File+line identifies the item, not every same-name token.
                if derive_match_role(
                    lang_of_path(&occ.file),
                    OccurrenceKind::Identifier,
                    &occ.context,
                    &occ.matched_text,
                    occ.column,
                ) == MatchRole::Definition
                {
                    occ.match_role = MatchRole::Definition;
                    occ.confidence = MatchConfidence::High;
                }
                return;
            }
            occ.match_role = MatchRole::LocalBinding;
            occ.confidence = MatchConfidence::High;
        }
    }

    fn definition_at_line(&self, file: &str, line: usize) -> Option<&SymbolAnchor> {
        self.definition_candidates
            .iter()
            .find(|def| def.file == file && def.line == Some(line))
    }

    fn definition_at_file(&self, file: &str) -> Option<SymbolAnchor> {
        let mut matches = self
            .definition_candidates
            .iter()
            .filter(|def| def.file == file);
        let first = matches.next().cloned()?;
        if matches.next().is_none() {
            Some(first)
        } else {
            // Multiple same-name defs in one file — refuse to pick.
            None
        }
    }

    fn local_symbol_at_line(&self, file: &str, line: usize) -> Option<&SymbolAnchor> {
        self.enclosing.get(file).and_then(|symbols| {
            symbols.iter().find(|symbol| {
                symbol.name == self.query
                    && symbol.line == Some(line)
                    && symbol.symbol_id.contains("::local::")
            })
        })
    }

    fn local_binding_before(&self, occ: &LiteralOccurrence) -> Option<SymbolAnchor> {
        self.local_bindings.get(&occ.file).and_then(|bindings| {
            bindings
                .iter()
                .rfind(|binding| {
                    binding.name == self.query && binding.line.is_some_and(|line| line < occ.line)
                })
                .cloned()
        })
    }
}

fn local_item_definition(kind: &str) -> bool {
    matches!(
        kind,
        "function"
            | "method"
            | "struct"
            | "enum"
            | "trait"
            | "type"
            | "class"
            | "interface"
            | "protocol"
            | "actor"
            | "module"
    )
}

/// Translate an occurrence's full-line 1-based char `column` into the
/// coordinate space of its `context` excerpt. For a short line the two
/// agree; for a windowed long line ([`context_snippet`]) the match always
/// lands right after the `…` prefix, at 1-based char
/// `CONTEXT_WINDOW_CHARS + 2`. Every candidate is verified by re-reading
/// `matched_text` at that spot, so a mistranslation degrades to `None`
/// (conservative) instead of pointing qualifier extraction at unrelated
/// text.
fn context_match_column(context: &str, column: usize, matched_text: &str) -> Option<usize> {
    if matched_text.is_empty() {
        return None;
    }
    let matches_at = |col: usize| {
        let idx = col.checked_sub(1)?;
        let mut tail = context.chars().skip(idx);
        matched_text
            .chars()
            .all(|expected| tail.next() == Some(expected))
            .then_some(col)
    };
    matches_at(column).or_else(|| matches_at(CONTEXT_WINDOW_CHARS + 2))
}

/// Extract the `<qualifier>` immediately preceding a `<qualifier>::<ident>`
/// call/path site on its own line — the text-based part of qualified-call
/// resolution. `column` is a 1-based char column INTO `context` (translate a
/// full-line [`LiteralOccurrence::column`] through [`context_match_column`]
/// first — `context` may be a windowed excerpt of a long line).
/// Returns `None` when the two characters before the match are not
/// `::`, or when no identifier characters precede them: this is deliberately
/// conservative single-line lexical evidence, never a parse.
fn qualifier_before(context: &str, column: usize) -> Option<String> {
    let chars: Vec<char> = context.chars().collect();
    let idx = column.checked_sub(1)?;
    // `idx > chars.len()` guards a column pointing past the excerpt:
    // `context` can be a WINDOWED snippet of a long line (see
    // [`context_snippet`]), so a full-line column may overshoot it. Unguarded
    // indexing here panicked ("index out of bounds: the len is 206 but the
    // index is 314") and one deep qualified hit killed the whole run.
    if idx < 2 || idx > chars.len() || chars[idx - 1] != ':' || chars[idx - 2] != ':' {
        return None;
    }
    let end = idx - 2;
    let mut start = end;
    while start > 0 && (chars[start - 1].is_alphanumeric() || chars[start - 1] == '_') {
        start -= 1;
    }
    if start == end {
        return None;
    }
    let qualifier: String = chars[start..end].iter().collect();
    if qualifier.is_empty() || qualifier.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        return None;
    }
    Some(qualifier)
}

fn import_mentions(import: &ImportEntry, query: &str) -> bool {
    import.symbols.iter().any(|symbol| {
        symbol.name == query || symbol.alias.as_deref().is_some_and(|alias| alias == query)
    }) || import.source.ends_with(query)
        || import.raw_path.contains(query)
        || import.source_raw.contains(query)
}

fn resolve_import_definition(
    snapshot: &Snapshot,
    file: &FileAnalysis,
    import: &ImportEntry,
    query: &str,
) -> Option<SymbolAnchor> {
    let target_path = import
        .resolved_path
        .as_deref()
        .and_then(|path| snapshot_path_for(snapshot, path))
        .or_else(|| rust_import_target_path(snapshot, &file.path, import));
    let target_path = target_path?;
    let query = import
        .symbols
        .iter()
        .find(|symbol| symbol.alias.as_deref() == Some(query))
        .map(|symbol| symbol.name.as_str())
        .unwrap_or(query);
    export_anchor(snapshot, &target_path, query)
        .or_else(|| reexport_anchor(snapshot, &target_path, query))
        .or_else(|| unique_module_export_anchor(snapshot, &target_path, query))
}

fn export_anchor(snapshot: &Snapshot, path: &str, query: &str) -> Option<SymbolAnchor> {
    snapshot.files.iter().find_map(|candidate| {
        (candidate.path == path).then(|| {
            candidate
                .exports
                .iter()
                .find(|export| export.name == query)
                .map(|export| SymbolAnchor {
                    name: export.name.clone(),
                    file: candidate.path.clone(),
                    line: export.line,
                    kind: export.kind.clone(),
                    symbol_id: crate::types::SymbolIdV1::from_parts(&candidate.path, &export.name)
                        .as_str()
                        .to_string(),
                })
        })?
    })
}

fn reexport_anchor(snapshot: &Snapshot, target_path: &str, query: &str) -> Option<SymbolAnchor> {
    let file = snapshot
        .files
        .iter()
        .find(|file| file.path == target_path)?;
    for reexport in &file.reexports {
        match &reexport.kind {
            ReexportKind::Star => {
                let source_path = reexport
                    .resolved
                    .as_deref()
                    .and_then(|path| snapshot_path_for(snapshot, path))
                    .or_else(|| rust_source_target_path(snapshot, &file.path, &reexport.source));
                if let Some(source_path) = source_path
                    && let Some(anchor) = export_anchor(snapshot, &source_path, query)
                {
                    return Some(anchor);
                }
            }
            ReexportKind::Named(names) => {
                let Some((original, _exported)) = names
                    .iter()
                    .find(|(original, exported)| original == query || exported == query)
                else {
                    continue;
                };
                let source_path = reexport
                    .resolved
                    .as_deref()
                    .and_then(|path| snapshot_path_for(snapshot, path))
                    .or_else(|| {
                        rust_reexport_named_source_target_path(
                            snapshot,
                            &file.path,
                            &reexport.source,
                            original,
                        )
                    });
                if let Some(source_path) = source_path
                    && let Some(anchor) = export_anchor(snapshot, &source_path, original)
                {
                    return Some(anchor);
                }
            }
        }
    }
    None
}

fn unique_module_export_anchor(
    snapshot: &Snapshot,
    target_path: &str,
    query: &str,
) -> Option<SymbolAnchor> {
    let module_dir = module_dir_for_path(target_path)?;
    let mut matches: Vec<_> = snapshot
        .files
        .iter()
        .filter(|file| file.path.starts_with(&module_dir) && file.path != target_path)
        .flat_map(|file| {
            file.exports
                .iter()
                .filter(move |export| export.name == query)
                .map(move |export| SymbolAnchor {
                    name: export.name.clone(),
                    file: file.path.clone(),
                    line: export.line,
                    kind: export.kind.clone(),
                    symbol_id: crate::types::SymbolIdV1::from_parts(&file.path, &export.name)
                        .as_str()
                        .to_string(),
                })
        })
        .collect();
    matches.sort_by(|a, b| a.file.cmp(&b.file).then_with(|| a.line.cmp(&b.line)));
    matches.dedup_by(|a, b| a.file == b.file && a.line == b.line && a.name == b.name);
    (matches.len() == 1).then(|| matches.remove(0))
}

fn module_dir_for_path(path: &str) -> Option<String> {
    let normalized = normalize_scope_path(path);
    if let Some(dir) = normalized.strip_suffix("/mod.rs") {
        return Some(format!("{dir}/"));
    }
    normalized
        .strip_suffix(".rs")
        .map(|module| format!("{module}/"))
}

fn snapshot_path_for(snapshot: &Snapshot, path: &str) -> Option<String> {
    let normalized = normalize_scope_path(path);
    snapshot
        .files
        .iter()
        .find(|file| {
            normalize_scope_path(&file.path) == normalized || file.path.ends_with(&normalized)
        })
        .map(|file| file.path.clone())
}

fn rust_import_target_path(
    snapshot: &Snapshot,
    importing_file: &str,
    import: &ImportEntry,
) -> Option<String> {
    let source = if import.source.is_empty() {
        import.raw_path.as_str()
    } else {
        import.source.as_str()
    };
    if let Some(remainder) = source.strip_prefix("mod::") {
        return rust_mod_decl_target_path(snapshot, importing_file, remainder);
    }
    rust_source_target_path(snapshot, importing_file, source)
}

/// Resolve a `mod <name>;` declaration (recorded as an import whose `source`
/// is `mod::<name>` or `mod::path:<explicit path>`, see
/// `analyzer::rust::mod::analyze_rust_file`) to its target file, purely
/// against the already-indexed snapshot paths — never disk I/O. A `mod.rs` /
/// `lib.rs` / `main.rs` declarer keeps its submodules alongside it; any other
/// `foo.rs` keeps them in a sibling `foo/` directory. Falls back to a
/// parent-directory sibling for the common `lib.rs`/`main.rs`-adjacent shape.
fn rust_mod_decl_target_path(
    snapshot: &Snapshot,
    importing_file: &str,
    remainder: &str,
) -> Option<String> {
    let normalized_file = normalize_scope_path(importing_file);
    let mut base: Vec<&str> = normalized_file.split('/').collect();
    let file_name = base.pop().unwrap_or("");

    if let Some(explicit_path) = remainder.strip_prefix("path:") {
        let mut candidate = base.join("/");
        if !candidate.is_empty() {
            candidate.push('/');
        }
        candidate.push_str(explicit_path);
        return snapshot_path_for(snapshot, &candidate);
    }

    let mut search_base = base.clone();
    if file_name != "mod.rs"
        && file_name != "lib.rs"
        && file_name != "main.rs"
        && let Some(stem) = file_name.strip_suffix(".rs")
    {
        search_base.push(stem);
    }

    let mut module_path = search_base.join("/");
    if !module_path.is_empty() {
        module_path.push('/');
    }
    module_path.push_str(remainder);
    let direct = format!("{module_path}.rs");
    let mod_rs = format!("{module_path}/mod.rs");
    if let Some(found) =
        snapshot_path_for(snapshot, &direct).or_else(|| snapshot_path_for(snapshot, &mod_rs))
    {
        return Some(found);
    }

    // Sibling fallback: `lib.rs`/`main.rs` submodules occasionally sit beside
    // a differently-named parent rather than under a same-stem directory.
    let mut sibling_path = base.join("/");
    if !sibling_path.is_empty() {
        sibling_path.push('/');
    }
    sibling_path.push_str(remainder);
    let sibling_direct = format!("{sibling_path}.rs");
    let sibling_mod = format!("{sibling_path}/mod.rs");
    snapshot_path_for(snapshot, &sibling_direct)
        .or_else(|| snapshot_path_for(snapshot, &sibling_mod))
}

fn rust_reexport_named_source_target_path(
    snapshot: &Snapshot,
    importing_file: &str,
    source: &str,
    original: &str,
) -> Option<String> {
    let mut source = source.trim();
    if source
        .rsplit("::")
        .next()
        .is_some_and(|last| last == original)
    {
        source = source
            .rsplit_once("::")
            .map(|(prefix, _)| prefix)
            .unwrap_or(source);
    }
    rust_source_target_path(snapshot, importing_file, source)
}

fn rust_source_target_path(
    snapshot: &Snapshot,
    importing_file: &str,
    source: &str,
) -> Option<String> {
    let mut source = source;
    if let Some((prefix, _)) = source.split_once('{') {
        source = prefix.trim_end_matches("::").trim();
    }
    source = source.trim_end_matches("::*");
    let source = source.trim().trim_end_matches(';').trim_end_matches("::");
    if source.is_empty() || source.starts_with("std::") || source.starts_with("core::") {
        return None;
    }

    let normalized_file = normalize_scope_path(importing_file);
    let mut base: Vec<&str> = normalized_file.split('/').collect();
    let file_name = base.pop().unwrap_or("");
    if file_name == "mod.rs" {
        // `mod.rs` already lives at the current module directory.
    }

    let mut segments: Vec<&str> = source.split("::").filter(|s| !s.is_empty()).collect();
    if segments.first() == Some(&"crate") {
        segments.remove(0);
        base.clear();
        base.push("src");
    } else {
        while segments.first() == Some(&"super") {
            segments.remove(0);
            if file_name == "mod.rs" {
                base.pop();
            }
        }
        if segments.first() == Some(&"self") {
            segments.remove(0);
        }
    }

    if segments.is_empty() {
        return None;
    }

    let mut module_path = base.join("/");
    if !module_path.is_empty() {
        module_path.push('/');
    }
    module_path.push_str(&segments.join("/"));
    let direct = format!("{module_path}.rs");
    let mod_rs = format!("{module_path}/mod.rs");
    snapshot_path_for(snapshot, &direct).or_else(|| snapshot_path_for(snapshot, &mod_rs))
}

fn normalize_scope_path(path: &str) -> String {
    path.trim()
        .replace('\\', "/")
        .trim_start_matches("./")
        .trim_end_matches('/')
        .to_string()
}

/// True when `path` is the selector itself, a file whose path continues the
/// selector (`src/lib` → `src/lib.rs`), or a snapshot file nested under that
/// directory/prefix (`src/cli` → `src/cli/dispatch.rs`).
fn scope_selects_as_prefix(scope: &str, path: &str) -> bool {
    if scope.is_empty() {
        return false;
    }
    if path == scope || path.starts_with(&format!("{scope}/")) {
        return true;
    }
    path.starts_with(scope) && path[scope.len()..].starts_with('.')
}

pub fn path_matches_scope(path: &str, scope: &str) -> bool {
    let path = normalize_scope_path(path);
    let scope = normalize_scope_path(scope);
    if scope.is_empty() {
        return false;
    }
    path == scope || path.ends_with(&format!("/{scope}")) || scope_selects_as_prefix(&scope, &path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proven_spans_are_bound_once_per_query_for_all_hit_files() {
        let fixture = tempfile::tempdir().expect("isolated span fixture");
        let first = "fn first() {\n    new();\n    new();\n}\nfn second() {\n    new();\n}\nconst OUT: fn() = new;\n";
        let second = "fn third() {\n    new();\n}\n";
        std::fs::write(fixture.path().join("one.rs"), first).expect("isolated span fixture");
        std::fs::write(fixture.path().join("two.rs"), second).expect("isolated span fixture");
        let result = scan_files([("one.rs", first), ("two.rs", second)], "new");
        let snapshot: Snapshot = serde_json::from_value(serde_json::json!({
            "metadata": {"roots": [fixture.path()]},
            "files": [
                {"path": "one.rs", "language": "rust", "local_symbols": [
                    {"name": "first", "kind": "function", "line": 1},
                    {"name": "second", "kind": "function", "line": 5}
                ]},
                {"path": "two.rs", "language": "rust", "local_symbols": [
                    {"name": "third", "kind": "function", "line": 1}
                ]}
            ]
        }))
        .expect("isolated span fixture");
        let roots = [fixture.path().to_path_buf()];
        let files = ["one.rs", "one.rs", "two.rs", "one.rs", "two.rs"].map(str::to_string);
        let mut index = SnapshotOccurrenceIndex::new(&snapshot, "new", &result.occurrences);
        index.bind_proven_spans(&files, &roots);
        let bound = index.span_ends.clone();
        assert_eq!(bound["one.rs"], vec![Some(4), Some(7)]);
        assert_eq!(bound["two.rs"], vec![Some(3)]);
        assert_eq!(result.occurrences.len(), 5);
        let owners = result
            .occurrences
            .iter()
            .map(|hit| index.enclosing_symbol(hit).map(|owner| owner.name))
            .collect::<Vec<_>>();
        assert_eq!(
            owners,
            [
                Some("first"),
                Some("first"),
                Some("second"),
                Some("one.rs"),
                Some("third")
            ]
            .map(|name| name.map(str::to_string))
        );
        assert_eq!(
            index
                .enclosing_symbol(&result.occurrences[3])
                .expect("outside-function hit retains its file anchor")
                .kind,
            "file"
        );

        // Later duplicate bindings must keep the source already bound for this
        // query, even if its path is no longer readable as that generation.
        std::fs::write(fixture.path().join("one.rs"), "").expect("isolated span fixture");
        std::fs::write(fixture.path().join("two.rs"), "").expect("isolated span fixture");
        index.bind_proven_spans(&files, &roots);
        assert_eq!(index.span_ends, bound);

        // The bound-source cache belongs to one query, never the next query.
        let mut next = SnapshotOccurrenceIndex::new(&snapshot, "new", &result.occurrences);
        next.bind_proven_spans(&files, &roots);
        assert_ne!(next.span_ends, bound);
    }

    #[test]
    fn private_item_definition_is_not_a_local_let_binding() {
        let source =
            "struct StopCanvasRequest { value: u64 }\nfn use_it(stop: StopCanvasRequest) {}\n";
        let mut result = scan_files([("src/lib.rs", source)], "StopCanvasRequest");
        let snapshot: Snapshot = serde_json::from_value(serde_json::json!({
            "metadata": {},
            "files": [{"path": "src/lib.rs", "language": "rust", "local_symbols": [
                {"name": "StopCanvasRequest", "kind": "struct", "line": 1}
            ]}]
        }))
        .unwrap();
        enrich_with_snapshot(&mut result, &snapshot);
        assert_eq!(result.occurrences[0].match_role, MatchRole::Definition);
        assert_eq!(
            result.occurrences[0]
                .resolved_definition
                .as_ref()
                .unwrap()
                .kind,
            "struct"
        );
        assert_eq!(result.role_summary.as_ref().unwrap().definitions, 1);
        assert_eq!(result.occurrences[1].match_role, MatchRole::Reference);

        let mut same_line =
            scan_files([("src/lib.rs", "fn request() { request(); }\n")], "request");
        let snapshot: Snapshot = serde_json::from_value(serde_json::json!({
            "metadata": {},
            "files": [{"path": "src/lib.rs", "language": "rust", "local_symbols": [
                {"name": "request", "kind": "function", "line": 1}
            ]}]
        }))
        .expect("private function snapshot");
        enrich_with_snapshot(&mut same_line, &snapshot);
        assert_eq!(same_line.occurrences[0].match_role, MatchRole::Definition);
        assert_eq!(same_line.occurrences[1].match_role, MatchRole::Reference);

        let mut shadow = scan_files(
            [(
                "src/lib.rs",
                "fn request() { let request = 0; consume(request); }\n",
            )],
            "request",
        );
        enrich_with_snapshot(&mut shadow, &snapshot);
        assert_eq!(
            shadow
                .occurrences
                .iter()
                .map(|occ| occ.match_role)
                .collect::<Vec<_>>(),
            [
                MatchRole::Definition,
                MatchRole::LocalBinding,
                MatchRole::Reference
            ]
        );

        let mut binding = scan_files(
            [("src/lib.rs", "let request = 1;\nconsume(request);\n")],
            "request",
        );
        let snapshot: Snapshot = serde_json::from_value(serde_json::json!({
            "metadata": {},
            "files": [{"path": "src/lib.rs", "language": "rust", "local_symbols": [
                {"name": "request", "kind": "variable", "line": 1}
            ]}]
        }))
        .unwrap();
        enrich_with_snapshot(&mut binding, &snapshot);
        assert_eq!(binding.occurrences[0].match_role, MatchRole::LocalBinding);
        assert_eq!(
            binding.occurrences[1]
                .resolved_definition
                .as_ref()
                .unwrap()
                .kind,
            "local_binding"
        );
    }

    #[test]
    fn token_boundary_rejects_substring_matches() {
        // `id` must NOT match inside `utterance_id`, `valid`, or `id_count`.
        let line = "let utterance_id = valid_id_count;";
        assert!(
            occurrences_in_line(line, "id").is_empty(),
            "naive substring match leaked across identifier boundaries"
        );
    }

    #[test]
    fn phrase_literals_use_fixed_string_semantics() {
        let line = "status: snapshot fresh; previous snapshot stale";
        assert_eq!(occurrences_in_line(line, "snapshot fresh"), vec![9]);
        assert_eq!(occurrences_in_line(line, "snapshot stale"), vec![34]);
    }

    #[test]
    fn token_boundary_matches_whole_identifier() {
        let line = "let mut utterance_id = 0;";
        let cols = occurrences_in_line(line, "utterance_id");
        assert_eq!(cols, vec![9], "expected one boundary match at column 9");
    }

    #[test]
    fn matches_multiple_occurrences_on_one_line() {
        let line = "utterance_id = utterance_id + 1;";
        let cols = occurrences_in_line(line, "utterance_id");
        assert_eq!(cols, vec![1, 16]);
    }

    #[test]
    fn matches_with_operator_punctuation_boundary() {
        // `utterance_id += 1` — boundary is whitespace then `+`.
        let line = "        utterance_id += 1;";
        let cols = occurrences_in_line(line, "utterance_id");
        assert_eq!(cols, vec![9]);
    }

    #[test]
    fn ascii_fast_path_matches_unicode_fallback_columns() {
        assert_eq!(
            occurrences_in_line_with("alpha beta alpha", "alpha", false),
            vec![1, 12]
        );

        // Non-ASCII prefix forces the char-based fallback; the reported column
        // remains a 1-based char column, not a byte offset.
        assert_eq!(occurrences_in_line("zażółć alpha", "alpha"), vec![8]);
    }

    #[test]
    fn imported_type_before_default_value_is_not_a_mutation() {
        let source = "import type { AgentSession } from './session';\nfunction load(source: AgentSession = this.session) {}\nAgentSession = replacement;\n";
        let hits = scan_text("consumer.ts", source, "AgentSession");
        assert_eq!(hits[0].match_role, MatchRole::Import);
        assert_eq!(hits[1].match_role, MatchRole::Reference);
        assert_eq!(hits[1].confidence, MatchConfidence::Medium);
        assert_eq!(hits[2].match_role, MatchRole::Mutation);
    }

    #[test]
    fn runtime_import_roles_are_not_field_emissions() {
        let hits = scan_text(
            "bench/event-fanout.bench.ts",
            "import { AgentSession } from '../session/agent-session';\n",
            "AgentSession",
        );
        assert_eq!(hits[0].match_role, MatchRole::Import);
    }

    #[test]
    fn typescript_import_roles_do_not_masquerade_as_definitions_or_fields() {
        let regex = regex::Regex::new("AgentSession").expect("literal import regex");
        for source in [
            "import {\n  type AgentSession,\n} from './session';\n",
            "import { AgentSession } from './session';\n",
            "import type {\n  AgentSession as Session,\n} from './session';\n",
            "import { type AgentSession as Session } from './session';\n",
            "import {\r\n  /* 🧪 */ type AgentSession,\r\n} from './session';\r\n",
        ] {
            let hits = scan_text("consumer.ts", source, "AgentSession");
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].match_role, MatchRole::Import, "{source}");
            assert_eq!(hits[0].occurrence_kind, OccurrenceKind::ImportLike);
            assert_eq!(hits[0].confidence, MatchConfidence::High);
            assert_eq!(
                scan_text_regex("consumer.ts", source, &regex)[0].match_role,
                MatchRole::Import,
                "regex shares source-role evidence"
            );
        }

        let source = "export class AgentSession {}\nexport type Session = AgentSession;\nconst event = { AgentSession };\nAgentSession = replacement;\n// type AgentSession,\nconst label = 'AgentSession';\n";
        let hits = scan_text("session.ts", source, "AgentSession");
        assert_eq!(
            hits.iter().map(|hit| hit.match_role).collect::<Vec<_>>(),
            vec![
                MatchRole::Definition,
                MatchRole::Reference,
                MatchRole::FieldEmission,
                MatchRole::Mutation,
                MatchRole::Comment,
                MatchRole::StringLiteral,
            ]
        );
        assert_eq!(
            scan_text("session.ts", source, "Session")[0].match_role,
            MatchRole::Definition
        );
    }

    #[test]
    fn import_roles_preserve_python_controls_and_non_code_boundaries() {
        let source = "from session import (\n    AgentSession as Session,\n)\nclass AgentSession:\n    pass\nAgentSession = replacement\n# AgentSession\nlabel = 'AgentSession'\n";
        let hits = scan_text("consumer.py", source, "AgentSession");
        assert_eq!(
            hits.iter().map(|hit| hit.match_role).collect::<Vec<_>>(),
            vec![
                MatchRole::Import,
                MatchRole::Definition,
                MatchRole::Mutation,
                MatchRole::Comment,
                MatchRole::StringLiteral
            ]
        );

        let source = "import {\n  /* type AgentSession,\n     AgentSession */\n  type AgentSession,\n} from './AgentSession';\nconst event = { AgentSession };\n";
        let hits = scan_text("consumer.ts", source, "AgentSession");
        assert_eq!(
            hits.iter().map(|hit| hit.match_role).collect::<Vec<_>>(),
            vec![
                MatchRole::Comment,
                MatchRole::Comment,
                MatchRole::Import,
                MatchRole::StringLiteral,
                MatchRole::FieldEmission
            ]
        );
        for source in ["import { type AgentSession,\n", "type AgentSession,\n"] {
            let malformed = scan_text("consumer.ts", source, "AgentSession");
            assert_eq!(malformed[0].match_role, MatchRole::Reference);
            assert_eq!(malformed[0].confidence, MatchConfidence::Medium);
        }
    }

    #[test]
    fn scan_text_finds_init_and_increment_and_field() {
        let text = "fn run() {\n    let mut utterance_id = 0;\n    utterance_id += 1;\n    Event { utterance_id };\n}\n";
        let occ = scan_text("src/lib.rs", text, "utterance_id");
        assert_eq!(occ.len(), 3, "init + increment + field emission");
        assert_eq!(occ[0].line, 2);
        assert_eq!(occ[1].line, 3);
        assert_eq!(occ[2].line, 4);
        assert_eq!(
            occ[0].range,
            OccurrenceRange {
                start: OccurrencePoint {
                    line: 2,
                    column: 13
                },
                end: OccurrencePoint {
                    line: 2,
                    column: 25
                }
            }
        );
        assert!(occ.iter().all(|o| o.source == "literal"));
        assert!(occ.iter().all(|o| o.matched_text == "utterance_id"));
        // Single-line classification rides along on every occurrence.
        assert_eq!(occ[0].occurrence_kind, OccurrenceKind::DefinitionLike);
        assert_eq!(occ[1].occurrence_kind, OccurrenceKind::MutationLike);
        assert_eq!(occ[2].occurrence_kind, OccurrenceKind::FieldEmitLike);
        assert_eq!(occ[0].match_role, MatchRole::LocalBinding);
        assert_eq!(occ[1].match_role, MatchRole::Mutation);
        assert_eq!(occ[2].match_role, MatchRole::FieldEmission);
        assert_eq!(occ[0].confidence, MatchConfidence::High);
        assert_eq!(occ[0].scope_classification, ScopeClassification::Production);
    }

    // ----- scope_classification: multi-language coarse bucketing -----
    //
    // Regression guard for the Python (and peer-language) underfeed: before the
    // fix, every non-Rust/TS/CSS source collapsed to `unknown`. These pin the
    // honest buckets across languages while keeping `unknown` strictly for
    // genuinely unrecognized file kinds.

    #[test]
    fn scope_classification_marks_python_sources_production() {
        for path in [
            "src/chat_generator.py",
            "app/models.py",
            "chat_generator.py",
            "pkg/service.go",
            "lib/widget.rb",
            "src/Main.java",
            "src/main.kt",
            "include/engine.hpp",
            "cmd/server/main.go",
        ] {
            assert_eq!(
                scope_classification(path, None),
                ScopeClassification::Production,
                "{path} should classify as production, not unknown"
            );
        }
    }

    #[test]
    fn scope_classification_keeps_rust_ts_css_production() {
        for path in [
            "loctree-rs/src/lib.rs",
            "editors/vscode/src/gateway.ts",
            "web/src/App.tsx",
            "web/src/styles.scss",
            "web/src/main.js",
        ] {
            assert_eq!(
                scope_classification(path, None),
                ScopeClassification::Production,
                "{path} must remain production (no regression)"
            );
        }
    }

    #[test]
    fn scope_classification_detects_python_tests() {
        for path in [
            "tests/test_chat.py",
            "app/test_models.py",
            "app/models_test.py",
            "conftest.py",
            "pkg/service_test.go",
            "spec/widget_spec.rb",
        ] {
            assert_eq!(
                scope_classification(path, None),
                ScopeClassification::Test,
                "{path} should classify as test"
            );
        }
    }

    #[test]
    fn scope_classification_detects_python_config() {
        for path in [
            "setup.py",
            "setup.cfg",
            "tox.ini",
            "pyproject.toml",
            "requirements.txt",
            "requirements-dev.txt",
            "Pipfile",
        ] {
            assert_eq!(
                scope_classification(path, None),
                ScopeClassification::Config,
                "{path} should classify as config"
            );
        }
    }

    #[test]
    fn scope_classification_detects_python_generated() {
        for path in [
            "app/__pycache__/models.cpython-312.pyc",
            "proto/service_pb2.py",
            "proto/service_pb2.pyi",
            "build/output.py",
        ] {
            assert_eq!(
                scope_classification(path, None),
                ScopeClassification::Generated,
                "{path} should classify as generated"
            );
        }
    }

    #[test]
    fn scope_classification_unknown_stays_honest() {
        // Genuinely unrecognized kinds must NOT be upgraded to production.
        for path in [
            "data/blob.bin",
            "assets/logo.png",
            "fixtures-root/sample.dat",
            "weird.xyz",
            "no_extension_file",
        ] {
            assert_eq!(
                scope_classification(path, None),
                ScopeClassification::Unknown,
                "{path} should stay unknown — an honest signal, not a guess"
            );
        }
    }

    #[test]
    fn scope_classification_shebang_sniffs_extensionless_scripts() {
        // `bin/theme` with no extension but a real bash shebang must
        // not collapse into Unknown when content is available to sniff.
        let content = "#!/usr/bin/env bash\necho hi\n";
        assert_eq!(
            scope_classification("bin/theme", Some(content)),
            ScopeClassification::Production,
            "shebang-sniffed extensionless script should classify as production"
        );
        // Without content, the honest Unknown default is unchanged (no regression).
        assert_eq!(
            scope_classification("bin/theme", None),
            ScopeClassification::Unknown,
            "no content available to sniff — stay honest, do not guess"
        );
    }

    // ----- classify_occurrence: the three proven Rust shapes + unknown -----
    //
    // These tests deliberately encode the acceptance strings verbatim and
    // document the limits of single-line classification. They do NOT claim
    // dataflow: a multiline struct literal stays `unknown` on purpose.

    /// Helper: classify `ident` at its first boundary occurrence on `line`.
    fn classify_first(line: &str, ident: &str) -> OccurrenceKind {
        let col = occurrences_in_line(line, ident)[0];
        classify_occurrence(line, ident, col)
    }

    #[test]
    fn classify_let_binding_is_definition_like() {
        assert_eq!(
            classify_first("    let mut utterance_id: u64 = 0;", "utterance_id"),
            OccurrenceKind::DefinitionLike
        );
        // `let` without `mut`, and no type annotation (the `=` must NOT win).
        assert_eq!(
            classify_first("    let utterance_id = 0;", "utterance_id"),
            OccurrenceKind::DefinitionLike
        );
    }

    #[test]
    fn classify_assignment_operators_are_mutation_like() {
        assert_eq!(
            classify_first("        utterance_id += 1;", "utterance_id"),
            OccurrenceKind::MutationLike
        );
        assert_eq!(
            classify_first("    utterance_id = next;", "utterance_id"),
            OccurrenceKind::MutationLike
        );
        assert_eq!(
            classify_first("    utterance_id <<= 2;", "utterance_id"),
            OccurrenceKind::MutationLike
        );
    }

    #[test]
    fn classify_comparison_and_match_arm_are_not_mutation() {
        // `==` is equality, `=>` is a match arm — neither is a mutation.
        assert_eq!(
            classify_first("    if utterance_id == 0 {", "utterance_id"),
            OccurrenceKind::Unknown
        );
        assert_eq!(
            classify_first("        utterance_id => handle(),", "utterance_id"),
            OccurrenceKind::Unknown
        );
        assert_eq!(
            classify_first("    if utterance_id >= 0 {", "utterance_id"),
            OccurrenceKind::Unknown
        );
    }

    #[test]
    fn classify_struct_field_shorthand_is_field_emit_like() {
        assert_eq!(
            classify_first("    UtteranceFinal { utterance_id, text };", "utterance_id"),
            OccurrenceKind::FieldEmitLike
        );
        // Shorthand somewhere in the middle of a single-line literal.
        assert_eq!(
            classify_first("    Event { seq, utterance_id, text }", "utterance_id"),
            OccurrenceKind::FieldEmitLike
        );
    }

    #[test]
    fn classify_is_conservative_for_ambiguous_sites() {
        // Multiline struct literal: opening `{` is on a previous line, so the
        // single-line view cannot prove field emission. Honest `unknown`.
        assert_eq!(
            classify_first("                    utterance_id,", "utterance_id"),
            OccurrenceKind::Unknown
        );
        // Function-call argument is NOT a struct field (innermost delim is `(`).
        assert_eq!(
            classify_first("    push(seq, utterance_id, text)", "utterance_id"),
            OccurrenceKind::Unknown
        );
        // Field-with-value longhand (`field: ty`) is not one of the three shapes.
        assert_eq!(
            classify_first("    pub utterance_id: u64,", "utterance_id"),
            OccurrenceKind::Unknown
        );
        // A plain read.
        assert_eq!(
            classify_first("    let n = utterance_id;", "utterance_id"),
            OccurrenceKind::Unknown
        );
    }

    #[test]
    fn occurrence_kind_label_matches_serialized_value() {
        // The human label and the JSON value must never drift.
        assert_eq!(OccurrenceKind::DefinitionLike.as_str(), "definition_like");
        assert_eq!(OccurrenceKind::MutationLike.as_str(), "mutation_like");
        assert_eq!(OccurrenceKind::FieldEmitLike.as_str(), "field_emit_like");
        assert_eq!(OccurrenceKind::Unknown.as_str(), "unknown");
        let json = serde_json::to_string(&OccurrenceKind::FieldEmitLike).unwrap();
        assert_eq!(json, "\"field_emit_like\"");
    }

    #[test]
    fn empty_query_finds_nothing() {
        assert!(occurrences_in_line("anything", "").is_empty());
        let res = scan_files([("a.rs", "anything")], "");
        assert!(res.occurrences.is_empty());
    }

    // ----- language-aware occurrence_kind taxonomy -----
    //
    // Each new kind has a dedicated single-line fixture, proving the classifier
    // labels real CSS/TS/Rust token shapes instead of a blanket `unknown`.

    /// Classify `ident`'s first occurrence in `text` for the given `path`
    /// (extension drives language selection).
    fn first_kind(path: &str, text: &str, ident: &str) -> OccurrenceKind {
        scan_text(path, text, ident)[0].occurrence_kind
    }

    #[test]
    fn css_property_name_is_css_property() {
        assert_eq!(
            first_kind(
                "styles.css",
                "  backdrop-filter: blur(4px);",
                "backdrop-filter"
            ),
            OccurrenceKind::CssProperty
        );
    }

    #[test]
    fn css_class_selector_is_class_token() {
        assert_eq!(
            first_kind("a.css", ".backdrop { opacity: 0.5; }", "backdrop"),
            OccurrenceKind::ClassToken
        );
    }

    #[test]
    fn css_custom_property_is_custom_property() {
        assert_eq!(
            first_kind("a.css", "  --backdrop: rgba(0,0,0,0.4);", "backdrop"),
            OccurrenceKind::CustomProperty
        );
        // Usage via var(--…) is also a custom property.
        assert_eq!(
            first_kind("a.css", "  color: var(--backdrop);", "backdrop"),
            OccurrenceKind::CustomProperty
        );
    }

    #[test]
    fn css_block_comment_is_comment() {
        assert_eq!(
            first_kind("a.css", "  /* backdrop tuning */", "backdrop"),
            OccurrenceKind::Comment
        );
    }

    #[test]
    fn ts_line_comment_is_comment() {
        assert_eq!(
            first_kind("a.ts", "  // backdrop overlay handling", "backdrop"),
            OccurrenceKind::Comment
        );
    }

    #[test]
    fn ts_string_literal_is_string_literal() {
        assert_eq!(
            first_kind("a.ts", "  const msg = \"open backdrop\";", "backdrop"),
            OccurrenceKind::StringLiteral
        );
    }

    #[test]
    fn ts_class_attribute_token_is_class_token() {
        assert_eq!(
            first_kind(
                "a.tsx",
                "  <div className=\"flex backdrop blur\" />",
                "backdrop"
            ),
            OccurrenceKind::ClassToken
        );
    }

    #[test]
    fn ts_data_attribute_is_data_attribute() {
        assert_eq!(
            first_kind("a.tsx", "  <div data-backdrop=\"true\" />", "backdrop"),
            OccurrenceKind::DataAttribute
        );
    }

    #[test]
    fn css_selector_occurrence_carries_line_and_range_metadata() {
        let occ = scan_text(
            "styles.css",
            ".checkout-success {\n  color: var(--checkout-success);\n}",
            "checkout-success",
        );

        assert_eq!(occ.len(), 2);
        assert_eq!(occ[0].line, 1);
        assert_eq!(occ[0].column, 2);
        assert_eq!(
            occ[0].range,
            OccurrenceRange {
                start: OccurrencePoint { line: 1, column: 2 },
                end: OccurrencePoint {
                    line: 1,
                    column: 18
                }
            }
        );
        assert_eq!(occ[0].occurrence_kind, OccurrenceKind::ClassToken);
        assert_eq!(occ[1].occurrence_kind, OccurrenceKind::CustomProperty);
    }

    #[test]
    fn scan_files_with_scope_keeps_only_requested_file() {
        let res = scan_files_with_scope(
            [
                ("src/a.css", ".checkout-success {}"),
                ("src/b.css", ".checkout-success {}"),
            ],
            "checkout-success",
            ScanOptions::default(),
            FileScope {
                file: Some("src/b.css"),
            },
        );

        assert_eq!(res.total, 1);
        assert_eq!(res.files_matched, 1);
        assert_eq!(res.occurrences[0].file, "src/b.css");
    }

    #[test]
    fn file_scope_resolution_accepts_unique_extensionless_snapshot_stem() {
        let resolution = FileScopeResolution::resolve(
            "adapter_brute_force",
            [
                "crates/aicx-retrieve/src/adapter_brute_force.rs",
                "crates/aicx-retrieve/src/lib.rs",
            ],
        );

        assert!(resolution.resolved);
        assert!(resolution.indexed);
        assert_eq!(resolution.status, "resolved");
        assert_eq!(
            resolution.matched_paths,
            vec!["crates/aicx-retrieve/src/adapter_brute_force.rs"]
        );
        assert!(
            resolution
                .scan_scope()
                .matches("crates/aicx-retrieve/src/adapter_brute_force.rs")
        );
    }

    #[test]
    fn file_scope_resolution_distinguishes_unresolved_and_ambiguous() {
        let unresolved = FileScopeResolution::resolve("missing", ["src/lib.rs"]);
        assert!(!unresolved.resolved);
        assert!(!unresolved.indexed);
        assert_eq!(unresolved.status, "unresolved");

        let ambiguous = FileScopeResolution::resolve(
            "mod",
            ["src/alpha/mod.rs", "src/beta/mod.rs", "src/lib.rs"],
        );
        assert!(!ambiguous.resolved);
        assert!(ambiguous.indexed);
        assert_eq!(ambiguous.status, "ambiguous");
        assert_eq!(ambiguous.matched_paths.len(), 2);
    }

    #[test]
    fn find_file_scope_expands_directories() {
        // G-FIND-FILE-DIR: `--file <dir>` / `--file <prefix>` must scan the
        // snapshot files under that selector, not collapse to scanned 0 of 0.
        let paths = [
            "src/cli/dispatch.rs",
            "src/cli/entrypoint.rs",
            "src/lib.rs",
            "docs/guide.md",
        ];

        let dir = FileScopeResolution::resolve("src/cli", paths);
        assert!(dir.resolved, "directory selectors must resolve");
        assert_eq!(dir.status, "resolved");
        assert_eq!(
            dir.matched_paths,
            vec!["src/cli/dispatch.rs", "src/cli/entrypoint.rs"]
        );
        let dir_scope = dir.scan_scope();
        assert!(dir_scope.matches("src/cli/dispatch.rs"));
        assert!(dir_scope.matches("src/cli/entrypoint.rs"));
        assert!(!dir_scope.matches("src/lib.rs"));
        assert!(!dir_scope.matches("docs/guide.md"));

        let prefix = FileScopeResolution::resolve("src/cli/dispatch", paths);
        assert!(prefix.resolved, "partial path prefixes must resolve");
        assert_eq!(prefix.matched_paths, vec!["src/cli/dispatch.rs"]);
        assert!(prefix.scan_scope().matches("src/cli/dispatch.rs"));
        assert!(!prefix.scan_scope().matches("src/cli/entrypoint.rs"));

        let missing = FileScopeResolution::resolve("no/such/dir", paths);
        assert!(!missing.resolved);
        assert!(!missing.indexed);
        assert_eq!(missing.status, "unresolved");
        assert!(
            !missing.scan_scope().matches("src/cli/dispatch.rs"),
            "unresolved must stay fail-loud, never 0-of-0 over the whole universe"
        );

        let hits = scan_files_with_scope(
            [
                ("src/cli/dispatch.rs", "fn handle_find() { TOKEN_SCOPED }"),
                ("src/cli/entrypoint.rs", "fn main() {}"),
                ("src/lib.rs", "TOKEN_SCOPED in the wrong tree"),
            ],
            "TOKEN_SCOPED",
            ScanOptions::default(),
            dir.scan_scope(),
        );
        assert!(
            hits.scope.as_ref().is_some_and(|s| s.files_scanned > 0),
            "directory scope must scan N>0 files, got {:?}",
            hits.scope
        );
        assert_eq!(hits.total, 1);
        assert_eq!(hits.occurrences[0].file, "src/cli/dispatch.rs");
    }

    #[test]
    fn scan_files_with_regex_finds_pattern_and_labels_context() {
        let re = regex::Regex::new(r"100\.[0-9]+\.[0-9]+\.[0-9]+").unwrap();
        let res = scan_files_with_regex(
            [
                ("app.py", "HOST = \"100.64.0.1\"\n"),
                ("notes.md", "node at 100.127.0.1 ok\n"),
            ],
            &re,
            FileScope::default(),
        );
        assert_eq!(res.total, 2);
        assert_eq!(res.files_matched, 2);
        assert_eq!(res.match_mode, MatchMode::Regex);
        assert_eq!(res.source, "regex");
        // matched_text is the ACTUAL match, not the pattern.
        let py = res.occurrences.iter().find(|o| o.file == "app.py").unwrap();
        assert_eq!(py.matched_text, "100.64.0.1");
        assert_eq!(py.source, "regex");
        // Context label distinguishes a live string-literal hit from prose — the
        // discrimination a secret/privacy audit needs.
        assert_eq!(py.occurrence_kind, OccurrenceKind::StringLiteral);
    }

    #[test]
    fn scan_files_with_regex_scans_and_flags_generated_artifacts() {
        // truth contract: artifact-classed files are scanned and tallied,
        // never skipped — otherwise `absence_trustworthy: true` lies about files
        // the scan silently left out (scorecard correctness loss vs rg).
        let re = regex::Regex::new(r"secret").unwrap();
        let res = scan_files_with_regex(
            [
                ("src/app.rs", "let secret = load();\n"),
                ("dist/bundle.js", "var secret=1\n"),
            ],
            &re,
            FileScope::default(),
        );
        assert_eq!(res.total, 2, "generated file is scanned, not skipped");
        let hit_files: Vec<&str> = res.occurrences.iter().map(|o| o.file.as_str()).collect();
        assert!(hit_files.contains(&"src/app.rs"));
        assert!(hit_files.contains(&"dist/bundle.js"));
        let scope = res.scope.as_ref().unwrap();
        assert_eq!(scope.files_scanned, 2);
        assert_eq!(scope.generated, 1, "the class tally survives as accounting");
        assert!(res.coverage_line.contains("artifact-flagged: generated(1)"));
        assert!(!res.coverage_line.contains("excluded:"));
    }

    #[test]
    fn literal_scan_covers_fixture_paths() {
        // Regression for the suite regex loss: rg saw hits under
        // tests/fixtures/** that the fence dropped from the literal universe.
        let res = scan_files(
            [
                ("src/lib.rs", "pub struct OccurrenceRole;\n"),
                (
                    "tests/fixtures/cfamily/README.md",
                    "documents OccurrenceRole coverage\n",
                ),
            ],
            "OccurrenceRole",
        );
        assert_eq!(res.total, 2, "fixture hit must be reported");
        assert_eq!(res.files_matched, 2);
        let scope = res.scope.as_ref().unwrap();
        assert_eq!(scope.files_scanned, 2);
        assert_eq!(scope.fixtures, 1);
    }

    #[test]
    fn context_snippet_windows_only_long_lines() {
        let short = "let x = secret;";
        assert_eq!(context_snippet(short, 9, 6), short);

        let long = format!("{}secret{}", "a".repeat(500), "b".repeat(500));
        let snip = context_snippet(&long, 501, 6);
        assert!(snip.contains("secret"));
        assert!(snip.starts_with('…') && snip.ends_with('…'));
        assert!(
            snip.chars().count() <= 2 * CONTEXT_WINDOW_CHARS + 6 + 2,
            "window stays bounded, got {} chars",
            snip.chars().count()
        );
    }

    /// Regression: `context` is a WINDOWED snippet of a
    /// long line, but resolution passed [`qualifier_before`] the occurrence's
    /// full-line column — `chars[idx - 1]` then read past the snippet
    /// ("index out of bounds: the len is 206 but the index is 314") and a
    /// single deep qualified hit killed the whole occurrences run.
    #[test]
    fn qualifier_before_survives_column_beyond_windowed_context() {
        let snippet = format!("…{}util::mint(7);", "x".repeat(90));
        assert_eq!(qualifier_before(&snippet, 315), None);
        assert_eq!(qualifier_before("short", 478), None);
    }

    /// On long lines, the full-line column is
    /// translated into snippet coordinates (match sits right after the `…`
    /// prefix) and verified against `matched_text`, so the qualifier is
    /// still read correctly instead of being silently lost.
    #[test]
    fn qualified_call_deep_in_long_line_still_resolves_its_qualifier() {
        let line = format!("let _s = \"{}\"; util::mint(7);", "x".repeat(300));
        let occs = scan_text("src/main.rs", &line, "mint");
        let occ = occs
            .iter()
            .find(|o| o.matched_text == "mint")
            .expect("literal scan must see the deep qualified hit");
        assert!(occ.context.starts_with('…'), "long line must be windowed");
        assert!(
            occ.column > occ.context.chars().count(),
            "the repro needs a column past the snippet (got {} vs {})",
            occ.column,
            occ.context.chars().count()
        );
        let column = context_match_column(&occ.context, occ.column, &occ.matched_text)
            .expect("translated column must land on the match");
        assert_eq!(
            qualifier_before(&occ.context, column).as_deref(),
            Some("util")
        );
    }

    /// Nothing a printed excerpt can carry may reprogram or reorder the pane.
    fn assert_terminal_safe(rendered: &str) {
        for c in rendered.chars() {
            assert!(
                !is_terminal_hostile(c),
                "sanitized excerpt still carries U+{:04X}: {rendered:?}",
                c as u32
            );
        }
    }

    #[test]
    fn sanitize_context_neutralizes_terminal_hostile_codepoints() {
        // A raw Shift-Out can switch a terminal into DEC Special Graphics.
        // Use visible placeholders so control characters remain identifiable.
        for (raw, expected) in [
            ('\u{0E}', '␎'),          // SO — the charset switch that poisoned the pane
            ('\u{1B}', '␛'),          // ESC — CSI/OSC sequence lead-in
            ('\u{00}', '␀'),          // NUL
            ('\u{09}', '␉'),          // TAB — snippets are single-line, so it is decoration
            ('\u{7F}', '␡'),          // DEL
            ('\u{9B}', '\u{FFFD}'),   // C1 CSI — one byte, full escape power
            ('\u{202E}', '\u{FFFD}'), // RLO — Trojan Source reordering
        ] {
            let input = format!("a{raw}b");
            let rendered = sanitize_context(&input);
            assert_eq!(
                rendered,
                format!("a{expected}b"),
                "U+{:04X} must render as its visible stand-in",
                raw as u32
            );
            assert_terminal_safe(&rendered);
        }

        // Clean text is passed through untouched and never reallocated.
        let clean = "let secret = \"…ąę🦀\";";
        assert!(matches!(sanitize_context(clean), Cow::Borrowed(_)));
        assert_eq!(sanitize_context(clean), clean);
    }

    #[test]
    fn context_snippet_sanitizes_control_bytes_inside_windowed_line() {
        // Both halves of the fix on one line: the excerpt must be windowed
        // (long minified/capture line) AND sanitized.
        let long = format!(
            "{}\u{0E}secret\u{1B}[31m{}",
            "a".repeat(500),
            "b".repeat(500)
        );
        let snip = context_snippet(&long, 502, 6);
        assert!(snip.contains("secret"), "match must survive: {snip:?}");
        assert!(snip.contains('␎'), "SO must be visible: {snip:?}");
        assert!(snip.contains('␛'), "ESC must be visible: {snip:?}");
        assert!(
            snip.starts_with('…') && snip.ends_with('…'),
            "still windowed"
        );
        assert_terminal_safe(&snip);

        // Short lines take the non-windowed path — sanitizing must cover it too.
        let short = context_snippet("x = \u{0E}y\u{7F}", 5, 1);
        assert_eq!(short, "x = ␎y␡");
        assert_terminal_safe(&short);
    }

    #[test]
    fn regex_scan_sanitizes_context_but_keeps_matched_text_raw() {
        // `context` is the human-printed surface and gets rewritten; `matched_text`
        // stays raw truth for machine consumers (serde escapes it on its own).
        let re = regex::Regex::new("secret").unwrap();
        let res = scan_files_with_regex(
            [("capture.log", "pre\u{0E}secret\u{1B}post\n")],
            &re,
            FileScope::default(),
        );
        assert_eq!(res.total, 1);
        let occ = &res.occurrences[0];
        assert_eq!(occ.context, "pre␎secret␛post");
        assert_eq!(occ.matched_text, "secret", "matched text stays raw");
    }

    #[test]
    fn unanchored_conflict_marker_regex_gets_anchor_hint() {
        // `=======` is periodic: it matches every 7th column of a decorative
        // banner. The scan still reports raw truth; the hint teaches the shape.
        let re = regex::Regex::new("<<<<<<<|=======|>>>>>>>").unwrap();
        let res = scan_files_with_regex(
            [("docs/banner.md", "# ==================================\n")],
            &re,
            FileScope::default(),
        );
        assert!(
            res.total > 1,
            "banner line yields periodic hits: {}",
            res.total
        );
        assert!(
            res.suggested_next
                .first()
                .is_some_and(|s| s.command.contains("^(<{7}( |$)|={7}$|>{7}( |$))")),
            "anchor hint must lead the suggestions: {:?}",
            res.suggested_next
        );

        // Already-anchored callers own the shape — no hint.
        let anchored = regex::Regex::new("^={7}$").unwrap();
        let res = scan_files_with_regex(
            [("docs/banner.md", "=======\n")],
            &anchored,
            FileScope::default(),
        );
        assert!(
            !res.suggested_next
                .iter()
                .any(|s| s.command.contains("^(<{7}( |$)")),
            "anchored query must not be re-taught: {:?}",
            res.suggested_next
        );
    }

    #[test]
    fn scan_files_with_regex_empty_on_no_match() {
        let re = regex::Regex::new(r"203\.0\.\d+\.\d+").unwrap();
        let res = scan_files_with_regex(
            [("app.py", "HOST = \"100.64.0.1\"\n")],
            &re,
            FileScope::default(),
        );
        assert_eq!(res.total, 0);
        assert_eq!(res.files_matched, 0);
        // The file WAS scanned — absence is real, not skipped.
        assert_eq!(res.scope.as_ref().unwrap().files_scanned, 1);
    }

    #[test]
    fn scan_results_carry_query_contract_and_suggested_next() {
        let res = scan_files(
            [("src/lib.rs", "pub fn LoctreeServer() {}")],
            "LoctreeServer",
        );
        assert_eq!(res.query_kind, QueryKind::Identifier);
        assert_eq!(res.match_mode, MatchMode::IdentifierBoundary);
        assert_eq!(
            res.occurrences[0].occurrence_kind,
            OccurrenceKind::Identifier
        );
        assert_eq!(res.occurrences[0].match_role, MatchRole::Definition);
        assert_eq!(res.occurrences[0].confidence, MatchConfidence::High);
        assert!(
            res.suggested_next
                .iter()
                .any(|s| s.command == "loct body 'LoctreeServer' --json")
        );
        assert_eq!(
            res.scope_classifications[0],
            ScopeClassificationCount {
                scope_classification: ScopeClassification::Production,
                count: 1,
            }
        );
    }

    #[test]
    fn role_summary_buckets_definitions_callsites_and_imports() {
        // One definition (`pub fn alpha`), two callsites (the `alpha()` reads),
        // and one import (`use crate::alpha`). The rollup must separate them so an
        // agent sees "defined once, used twice" without walking every hit.
        let res = scan_files(
            [(
                "src/lib.rs",
                "pub fn alpha() {}\nfn beta() { alpha(); alpha(); }\nuse crate::alpha;",
            )],
            "alpha",
        );
        let summary = res
            .role_summary
            .expect("role_summary is present whenever there is at least one hit");
        assert_eq!(summary.definitions, 1, "the `pub fn alpha` definition site");
        assert_eq!(summary.callsites, 2, "the two `alpha()` read sites");
        assert_eq!(summary.imports, 1, "the `use crate::alpha` import site");
        assert!(
            summary.definition_files.contains(&"src/lib.rs".to_string()),
            "the definition file is pointed to for follow-up"
        );
    }

    #[test]
    fn role_summary_splits_callsites_by_occurrence_kind() {
        // References / mutations / field-emissions / local-bindings used to
        // collapse into one undifferentiated `callsites` bucket, so a kwarg-style
        // field shorthand or a local rebinding looked exactly like a real call
        // site. The rollup must expose each kind while keeping `callsites` as the
        // historical sum (no regression for existing readers).
        let res = scan_files(
            [(
                "src/lib.rs",
                "print(gamma);\ngamma += 1;\nWidget { gamma };\nlet gamma = 0;\n",
            )],
            "gamma",
        );
        let summary = res
            .role_summary
            .expect("role_summary is present whenever there is at least one hit");
        assert_eq!(summary.references, 1, "the `print(gamma)` read site");
        assert_eq!(summary.mutations, 1, "the `gamma += 1` write site");
        assert_eq!(
            summary.field_emissions, 1,
            "the `Widget {{ gamma }}` shorthand — not a call"
        );
        assert_eq!(
            summary.local_bindings, 1,
            "the `let gamma = 0` rebinding — not a call"
        );
        assert_eq!(
            summary.callsites,
            summary.references
                + summary.mutations
                + summary.field_emissions
                + summary.local_bindings,
            "callsites remains the historical sum of the four split buckets"
        );
    }

    #[test]
    fn not_found_omits_role_summary() {
        // A not-found result must omit the rollup entirely (additive: the field
        // is `None`, not a misleading all-zeros object).
        let res = scan_files([("src/lib.rs", "pub fn present() {}")], "MissingSymbol");
        assert_eq!(res.total, 0);
        assert!(res.role_summary.is_none());
        assert!(res.file_context.is_empty());
    }

    #[test]
    fn enrich_attaches_importer_consumer_context_from_edges() {
        // `page.rs` imports `widget.rs`; a literal hit in `widget.rs` must carry
        // the consumer (`page.rs`) so the flat hit list becomes blast-radius
        // aware. Edges come from the snapshot — the same source `slice`/`impact`
        // read — so the literal and structural surfaces never disagree.
        let mut res = scan_files([("src/widget.rs", "pub fn render() {}")], "render");
        let snapshot: Snapshot = serde_json::from_str(
            r#"{
                "metadata": {},
                "files": [
                    {"path": "src/widget.rs"},
                    {"path": "src/page.rs"}
                ],
                "edges": [
                    {"from": "src/page.rs", "to": "src/widget.rs", "label": "import"}
                ]
            }"#,
        )
        .expect("minimal snapshot deserializes via serde defaults");
        enrich_with_snapshot(&mut res, &snapshot);
        let ctx = res
            .file_context
            .iter()
            .find(|c| c.file == "src/widget.rs")
            .expect("file context attached for the hit-carrying file");
        assert!(
            ctx.imported_by.contains(&"src/page.rs".to_string()),
            "page.rs consumes widget.rs, so it is listed as an importer"
        );
        assert_eq!(ctx.hits, 1, "one literal hit in widget.rs");
        assert!(
            !ctx.truncated,
            "a single edge is well under the truncation cap"
        );
    }

    #[test]
    fn same_name_across_languages_does_not_resolve_without_edge() {
        // A shell `runtime_root=` and a Python `def runtime_root` share a name
        // but nothing else. The old global-uniqueness fallback resolved the
        // shell hit to the Python definition just because it was the
        // snapshot's only candidate — that must no longer happen without a
        // shared language or a proven import edge between the two files.
        let mut res = scan_files(
            [
                (
                    "scripts/setup.sh",
                    "runtime_root=/opt/app\necho \"$runtime_root\"\n",
                ),
                (
                    "app/config.py",
                    "def runtime_root():\n    return '/opt/app'\n",
                ),
            ],
            "runtime_root",
        );
        let snapshot: Snapshot = serde_json::from_str(
            r#"{
                "metadata": {},
                "files": [
                    {"path": "scripts/setup.sh", "language": "shell"},
                    {
                        "path": "app/config.py",
                        "language": "python",
                        "exports": [
                            {"name": "runtime_root", "kind": "function", "export_type": "named", "line": 1}
                        ]
                    }
                ]
            }"#,
        )
        .expect("minimal snapshot deserializes via serde defaults");
        enrich_with_snapshot(&mut res, &snapshot);

        let shell_hit = res
            .occurrences
            .iter()
            .find(|o| o.file == "scripts/setup.sh" && o.match_role == MatchRole::Mutation)
            .expect("the `runtime_root=` assignment is present");
        assert!(
            shell_hit.resolved_definition.is_none(),
            "a same-named Python def must not resolve a shell assignment without a shared language or import edge"
        );
    }

    #[test]
    fn qualifier_index_is_bounded_to_queried_sites() {
        let import = |source: &str, name: &str, resolved: Option<&str>| {
            serde_json::json!({
                "line": 1, "source": source, "source_raw": source,
                "kind": "Static", "resolved_path": resolved, "is_bare": true,
                "symbols": [{"name": name, "alias": null, "is_default": false}],
                "resolution": "Unknown", "is_type_checking": false, "raw_path": source
            })
        };
        let export = serde_json::json!({
            "name": "analyze", "kind": "function", "export_type": "named", "line": 1
        });
        let mut used_import = import("mod::used", "used", None);
        used_import["symbols"][0]["alias"] = serde_json::json!("renamed");
        let snapshot: Snapshot = serde_json::from_value(serde_json::json!({
            "metadata": {},
            "files": [
                {"path": "src/main.rs", "language": "rust", "imports": [
                    used_import,
                    import("mod::unused", "unused", None)
                ]},
                {"path": "src/used.rs", "language": "rust", "exports": [export]},
                {"path": "src/unused.rs", "language": "rust", "exports": [export]},
                {"path": "web/client.ts", "language": "ts", "imports": [
                    import("helper", "analyze", Some("web/helper.ts"))
                ]},
                {"path": "web/helper.ts", "language": "ts", "exports": [export]},
                {"path": "web/helper.rs", "language": "rust", "exports": [export]}
            ]
        }))
        .expect("mixed-language snapshot deserializes");
        let results = scan_files(
            [
                ("src/main.rs", "fn run() { renamed::analyze(); }\n"),
                ("web/client.ts", "analyze();\n"),
            ],
            "analyze",
        );
        let index = SnapshotOccurrenceIndex::new(&snapshot, "analyze", &results.occurrences);
        assert_eq!(
            index.qualifier_targets.len(),
            1,
            "unqueried Rust modules and unqualified TypeScript imports need no qualifier lookup"
        );
        let qualified = results
            .occurrences
            .iter()
            .find(|occ| occ.file == "src/main.rs")
            .expect("qualified Rust call is present");
        assert_eq!(
            index
                .qualified_definition(qualified)
                .expect("the queried qualifier still resolves")
                .file,
            "src/used.rs"
        );
        assert_eq!(
            index.imports["web/client.ts"].file, "web/helper.ts",
            "ordinary imports retain their existing resolved target"
        );
        let unqualified = scan_files([("web/client.ts", "analyze();\n")], "analyze");
        assert!(
            SnapshotOccurrenceIndex::new(&snapshot, "analyze", &unqualified.occurrences)
                .qualifier_targets
                .is_empty()
        );
    }

    #[test]
    fn path_qualified_call_resolves_through_mod_declaration() {
        // `diff::analyze(x)` in a file with `mod diff;`, with FOUR `analyze`
        // definitions across the snapshot (including one in diff.rs itself).
        // Global same-name uniqueness can never resolve this ambiguously; the
        // `diff::` qualifier must narrow it to diff.rs specifically.
        let mut res = scan_files(
            [(
                "src/mod.rs",
                "mod diff;\n\nfn run(x: u32) {\n    diff::analyze(x);\n}\n",
            )],
            "analyze",
        );
        let snapshot: Snapshot = serde_json::from_str(
            r#"{
                "metadata": {},
                "files": [
                    {
                        "path": "src/mod.rs",
                        "language": "rust",
                        "imports": [
                            {
                                "line": 1,
                                "source": "mod::diff",
                                "source_raw": "mod diff;",
                                "kind": "Static",
                                "resolved_path": null,
                                "is_bare": true,
                                "symbols": [{"name": "diff", "alias": null, "is_default": false}],
                                "resolution": "Unknown",
                                "is_type_checking": false,
                                "is_mod_declaration": true,
                                "raw_path": "mod::diff"
                            }
                        ]
                    },
                    {
                        "path": "src/diff.rs",
                        "language": "rust",
                        "exports": [{"name": "analyze", "kind": "function", "export_type": "named", "line": 1}]
                    },
                    {
                        "path": "src/other_a.rs",
                        "language": "rust",
                        "exports": [{"name": "analyze", "kind": "function", "export_type": "named", "line": 1}]
                    },
                    {
                        "path": "src/other_b.rs",
                        "language": "rust",
                        "exports": [{"name": "analyze", "kind": "function", "export_type": "named", "line": 1}]
                    },
                    {
                        "path": "src/other_c.rs",
                        "language": "rust",
                        "exports": [{"name": "analyze", "kind": "function", "export_type": "named", "line": 1}]
                    }
                ]
            }"#,
        )
        .expect("minimal snapshot deserializes via serde defaults");
        enrich_with_snapshot(&mut res, &snapshot);

        let call = res
            .occurrences
            .iter()
            .find(|o| o.file == "src/mod.rs" && o.match_role == MatchRole::Reference)
            .expect("the `diff::analyze(x)` call site is present");
        let resolved = call
            .resolved_definition
            .as_ref()
            .expect("qualifier resolution must land on diff.rs's analyze, not refuse ambiguously");
        assert_eq!(resolved.file, "src/diff.rs");
    }

    #[test]
    fn cfg_test_ranges_resolve_against_snapshot_root_not_cwd() {
        // `occ.file` is root-relative, and the old code read it
        // against the process cwd. Here the fixture lives in a temp dir the
        // test NEVER chdirs into; only the snapshot's `metadata.roots` knows
        // where the file is. cwd = workspace, project = temp dir.
        let content = "pub fn analyze() {}\n\n#[cfg(test)]\nmod tests {\n    fn t() {\n        analyze();\n    }\n}\n";
        let fixture = tempfile::tempdir().expect("create isolated fixture directory");
        let dir = fixture.path().to_path_buf();
        std::fs::write(dir.join("lib.rs"), content).expect("write temp fixture file");

        let mut res = scan_files([("lib.rs", content)], "analyze");
        let snapshot: Snapshot = serde_json::from_str(&format!(
            r#"{{"metadata": {{"roots": [{:?}]}}, "files": [{{"path": "lib.rs", "language": "rust"}}]}}"#,
            dir.to_string_lossy()
        ))
        .expect("minimal snapshot deserializes via serde defaults");
        enrich_with_snapshot(&mut res, &snapshot);

        let test_hit = res
            .occurrences
            .iter()
            .find(|o| o.line == 6)
            .expect("the `analyze()` call inside `mod tests` is present");
        assert_eq!(
            test_hit.scope_classification,
            ScopeClassification::Test,
            "cfg-test ranges must be read via the snapshot root, not the process cwd"
        );
    }

    #[test]
    fn tracked_count_comes_from_the_given_root_not_cwd() {
        // cwd A, project B. The tracked denominator must be B's,
        // and with no root it must stay unknown instead of counting whatever
        // repo the process happens to sit in.
        let fixture = tempfile::tempdir().expect("create isolated fixture directory");
        let dir = fixture.path().to_path_buf();
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(args)
                .output()
                .expect("git runs")
        };
        assert!(git(&["init", "-q"]).status.success());
        std::fs::write(dir.join("a.sh"), "echo a\n").unwrap();
        std::fs::write(dir.join("b.sh"), "echo b\n").unwrap();
        assert!(git(&["add", "."]).status.success());

        let with_root = IndexedUniverse::from_analyses(&[], Some(dir.as_path()));
        assert_eq!(
            with_root.tracked.files,
            Some(2),
            "tracked count must be the given root's ls-files count"
        );
        let without_root = IndexedUniverse::from_analyses(&[], None);
        assert_eq!(
            without_root.tracked.files, None,
            "no root means an unknown denominator, never the cwd repo's count"
        );
    }

    #[test]
    fn cfg_test_mod_hits_downgrade_scope_to_test() {
        // A production `fn analyze` is called again inside an inline
        // `#[cfg(test)] mod tests { .. }` in the SAME file. That call site is
        // test-scoped even though `scope_classification` (path-only) reads the
        // whole file as production.
        let content = "pub fn analyze() {}\n\n#[cfg(test)]\nmod tests {\n    fn t() {\n        analyze();\n    }\n}\n";
        let fixture = tempfile::tempdir().expect("create isolated fixture directory");
        let dir = fixture.path().to_path_buf();
        let file_path = dir.join("lib.rs");
        std::fs::write(&file_path, content).expect("write temp fixture file");
        let path_str = file_path.to_string_lossy().to_string();

        let mut res = scan_files([(path_str.as_str(), content)], "analyze");
        let snapshot: Snapshot = serde_json::from_str(&format!(
            r#"{{"metadata": {{}}, "files": [{{"path": {:?}, "language": "rust"}}]}}"#,
            path_str
        ))
        .expect("minimal snapshot deserializes via serde defaults");
        enrich_with_snapshot(&mut res, &snapshot);

        let test_hit = res
            .occurrences
            .iter()
            .find(|o| o.line == 6)
            .expect("the `analyze()` call inside `mod tests` is present");
        assert_eq!(
            test_hit.scope_classification,
            ScopeClassification::Test,
            "a call inside an inline #[cfg(test)] mod must classify as Test even though the file is production"
        );

        let def_hit = res
            .occurrences
            .iter()
            .find(|o| o.line == 1)
            .expect("the `pub fn analyze` definition site is present");
        assert_eq!(
            def_hit.scope_classification,
            ScopeClassification::Production,
            "the definition outside the test module stays production"
        );
    }

    #[test]
    fn symbol_usage_count_is_not_file_fan_in() {
        // Four files import src/util.rs (file-level fan-in 4), but the
        // specific exported symbol `helper` has zero call sites in this
        // query's hit set. `fan_in` may honestly report 4; `symbol_usages`
        // must report 0 — not silently reuse the file's fan-in.
        let mut res = scan_files([("src/util.rs", "pub fn helper() {}\n")], "helper");
        let snapshot: Snapshot = serde_json::from_str(
            r#"{
                "metadata": {},
                "files": [
                    {
                        "path": "src/util.rs",
                        "language": "rust",
                        "exports": [{"name": "helper", "kind": "function", "export_type": "named", "line": 1}]
                    },
                    {"path": "src/a.rs", "language": "rust"},
                    {"path": "src/b.rs", "language": "rust"},
                    {"path": "src/c.rs", "language": "rust"},
                    {"path": "src/d.rs", "language": "rust"}
                ],
                "edges": [
                    {"from": "src/a.rs", "to": "src/util.rs", "label": "import"},
                    {"from": "src/b.rs", "to": "src/util.rs", "label": "import"},
                    {"from": "src/c.rs", "to": "src/util.rs", "label": "import"},
                    {"from": "src/d.rs", "to": "src/util.rs", "label": "import"}
                ]
            }"#,
        )
        .expect("minimal snapshot deserializes via serde defaults");
        enrich_with_snapshot(&mut res, &snapshot);

        let def_hit = res
            .occurrences
            .iter()
            .find(|o| o.match_role == MatchRole::Definition)
            .expect("the `pub fn helper` definition site is present");
        let facts = def_hit
            .enclosing_facts
            .as_ref()
            .expect("enclosing facts present for a named function definition");
        assert_eq!(facts.fan_in, 4, "file-level fan-in is honestly 4 importers");
        assert_eq!(
            facts.symbol_usages, 0,
            "the exported symbol itself has zero call sites in this hit set — not 4"
        );
    }

    #[test]
    fn namesakes_verdict_flags_distinct_unconnected_definitions() {
        let mut res = scan_files([("src/a.rs", "pub fn widget() {}\n")], "widget");
        let snapshot: Snapshot = serde_json::from_str(
            r#"{
                "metadata": {},
                "files": [
                    {"path": "src/a.rs", "language": "rust", "exports": [{"name": "widget", "kind": "function", "export_type": "named", "line": 1}]},
                    {"path": "src/b.rs", "language": "rust", "exports": [{"name": "widget", "kind": "function", "export_type": "named", "line": 5}]},
                    {"path": "src/c.rs", "language": "rust", "exports": [{"name": "widget", "kind": "function", "export_type": "named", "line": 9}]},
                    {"path": "src/d.rs", "language": "rust", "exports": [{"name": "widget", "kind": "function", "export_type": "named", "line": 13}]}
                ]
            }"#,
        )
        .expect("minimal snapshot deserializes via serde defaults");
        enrich_with_snapshot(&mut res, &snapshot);

        let namesakes = res
            .namesakes
            .as_ref()
            .expect("four unconnected same-name definitions must produce a namesakes verdict");
        assert_eq!(namesakes.distinct_definitions, 4);
        assert_eq!(
            namesakes.files,
            vec![
                "src/a.rs".to_string(),
                "src/b.rs".to_string(),
                "src/c.rs".to_string(),
                "src/d.rs".to_string(),
            ]
        );
    }

    #[test]
    fn semantic_label_joins_log_message_at_matching_line() {
        let mut res = scan_files(
            [("src/service.rs", "fn run() {\n    let startup = true;\n}\n")],
            "startup",
        );
        let snapshot: Snapshot = serde_json::from_str(
            r#"{
                "metadata": {},
                "files": [
                    {
                        "path": "src/service.rs",
                        "language": "rust",
                        "log_messages": [
                            {"level": "info", "macro_or_fn": "log::info!", "format_string": "startup", "line": 2}
                        ]
                    }
                ]
            }"#,
        )
        .expect("minimal snapshot deserializes via serde defaults");
        enrich_with_snapshot(&mut res, &snapshot);

        let hit = res
            .occurrences
            .iter()
            .find(|o| o.line == 2)
            .expect("the `startup` hit on line 2 is present");
        assert_eq!(
            hit.semantic_label.as_deref(),
            Some("log:info"),
            "a hit on a line recorded in log_messages must carry the log-level label"
        );
    }

    #[test]
    fn hit_shape_withholds_the_dataflow_story_for_a_module_declaration() {
        // `loct find health_score` narrated "1 definition, 1 write site, 60
        // read site(s) — state flag / single-writer pattern" when the sole
        // definition was `pub mod health_score;`. Role *counts* cannot tell a
        // module from a variable; the introducer can, and the narrative must
        // not outrun it.
        //
        // The fixture deliberately does NOT spell `health_score`: the
        // grep-impossible eval runs `loct find health_score` against this very
        // repository, so a test using that name would add a definition to the
        // live hit set and quietly disarm the question this test protects.
        let src = "\
pub mod shape_probe_score;\n\
shape_probe_score = 5;\n\
read_one(shape_probe_score);\n\
read_two(shape_probe_score);\n";
        let res = scan_files([("src/analyzer/mod.rs", src)], "shape_probe_score");

        let shape = res.hit_shape.as_ref().expect("hit_shape present");
        assert_eq!(
            (shape.definitions, shape.writers, shape.readers),
            (1, 1, 2),
            "precondition: the counts alone still look like a single-writer flag"
        );
        assert_ne!(
            shape.label, "single_writer",
            "a module declaration is not a state flag: {shape:?}"
        );
        let note = shape.note.clone().unwrap_or_default();
        assert!(
            !note.contains("state flag"),
            "state-flag wording survived: {note}"
        );
        assert!(
            note.contains("`mod`"),
            "the withheld shape must name what the definition actually is: {note}"
        );
    }

    #[test]
    fn hit_shape_still_narrates_a_real_value_declaration() {
        // The gate is about *what* the definition is, not about muting the
        // shape layer: a genuine value declaration keeps its story.
        let src = "\
const shape_probe_score: u8 = 1;\n\
shape_probe_score = 5;\n\
read_one(shape_probe_score);\n";
        let res = scan_files([("src/state.rs", src)], "shape_probe_score");

        let shape = res.hit_shape.as_ref().expect("hit_shape present");
        assert_eq!(
            shape.label, "single_writer",
            "const + write + read is exactly the shape this label exists for: {shape:?}"
        );
    }

    #[test]
    fn swift_var_is_definition_and_assignment_is_mutation() {
        // Operator proof case (trustAgentConnection): Swift `var` declaration
        // and a later assignment must not all collapse to `reference` with
        // definitions: 0. Lexical introducers + cross-lang mutation cover the
        // line-local half; symbol-table enrichment seals the definition role.
        let src = "\
class SSHClient {\n\
    var trustAgentConnection: Bool = true\n\
    func connect() {\n\
        client.trustAgentConnection = false\n\
    }\n\
}\n\
class AgentConstraints {\n\
    func enforce() {\n\
        return client.trustAgentConnection\n\
    }\n\
}\n";
        let mut res = scan_files([("SSHClient.swift", src)], "trustAgentConnection");
        assert_eq!(res.total, 3, "decl + write + read");

        let roles: Vec<MatchRole> = res.occurrences.iter().map(|o| o.match_role).collect();
        assert!(
            roles.contains(&MatchRole::Definition),
            "var introducer must yield definition, got {roles:?}"
        );
        assert!(
            roles.contains(&MatchRole::Mutation),
            "assignment must yield mutation, got {roles:?}"
        );
        assert!(
            roles.contains(&MatchRole::Reference),
            "bare read must stay reference, got {roles:?}"
        );

        let summary = res.role_summary.as_ref().expect("role_summary present");
        assert_eq!(summary.definitions, 1);
        assert!(summary.callsites >= 2);

        let shape = res.hit_shape.as_ref().expect("hit_shape present");
        assert_eq!(
            shape.label, "single_writer",
            "1 def + 1 write + reads → single_writer, got {:?}",
            shape
        );

        // Snapshot with the export proves symbol-table reclassification path.
        let snapshot: Snapshot = serde_json::from_str(
            r#"{
                "metadata": {},
                "files": [{
                    "path": "SSHClient.swift",
                    "exports": [
                        {"name": "SSHClient", "kind": "class", "export_type": "named", "line": 1},
                        {"name": "trustAgentConnection", "kind": "var", "export_type": "named", "line": 2},
                        {"name": "connect", "kind": "func", "export_type": "named", "line": 3},
                        {"name": "AgentConstraints", "kind": "class", "export_type": "named", "line": 7},
                        {"name": "enforce", "kind": "func", "export_type": "named", "line": 8}
                    ]
                }],
                "edges": [
                    {"from": "AgentConstraints.swift", "to": "SSHClient.swift", "label": "import"}
                ]
            }"#,
        )
        .expect("swift snapshot deserializes");
        enrich_with_snapshot(&mut res, &snapshot);

        let def = res
            .occurrences
            .iter()
            .find(|o| o.match_role == MatchRole::Definition)
            .expect("definition role survives enrichment");
        assert_eq!(def.line, 2);
        assert_eq!(def.confidence, MatchConfidence::High);
        assert!(
            def.resolved_definition
                .as_ref()
                .is_some_and(|d| d.name == "trustAgentConnection"),
            "definition site resolves to itself via symbol table"
        );
        assert!(
            def.enclosing_facts
                .as_ref()
                .is_some_and(|f| f.fan_in == 1 && f.exported),
            "enclosing facts carry proven fan-in and export flag"
        );

        let post = res
            .role_summary
            .as_ref()
            .expect("role_summary after enrich");
        assert_eq!(post.definitions, 1, "symbol table must not drop the def");
        assert_eq!(
            res.hit_shape.as_ref().map(|s| s.label),
            Some("single_writer")
        );
    }

    #[test]
    fn underscore_grouped_numeric_literals_match_folded_digits() {
        let line = "const LIMIT: u32 = 510_464;";
        let column = line.find("510_464").expect("literal") + 1;
        assert_eq!(occurrences_in_line(line, "510464"), vec![column]);
        assert_eq!(occurrences_in_line(line, "510_464"), vec![column]);
        assert!(occurrences_in_line(line, "a510464").is_empty());
        assert!(occurrences_in_line("let utterance_id = 1;", "id").is_empty());
        assert!(occurrences_in_line("let a510464 = 1;", "510464").is_empty());
    }

    #[test]
    fn css_theme_custom_property_is_style_variable() {
        let src = "@theme {\n  --font-sans: \"Inter\";\n}\n";
        let res = scan_files([("theme.css", src)], "--font-sans");
        assert_eq!(res.total, 1);
        assert_eq!(res.occurrences[0].match_role, MatchRole::StyleVariable);
    }

    #[test]
    fn swift_let_declaration_is_definition() {
        let src = "let sessionToken = \"abc\"\nprint(sessionToken)\n";
        let res = scan_files([("Session.swift", src)], "sessionToken");
        let roles: Vec<MatchRole> = res.occurrences.iter().map(|hit| hit.match_role).collect();
        assert!(
            roles.contains(&MatchRole::Definition),
            "Swift let must be a definition, got {roles:?}"
        );
    }

    #[test]
    fn enum_variant_construction_is_use_not_definition() {
        let src =
            "enum Status { Ready }\nlet value = Status::Ready;\nlet built = Ready { code: 1 };\n";
        let res = scan_files([("status.rs", src)], "Ready");
        let by_line: Vec<(usize, MatchRole)> = res
            .occurrences
            .iter()
            .map(|hit| (hit.line, hit.match_role))
            .collect();
        assert!(
            by_line.contains(&(1, MatchRole::Definition)),
            "variant on the enum line is a definition: {by_line:?}"
        );
        assert!(
            by_line.contains(&(2, MatchRole::Reference)),
            "Status::Ready is a use: {by_line:?}"
        );
        assert!(
            by_line.contains(&(3, MatchRole::Reference)),
            "Ready {{ }} construction is a use: {by_line:?}"
        );
    }

    #[test]
    fn enrich_promotes_export_line_to_definition_over_reference() {
        // Even when the lexical introducer is unknown (no keyword), a snapshot
        // export on the exact line must win over a bare reference role.
        let mut res = scan_files(
            [("Weird.xyz", "    trustAgentConnection\n")],
            "trustAgentConnection",
        );
        assert_eq!(res.occurrences[0].match_role, MatchRole::Reference);

        let snapshot: Snapshot = serde_json::from_str(
            r#"{
                "metadata": {},
                "files": [{
                    "path": "Weird.xyz",
                    "exports": [
                        {"name": "trustAgentConnection", "kind": "var", "export_type": "named", "line": 1}
                    ]
                }]
            }"#,
        )
        .expect("snapshot");
        enrich_with_snapshot(&mut res, &snapshot);
        assert_eq!(res.occurrences[0].match_role, MatchRole::Definition);
        assert_eq!(res.occurrences[0].confidence, MatchConfidence::High);
        assert_eq!(res.role_summary.as_ref().unwrap().definitions, 1);
    }

    #[test]
    fn zero_results_suggest_broadening_without_fuzzy_evidence() {
        let res = scan_files([("src/lib.rs", "pub fn present() {}")], "MissingSymbol");
        assert_eq!(res.total, 0);
        assert_eq!(res.query_kind, QueryKind::Identifier);
        assert!(res.scope_classifications.is_empty());
        assert!(res.suggested_next.iter().any(|s| {
            s.command == "loct find --discover 'MissingSymbol' --json"
                && s.reason
                    .contains("without treating suggestions as evidence")
        }));
    }

    #[test]
    fn ts_bare_identifier_is_identifier() {
        assert_eq!(
            first_kind("a.ts", "  const x = backdrop;", "backdrop"),
            OccurrenceKind::Identifier
        );
    }

    #[test]
    fn rust_doc_comment_is_comment() {
        assert_eq!(
            first_kind("a.rs", "/// uses the backdrop counter", "backdrop"),
            OccurrenceKind::Comment
        );
    }

    #[test]
    fn rust_plain_read_is_identifier_not_unknown() {
        // The honest upgrade: an ordinary read is `identifier`, not `unknown`.
        assert_eq!(
            first_kind("a.rs", "    let n = backdrop;", "backdrop"),
            OccurrenceKind::Identifier
        );
    }

    // ----- whole_token boundary -----

    #[test]
    fn whole_token_excludes_hyphenated_neighbors() {
        let line = "  z-index: var(--sample-z-overlay-backdrop);";
        // Default boundary: `backdrop` leaks into the hyphenated custom property.
        assert_eq!(occurrences_in_line_with(line, "backdrop", false).len(), 1);
        // whole_token: hyphen is token-internal, so the noisy hit disappears.
        assert!(occurrences_in_line_with(line, "backdrop", true).is_empty());
    }

    #[test]
    fn whole_token_keeps_free_standing_token() {
        let line = ".backdrop { opacity: 0.5; }";
        assert_eq!(occurrences_in_line_with(line, "backdrop", true), vec![2]);
    }

    #[test]
    fn scan_files_with_whole_token_drops_z_index_noise() {
        let css = ".backdrop {}\n  --sample-z-overlay-backdrop: 40;";
        let loose = scan_files_with([("a.css", css)], "backdrop", ScanOptions::default());
        let tight = scan_files_with(
            [("a.css", css)],
            "backdrop",
            ScanOptions {
                whole_token: true,
                ..Default::default()
            },
        );
        assert_eq!(loose.total, 2, "default boundary keeps both hits");
        assert_eq!(
            tight.total, 1,
            "whole_token keeps only the free-standing one"
        );
    }

    // ----- aggregation: group_by_file + count_only/slim -----

    #[test]
    fn group_by_file_rolls_up_per_file_counts() {
        let mut res = scan_files(
            [
                ("a.css", ".backdrop {}\n.backdrop {}"),
                ("b.css", ".backdrop {}"),
            ],
            "backdrop",
        );
        res.apply_report(ReportOptions {
            group_by_file: true,
            count_only: false,
            offset: 0,
            limit: None,
        });
        let by_file = res.by_file.expect("group_by_file populates by_file");
        assert_eq!(by_file.len(), 2);
        assert_eq!(
            by_file[0],
            FileCount {
                file: "a.css".into(),
                count: 2,
                scope_classification: ScopeClassification::Production,
            }
        );
        assert_eq!(
            by_file[1],
            FileCount {
                file: "b.css".into(),
                count: 1,
                scope_classification: ScopeClassification::Production,
            }
        );
        // The full list is still present (group_by_file is additive).
        assert_eq!(res.occurrences.len(), 3);
    }

    #[test]
    fn count_only_suppresses_occurrences_but_keeps_total() {
        let mut res = scan_files([("a.css", ".backdrop {}\n.backdrop {}")], "backdrop");
        res.apply_report(ReportOptions {
            group_by_file: false,
            count_only: true,
            offset: 0,
            limit: None,
        });
        assert!(res.slim, "count_only marks the result slim");
        assert!(res.occurrences.is_empty(), "occurrences suppressed");
        assert_eq!(res.total, 2, "total survives slim truncation");
        assert_eq!(res.files_matched, 1);
    }

    #[test]
    fn slim_serialization_is_distinguishable_from_not_found() {
        let mut res = scan_files([("a.css", ".backdrop {}")], "backdrop");
        res.apply_report(ReportOptions {
            group_by_file: false,
            count_only: true,
            offset: 0,
            limit: None,
        });
        let json = serde_json::to_value(&res).unwrap();
        assert_eq!(json["slim"], serde_json::json!(true));
        assert_eq!(json["total"], serde_json::json!(1));
        // by_file omitted when not requested (additive, no shape churn).
        assert!(json.get("by_file").is_none());
    }

    #[test]
    fn paged_report_returns_requested_slice_with_next_offset() {
        let mut res = scan_files(
            [("a.css", ".backdrop {}\n.backdrop {}\n.backdrop {}")],
            "backdrop",
        );
        res.apply_report(ReportOptions {
            group_by_file: false,
            count_only: false,
            offset: 1,
            limit: Some(1),
        });

        let page = res.page.expect("limit populates page metadata");
        assert_eq!(res.total, 3, "total remains the full occurrence count");
        assert_eq!(res.occurrences.len(), 1);
        assert_eq!(res.emitted, 1);
        assert_eq!(res.offset, 1);
        assert!(res.truncated);
        assert_eq!(res.occurrences[0].line, 2);
        assert_eq!(page.offset, 1);
        assert_eq!(page.limit, 1);
        assert_eq!(page.returned, 1);
        assert!(page.has_more);
        assert_eq!(page.next_offset, Some(2));
    }

    #[test]
    fn paged_report_handles_final_page_without_next_offset() {
        let mut res = scan_files([("a.css", ".backdrop {}\n.backdrop {}")], "backdrop");
        res.apply_report(ReportOptions {
            group_by_file: false,
            count_only: false,
            offset: 1,
            limit: Some(10),
        });

        let page = res.page.expect("limit populates page metadata");
        assert_eq!(res.occurrences.len(), 1);
        assert_eq!(page.returned, 1);
        assert!(!page.has_more);
        assert_eq!(page.next_offset, None);
    }

    #[test]
    fn test_coverage_contract_statistics() {
        let files = [
            ("src/lib.rs", "pub fn hello() {}"),
            ("tests/fixtures/foo.rs", "fn test_foo() {}"),
            ("dist/bundle.js", "console.log(1);"),
        ];
        let res = scan_files_with_scope(
            files.iter().map(|(p, c)| (*p, *c)),
            "hello",
            ScanOptions::default(),
            FileScope::default(),
        );
        let scope = res.scope.expect("scope stats must be populated");
        // truth contract: every universe file is scanned; artifact
        // classes are accounting overlays, not subtractions from coverage.
        assert_eq!(scope.files_scanned, 3);
        assert_eq!(scope.fixtures, 1);
        assert_eq!(scope.generated, 1);
        assert_eq!(scope.vendored, 0);
        assert_eq!(scope.templates, 0);
        assert_eq!(scope.files_in_universe, 3);
        assert_eq!(scope.files_scanned, scope.files_in_universe);
        assert!(res.coverage_line.contains("scanned 3 of 3 indexed files"));
        assert!(res.coverage_line.contains("fixtures(1)"));
        assert!(res.coverage_line.contains("generated(1)"));
        assert_eq!(res.universe.indexed_files, 3);
        assert_eq!(res.universe.scanned_files, 3);
        assert!(res.universe.scan_complete);
        assert_eq!(res.universe.tracked.files, None);
        assert_eq!(res.universe.untracked.files, None);
        assert_eq!(res.universe.ignored.files, Some(0));
        assert_eq!(res.universe.generated.files, Some(1));
        assert_eq!(res.universe.fixtures.files, Some(1));
        assert!(!res.universe.exclusions.is_empty());
        assert!(res.universe.has_exclusion_boundary());
        let caveat = res
            .universe
            .absence_exclusion_caveat()
            .expect("outside_snapshot makes absolute absence conditional");
        assert!(caveat.contains("scanned universe"));
        assert!(caveat.contains("outside_snapshot"));
    }

    #[test]
    fn snapshot_universe_exposes_unreadable_delta_without_inventing_git_counts() {
        let mut snapshot = Snapshot::new(vec!["src".to_string()]);
        snapshot
            .files
            .push(FileAnalysis::new("src/readable.rs".into()));
        snapshot
            .files
            .push(FileAnalysis::new("src/non_utf8.bin".into()));

        let mut res = scan_files([("src/readable.rs", "pub fn needle() {}")], "needle");
        res.declare_snapshot_universe(&snapshot, FileScope::default());

        assert_eq!(res.universe.indexed_files, 2);
        assert_eq!(res.universe.scanned_files, 1);
        assert!(!res.universe.scan_complete);
        assert!(res.coverage_line.contains("coverage incomplete"));
        let unreadable = res
            .universe
            .exclusions
            .iter()
            .find(|entry| entry.kind == "unreadable_or_non_utf8")
            .expect("silent indexed/scanned delta must become an exclusion");
        assert_eq!(unreadable.files, Some(1));
        assert_eq!(res.universe.tracked.files, None);
        assert_eq!(res.universe.untracked.files, None);
    }

    /// when the snapshot carries gather scan diagnostics, the
    /// `outside_snapshot` boundary gets an exact count and per-reason
    /// exclusions name a capped path sample instead of `files: None`.
    #[test]
    fn snapshot_universe_names_excluded_paths_from_scan_diagnostics() {
        use crate::fs_utils::{GatherDiagnostics, GatherExclusionBucket, GatherExclusionReason};

        let mut snapshot = Snapshot::new(vec![".".to_string()]);
        snapshot
            .files
            .push(FileAnalysis::new("src/present.rs".into()));
        snapshot.scan_diagnostics = Some(GatherDiagnostics {
            buckets: vec![
                GatherExclusionBucket {
                    reason: GatherExclusionReason::UnsupportedExtension,
                    count: 2,
                    sample: vec!["notes.xyz".to_string(), "data.bin".to_string()],
                },
                GatherExclusionBucket {
                    reason: GatherExclusionReason::Hidden,
                    count: 1,
                    sample: vec![".hidden/data.rs".to_string()],
                },
            ],
        });

        let mut res = scan_files([("src/present.rs", "pub fn needle() {}")], "needle");
        res.declare_snapshot_universe(&snapshot, FileScope::default());

        let outside = res
            .universe
            .exclusions
            .iter()
            .find(|entry| entry.kind == "outside_snapshot")
            .expect("outside_snapshot boundary must remain");
        assert_eq!(outside.files, Some(3), "diagnostics give an exact count");

        let unsupported = res
            .universe
            .exclusions
            .iter()
            .find(|entry| entry.kind == "unsupported_extension")
            .expect("per-reason exclusion must exist");
        assert_eq!(unsupported.files, Some(2));
        assert_eq!(unsupported.sample, vec!["notes.xyz", "data.bin"]);

        // Human surfaces: concise sample mentions, never full lists.
        let summary = res.universe.exclusion_kinds_summary();
        assert!(summary.contains("unsupported_extension(2), e.g. notes.xyz"));
        assert!(res.coverage_line.contains("excluded sample:"));
        assert!(
            res.coverage_line
                .contains("notes.xyz (unsupported_extension)")
        );
    }

    /// the untracked overlay names the untracked paths (sample)
    /// and marks truncation explicitly.
    #[test]
    fn untracked_overlay_carries_path_sample() {
        let mut universe = IndexedUniverse::from_analyses_with_tracked(&[], None);
        universe.declare_untracked(3, false, 0, vec!["scratch.rs".to_string()]);

        let exclusion = universe
            .exclusions
            .iter()
            .find(|entry| entry.kind == "untracked")
            .expect("untracked exclusion must exist");
        assert_eq!(exclusion.files, Some(3));
        assert_eq!(exclusion.sample, vec!["scratch.rs"]);
        assert!(
            exclusion
                .reason
                .contains("sample truncated to first 1 of 3 paths"),
            "truncation must be explicit: {}",
            exclusion.reason
        );
        assert_eq!(
            universe.exclusion_sample_note().as_deref(),
            Some("excluded sample: scratch.rs (untracked)")
        );
    }

    #[test]
    fn analyzer_universe_declares_generated_fixtures_and_ignored_policy() {
        let product = FileAnalysis::new("src/lib.rs".into());
        let mut generated = FileAnalysis::new("src/generated/client.rs".into());
        generated.is_generated = true;
        let fixture = FileAnalysis::new("tests/fixtures/sample.rs".into());
        let mut ignored = FileAnalysis::new("vendor/ignored.rs".into());
        ignored.ignored = true;

        // this test is about the artifact-classification policy
        // (generated/fixtures/ignored), not about git tracking — use the
        // injectable core directly with `tracked: None` so it stays a unit
        // test (no real `git` process) and keeps testing exactly what it
        // always tested. See `h9_*` tests below for the tracked-count gap.
        let universe = IndexedUniverse::from_analyses_with_tracked(
            &[product, generated, fixture, ignored],
            None,
        );

        assert_eq!(universe.indexed_files, 4);
        assert_eq!(universe.scanned_files, 4);
        assert!(universe.scan_complete);
        assert_eq!(universe.tracked.files, None);
        assert_eq!(universe.untracked.files, None);
        assert_eq!(universe.ignored.files, Some(1));
        assert_eq!(universe.generated.files, Some(1));
        assert_eq!(universe.fixtures.files, Some(1));
        assert!(!universe.exclusions.is_empty());
    }

    #[test]
    fn tracked_exceeding_scanned_exposes_the_coverage_gap() {
        // A fake `tracked` count ahead of `analyses.len()` — no real `git`
        // process spawned — must surface the shortfall instead of the old
        // tautological indexed==scanned==100% claim.
        let product = FileAnalysis::new("src/lib.rs".into());
        let universe = IndexedUniverse::from_analyses_with_tracked(&[product], Some(5));

        assert_eq!(universe.scanned_files, 1);
        assert_eq!(universe.tracked.files, Some(5));
        assert!(
            !universe.scan_complete,
            "git tracks more files than were scanned — coverage must not claim complete"
        );
        assert!(
            universe
                .exclusions
                .iter()
                .any(|exclusion| exclusion.kind == "tracked_not_scanned"
                    && exclusion.files == Some(4)),
            "the exact shortfall (5 tracked - 1 scanned = 4) must be a named, counted exclusion: {:?}",
            universe.exclusions
        );
        assert!(
            universe.summary_line().contains("coverage incomplete"),
            "the honest gap must surface in the human summary line too: {}",
            universe.summary_line()
        );
    }

    #[test]
    fn tracked_at_or_below_scanned_stays_complete() {
        let a = FileAnalysis::new("src/a.rs".into());
        let b = FileAnalysis::new("src/b.rs".into());
        let universe = IndexedUniverse::from_analyses_with_tracked(&[a, b], Some(2));

        assert!(universe.scan_complete);
        assert!(
            !universe
                .exclusions
                .iter()
                .any(|exclusion| exclusion.kind == "tracked_not_scanned"),
            "tracked == scanned is genuinely complete — no shortfall to name"
        );
    }

    #[test]
    fn no_tracked_count_stays_honestly_unknown() {
        // Non-git dirs (or a failed git call) must not invent a tracked
        // count — `from_analyses`'s own git call already returns `None` for
        // these; this exercises the same contract through the injectable core.
        let product = FileAnalysis::new("src/lib.rs".into());
        let universe = IndexedUniverse::from_analyses_with_tracked(&[product], None);

        assert_eq!(universe.tracked.files, None);
        assert!(universe.scan_complete);
    }

    #[test]
    fn new_kind_labels_match_serialized_values() {
        for (kind, label) in [
            (OccurrenceKind::CssProperty, "css_property"),
            (OccurrenceKind::ClassToken, "class_token"),
            (OccurrenceKind::CustomProperty, "custom_property"),
            (OccurrenceKind::Comment, "comment"),
            (OccurrenceKind::StringLiteral, "string_literal"),
            (OccurrenceKind::DataAttribute, "data_attribute"),
            (OccurrenceKind::Identifier, "identifier"),
        ] {
            assert_eq!(kind.as_str(), label);
            assert_eq!(
                serde_json::to_string(&kind).unwrap(),
                format!("\"{label}\"")
            );
        }
    }

    #[test]
    fn expand_literal_patterns_splits_agent_pipe_or() {
        let patterns =
            expand_literal_patterns(&["global_async_runtime|get_tokio_runtime".to_string()]);
        assert_eq!(
            patterns,
            vec![
                "global_async_runtime".to_string(),
                "get_tokio_runtime".to_string()
            ]
        );
    }

    #[test]
    fn expand_literal_patterns_multi_arg_or() {
        let patterns = expand_literal_patterns(&[
            "Props".to_string(),
            "Options".to_string(),
            "ViewModel".to_string(),
        ]);
        assert_eq!(patterns, vec!["Props", "Options", "ViewModel"]);
    }

    #[test]
    fn expand_literal_patterns_splits_regexish_terms_as_literals() {
        // Pipe still splits; each term is exact-string (not regex). Real regex
        // OR remains `--regex`.
        let patterns = expand_literal_patterns(&["foo.*|bar+".to_string()]);
        assert_eq!(patterns, vec!["foo.*".to_string(), "bar+".to_string()]);
    }

    #[test]
    fn expand_literal_patterns_respects_escaped_pipe() {
        let patterns = expand_literal_patterns(&["a\\|b|c".to_string()]);
        assert_eq!(patterns, vec!["a|b".to_string(), "c".to_string()]);
    }

    #[test]
    fn multi_literal_scan_unions_exact_hits() {
        let files = [
            ("a.rs", "fn global_async_runtime() {}"),
            ("b.rs", "fn get_tokio_runtime() {}"),
            ("c.rs", "fn other() {}"),
        ];
        let patterns = expand_literal_patterns(&["global_async_runtime|get_tokio_runtime".into()]);
        let parts: Vec<_> = patterns
            .iter()
            .map(|p| scan_files_with(files.iter().copied(), p, ScanOptions::default()))
            .collect();
        let merged = merge_occurrence_results("global_async_runtime|get_tokio_runtime", parts);
        assert_eq!(merged.match_mode, MatchMode::MultiLiteral);
        assert_eq!(merged.total, 2);
        assert_eq!(merged.files_matched, 2);
        let texts: Vec<_> = merged
            .occurrences
            .iter()
            .map(|o| o.matched_text.as_str())
            .collect();
        assert!(texts.contains(&"global_async_runtime"));
        assert!(texts.contains(&"get_tokio_runtime"));
    }

    #[test]
    fn multiliteral_or_with_metachars_splits() {
        // G-MULTILITERAL-DEGRADE: `.` / `(` in a term must not veto pipe-split.
        let dotted = expand_literal_patterns(&["foo.bar|baz".to_string()]);
        assert_eq!(dotted, vec!["foo.bar".to_string(), "baz".to_string()]);
        let parens = expand_literal_patterns(&["init(|ready".to_string()]);
        assert_eq!(parens, vec!["init(".to_string(), "ready".to_string()]);

        let files = [
            ("a.rs", "let x = foo.bar;\n"),
            ("b.rs", "const baz = 1;\n"),
            ("c.rs", "fn other() {}\n"),
        ];
        let merged = scan_files_for_literal_query(
            &files,
            "foo.bar|baz",
            ScanOptions::default(),
            FileScope::default(),
        );
        assert_eq!(merged.match_mode, MatchMode::MultiLiteral);
        assert_eq!(merged.match_mode.interpreted_as(), "multi_literal");
        assert_eq!(
            merged.total, 2,
            "both terms must hit as exact literals, not 0"
        );
        let texts: Vec<_> = merged
            .occurrences
            .iter()
            .map(|o| o.matched_text.as_str())
            .collect();
        assert!(texts.contains(&"foo.bar"));
        assert!(texts.contains(&"baz"));
    }

    #[test]
    fn pipe_query_reports_interpretation() {
        // Zero-hit must name how the query was interpreted — not a silent
        // fixed_string search for the pipe character.
        let files = [("a.rs", "fn present() {}\n")];
        let merged = scan_files_for_literal_query(
            &files,
            "no_such_foo.bar|no_such_baz",
            ScanOptions::default(),
            FileScope::default(),
        );
        assert_eq!(merged.total, 0);
        assert_eq!(merged.match_mode, MatchMode::MultiLiteral);
        assert_eq!(merged.match_mode.interpreted_as(), "multi_literal");

        let single = scan_files_with(
            files.iter().copied(),
            "no_such_ident",
            ScanOptions::default(),
        );
        assert_eq!(single.total, 0);
        assert_eq!(single.match_mode.interpreted_as(), "fixed_string");
        assert_eq!(MatchMode::Regex.interpreted_as(), "regex");

        assert!(
            positional_dot_query_error(&["runtime-install".into(), ".".into()]).is_some(),
            "grep-style trailing '.' must be a loud positional error"
        );
        assert!(
            positional_dot_query_error(&[".".into()]).is_none(),
            "a single-query literal '.' stays a literal search"
        );
    }

    #[test]
    fn generated_files_filterable_in_literal_scan() {
        let files = [
            ("src/banner.rs", "fn banner_marker() {}\n"),
            ("dist/bundle.js", "function banner_marker() {}\n"),
            (
                "tests/fixtures/mermaid.min.js",
                "/* minified */ banner_marker();\n",
            ),
        ];

        // 1) Default scan (opt-in flag not set): all 3 hits present, matches historical behavior
        let default_res = scan_files_with(
            files.iter().copied(),
            "banner_marker",
            ScanOptions::default(),
        );
        assert_eq!(
            default_res.total, 3,
            "default scan should include all 3 hits"
        );
        assert_eq!(default_res.files_matched, 3);
        assert_eq!(default_res.generated_skipped, None);
        assert!(
            !default_res.coverage_line.contains("generated_skipped"),
            "default coverage line should not mention generated_skipped"
        );

        // 2) Opt-in `--no-generated`: generated and minified files are skipped and counted
        let no_gen_res = scan_files_with(
            files.iter().copied(),
            "banner_marker",
            ScanOptions {
                whole_token: false,
                no_generated: true,
            },
        );
        assert_eq!(no_gen_res.total, 1, "only production source should remain");
        assert_eq!(no_gen_res.files_matched, 1);
        assert_eq!(no_gen_res.occurrences[0].file, "src/banner.rs");
        assert_eq!(
            no_gen_res.generated_skipped,
            Some(2),
            "two generated/minified hits must be counted in generated_skipped"
        );
        assert!(
            no_gen_res.coverage_line.contains("generated_skipped: 2"),
            "coverage line must include generated_skipped: 2, got: {}",
            no_gen_res.coverage_line
        );
    }

    #[test]
    fn snapshot_records_generated_flag_used_in_enrichment() {
        use crate::types::FileAnalysis;

        let files = [
            ("src/core.rs", "fn target_symbol() {}\n"),
            ("src/custom_codegen.rs", "fn target_symbol() {}\n"),
        ];

        let mut res = scan_files_with(
            files.iter().copied(),
            "target_symbol",
            ScanOptions {
                whole_token: false,
                no_generated: true,
            },
        );
        let mut snapshot = Snapshot::new(vec![".".into()]);
        let mut f1 = FileAnalysis::new("src/core.rs".into());
        f1.is_generated = false;
        let mut f2 = FileAnalysis::new("src/custom_codegen.rs".into());
        f2.is_generated = true;
        snapshot.files = vec![f1, f2];

        enrich_with_snapshot(&mut res, &snapshot);
        assert_eq!(res.total, 1);
        assert_eq!(res.occurrences[0].file, "src/core.rs");
        assert_eq!(res.generated_skipped, Some(1));
        assert!(
            res.coverage_line.contains("generated_skipped: 1"),
            "coverage line must reflect snapshot-recorded generated hits, got: {}",
            res.coverage_line
        );
    }

    #[test]
    fn regex_scan_filters_generated_files() {
        let files = [
            ("src/banner.rs", "fn banner_marker_foo() {}\n"),
            ("tests/fixtures/mermaid.min.js", "banner_marker_bar();\n"),
        ];
        let re = regex::Regex::new("banner_marker_\\w+").unwrap();

        let default_res = scan_files_with_regex(files.iter().copied(), &re, FileScope::default());
        assert_eq!(default_res.total, 2);
        assert_eq!(default_res.generated_skipped, None);

        let no_gen_res = scan_files_with_regex_opts(
            files.iter().copied(),
            &re,
            FileScope::default(),
            ScanOptions {
                whole_token: false,
                no_generated: true,
            },
        );
        assert_eq!(no_gen_res.total, 1);
        assert_eq!(no_gen_res.occurrences[0].file, "src/banner.rs");
        assert_eq!(no_gen_res.generated_skipped, Some(1));
        assert!(no_gen_res.coverage_line.contains("generated_skipped: 1"));
    }
}
