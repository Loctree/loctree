//! Static analysis engine for loctree.
//!
//! This module contains language-specific analyzers and cross-cutting analysis features:
//!
//! ## Language Analyzers
//! - [`ast_js`] / [`js`] - TypeScript/JavaScript AST analysis
//! - [`py`] - Python import/export analysis
//! - [`rust`] - Rust analysis (Tauri commands, mod statements)
//! - [`css`] - CSS/SCSS dependency tracking
//! - [`dart`] - Dart/Flutter import/export analysis (lightweight)
//!
//! ## Analysis Features
//! - [`cycles`] - Circular import detection (Tarjan's SCC algorithm)
//! - [`dead_parrots`] - Dead/unused export detection
//! - [`coverage`] - Tauri command coverage (FE→BE matching)
//! - [`trace`] - Handler tracing through the call graph
//! - [`pipelines`] - Data flow pipeline analysis
//!
//! ## Output Formats
//! - [`for_ai`] - AI-optimized JSON with quick wins
//! - [`html`] - Interactive HTML reports
//! - [`sarif`] - SARIF 2.1.0 for CI integration
//! - [`report`] - Report data structures

pub mod assets;
pub mod ast_js;
pub mod audit_report;
pub mod barrels;
pub mod c_family_syntax;
pub mod cargo_manifest;
pub mod classify;
pub mod coverage;
pub mod coverage_gaps;
mod css;
pub mod cursor_surface;
pub mod cycles;
pub mod dart;
pub mod dead_parrots;
pub mod dist;
pub mod dist_vlq;
pub mod entrypoints;
pub mod env_truth;
pub mod findings;
pub mod findings_text;
pub mod for_ai;
pub mod frameworks;
pub mod go;
mod graph;
pub mod health_inputs;
pub mod health_score;
pub mod html;
pub(crate) mod html_analyzer;
#[cfg(all(target_os = "macos", feature = "deep-index-macos"))]
pub mod indexstore;
pub mod insights;
pub mod js;
pub mod makefile;
pub mod manifests;
pub mod occurrences;
pub mod open_server;
pub mod output;
pub mod pipelines;
pub mod policy;
pub use pipelines::proxy_bridges;
#[doc(hidden)]
pub mod link_inputs;
pub mod py;
pub mod regexes;
pub mod report;
pub mod resolvers;
pub mod root_scan;
pub mod route_twins;
pub mod runner;
pub mod rust;
pub mod sarif;
pub mod scan;
#[cfg(feature = "deep-index")]
pub mod scip;
pub mod search;
pub mod semantic_twins;
pub mod shell;
pub mod suppression_inventory;
pub mod swift;
pub use swift::swift_routes;
pub mod test_coverage;
pub mod trace;
mod tsconfig;
pub mod twins;
pub mod zig;

/// One newline index for a borrowed source buffer.
///
/// `offset_to_line` used to count `content[..offset]` on every call. A file
/// with N items then paid O(N²) because each item asked for its own line.
/// Indexing the buffer once makes each later lookup O(log N). The guard
/// removes that index before the buffer can be freed, including on unwind.
struct ActiveLineIndex {
    id: u64,
    ptr: *const u8,
    len: usize,
    newlines: Vec<usize>,
}

std::thread_local! {
    static LINE_INDEX_STACK: std::cell::RefCell<Vec<ActiveLineIndex>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

#[must_use = "hold the guard while offset_to_line runs on this buffer"]
pub(super) struct LineIndexGuard<'a> {
    id: u64,
    _content: std::marker::PhantomData<&'a str>,
}

impl Drop for LineIndexGuard<'_> {
    fn drop(&mut self) {
        LINE_INDEX_STACK.with(|stack| {
            let mut stack = stack.borrow_mut();
            if let Some(pos) = stack.iter().rposition(|idx| idx.id == self.id) {
                stack.swap_remove(pos);
            }
        });
    }
}

/// Remember newline positions in `content` for later `offset_to_line` calls
/// on this same buffer. The returned guard must be held while those calls run.
pub(super) fn index_lines(content: &str) -> LineIndexGuard<'_> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let mut newlines = Vec::new();
    for (i, byte) in content.bytes().enumerate() {
        if byte == b'\n' {
            newlines.push(i);
        }
    }
    LINE_INDEX_STACK.with(|stack| {
        stack.borrow_mut().push(ActiveLineIndex {
            id,
            ptr: content.as_ptr(),
            len: content.len(),
            newlines,
        });
    });
    LineIndexGuard {
        id,
        _content: std::marker::PhantomData,
    }
}

fn indexed_line(content: &str, offset: usize) -> Option<usize> {
    LINE_INDEX_STACK.with(|stack| {
        let stack = stack.borrow();
        let idx = stack
            .iter()
            .rev()
            .find(|idx| idx.ptr == content.as_ptr() && idx.len == content.len())?;
        Some(idx.newlines.partition_point(|&pos| pos < offset) + 1)
    })
}

pub(super) fn offset_to_line(content: &str, offset: usize) -> usize {
    if offset <= content.len()
        && let Some(line) = indexed_line(content, offset)
    {
        return line;
    }
    content[..offset].bytes().filter(|b| *b == b'\n').count() + 1
}

/// Check if a file path looks like a test file.
/// Single canonical definition lives in [`classify::is_test_file`].
pub use self::classify::is_test_file;

/// Build an open URL for IDE integration
/// Format: loctree://open?f={file}&l={line}
/// Or if open_base is provided (e.g., "http://127.0.0.1:7777"):
/// Format: {open_base}/open?f={file}&l={line}
pub fn build_open_url(file: &str, line: Option<usize>, open_base: Option<&str>) -> String {
    let base = open_base.unwrap_or("loctree://");
    let path = if base.ends_with('/') {
        format!("{}open", base)
    } else if base.contains("://") {
        format!("{}/open", base)
    } else {
        format!("{}://open", base)
    };

    match line {
        Some(l) => format!("{}?f={}&l={}", path, urlencoding::encode(file), l),
        None => format!("{}?f={}", path, urlencoding::encode(file)),
    }
}

pub use cycles::{ClassifiedCycle, CycleClassification};
pub use report::{
    AiInsight, CommandGap, DupLocation, DupSeverity, GraphComponent, GraphData, GraphNode,
    RankedDup, ReportSection,
};
pub use runner::run_import_analyzer;
