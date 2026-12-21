//! SQLite diet: keep minified/vendored megablobs out of the persisted symbol rows.
//!
//! A single `cytoscape.min.js` carries hundreds of thousands of local symbols
//! and usage sites that no query ever reads (field measurement 2026-12:
//! 181.9 MB of `symbol_usages`/`local_symbols` for one file). The file itself
//! still matters for `tree`, `impact` and `slice`, so the diet keeps the
//! lightweight `FileAnalysis` node (path, size, hashes, exports, imports) and
//! drops only the two heavy per-file symbol tables.
//!
//! The diet is applied once, at analysis build time (`root_scan`), so the
//! in-memory snapshot of the scanning process and every later hydrated copy
//! agree. Persistence layers never strip on their own.
//!
//! Marker: a dieted file carries `resource_kind == Some("vendored")`. No new
//! `FileAnalysis` field was added, so the wire shape and every struct literal
//! stay unchanged.
//!
//! Never stripped: generated UniFFI bindings (`*_ffi.swift`). They are machine
//! written but they are the Swift side of a real FFI seam and their symbols
//! are what `impact` and `find` resolve against.

use crate::types::FileAnalysis;
use std::path::Path;

/// `FileAnalysis::resource_kind` value stamped on dieted files.
pub const VENDORED_RESOURCE_KIND: &str = "vendored";

/// Files smaller than this are never content-classified: a small file cannot
/// be a megablob and the read would be wasted.
pub const MIN_CANDIDATE_BYTES: u64 = 16 * 1024;

/// Average bytes per line above which a candidate counts as minified.
pub const MAX_AVERAGE_LINE_BYTES: usize = 400;

/// Longest single line (bytes) above which a candidate counts as minified.
pub const MAX_LINE_BYTES: usize = 4096;

/// Languages (`detect_language` labels) that content classification applies to.
const CONTENT_CANDIDATE_LANGUAGES: &[&str] = &["js", "ts", "css"];

/// Why a file was put on the diet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DietReason {
    /// `*.min.js`, `*.bundle.js`, `*.min.css`.
    MinifiedName,
    /// Average line length above [`MAX_AVERAGE_LINE_BYTES`].
    AverageLineLength,
    /// A single line longer than [`MAX_LINE_BYTES`].
    LongLine,
}

impl DietReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MinifiedName => "minified_name",
            Self::AverageLineLength => "average_line_length",
            Self::LongLine => "long_line",
        }
    }
}

/// Generated UniFFI Swift bindings. Always exempt from the diet.
pub fn is_protected_binding(path: &str) -> bool {
    path.to_ascii_lowercase().ends_with("_ffi.swift")
}

/// True when the analysis already carries the diet marker.
pub fn is_dieted(analysis: &FileAnalysis) -> bool {
    analysis.resource_kind.as_deref() == Some(VENDORED_RESOURCE_KIND)
}

/// Path-only classification: minified/bundled artifact names.
pub fn classify_by_name(path: &str) -> Option<DietReason> {
    if is_protected_binding(path) {
        return None;
    }
    let lower = path.to_ascii_lowercase();
    let name = lower.rsplit(['/', '\\']).next().unwrap_or(lower.as_str());
    (name.ends_with(".min.js") || name.ends_with(".bundle.js") || name.ends_with(".min.css"))
        .then_some(DietReason::MinifiedName)
}

/// Content classification over the complete file bytes.
///
/// Returns `None` below [`MIN_CANDIDATE_BYTES`].
pub fn classify_by_content(bytes: &[u8]) -> Option<DietReason> {
    if (bytes.len() as u64) < MIN_CANDIDATE_BYTES {
        return None;
    }
    let mut lines = 1usize;
    let mut longest = 0usize;
    let mut current = 0usize;
    for &byte in bytes {
        if byte == b'\n' {
            lines += 1;
            longest = longest.max(current);
            current = 0;
        } else {
            current += 1;
        }
    }
    longest = longest.max(current);
    if longest > MAX_LINE_BYTES {
        return Some(DietReason::LongLine);
    }
    if bytes.len() / lines > MAX_AVERAGE_LINE_BYTES {
        return Some(DietReason::AverageLineLength);
    }
    None
}

fn is_content_candidate(analysis: &FileAnalysis) -> bool {
    analysis.size >= MIN_CANDIDATE_BYTES
        && CONTENT_CANDIDATE_LANGUAGES.contains(&analysis.language.as_str())
}

/// Strip the heavy per-file symbol tables and stamp the marker.
///
/// Returns how many rows were dropped. Keeps path, size, hashes, imports,
/// exports and every other lightweight field, so `tree`, `impact` and `slice`
/// stay accurate. Releases the vectors' capacity instead of `clear()`ing it.
pub fn apply_diet(analysis: &mut FileAnalysis) -> usize {
    let dropped = analysis.symbol_usages.len() + analysis.local_symbols.len();
    analysis.symbol_usages = Vec::new();
    analysis.local_symbols = Vec::new();
    analysis.resource_kind = Some(VENDORED_RESOURCE_KIND.to_string());
    dropped
}

/// Classify one freshly analyzed file and apply the diet when it qualifies.
///
/// `read_content` allows the content heuristics (one extra read, only for JS/TS/CSS
/// files of at least [`MIN_CANDIDATE_BYTES`]). Name-based classification
/// always runs. Idempotent: an already dieted analysis is left as it is.
pub fn diet_analysis(
    root: &Path,
    file: &Path,
    analysis: &mut FileAnalysis,
    read_content: bool,
) -> Option<DietReason> {
    if is_protected_binding(&analysis.path) || is_dieted(analysis) {
        return None;
    }
    let reason = classify_by_name(&analysis.path).or_else(|| {
        if !read_content || !is_content_candidate(analysis) {
            return None;
        }
        crate::fs_utils::read_within(root, file)
            .ok()
            .and_then(|bytes| classify_by_content(&bytes))
    })?;
    apply_diet(analysis);
    Some(reason)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{FileAnalysis, LocalSymbol, SymbolUsage};

    fn analysis(path: &str, language: &str, size: u64) -> FileAnalysis {
        FileAnalysis {
            path: path.to_string(),
            language: language.to_string(),
            size,
            local_symbols: vec![LocalSymbol {
                name: "t".to_string(),
                kind: "variable".to_string(),
                line: Some(1),
                context: String::new(),
                is_exported: false,
            }],
            symbol_usages: vec![SymbolUsage {
                name: "t".to_string(),
                line: 1,
                context: String::new(),
            }],
            ..Default::default()
        }
    }

    #[test]
    fn minified_names_are_classified_and_ffi_swift_is_protected() {
        assert_eq!(
            classify_by_name("assets/cytoscape.min.js"),
            Some(DietReason::MinifiedName)
        );
        assert_eq!(
            classify_by_name("dist/app.bundle.js"),
            Some(DietReason::MinifiedName)
        );
        assert_eq!(
            classify_by_name("styles/site.MIN.css"),
            Some(DietReason::MinifiedName)
        );
        assert_eq!(classify_by_name("src/app.js"), None);
        assert_eq!(classify_by_name("Sources/Bridge/loctree_ffi.swift"), None);
        assert!(is_protected_binding("Sources/Bridge/loctree_ffi.swift"));
    }

    #[test]
    fn content_heuristics_need_a_candidate_sized_blob() {
        let long_line = vec![b'a'; (MAX_LINE_BYTES + 1).max(MIN_CANDIDATE_BYTES as usize)];
        assert_eq!(classify_by_content(&long_line), Some(DietReason::LongLine));
        assert_eq!(classify_by_content(b"var a=1;"), None);

        let mut tidy = Vec::new();
        while (tidy.len() as u64) < MIN_CANDIDATE_BYTES + 1024 {
            tidy.extend_from_slice(b"const answer = compute(value);\n");
        }
        assert_eq!(classify_by_content(&tidy), None);
    }

    #[test]
    fn apply_diet_keeps_the_node_and_drops_symbol_tables() {
        let mut file = analysis("vendor/lib.min.js", "js", 90_000);
        let dropped = apply_diet(&mut file);
        assert_eq!(dropped, 2);
        assert!(file.symbol_usages.is_empty());
        assert!(file.local_symbols.is_empty());
        assert_eq!(file.path, "vendor/lib.min.js");
        assert_eq!(file.size, 90_000);
        assert!(is_dieted(&file));
    }

    #[test]
    fn diet_analysis_never_touches_generated_swift_bindings() {
        let root = Path::new(".");
        let mut file = analysis("Sources/loctree_ffi.swift", "swift", 90_000);
        let reason = diet_analysis(root, Path::new("loctree_ffi.swift"), &mut file, true);
        assert_eq!(reason, None);
        assert_eq!(file.local_symbols.len(), 1);
        assert_eq!(file.symbol_usages.len(), 1);
        assert!(!is_dieted(&file));
    }
}
