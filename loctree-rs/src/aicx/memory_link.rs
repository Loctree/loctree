//! Shared, fail-closed decision resolver for diff and find.
//!
//! Search paths belong to the memory store. Only snapshot-proven targets
//! enter structural analysis; passage support and human authority are separate.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::overlay::{
    self, OverlayAuthority, OverlayLifecycle, OverlayTarget, OverlayVerification,
};
use super::{
    AicxClient, AicxSearchOutcome, AicxSearchWireItem, IndexSnapshot, OracleStatus,
    SearchProjection, SemanticReadiness,
};
use crate::analyzer::occurrences;
use crate::git::GitRepo;
use crate::impact::{ImpactOptions, analyze_impact};
use crate::pack::AuthorityLabel;
use crate::snapshot::Snapshot;

const MAX_QUERIES: usize = 3;
const MAX_TARGETS: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExcerptSource {
    MatchedPassage,
    LexicalContext,
    LegacySessionPreview,
    Unavailable,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateDisposition {
    Supported,
    WeakCandidate,
    Unsupported,
    Meta,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotSide {
    Base,
    Target,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangedSymbol {
    pub repo_path: String,
    pub qualified_symbol: String,
    pub side: SnapshotSide,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct MemoryTarget {
    pub repo_path: String,
    pub qualified_symbol: Option<String>,
    pub side: SnapshotSide,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcceptedDecision {
    pub session_id: Option<String>,
    pub project: String,
    pub agent: String,
    pub date: String,
    pub excerpt: String,
    pub excerpt_source: ExcerptSource,
    pub candidate_disposition: CandidateDisposition,
    pub authority: AuthorityLabel,
    pub targets: Vec<MemoryTarget>,
    pub classification: String,
    pub commit_link: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SuppressedCandidate {
    pub session_id: Option<String>,
    pub candidate_disposition: Option<CandidateDisposition>,
    pub excerpt_source: Option<ExcerptSource>,
    pub reason: String,
}

/// One lexical site, grouped by target, enclosing symbol and category. These
/// are lexical/AST observations, never a claim of compiler-resolved references.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolUseLocation {
    pub target: MemoryTarget,
    pub repo_path: String,
    pub line: usize,
    pub column: usize,
    pub enclosing_symbol: Option<String>,
    pub category: String,
    pub source: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileImpactClaim {
    pub target: MemoryTarget,
    pub label: String,
    pub direct_importers: Vec<String>,
    pub declaration_consumers: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecisionMemoryClaim {
    pub session_id: Option<String>,
    pub intent_id: Option<String>,
    pub authority: AuthorityLabel,
    pub classification: String,
    pub targets: Vec<MemoryTarget>,
    pub thesis: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImpactClaims {
    pub symbol_uses: Vec<SymbolUseLocation>,
    pub file_impact: Vec<FileImpactClaim>,
    pub decision_memory: Vec<DecisionMemoryClaim>,
    pub drifted_targets: Vec<MemoryTarget>,
    /// Explicit empty test list is a coverage gap, not evidence of no tests.
    pub tests: Vec<SymbolUseLocation>,
    pub coverage_gaps: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueryMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub returned_hits: Option<usize>,
    pub oracle_status: Option<OracleStatus>,
    pub index_snapshot: Option<IndexSnapshot>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AicxMemoryPayload {
    pub status: String,
    pub transport: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oracle_status: Option<OracleStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub index_snapshot: Option<IndexSnapshot>,
    pub accepted_decisions: Vec<AcceptedDecision>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub suppressed_candidates: Vec<SuppressedCandidate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub impact_claims: Option<ImpactClaims>,
    #[serde(default)]
    pub query_capped: bool,
    /// Preserve every envelope when diff issues several bounded queries.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub query_metadata: Vec<QueryMetadata>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "error_kind", rename_all = "snake_case")]
pub enum MemoryLinkError {
    AmbiguousProject {
        requested_project: String,
        candidates: Vec<String>,
        message: String,
    },
    ProjectNotFound {
        requested_project: String,
        message: String,
    },
    SemanticSearchUnavailable {
        cause: String,
        message: String,
    },
    Unavailable {
        reason: String,
    },
    TimedOut {
        timeout: Duration,
    },
}

impl std::fmt::Display for MemoryLinkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AmbiguousProject { message, .. }
            | Self::ProjectNotFound { message, .. }
            | Self::SemanticSearchUnavailable { message, .. } => f.write_str(message),
            Self::Unavailable { reason } => f.write_str(reason),
            Self::TimedOut { timeout } => write!(f, "AICX search timed out after {timeout:?}"),
        }
    }
}
impl std::error::Error for MemoryLinkError {}

pub struct MemoryLink {
    client: Arc<AicxClient>,
    cli_project: Option<String>,
    projection: SearchProjection,
}

impl MemoryLink {
    pub fn new(client: Arc<AicxClient>, cli_project: Option<String>) -> Self {
        Self {
            client,
            cli_project,
            projection: SearchProjection::Excerpt,
        }
    }

    /// Private output is closed before project resolution or any I/O. Until
    /// projection capability negotiation exists, no free-form field is safe.
    pub fn with_projection(mut self, projection: SearchProjection) -> Self {
        self.projection = projection;
        self
    }

    fn check_projection(&self) -> Result<(), MemoryLinkError> {
        if self.projection == SearchProjection::MetadataOnly {
            Err(MemoryLinkError::Unavailable {
                reason: "metadata_only projection support is unverified".into(),
            })
        } else {
            Ok(())
        }
    }

    pub fn resolve_for_diff(
        &self,
        git_owner_repo: Option<&str>,
        changed_symbols: &[ChangedSymbol],
        from_snapshot: Option<&Snapshot>,
        to_snapshot: &Snapshot,
        git_repo: Option<&GitRepo>,
        target_is_commit: bool,
    ) -> Result<AicxMemoryPayload, MemoryLinkError> {
        self.check_projection()?;
        let project = self.project(git_owner_repo, to_snapshot)?;
        let mut queries = Vec::new();
        for symbol in changed_symbols {
            if !symbol.qualified_symbol.trim().is_empty()
                && !queries.contains(&symbol.qualified_symbol)
            {
                queries.push(symbol.qualified_symbol.clone());
            }
        }
        let query_capped = queries.len() > MAX_QUERIES || changed_symbols.len() > MAX_TARGETS;
        queries.truncate(MAX_QUERIES);
        self.resolve(
            &project,
            &queries,
            ResolutionContext {
                changed: changed_symbols,
                base: from_snapshot,
                target: to_snapshot,
                git: git_repo,
                is_diff: true,
                target_is_commit,
                capped: query_capped,
            },
        )
    }

    pub fn resolve_for_find(
        &self,
        query: &str,
        git_owner_repo: Option<&str>,
        matched_symbols: &[String],
        snapshot: &Snapshot,
    ) -> Result<AicxMemoryPayload, MemoryLinkError> {
        self.check_projection()?;
        let project = self.project(git_owner_repo, snapshot)?;
        // One request also supports a natural-language query with zero local hits.
        // The returned passage, not an unrelated local match, supplies targets.
        let git = snapshot
            .metadata
            .roots
            .first()
            .and_then(|root| GitRepo::discover(Path::new(root)).ok());
        self.resolve(
            &project,
            &[query.to_string()],
            ResolutionContext {
                changed: &[],
                base: None,
                target: snapshot,
                git: git.as_ref(),
                is_diff: false,
                target_is_commit: false,
                capped: matched_symbols.iter().collect::<BTreeSet<_>>().len() > MAX_TARGETS,
            },
        )
    }

    fn project(&self, owner: Option<&str>, snapshot: &Snapshot) -> Result<String, MemoryLinkError> {
        self.cli_project
            .as_deref()
            .filter(|p| !p.trim().is_empty())
            .or(snapshot
                .metadata
                .git_owner_repo
                .as_deref()
                .filter(|p| !p.trim().is_empty()))
            .or(owner.filter(|p| !p.trim().is_empty()))
            .map(str::to_string)
            .ok_or_else(|| MemoryLinkError::AmbiguousProject {
                requested_project: String::new(),
                candidates: Vec::new(),
                message: "AICX project is unknown; supply --aicx-project owner/repo".into(),
            })
    }

    fn resolve(
        &self,
        project: &str,
        queries: &[String],
        context: ResolutionContext<'_>,
    ) -> Result<AicxMemoryPayload, MemoryLinkError> {
        let ResolutionContext {
            changed,
            base,
            target,
            git,
            is_diff,
            target_is_commit,
            mut capped,
        } = context;
        let mut payload = AicxMemoryPayload {
            status: "empty".into(),
            transport: "cli".into(),
            project: Some(project.into()),
            oracle_status: None,
            index_snapshot: None,
            accepted_decisions: Vec::new(),
            suppressed_candidates: Vec::new(),
            impact_claims: Some(ImpactClaims::default()),
            query_capped: capped,
            query_metadata: Vec::new(),
        };
        let mut rows = Vec::new();
        let mut degraded = false;
        for query in queries.iter().take(MAX_QUERIES) {
            match self
                .client
                .search_outcome(project, query, SearchProjection::Excerpt)
            {
                AicxSearchOutcome::Success {
                    items,
                    oracle_status,
                    index_snapshot,
                    transport,
                    ..
                } => {
                    let oracle_status = oracle_status.map(|status| *status);
                    degraded |= oracle_status
                        .as_ref()
                        .is_none_or(|o| !matches!(o.readiness(), SemanticReadiness::Ready));
                    degraded |= oracle_status
                        .as_ref()
                        .and_then(|o| o.retrieval.as_ref())
                        .is_some_and(|r| r.completeness.as_deref() == Some("partial"));
                    if payload.query_metadata.is_empty() {
                        payload.oracle_status = oracle_status.clone();
                        payload.index_snapshot = index_snapshot.clone();
                    }
                    payload.query_metadata.push(QueryMetadata {
                        returned_hits: Some(items.len()),
                        oracle_status,
                        index_snapshot,
                    });
                    payload.transport = transport;
                    rows.extend(items);
                }
                AicxSearchOutcome::AmbiguousProject {
                    requested_project,
                    candidates,
                    message,
                } => {
                    return Err(MemoryLinkError::AmbiguousProject {
                        requested_project,
                        candidates,
                        message,
                    });
                }
                AicxSearchOutcome::ProjectNotFound {
                    requested_project,
                    message,
                } => {
                    return Err(MemoryLinkError::ProjectNotFound {
                        requested_project,
                        message,
                    });
                }
                AicxSearchOutcome::SemanticSearchUnavailable { cause, message } => {
                    return Err(MemoryLinkError::SemanticSearchUnavailable { cause, message });
                }
                AicxSearchOutcome::Unavailable { reason } => {
                    return Err(MemoryLinkError::Unavailable { reason });
                }
                AicxSearchOutcome::TimedOut { timeout } => {
                    return Err(MemoryLinkError::TimedOut { timeout });
                }
            }
        }
        let mut claims = ImpactClaims::default();
        let mut bound = BTreeSet::new();
        // Changed symbols are independently verified on their own snapshot side.
        for change in changed.iter().take(MAX_TARGETS) {
            let candidate = MemoryTarget {
                repo_path: change.repo_path.clone(),
                qualified_symbol: Some(change.qualified_symbol.clone()),
                side: change.side,
            };
            if side_snapshot(change.side, base, target)
                .is_some_and(|s| target_exists(s, &candidate))
            {
                bound.insert(candidate);
            } else {
                claims.drifted_targets.push(candidate);
            }
        }
        let mut seen = BTreeSet::new();
        for row in rows {
            let excerpt = row
                .matches
                .iter()
                .filter(|s| !s.trim().is_empty())
                .cloned()
                .collect::<Vec<_>>()
                .join("\n");
            let identity = (
                row.session_id.clone(),
                row.session.clone(),
                excerpt.clone(),
                row.path.clone(),
            );
            if !seen.insert(identity) {
                continue;
            }
            let mut targets = BTreeSet::new();
            let mut drifted = false;
            // Verified overlays are an independent lane. Search row authority
            // stays agent/guess even when a joined overlay is human-confirmed.
            for (side, snapshot) in [
                (SnapshotSide::Base, base),
                (SnapshotSide::Target, Some(target)),
            ] {
                let Some(snapshot) = snapshot else {
                    continue;
                };
                for entry in joined_overlay(snapshot, project, &row) {
                    let candidate = match &entry.target {
                        OverlayTarget::Repo => None,
                        OverlayTarget::Path { path } => Some(MemoryTarget {
                            repo_path: path.clone(),
                            qualified_symbol: None,
                            side,
                        }),
                        OverlayTarget::Symbol {
                            path,
                            qualified_symbol,
                        } => {
                            let paths = symbol_paths(snapshot, qualified_symbol);
                            path.clone()
                                .or_else(|| (paths.len() == 1).then(|| paths[0].clone()))
                                .map(|repo_path| MemoryTarget {
                                    repo_path,
                                    qualified_symbol: Some(qualified_symbol.clone()),
                                    side,
                                })
                        }
                    };
                    let mut verified = Vec::new();
                    let classification = match candidate {
                        Some(candidate) if target_exists(snapshot, &candidate) => {
                            if bound.contains(&candidate) || bound.len() < MAX_TARGETS {
                                bound.insert(candidate.clone());
                                targets.insert(candidate.clone());
                                verified.push(candidate);
                            } else {
                                capped = true;
                            }
                            "grounded"
                        }
                        Some(candidate) => {
                            claims.drifted_targets.push(candidate);
                            drifted = true;
                            "drifted_targets"
                        }
                        None if matches!(entry.target, OverlayTarget::Repo) => "project_level",
                        None => {
                            drifted = true;
                            "drifted_targets"
                        }
                    };
                    claims.decision_memory.push(DecisionMemoryClaim {
                        session_id: row.session_id.clone(),
                        intent_id: Some(entry.intent_id),
                        authority: match entry.authority {
                            OverlayAuthority::OperatorConfirmed => AuthorityLabel::AicxOperator,
                            OverlayAuthority::AgentDerived => AuthorityLabel::AicxAgent,
                            OverlayAuthority::Inferred => AuthorityLabel::SemanticGuess,
                        },
                        classification: classification.into(),
                        targets: verified,
                        thesis: entry.thesis,
                    });
                }
            }
            // Independent verified overlay rows survive search abstention.
            for item in &targets {
                if bound.len() < MAX_TARGETS {
                    bound.insert(item.clone());
                } else if !bound.contains(item) {
                    capped = true;
                }
            }
            if row.candidate_disposition != Some(CandidateDisposition::Supported)
                || !matches!(
                    row.excerpt_source,
                    Some(ExcerptSource::MatchedPassage | ExcerptSource::LexicalContext)
                )
                || excerpt.trim().is_empty()
            {
                payload.suppressed_candidates.push(SuppressedCandidate {
                    session_id: row.session_id.clone(),
                    candidate_disposition: row.candidate_disposition,
                    excerpt_source: row.excerpt_source,
                    reason: "decision_acceptance_allowlist_not_satisfied".into(),
                });
                continue;
            }
            if !row.project.eq_ignore_ascii_case(project) {
                payload.suppressed_candidates.push(SuppressedCandidate {
                    session_id: row.session_id.clone(),
                    candidate_disposition: row.candidate_disposition,
                    excerpt_source: row.excerpt_source,
                    reason: "project_scope_mismatch".into(),
                });
                continue;
            }
            if is_diff {
                // Never verify a removed symbol against the target snapshot.
                for change in changed.iter().take(MAX_TARGETS) {
                    if mentions(&excerpt, &change.qualified_symbol) {
                        let candidate = MemoryTarget {
                            repo_path: change.repo_path.clone(),
                            qualified_symbol: Some(change.qualified_symbol.clone()),
                            side: change.side,
                        };
                        if bound.contains(&candidate) {
                            targets.insert(candidate);
                        } else {
                            drifted = true;
                        }
                    }
                }
            }
            for candidate in excerpt_targets(&excerpt, target, SnapshotSide::Target) {
                // A removed target belongs exclusively to its base snapshot.
                if changed.iter().any(|c| {
                    c.side == SnapshotSide::Base
                        && c.repo_path == candidate.repo_path
                        && candidate.qualified_symbol.as_deref()
                            == Some(c.qualified_symbol.as_str())
                }) {
                    continue;
                }
                if targets.len() >= MAX_TARGETS {
                    capped = true;
                    break;
                }
                targets.insert(candidate);
            }
            // A decision can name a file after it disappears from the repository.
            for word in excerpt.split_whitespace() {
                let path = word
                    .trim_matches(['`', '"', '\'', '(', ')', ';', ','])
                    .trim_end_matches('.');
                let Some((directory, _)) = path.split_once('/') else {
                    continue;
                };
                if !safe_repo_path(path) || Path::new(path).extension().is_none() {
                    continue;
                }
                let present = |snap: &Snapshot| snap.files.iter().any(|f| f.path == path);
                if !present(target)
                    && !base.is_some_and(present)
                    && target.files.iter().any(|f| {
                        f.path
                            .split_once('/')
                            .is_some_and(|(root, _)| root == directory)
                    })
                {
                    claims.drifted_targets.push(MemoryTarget {
                        repo_path: path.into(),
                        qualified_symbol: None,
                        side: SnapshotSide::Target,
                    });
                    drifted = true;
                }
            }
            if !is_diff {
                for token in excerpt.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == ':'))
                {
                    let token = token.trim_matches(':');
                    if token.contains("::") && symbol_paths(target, token).is_empty() {
                        claims.drifted_targets.push(MemoryTarget {
                            repo_path: String::new(),
                            qualified_symbol: Some(token.into()),
                            side: SnapshotSide::Target,
                        });
                        drifted = true;
                    }
                }
            }
            let targets: Vec<_> = targets
                .into_iter()
                .filter(|item| {
                    if bound.contains(item) {
                        true
                    } else if bound.len() < MAX_TARGETS {
                        bound.insert(item.clone());
                        true
                    } else {
                        capped = true;
                        false
                    }
                })
                .collect();
            let authority = if row.frame_kind.as_deref() == Some("agent_reply") {
                AuthorityLabel::AicxAgent
            } else {
                AuthorityLabel::SemanticGuess
            };
            let classification = if !targets.is_empty() {
                "grounded"
            } else if drifted {
                "drifted_targets"
            } else {
                "project_level"
            };
            claims.decision_memory.push(DecisionMemoryClaim {
                session_id: row.session_id.clone(),
                intent_id: None,
                authority,
                classification: classification.into(),
                targets: targets.clone(),
                thesis: excerpt.clone(),
            });
            payload.accepted_decisions.push(AcceptedDecision {
                session_id: row.session_id.clone(),
                project: row.project,
                agent: row.agent,
                date: row.date,
                excerpt,
                excerpt_source: row.excerpt_source.expect("allowlist checked"),
                candidate_disposition: CandidateDisposition::Supported,
                authority,
                targets,
                classification: classification.into(),
                commit_link: commit_link(row.git_commit.as_deref(), git),
            });
        }
        for side in [SnapshotSide::Base, SnapshotSide::Target] {
            let Some(snapshot) = side_snapshot(side, base, target) else {
                continue;
            };
            let targets: Vec<_> = bound.iter().filter(|t| t.side == side).cloned().collect();
            collect_impact(
                snapshot,
                &targets,
                git,
                side == SnapshotSide::Base || target_is_commit,
                &mut claims,
            );
        }
        claims.drifted_targets.sort();
        claims.drifted_targets.dedup();
        if !bound.is_empty() && claims.tests.is_empty() {
            claims
                .coverage_gaps
                .push("no matching test sites verified; tests: []".into());
        }
        degraded |= !claims.coverage_gaps.is_empty();
        payload.status = if degraded {
            "degraded"
        } else if payload.accepted_decisions.is_empty() {
            "empty"
        } else {
            "connected"
        }
        .into();
        payload.query_capped = capped || queries.len() > MAX_QUERIES;
        payload.impact_claims = Some(claims);
        Ok(payload)
    }
}

struct ResolutionContext<'a> {
    changed: &'a [ChangedSymbol],
    base: Option<&'a Snapshot>,
    target: &'a Snapshot,
    git: Option<&'a GitRepo>,
    is_diff: bool,
    target_is_commit: bool,
    capped: bool,
}

fn side_snapshot<'a>(
    side: SnapshotSide,
    base: Option<&'a Snapshot>,
    target: &'a Snapshot,
) -> Option<&'a Snapshot> {
    match side {
        SnapshotSide::Base => base,
        SnapshotSide::Target => Some(target),
    }
}

fn safe_repo_path(path: &str) -> bool {
    !path.is_empty()
        && Path::new(path)
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
}

fn mentions(text: &str, symbol: &str) -> bool {
    !symbol.is_empty() && !occurrences::occurrences_in_line_with(text, symbol, true).is_empty()
}

fn symbol_paths(snapshot: &Snapshot, symbol: &str) -> Vec<String> {
    let mut paths = BTreeSet::new();
    for file in &snapshot.files {
        if file.exports.iter().any(|s| s.name == symbol)
            || file.local_symbols.iter().any(|s| {
                s.kind != "import"
                    && (s.name == symbol
                        || (s.kind == "enum_variant"
                            && s.context.strip_prefix("enum variant ") == Some(symbol)))
            })
        {
            paths.insert(file.path.clone());
        }
    }
    if let Some(graph) = &snapshot.symbol_graph {
        for node in &graph.symbols {
            if (node.qualified_name.as_deref() == Some(symbol) || node.name == symbol)
                && let Some(path) = &node.file
            {
                paths.insert(path.to_string_lossy().into_owned());
            }
        }
    }
    paths.into_iter().filter(|p| safe_repo_path(p)).collect()
}

fn target_exists(snapshot: &Snapshot, target: &MemoryTarget) -> bool {
    safe_repo_path(&target.repo_path)
        && snapshot.files.iter().any(|f| f.path == target.repo_path)
        && target
            .qualified_symbol
            .as_deref()
            .is_none_or(|s| symbol_paths(snapshot, s).contains(&target.repo_path))
}

fn excerpt_targets(text: &str, snapshot: &Snapshot, side: SnapshotSide) -> Vec<MemoryTarget> {
    let mut targets = BTreeSet::new();
    for file in &snapshot.files {
        if !safe_repo_path(&file.path) {
            continue;
        }
        let names = file.exports.iter().map(|s| s.name.as_str()).chain(
            file.local_symbols
                .iter()
                .filter(|s| s.kind != "import")
                .map(|s| {
                    if s.kind == "enum_variant" {
                        s.context.strip_prefix("enum variant ").unwrap_or(&s.name)
                    } else {
                        s.name.as_str()
                    }
                }),
        );
        for name in names {
            if mentions(text, name) {
                targets.insert(MemoryTarget {
                    repo_path: file.path.clone(),
                    qualified_symbol: Some(name.into()),
                    side,
                });
            }
        }
        if mentions(text, &file.path) {
            targets.insert(MemoryTarget {
                repo_path: file.path.clone(),
                qualified_symbol: None,
                side,
            });
        }
    }
    if let Some(graph) = &snapshot.symbol_graph {
        for node in &graph.symbols {
            let name = node.qualified_name.as_deref().unwrap_or(&node.name);
            if mentions(text, name)
                && let Some(path) = &node.file
            {
                let target = MemoryTarget {
                    repo_path: path.to_string_lossy().into_owned(),
                    qualified_symbol: Some(name.into()),
                    side,
                };
                if target_exists(snapshot, &target) {
                    targets.insert(target);
                }
            }
        }
    }
    targets.into_iter().collect()
}

fn commit_link(commit: Option<&str>, git: Option<&GitRepo>) -> Option<String> {
    let commit = commit?;
    if !(7..=40).contains(&commit.len())
        || !commit
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return None;
    }
    git?.resolve_ref(commit).ok()
}

fn joined_overlay(
    snapshot: &Snapshot,
    project: &str,
    row: &AicxSearchWireItem,
) -> Vec<overlay::OverlayEntry> {
    if !row.project.eq_ignore_ascii_case(project) {
        return Vec::new();
    }
    let Some(session) = row.session_id.as_deref().filter(|s| !s.is_empty()) else {
        return Vec::new();
    };
    let Some(root) = snapshot.metadata.roots.first() else {
        return Vec::new();
    };
    let Ok(Some(cache)) = overlay::load_cached_overlay(Path::new(root)) else {
        return Vec::new();
    };
    // Require schema, repo, snapshot and a recent cache; unknown freshness is
    // not silently promoted. Never spawn a refresh from this resolver.
    if cache.doc.schema.as_deref() != Some(overlay::OVERLAY_SCHEMA_VERSION)
        || !cache.doc.repo_id.eq_ignore_ascii_case(project)
        || snapshot.metadata.git_commit.as_deref() != Some(cache.doc.snapshot_commit.as_str())
        || cache.age.is_none_or(|age| age > Duration::from_secs(300))
    {
        return Vec::new();
    }
    cache
        .doc
        .entries
        .into_iter()
        .filter(|entry| {
            entry.status == OverlayLifecycle::Current
                && entry.verification_status == OverlayVerification::Verified
                && entry.refs.iter().any(|r| {
                    r.store_ref
                        .strip_prefix("session:")
                        .and_then(|s| s.split_once('#').map(|(id, _)| id))
                        .is_some_and(|id| id == session)
                })
        })
        .collect()
}

fn collect_impact(
    snapshot: &Snapshot,
    targets: &[MemoryTarget],
    git: Option<&GitRepo>,
    historical: bool,
    claims: &mut ImpactClaims,
) {
    let mut files = BTreeSet::new();
    for target in targets {
        if files.insert(target.repo_path.clone()) {
            let result = analyze_impact(
                snapshot,
                &target.repo_path,
                &ImpactOptions {
                    max_depth: Some(1),
                    include_reexports: true,
                },
            );
            claims.file_impact.push(FileImpactClaim {
                target: target.clone(),
                label: "file importers, not symbol users".into(),
                direct_importers: result
                    .direct_consumers
                    .into_iter()
                    .map(|e| e.file)
                    .collect(),
                declaration_consumers: result.propagation.declaration_consumers,
            });
        }
    }
    if !targets.iter().any(|t| t.qualified_symbol.is_some()) {
        return;
    }
    let mut contents = BTreeMap::new();
    for file in &snapshot.files {
        if !safe_repo_path(&file.path) {
            continue;
        }
        let text = if historical {
            git.zip(snapshot.metadata.git_commit.as_deref())
                .and_then(|(git, commit)| git.file_content_at(commit, Path::new(&file.path)).ok())
        } else {
            snapshot.metadata.roots.first().and_then(|root| {
                let root = Path::new(root).canonicalize().ok()?;
                let path = root.join(&file.path).canonicalize().ok()?;
                if !path.starts_with(&root) {
                    return None;
                }
                std::fs::read_to_string(path).ok()
            })
        };
        if let Some(text) = text {
            // Avoid mixing current disk bytes with a stale snapshot's AST.
            if !file.content_hash.is_empty()
                && crate::snapshot::sha256_hex(Sha256::digest(text.as_bytes())) != file.content_hash
            {
                claims
                    .coverage_gaps
                    .push(format!("source differs from snapshot: {}", file.path));
                continue;
            }
            contents.insert(file.path.clone(), text);
        } else {
            claims.coverage_gaps.push(format!(
                "source unavailable for {:?}: {}",
                targets[0].side, file.path
            ));
        }
    }
    let spans = bind_sites(snapshot, &contents);
    for target in targets {
        let Some(symbol) = target.qualified_symbol.as_deref() else {
            continue;
        };
        let results = occurrences::scan_files(
            contents.iter().map(|(p, t)| (p.as_str(), t.as_str())),
            symbol,
        );
        for site in results.occurrences {
            let (enclosing_symbol, category) = enclosing_site(&spans, &site.file, site.line);
            let location = SymbolUseLocation {
                target: target.clone(),
                repo_path: site.file,
                line: site.line,
                column: site.column,
                enclosing_symbol,
                category: category.into(),
                source: "lexical_with_snapshot_ast".into(),
            };
            if category == "test" {
                claims.tests.push(location.clone());
            }
            claims.symbol_uses.push(location);
        }
    }
    claims.symbol_uses.sort_by(|a, b| {
        (
            &a.target,
            &a.enclosing_symbol,
            &a.category,
            &a.repo_path,
            a.line,
            a.column,
        )
            .cmp(&(
                &b.target,
                &b.enclosing_symbol,
                &b.category,
                &b.repo_path,
                b.line,
                b.column,
            ))
    });
}

/// Bind extents against the same source generation as the lexical scan. The
/// general occurrence enricher reads the live tree, so historical diff must
/// use the shared body-boundary primitive on the fetched Git bytes instead.
struct BoundSite {
    name: String,
    start: usize,
    end: usize,
    test: bool,
}

fn bind_sites(
    snapshot: &Snapshot,
    contents: &BTreeMap<String, String>,
) -> BTreeMap<String, (Vec<BoundSite>, &'static str)> {
    let mut bound = BTreeMap::new();
    for file in &snapshot.files {
        let Some(text) = contents.get(&file.path) else {
            continue;
        };
        let lines: Vec<_> = text.lines().collect();
        let language = Path::new(&file.path)
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        let mut sites = Vec::new();
        for (name, kind, start) in file
            .exports
            .iter()
            .map(|s| (&s.name, &s.kind, s.line))
            .chain(
                file.local_symbols
                    .iter()
                    .map(|s| (&s.name, &s.kind, s.line)),
            )
        {
            let Some(start) = start else {
                continue;
            };
            if !matches!(
                kind.as_str(),
                "function"
                    | "method"
                    | "fn"
                    | "class"
                    | "struct"
                    | "enum"
                    | "trait"
                    | "impl"
                    | "mod"
                    | "module"
            ) {
                continue;
            }
            let end = crate::body::proven_body_end_line(&lines, start, language).unwrap_or(start);
            let attrs = lines
                .iter()
                .take(start.saturating_sub(1))
                .rev()
                .take_while(|l| l.trim().starts_with('#') || l.trim().is_empty())
                .copied()
                .collect::<Vec<_>>()
                .join(" ");
            sites.push(BoundSite {
                name: name.clone(),
                start,
                end,
                test: attrs.contains("#[test]")
                    || attrs.contains("::test]")
                    || attrs.contains("cfg(test)"),
            });
        }
        let category = if file.is_test {
            "test"
        } else if file.kind == "doc" || file.resource_kind.as_deref() == Some("doc") {
            "docs"
        } else {
            "production"
        };
        bound.insert(file.path.clone(), (sites, category));
    }
    bound
}

fn enclosing_site(
    spans: &BTreeMap<String, (Vec<BoundSite>, &'static str)>,
    path: &str,
    line: usize,
) -> (Option<String>, &'static str) {
    let Some((sites, category)) = spans.get(path) else {
        return (None, "other");
    };
    let enclosing: Vec<_> = sites
        .iter()
        .filter(|s| s.start <= line && line <= s.end)
        .collect();
    let category = if enclosing.iter().any(|s| s.test) {
        "test"
    } else {
        *category
    };
    (
        enclosing
            .into_iter()
            .max_by_key(|s| s.start)
            .map(|s| s.name.clone()),
        category,
    )
}

#[cfg(test)]
mod memory_link_contract {
    use super::*;

    #[test]
    fn absent_or_unresolved_commit_has_no_link() {
        let dir = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init(dir.path()).unwrap();
        let tree_id = repo.treebuilder(None).unwrap().write().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        let sig = git2::Signature::now("Fixture", "fixture@example.invalid").unwrap();
        let commit = repo
            .commit(Some("HEAD"), &sig, &sig, "baseline", &tree, &[])
            .unwrap()
            .to_string();
        let git = GitRepo::discover(dir.path()).unwrap();
        for candidate in [
            None,
            Some("HEAD"),
            Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
        ] {
            assert!(commit_link(candidate, Some(&git)).is_none());
        }
        assert_eq!(commit_link(Some(&commit), Some(&git)), Some(commit));
    }

    #[test]
    fn removed_targets_require_the_base_snapshot() {
        let root = tempfile::tempdir().unwrap();
        let target = Snapshot::new(vec![root.path().display().to_string()]);
        let base = target.clone();
        assert!(side_snapshot(SnapshotSide::Base, None, &target).is_none());
        assert!(std::ptr::eq(
            side_snapshot(SnapshotSide::Base, Some(&base), &target).unwrap(),
            &base
        ));
        assert!(std::ptr::eq(
            side_snapshot(SnapshotSide::Target, Some(&base), &target).unwrap(),
            &target
        ));
    }
}
