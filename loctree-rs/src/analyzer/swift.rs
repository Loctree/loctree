//! Lightweight Swift (.swift) analyzer.
//!
//! Regex-based parser that extracts public declarations (`class`, `struct`, `enum`, `protocol`, `func`, `var`, `let`, `extension`),
//! `@import` / `import` statements, and symbol usages.

use std::collections::{HashMap, HashSet};

use once_cell::sync::Lazy;
use regex::Regex;

use crate::types::{
    ExportSymbol, FileAnalysis, ImportEntry, ImportKind, ImportResolutionKind, LocalSymbol,
    SymbolUsage,
};

#[path = "swift_routes.rs"]
pub mod swift_routes;

// Public declarations:   public final class NAME / struct NAME / func NAME /
// protocol NAME / actor NAME / extension NAME.
// Attributes match `RE_SWIFT_CONFORMANCE` (any `@Name` / `@Name(...)`), not
// only `@objc`. Modifiers include the ones Swift allows before a decl keyword.
static RE_SWIFT_DECL: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"^\s*(?:@[A-Za-z_][A-Za-z0-9_]*(?:\([^)]*\))?\s+)*(?:(?:public|internal|private|fileprivate|open|final|override|static|class|mutating|nonmutating|lazy|weak|unowned|nonisolated|indirect|package|required|convenience|dynamic)\s+)*(class|struct|enum|protocol|extension|actor|func|var|let)\s+([A-Za-z_][A-Za-z0-9_]*)",
    )
    .expect("valid swift decl regex")
});

// `import Foundation`, `@testable import MyApp`
static RE_IMPORT: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"^\s*(?:@testable\s+)?import\s+(?:class\s+|struct\s+|enum\s+|protocol\s+|func\s+|var\s+|let\s+)?([A-Za-z0-9_.]+)")
        .expect("valid swift import regex")
});

// Regex to capture potential symbol usages (CamelCase or known patterns)
static RE_WORD: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"\b([A-Z][A-Za-z0-9_]*|[a-z][A-Za-z0-9_]*)\b").expect("valid swift word regex")
});

// Type declaration with an inheritance clause:
//   `struct ContentView: View {`, `final class Suite: XCTestCase {`,
//   `extension ContentView: View {`, `struct S<T>: Widget where T: Sendable {`
static RE_SWIFT_CONFORMANCE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"^\s*(?:@[A-Za-z_][A-Za-z0-9_]*(?:\([^)]*\))?\s+)*(?:(?:public|internal|private|fileprivate|open|final|indirect)\s+)*(?:class|struct|enum|actor|extension)\s+([A-Za-z_][A-Za-z0-9_]*)(?:<[^>]*>)?\s*:\s*([^{]+)",
    )
    .expect("valid swift conformance regex")
});

pub fn analyze_swift_file(content: &str, relative: String) -> FileAnalysis {
    let mut analysis = FileAnalysis::new(relative);
    analysis.imports = parse_imports(content);
    // Comments and string literals share one mask so a declaration-shaped
    // line inside `/* */` or `"""` is not an export, and a name there is
    // not a usage. `parse_local_uses` keeps the older line scan on purpose:
    // dead-code still sees the same use sites it saw before this mask.
    let masked = mask_swift_non_code(content);
    let mut owners = HashMap::new();
    analysis.exports = parse_exports(&masked, &mut owners);
    let (usages, names) = parse_symbol_usages(content, &masked, &analysis.exports);
    analysis.symbol_usages = usages;
    analysis.symbol_usage_names = names;
    analysis.local_uses = parse_local_uses(content, &analysis.exports);
    apply_runtime_dispatch_signals(content, &mut analysis);
    apply_framework_conformance_credits(&masked, &owners, &mut analysis);
    credit_uniffi_generated_glue(content, &mut analysis);
    let route_extract = swift_routes::extract_swift_routes_from_source(content, &analysis.path);
    for route in &route_extract.routes {
        if let Some(handler) = &route.handler
            && !analysis.local_uses.contains(handler)
        {
            analysis.local_uses.push(handler.clone());
        }
    }
    for xpc_impl in &route_extract.xpc_impls {
        for m in &xpc_impl.methods {
            if !analysis.local_uses.contains(&m.name) {
                analysis.local_uses.push(m.name.clone());
            }
        }
    }
    analysis.routes = swift_routes::to_route_infos(&route_extract);
    analysis
}

/// Swift surfaces enumerated by tooling rather than referenced by identifier:
/// Xcode discovers `PreviewProvider` conformances and the XCTest runner
/// discovers `XCTestCase` subclasses at build/run time. Their declarations
/// carry zero in-code references while being fully live.
const SWIFT_ENUMERATED_CONFORMANCES: &[&str] = &["PreviewProvider", "XCTestCase"];

/// Protocols whose `body` requirement is invoked exclusively through SwiftUI
/// dispatch — `var body` on a conforming type is never read by identifier.
const SWIFT_BODY_REQUIREMENT_PROTOCOLS: &[&str] = &[
    "App",
    "Scene",
    "View",
    "Widget",
    "WidgetBundle",
    "ViewModifier",
    "Commands",
    "ToolbarContent",
    "Shape",
    "InsettableShape",
    "Gesture",
    "PreviewModifier",
];

/// AppKit/UIKit (and peers) delegate/datasource protocols whose requirement
/// methods are invoked by the framework dynamically — never by identifier.
///
/// W9-B / private contributor feedback (not exported) (2026-07-23): W9-A credited SwiftUI `body`/`previews`
/// and XCTest, but left NSToolbarDelegate / NSTableView* methods as dead-HIGH
/// (e.g. `toolbarDefaultItemIdentifiers` in vibecrafted). Conformance in the
/// same file gates the credit so a free-standing helper with the same name
/// stays a dead candidate.
///
/// Method names are the Swift base name the regex export parser captures
/// (`func numberOfRows(in:)` → `numberOfRows`). Shared overloads collapse to
/// one base (`func tableView(...)` for many NSTableView* requirements).
const SWIFT_PROTOCOL_DISPATCH_REQUIREMENTS: &[(&str, &[&str])] = &[
    (
        "NSToolbarDelegate",
        &[
            "toolbar",
            "toolbarDefaultItemIdentifiers",
            "toolbarAllowedItemIdentifiers",
            "toolbarSelectableItemIdentifiers",
            "toolbarWillAddItem",
            "toolbarDidRemoveItem",
        ],
    ),
    (
        "NSTableViewDataSource",
        &["numberOfRows", "tableView", "acceptDrop", "validateDrop"],
    ),
    (
        "NSTableViewDelegate",
        &[
            "tableView",
            "tableViewSelectionDidChange",
            "tableViewSelectionIsChanging",
            "tableViewColumnDidMove",
            "tableViewColumnDidResize",
            "selectionShouldChange",
        ],
    ),
    (
        "NSOutlineViewDataSource",
        &["outlineView", "acceptDrop", "validateDrop"],
    ),
    (
        "NSOutlineViewDelegate",
        &["outlineView", "outlineViewSelectionDidChange"],
    ),
    (
        "NSCollectionViewDataSource",
        &["numberOfSections", "collectionView"],
    ),
    ("NSCollectionViewDelegate", &["collectionView"]),
    (
        "NSMenuDelegate",
        &[
            "menu",
            "menuNeedsUpdate",
            "menuWillOpen",
            "menuDidClose",
            "numberOfItemsInMenu",
            "menuHasKeyEquivalent",
        ],
    ),
    (
        "NSWindowDelegate",
        &[
            "windowWillClose",
            "windowDidResize",
            "windowShouldClose",
            "windowDidBecomeKey",
            "windowDidResignKey",
            "windowDidBecomeMain",
            "windowDidResignMain",
            "windowWillMiniaturize",
            "windowDidMiniaturize",
            "windowDidDeminiaturize",
            "windowDidEnterFullScreen",
            "windowDidExitFullScreen",
            "windowWillReturnFieldEditor",
            "window",
        ],
    ),
    (
        "NSTextViewDelegate",
        &[
            "textDidChange",
            "textDidBeginEditing",
            "textDidEndEditing",
            "textView",
            "textShouldBeginEditing",
            "textShouldEndEditing",
        ],
    ),
    (
        "NSTextFieldDelegate",
        &[
            "controlTextDidChange",
            "controlTextDidBeginEditing",
            "controlTextDidEndEditing",
            "control",
        ],
    ),
    (
        "NSApplicationDelegate",
        // Overlaps SWIFT_FRAMEWORK_DISPATCH_METHODS for name-only credit;
        // protocol gate still helps methods not yet on that curated list.
        &[
            "applicationDidFinishLaunching",
            "applicationWillFinishLaunching",
            "applicationWillTerminate",
            "applicationShouldTerminateAfterLastWindowClosed",
            "applicationShouldTerminate",
            "applicationSupportsSecureRestorableState",
            "applicationDidBecomeActive",
            "applicationWillBecomeActive",
            "applicationDidResignActive",
            "applicationWillResignActive",
            "applicationDidHide",
            "applicationDidUnhide",
            "applicationShouldHandleReopen",
            "applicationDockMenu",
            "applicationOpenUntitledFile",
            "applicationShouldOpenUntitledFile",
            "applicationDidChangeScreenParameters",
            "application",
        ],
    ),
    (
        "UIApplicationDelegate",
        &[
            "application",
            "applicationDidFinishLaunching",
            "applicationWillTerminate",
            "applicationDidBecomeActive",
            "applicationWillResignActive",
            "applicationDidEnterBackground",
            "applicationWillEnterForeground",
        ],
    ),
    ("UITableViewDataSource", &["numberOfSections", "tableView"]),
    ("UITableViewDelegate", &["tableView", "scrollViewDidScroll"]),
    (
        "UICollectionViewDataSource",
        &["numberOfSections", "collectionView"],
    ),
    (
        "UICollectionViewDelegate",
        &["collectionView", "scrollViewDidScroll"],
    ),
    (
        "UIScrollViewDelegate",
        &[
            "scrollViewDidScroll",
            "scrollViewWillBeginDragging",
            "scrollViewDidEndDragging",
            "scrollViewDidEndDecelerating",
            "scrollViewDidZoom",
            "viewForZooming",
        ],
    ),
    (
        "UITextFieldDelegate",
        &[
            "textField",
            "textFieldShouldBeginEditing",
            "textFieldDidBeginEditing",
            "textFieldShouldEndEditing",
            "textFieldDidEndEditing",
            "textFieldShouldReturn",
            "textFieldShouldClear",
        ],
    ),
    (
        "UITextViewDelegate",
        &[
            "textView",
            "textViewShouldBeginEditing",
            "textViewDidBeginEditing",
            "textViewShouldEndEditing",
            "textViewDidEndEditing",
            "textViewDidChange",
            "textViewDidChangeSelection",
        ],
    ),
    ("WKNavigationDelegate", &["webView"]),
    ("WKUIDelegate", &["webView"]),
    ("WKScriptMessageHandler", &["userContentController"]),
    (
        "NSOpenSavePanelDelegate",
        &["panel", "panelSelectionDidChange"],
    ),
    ("NSSharingServicePickerDelegate", &["sharingServicePicker"]),
    (
        "NSGestureRecognizerDelegate",
        &["gestureRecognizer", "gestureRecognizerShouldBegin"],
    ),
];

/// Look up curated framework-dispatched requirement method names for a
/// protocol base name (`AppKit.NSToolbarDelegate` already stripped to
/// `NSToolbarDelegate` by the caller).
fn protocol_dispatch_requirement_methods(proto: &str) -> Option<&'static [&'static str]> {
    SWIFT_PROTOCOL_DISPATCH_REQUIREMENTS
        .iter()
        .find(|(name, _)| *name == proto)
        .map(|(_, methods)| *methods)
}

/// XCTest methods invoked by the runner, never by identifier.
fn is_xctest_dispatch_method(name: &str) -> bool {
    name.starts_with("test")
        || matches!(
            name,
            "setUp" | "setUpWithError" | "tearDown" | "tearDownWithError" | "invokeTest"
        )
}

/// True when a stripped line looks like a new declaration / `where` clause /
/// brace body rather than a multi-line inheritance-clause continuation
/// (`NSToolbarDelegate,` / `NSTableViewDataSource`).
fn looks_like_swift_decl_start(trimmed: &str) -> bool {
    if trimmed.is_empty() || trimmed == "{" || trimmed.starts_with('}') {
        return true;
    }
    if trimmed.starts_with('@') || trimmed.starts_with("where ") {
        return true;
    }
    let first = trimmed.split_whitespace().next().unwrap_or("");
    matches!(
        first,
        "import"
            | "class"
            | "struct"
            | "enum"
            | "protocol"
            | "extension"
            | "actor"
            | "func"
            | "var"
            | "let"
            | "init"
            | "deinit"
            | "subscript"
            | "typealias"
            | "associatedtype"
            | "public"
            | "internal"
            | "private"
            | "fileprivate"
            | "open"
            | "final"
            | "static"
            | "override"
            | "required"
            | "convenience"
            | "lazy"
            | "weak"
            | "unowned"
            | "mutating"
            | "nonmutating"
            | "indirect"
            | "case"
    )
}

/// Walk file lines and yield `(type_name, inheritance_clause)` pairs, folding
/// multi-line clauses such as:
///
/// ```swift
/// final class MainWindowController: NSWindowController,
///     NSToolbarDelegate, NSTableViewDataSource
/// {
/// ```
///
/// Continuation lines are absorbed until `{`, a `where` clause, or a real
/// declaration start. Line-oriented only — matching the rest of the analyzer.
fn iter_swift_conformance_clauses(content: &str) -> Vec<(usize, String, String)> {
    let lines: Vec<&str> = content.lines().collect();
    let mut out: Vec<(usize, String, String)> = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = strip_line_comment(lines[i]);
        let Some(caps) = RE_SWIFT_CONFORMANCE.captures(line) else {
            i += 1;
            continue;
        };
        let declaration_line = i + 1;
        let type_name = caps
            .get(1)
            .map(|m| m.as_str().to_string())
            .unwrap_or_default();
        let mut clause = caps
            .get(2)
            .map(|m| m.as_str().trim().to_string())
            .unwrap_or_default();

        // Inheritance still open when the opening brace is not on this line
        // (common for long AppKit delegate lists).
        if !line.contains('{') {
            let mut j = i + 1;
            while j < lines.len() {
                let cont = strip_line_comment(lines[j]).trim();
                if cont.is_empty() {
                    j += 1;
                    continue;
                }
                if cont.starts_with('{') {
                    j += 1;
                    break;
                }
                if looks_like_swift_decl_start(cont) {
                    break;
                }
                let piece = cont.trim_end_matches('{').trim().trim_end_matches(',');
                if !piece.is_empty() {
                    if !clause.is_empty() && !clause.ends_with(',') {
                        clause.push(',');
                    }
                    clause.push_str(piece);
                }
                j += 1;
                if cont.contains('{') {
                    break;
                }
            }
            i = j;
        } else {
            i += 1;
        }

        // Drop a trailing `where` constraint tail: `View where T: Equatable`.
        if let Some(idx) = clause.find(" where ") {
            clause.truncate(idx);
        } else if let Some(idx) = clause.find("\twhere ") {
            clause.truncate(idx);
        }

        out.push((declaration_line, type_name, clause));
    }
    out
}

/// Stored on `FileAnalysis::local_symbols` so a later snapshot-wide pass can
/// credit witnesses whose protocol is declared in a different file.
const SWIFT_PROTOCOL_REQUIREMENT_KIND: &str = "swift.protocol.requirement";
const SWIFT_WITNESS_CANDIDATE: &str = "swift.protocol.candidate";
pub(super) const SWIFT_SDK_WITNESS: &str = "swift.protocol.sdk_candidate";
const SWIFT_PROTOCOL_PARENT_KIND: &str = "swift.protocol.parent";
const SWIFT_PROTOCOL_CONFORMANCE_KIND: &str = "swift.protocol.conformance";

struct ProtocolIndex {
    requirements: HashMap<String, Vec<String>>,
    parents: HashMap<String, Vec<String>>,
}

fn protocol_base_name(piece: &str) -> Option<&str> {
    let head = piece.split_whitespace().next()?;
    let proto = head.split('<').next().unwrap_or(head);
    let proto = proto.rsplit('.').next().unwrap_or(proto);
    (!proto.is_empty()).then_some(proto)
}

fn parse_protocol_parent_list(clause: &str) -> Vec<String> {
    let mut clause = clause.trim().to_string();
    if let Some(idx) = clause.find(" where ") {
        clause.truncate(idx);
    } else if let Some(idx) = clause.find("\twhere ") {
        clause.truncate(idx);
    }
    clause
        .split(',')
        .filter_map(protocol_base_name)
        .map(str::to_string)
        .collect()
}

fn brace_delta(text: &str) -> i32 {
    let mut depth = 0i32;
    for ch in text.chars() {
        match ch {
            '{' => depth += 1,
            '}' => depth -= 1,
            _ => {}
        }
    }
    depth
}

fn collect_protocol_requirement(line: &str, reqs: &mut Vec<String>) {
    let Some(caps) = RE_SWIFT_DECL.captures(line) else {
        return;
    };
    let keyword = caps.get(1).map(|m| m.as_str()).unwrap_or("");
    if !matches!(keyword, "func" | "var" | "let") {
        return;
    }
    if let Some(name) = caps.get(2).map(|m| m.as_str())
        && !name.is_empty()
    {
        reqs.push(name.to_string());
    }
}

/// Discover protocol requirement names (and inheritance) from `protocol P { … }`
/// declarations in this file. Framework protocols that never appear in the
/// snapshot stay on the curated fallback lists.
fn index_swift_protocols(content: &str) -> ProtocolIndex {
    let lines: Vec<&str> = content.lines().collect();
    let mut requirements: HashMap<String, Vec<String>> = HashMap::new();
    let mut parents: HashMap<String, Vec<String>> = HashMap::new();
    let mut i = 0;
    while i < lines.len() {
        let line = strip_line_comment(lines[i]);
        let Some(caps) = RE_SWIFT_DECL.captures(line) else {
            i += 1;
            continue;
        };
        if caps.get(1).map(|m| m.as_str()) != Some("protocol") {
            i += 1;
            continue;
        }
        let Some(name_m) = caps.get(2) else {
            i += 1;
            continue;
        };
        let name = name_m.as_str().to_string();
        if name.is_empty() {
            i += 1;
            continue;
        }

        let mut tail = line[name_m.end()..].to_string();
        let mut j = i;
        while !tail.contains('{') && j + 1 < lines.len() {
            let next = strip_line_comment(lines[j + 1]);
            let trimmed = next.trim();
            if trimmed.is_empty() {
                j += 1;
                continue;
            }
            if looks_like_swift_decl_start(trimmed) && !trimmed.starts_with('{') {
                break;
            }
            tail.push(' ');
            tail.push_str(trimmed);
            j += 1;
        }

        if let Some(colon) = tail.find(':') {
            let after = &tail[colon + 1..];
            let until = after.find('{').unwrap_or(after.len());
            let pars = parse_protocol_parent_list(&after[..until]);
            if !pars.is_empty() {
                parents.insert(name.clone(), pars);
            }
        }

        let mut reqs: Vec<String> = Vec::new();
        if let Some(brace_at) = tail.find('{') {
            let mut depth = 1i32;
            let remainder = &tail[brace_at + 1..];
            if depth == 1 {
                collect_protocol_requirement(remainder, &mut reqs);
            }
            depth += brace_delta(remainder);
            j += 1;
            while depth > 0 && j < lines.len() {
                let body_line = strip_line_comment(lines[j]);
                if depth == 1 {
                    collect_protocol_requirement(body_line, &mut reqs);
                }
                depth += brace_delta(body_line);
                j += 1;
            }
            i = j;
        } else {
            i += 1;
        }

        if !reqs.is_empty() {
            let mut seen = HashSet::new();
            reqs.retain(|r| seen.insert(r.clone()));
            requirements.insert(name, reqs);
        }
    }
    ProtocolIndex {
        requirements,
        parents,
    }
}

fn requirement_names_for(
    proto: &str,
    index: &ProtocolIndex,
    visiting: &mut HashSet<String>,
) -> HashSet<String> {
    if !visiting.insert(proto.to_string()) {
        return HashSet::new();
    }
    let mut out = HashSet::new();
    if let Some(reqs) = index.requirements.get(proto) {
        out.extend(reqs.iter().cloned());
    }
    if let Some(methods) = protocol_dispatch_requirement_methods(proto) {
        out.extend(methods.iter().map(|m| (*m).to_string()));
    }
    if SWIFT_BODY_REQUIREMENT_PROTOCOLS.contains(&proto) {
        out.insert("body".to_string());
    }
    if let Some(pars) = index.parents.get(proto) {
        for parent in pars {
            out.extend(requirement_names_for(parent, index, visiting));
        }
    }
    visiting.remove(proto);
    out
}

fn attach_protocol_index(analysis: &mut FileAnalysis, index: &ProtocolIndex) {
    for (proto, reqs) in &index.requirements {
        for req in reqs {
            analysis.local_symbols.push(LocalSymbol {
                name: req.clone(),
                kind: SWIFT_PROTOCOL_REQUIREMENT_KIND.to_string(),
                line: None,
                context: proto.clone(),
                is_exported: false,
            });
        }
    }
    for (proto, pars) in &index.parents {
        for parent in pars {
            analysis.local_symbols.push(LocalSymbol {
                name: parent.clone(),
                kind: SWIFT_PROTOCOL_PARENT_KIND.to_string(),
                line: None,
                context: proto.clone(),
                is_exported: false,
            });
        }
    }
}

/// SwiftPM source files share a module under Sources/<target>. Outside that
/// layout, require the same directory before borrowing conformance evidence.
fn swift_target(path: &str) -> &std::path::Path {
    let dir = std::path::Path::new(path)
        .parent()
        .unwrap_or(std::path::Path::new(""));
    dir.ancestors()
        .find(|ancestor| {
            ancestor
                .parent()
                .and_then(|p| p.file_name())
                .is_some_and(|p| p == "Sources" || p == "Tests")
        })
        .unwrap_or(dir)
}

/// Snapshot-wide protocol-witness credits: `(file path → requirement names)`.
///
/// Same-file credit already lands in `local_uses`. This pass covers the
/// remaining G-SWIFT-DEAD-FP shape: protocol `P` declared in one file,
/// `struct S: P` / `extension S: P` implementing `P`'s requirements in
/// another. Curated AppKit/SwiftUI lists remain a fallback for protocols
/// that never appear in the snapshot.
pub(crate) fn protocol_witness_credits(
    analyses: &[FileAnalysis],
) -> HashMap<String, HashSet<String>> {
    let mut requirements: HashMap<String, Vec<String>> = HashMap::new();
    let mut parents: HashMap<String, Vec<String>> = HashMap::new();
    for analysis in analyses {
        if !analysis.path.ends_with(".swift") {
            continue;
        }
        for sym in &analysis.local_symbols {
            match sym.kind.as_str() {
                SWIFT_PROTOCOL_REQUIREMENT_KIND if !sym.context.is_empty() => {
                    requirements
                        .entry(sym.context.clone())
                        .or_default()
                        .push(sym.name.clone());
                }
                SWIFT_PROTOCOL_PARENT_KIND if !sym.context.is_empty() => {
                    parents
                        .entry(sym.context.clone())
                        .or_default()
                        .push(sym.name.clone());
                }
                _ => {}
            }
        }
    }
    let index = ProtocolIndex {
        requirements,
        parents,
    };

    // Empty extensions can declare conformance for methods in a sibling file.
    // The existing Swift AST fragment records the ranges of their actual owners.
    let mut owner_requirements = HashMap::<_, HashSet<String>>::new();
    for file in analyses.iter().filter(|file| file.path.ends_with(".swift")) {
        for fact in file
            .local_symbols
            .iter()
            .filter(|s| s.kind == SWIFT_PROTOCOL_CONFORMANCE_KIND && !s.context.is_empty())
        {
            owner_requirements
                .entry((swift_target(&file.path), fact.context.as_str()))
                .or_default()
                .extend(requirement_names_for(
                    &fact.name,
                    &index,
                    &mut HashSet::new(),
                ));
        }
    }

    let mut credits: HashMap<String, HashSet<String>> = HashMap::new();
    for analysis in analyses {
        if !analysis.path.ends_with(".swift") {
            continue;
        }
        let mut credited = HashSet::new();
        // Pre-owner snapshots have only file-wide conformance markers. Preserve
        // their previous behavior until the analyzer refreshes the file.
        let legacy = analysis
            .local_symbols
            .iter()
            .any(|sym| sym.kind == SWIFT_PROTOCOL_CONFORMANCE_KIND && sym.context.is_empty());
        for sym in &analysis.local_symbols {
            if matches!(
                sym.kind.as_str(),
                SWIFT_WITNESS_CANDIDATE | SWIFT_SDK_WITNESS
            ) {
                if requirement_names_for(&sym.context, &index, &mut HashSet::new())
                    .contains(&sym.name)
                {
                    credited.insert(sym.name.clone());
                }
            } else if legacy && sym.kind == SWIFT_PROTOCOL_CONFORMANCE_KIND {
                credited.extend(requirement_names_for(
                    &sym.name,
                    &index,
                    &mut HashSet::new(),
                ));
            }
        }
        {
            let owners: Vec<_> = if let Some(graph) = &analysis.symbol_fragment {
                FileAnalysis::swift_owners(graph).collect()
            } else {
                analysis
                    .swift_type_owners
                    .iter()
                    .map(|(name, range)| (name.as_str(), *range))
                    .collect()
            };
            for exp in analysis
                .exports
                .iter()
                .filter(|exp| matches!(exp.kind.as_str(), "func" | "var" | "let"))
            {
                let Some(line) = exp.line else { continue };
                let owner = owners
                    .iter()
                    .filter(|(_, r)| r.start_line <= line && line <= r.end_line)
                    .min_by_key(|(_, r)| r.end_byte.saturating_sub(r.start_byte));
                if owner.is_some_and(|(name, _)| {
                    owner_requirements
                        .get(&(swift_target(&analysis.path), *name))
                        .is_some_and(|requirements| requirements.contains(&exp.name))
                }) {
                    credited.insert(exp.name.clone());
                }
            }
        }
        if !credited.is_empty() {
            credits.insert(analysis.path.clone(), credited);
        }
    }

    // A protocol requirement declaration is live API once any snapshot file
    // conforms to it — otherwise `protocol P { func f() }` looks unused
    // even while `struct S: P { func f() }` is credited as a witness.
    let conformed: HashSet<String> = analyses
        .iter()
        .flat_map(|analysis| {
            analysis
                .local_symbols
                .iter()
                .filter(|sym| sym.kind == SWIFT_PROTOCOL_CONFORMANCE_KIND)
                .map(|sym| sym.name.clone())
        })
        .collect();
    for analysis in analyses {
        if !analysis.path.ends_with(".swift") {
            continue;
        }
        let mut methods = HashSet::new();
        let mut visiting_protos: HashSet<String> = HashSet::new();
        for sym in &analysis.local_symbols {
            if sym.kind == SWIFT_PROTOCOL_REQUIREMENT_KIND
                && conformed.contains(&sym.context)
                && visiting_protos.insert(sym.context.clone())
            {
                let mut visiting = HashSet::new();
                methods.extend(requirement_names_for(&sym.context, &index, &mut visiting));
            }
        }
        if methods.is_empty() {
            continue;
        }
        let extra: HashSet<String> = analysis
            .exports
            .iter()
            .filter(|exp| {
                matches!(exp.kind.as_str(), "func" | "var" | "let") && methods.contains(&exp.name)
            })
            .map(|exp| exp.name.clone())
            .collect();
        if !extra.is_empty() {
            credits
                .entry(analysis.path.clone())
                .or_default()
                .extend(extra);
        }
    }
    credits
}

/// Credit framework-reached declarations the identifier scan cannot see
/// (LCT-G01 class G false-dead family, W9-A + W9-B + W3-05):
/// - a type conforming to [`SWIFT_ENUMERATED_CONFORMANCES`] plus its
///   requirement members (`previews`, `test*`/lifecycle methods),
/// - `var body` when the file declares a conformance to a
///   [`SWIFT_BODY_REQUIREMENT_PROTOCOLS`] protocol (directly or via
///   `extension`),
/// - `func`/`var`/`let` members matching requirements of protocols
///   declared in the snapshot (W3-05) **or** curated AppKit/UIKit
///   delegate/datasource lists ([`SWIFT_PROTOCOL_DISPATCH_REQUIREMENTS`])
///   as fallback when the protocol is outside the snapshot.
///
/// A requirement may be implemented in the primary type or an extension.
fn apply_framework_conformance_credits(
    masked: &str,
    owners: &HashMap<usize, String>,
    analysis: &mut FileAnalysis,
) {
    let index = index_swift_protocols(masked);
    attach_protocol_index(analysis, &index);
    let mut conformances = HashMap::<String, Vec<(String, bool)>>::new();
    let mut coding_key_lines = HashSet::new();
    for (line, owner, clause) in iter_swift_conformance_clauses(masked) {
        for piece in clause.split(',') {
            let Some(proto) = protocol_base_name(piece) else {
                continue;
            };
            if owner == "CodingKeys" && proto == "CodingKey" {
                coding_key_lines.insert(line);
            }
            let qualified_sdk = piece
                .trim()
                .split_once('.')
                .is_some_and(|(module, _)| analysis.imports.iter().any(|imp| imp.source == module));
            let probable_sdk = qualified_sdk
                || (!analysis.imports.is_empty()
                    && (proto.ends_with("Delegate")
                        || proto.ends_with("DataSource")
                        || proto.ends_with("Protocol")));
            conformances
                .entry(owner.clone())
                .or_default()
                .push((proto.to_owned(), probable_sdk));
            analysis.local_symbols.push(LocalSymbol {
                name: proto.into(),
                context: owner.clone(),
                line: None,
                kind: SWIFT_PROTOCOL_CONFORMANCE_KIND.into(),
                is_exported: false,
            });
            if SWIFT_ENUMERATED_CONFORMANCES.contains(&proto)
                && !analysis.local_uses.contains(&owner)
            {
                analysis.local_uses.push(owner.clone());
            }
        }
    }

    for exp in &analysis.exports {
        let Some(protocols) = exp
            .line
            .and_then(|line| owners.get(&line))
            .and_then(|owner| conformances.get(owner))
        else {
            continue;
        };
        let coding_keys = exp.name == "CodingKeys"
            && exp.kind == "enum"
            && exp
                .line
                .is_some_and(|line| coding_key_lines.contains(&line))
            && protocols
                .iter()
                .any(|(p, _)| matches!(p.as_str(), "Codable" | "Encodable" | "Decodable"));
        let mut live = coding_keys;
        if matches!(exp.kind.as_str(), "func" | "var" | "let") {
            for (proto, sdk) in protocols {
                let dispatched = requirement_names_for(proto, &index, &mut HashSet::new())
                    .contains(&exp.name)
                    || (proto == "PreviewProvider" && exp.name == "previews")
                    || (proto == "XCTestCase"
                        && exp.kind == "func"
                        && is_xctest_dispatch_method(&exp.name));
                live |= dispatched;
                if dispatched
                    || protocol_dispatch_requirement_methods(proto).is_some()
                    || SWIFT_BODY_REQUIREMENT_PROTOCOLS.contains(&proto.as_str())
                    || SWIFT_ENUMERATED_CONFORMANCES.contains(&proto.as_str())
                    || matches!(
                        proto.as_str(),
                        "Codable" | "Encodable" | "Decodable" | "CodingKey"
                    )
                    || index.requirements.contains_key(proto)
                {
                    continue;
                }
                let candidate_kind =
                    if *sdk && !matches!(exp.access.as_str(), "private" | "fileprivate") {
                        SWIFT_SDK_WITNESS
                    } else {
                        SWIFT_WITNESS_CANDIDATE
                    };
                analysis.local_symbols.push(LocalSymbol {
                    name: exp.name.clone(),
                    context: proto.clone(),
                    line: exp.line,
                    kind: candidate_kind.into(),
                    is_exported: false,
                });
            }
        }
        if live && !analysis.local_uses.contains(&exp.name) {
            analysis.local_uses.push(exp.name.clone());
        }
    }
}

/// A UniFFI-generated Swift bridge file is saturated with `FfiConverter*` glue;
/// a hand-written file almost never carries more than one or two. Two
/// independent corroborating signals (this density AND the autogenerated header)
/// keep the detection precise so a hand-written `*_ffi.swift` is not fenced.
const UNIFFI_FFICONVERTER_DENSITY_THRESHOLD: usize = 4;

/// Recognize a UniFFI-generated Swift bridge file and credit ALL of its exports
/// as `local_uses` so they are not flagged HIGH-confidence dead.
///
/// private contributor feedback (not exported) (2026-06-26): `loct dead --full` flagged ~50 symbols in
/// `*_ffi.swift` (`FfiConverterType*_lift/_lower`, `UNIFFI_CALLBACK_*`,
/// `uniffiTraitInterface*`, …) as HIGH dead. These are machine-written FFI glue
/// whose ONLY consumers live across the FFI boundary (C / Rust) — exactly the
/// `pub extern "C" fn` blind spot, on the Swift side. They have 0 in-Swift
/// references yet are 100% live.
///
/// Detection is deliberately narrow (the prior hak warned against overreaching
/// generated-file detection): the canonical UniFFI autogenerated header OR a
/// high `FfiConverter` density. Crediting can only REMOVE a dead flag, never add
/// one, and only fires on a recognized generated bridge, so genuine dead code in
/// a hand-written file stays detectable.
fn credit_uniffi_generated_glue(content: &str, analysis: &mut FileAnalysis) {
    if !is_uniffi_generated_bridge(content) {
        return;
    }
    // The bridge is machine-written: flag it so content-blind surfaces
    // (the diff artifact fence, `find --no-generated`, inventories) can
    // treat it like any other codegen output even though its path carries
    // no `generated`/`.gen.` marker.
    analysis.is_generated = true;
    let existing: std::collections::HashSet<&str> =
        analysis.local_uses.iter().map(|u| u.as_str()).collect();
    let credited: Vec<String> = analysis
        .exports
        .iter()
        .map(|e| e.name.clone())
        .filter(|name| !existing.contains(name.as_str()))
        .collect();
    // Dedup credited names (an export may appear twice with different kinds).
    let mut seen = std::collections::HashSet::new();
    for name in credited {
        if seen.insert(name.clone()) {
            analysis.local_uses.push(name);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UniffiKind {
    Function,
    Method,
    Type,
    Constructor,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct UniffiLink {
    pub rust_file: String,
    pub rust_symbol: String,
    pub rust_line: usize,
    pub swift_name: String,
    pub swift_file: String,
    pub swift_line: usize,
    pub kind: UniffiKind,
}

struct BindingExport {
    file: String,
    symbol: String,
    line: usize,
    swift_name: String,
    owner: Option<String>,
    kind: UniffiKind,
}

fn node_text<'a>(node: tree_sitter::Node<'_>, source: &'a str) -> &'a str {
    &source[node.byte_range()]
}

#[derive(Default)]
struct BindingAttributes {
    export: bool,
    derived_type: bool,
    rename: Option<String>,
}

fn binding_attributes(item: tree_sitter::Node<'_>, source: &str) -> BindingAttributes {
    let mut attrs = BindingAttributes::default();
    let mut prev = item.prev_named_sibling();
    while let Some(node) = prev {
        prev = node.prev_named_sibling();
        if node.is_extra() {
            continue;
        }
        if node.kind() != "attribute_item" {
            break;
        }
        let Some(attr) = node.named_child(0) else {
            continue;
        };
        let Some(path) = attr.named_child(0) else {
            continue;
        };
        let path = node_text(path, source).replace(char::is_whitespace, "");
        let args = attr.child_by_field_name("arguments");
        match path.as_str() {
            "uniffi::export" | "uniffi::constructor" | "uniffi::method" => {
                attrs.export |= path == "uniffi::export";
                if let Some(args) = args {
                    let mut cursor = args.walk();
                    let tokens: Vec<_> = args
                        .children(&mut cursor)
                        .filter(|child| !child.is_extra())
                        .map(|child| node_text(child, source))
                        .collect();
                    for entry in tokens.windows(3) {
                        if entry[0] == "name" && entry[1] == "=" {
                            attrs.rename = entry[2]
                                .strip_prefix('"')
                                .and_then(|value| value.strip_suffix('"'))
                                .map(str::to_owned);
                        }
                    }
                }
            }
            "derive" => {
                if let Some(args) = args {
                    let mut cursor = args.walk();
                    let tokens: Vec<_> = args
                        .children(&mut cursor)
                        .filter(|child| !child.is_extra())
                        .map(|child| node_text(child, source))
                        .collect();
                    attrs.derived_type |= tokens
                        .split(|token| matches!(*token, "(" | "," | ")"))
                        .any(|path| {
                            matches!(
                                path,
                                ["uniffi", "::", "Record" | "Enum" | "Object" | "Error"]
                            )
                        });
                }
            }
            _ => {}
        }
    }
    attrs
}

fn collect_binding_exports(
    scope: tree_sitter::Node<'_>,
    source: &str,
    file: &str,
    owner: Option<&str>,
    exports: &mut Vec<BindingExport>,
) {
    use heck::ToLowerCamelCase;
    let mut cursor = scope.walk();
    for item in scope.named_children(&mut cursor) {
        if item.kind() == "mod_item" {
            if let Some(body) = item.child_by_field_name("body") {
                collect_binding_exports(body, source, file, None, exports);
            }
            continue;
        }
        let attrs = binding_attributes(item, source);
        if item.kind() == "impl_item" && attrs.export {
            if let (Some(ty), Some(body)) = (
                item.child_by_field_name("type"),
                item.child_by_field_name("body"),
            ) {
                let owner = node_text(ty, source)
                    .rsplit("::")
                    .next()
                    .unwrap_or_default();
                collect_binding_exports(body, source, file, Some(owner), exports);
            }
            continue;
        }
        let Some(name) = item.child_by_field_name("name") else {
            continue;
        };
        let symbol = node_text(name, source).trim_start_matches("r#");
        let kind = match (item.kind(), owner) {
            ("function_item", Some(_)) => {
                let mut cursor = item.walk();
                if !item
                    .named_children(&mut cursor)
                    .any(|n| n.kind() == "visibility_modifier" && node_text(n, source) == "pub")
                {
                    continue;
                }
                // `fn new` is the default constructor: generated Swift
                // exposes it as the `Owner(...)` initializer. A named factory
                // marked #[uniffi::constructor] (`fn create`) is generated as
                // a static `Owner.create(...)` and must link as a method on
                // the owner, never via the initializer (ported from claude
                // 1c690726).
                if symbol == "new" {
                    UniffiKind::Constructor
                } else {
                    UniffiKind::Method
                }
            }
            ("function_item", None) if attrs.export => UniffiKind::Function,
            ("struct_item" | "enum_item", None) if attrs.derived_type => UniffiKind::Type,
            ("trait_item", None) if attrs.export => UniffiKind::Type,
            _ => continue,
        };
        let exposed = attrs.rename.as_deref().unwrap_or(symbol);
        let swift_name = match kind {
            UniffiKind::Constructor => owner.unwrap_or(symbol).to_owned(),
            UniffiKind::Type => exposed.to_owned(),
            _ => exposed.to_lower_camel_case(),
        };
        exports.push(BindingExport {
            file: file.into(),
            symbol: symbol.into(),
            line: name.start_position().row + 1,
            swift_name,
            owner: owner.map(str::to_owned),
            kind,
        });
    }
}

fn swift_callee(node: tree_sitter::Node<'_>) -> Option<tree_sitter::Node<'_>> {
    match node.kind() {
        "call_expression" => node.named_child(0),
        "constructor_expression" => node.child_by_field_name("constructed_type"),
        "try_expression" | "await_expression" | "optional_chaining_expression" => {
            swift_callee(node.named_child(node.named_child_count().checked_sub(1)?)?)
        }
        _ => None,
    }
}

fn clean_swift_type(raw: &str) -> &str {
    let mut t = raw.trim();
    for prefix in ["any ", "some ", "weak ", "unowned "] {
        if let Some(rest) = t.strip_prefix(prefix) {
            t = rest.trim();
        }
    }
    t = t.trim_end_matches(['?', '!']).trim();
    if let Some(inner) = t.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        t = inner.trim();
    }
    t.split('<').next().unwrap_or(t).trim()
}

struct SwiftBindingCalls<'a> {
    path: &'a str,
    source: &'a str,
    by_name: &'a HashMap<&'a str, Vec<&'a BindingExport>>,
    shadowed: &'a HashSet<&'a str>,
    variables: Vec<(&'a str, &'a str)>,
    links: &'a mut Vec<UniffiLink>,
}

impl<'a> SwiftBindingCalls<'a> {
    fn record(&mut self, node: tree_sitter::Node<'_>, kind: UniffiKind, owner: Option<&str>) {
        let name = node_text(node, self.source).trim_matches('`');
        let Some(exports) = self.by_name.get(name) else {
            return;
        };
        if (kind != UniffiKind::Method && self.shadowed.contains(name))
            || owner.is_some_and(|ty| self.shadowed.contains(ty))
        {
            return;
        }
        let mut matches = exports.iter().filter(|export| {
            export.kind == kind && (kind != UniffiKind::Method || owner == export.owner.as_deref())
        });
        let first_match = matches.next();
        let matched_export = if let Some(export) = first_match
            && matches.next().is_none()
        {
            Some(export)
        } else if kind == UniffiKind::Method
            && first_match.is_none()
            && !matches!(owner, Some("self" | "super"))
        {
            // When the Swift receiver is an unannotated property or factory return
            // (e.g. `try await hotkeys.startComposerTurnRecording()` or
            // `try session.duplicateSocket()`), fall back iff one unique
            // UniFFI `impl` method in the workspace matches that camelCase name.
            let mut uniq = exports
                .iter()
                .filter(|export| export.kind == UniffiKind::Method);
            if let Some(only) = uniq.next()
                && uniq.next().is_none()
            {
                Some(only)
            } else {
                None
            }
        } else {
            None
        };
        if let Some(export) = matched_export {
            self.links.push(UniffiLink {
                rust_file: export.file.clone(),
                rust_symbol: export.symbol.clone(),
                rust_line: export.line,
                swift_name: name.into(),
                swift_file: self.path.into(),
                swift_line: node.start_position().row + 1,
                kind,
            });
        }
    }

    fn visit(&mut self, node: tree_sitter::Node<'_>) {
        let bindings_start = self.variables.len();
        if let Some(callee) = swift_callee(node)
            .filter(|_| matches!(node.kind(), "call_expression" | "constructor_expression"))
        {
            if callee.kind() == "navigation_expression" {
                if let (Some(target), Some(name)) = (
                    callee.child_by_field_name("target"),
                    callee
                        .child_by_field_name("suffix")
                        .and_then(|n| n.child_by_field_name("suffix")),
                ) {
                    let unwrapped_target = if target.kind() == "optional_chaining_expression" {
                        target.named_child(0).unwrap_or(target)
                    } else {
                        target
                    };
                    let ident_raw = node_text(unwrapped_target, self.source);
                    let ident = ident_raw
                        .rsplit('.')
                        .next()
                        .unwrap_or(ident_raw)
                        .trim_end_matches(['?', '!']);
                    let owner = if let Some(ctor) = swift_callee(unwrapped_target) {
                        node_text(ctor, self.source)
                    } else {
                        self.variables
                            .iter()
                            .rev()
                            .find(|(var, _)| *var == ident)
                            .map_or(ident, |(_, ty)| *ty)
                    };
                    self.record(name, UniffiKind::Method, Some(owner));
                }
            } else if matches!(callee.kind(), "simple_identifier" | "user_type") {
                let name = node_text(callee, self.source);
                if !self.variables.iter().rev().any(|(var, _)| *var == name) {
                    self.record(callee, UniffiKind::Function, None);
                    self.record(callee, UniffiKind::Constructor, None);
                    self.record(callee, UniffiKind::Type, None);
                }
            }
        } else if node.kind() == "user_type" {
            self.record(node, UniffiKind::Type, None);
        } else if node.kind() == "navigation_expression"
            && let Some(target) = node.child_by_field_name("target")
            && target.kind() == "simple_identifier"
            && !self
                .variables
                .iter()
                .any(|(var, _)| *var == node_text(target, self.source))
        {
            // Enum cases are normally used as State.ready, with no call suffix.
            self.record(target, UniffiKind::Type, None);
        }

        if matches!(node.kind(), "property_declaration" | "parameter")
            && let Some(name) = node.child_by_field_name("name")
        {
            let mut cursor = node.walk();
            let annotation = node
                .named_children(&mut cursor)
                .find(|n| n.kind() == "type_annotation");
            let ty = node
                .child_by_field_name("type")
                .or_else(|| annotation.and_then(|n| n.child_by_field_name("type")))
                .or_else(|| node.child_by_field_name("value").and_then(swift_callee));
            // An untyped local still shadows an outer binding of the same name.
            self.variables.push((
                node_text(name, self.source),
                ty.map_or("", |n| clean_swift_type(node_text(n, self.source))),
            ));
        }
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            self.visit(child);
        }
        if matches!(
            node.kind(),
            "function_declaration"
                | "init_declaration"
                | "lambda_literal"
                | "class_declaration"
                | "statements"
        ) {
            self.variables.truncate(bindings_start);
        }
    }
}

/// Read only indexed paths through the caller's source owner. Do not parse Swift
/// until a Rust source actually declares a UniFFI binding.
fn binding_evidence(
    files: &[FileAnalysis],
    mut read: impl FnMut(&str) -> Option<String>,
) -> (Vec<BindingExport>, Vec<UniffiLink>) {
    let mut exports = Vec::new();
    let mut links = Vec::new();
    let mut rust_parser = None;
    for file in files.iter().filter(|f| f.path.ends_with(".rs")) {
        if let Some(source) = read(&file.path)
            && source.contains("uniffi")
        {
            let parser = match &mut rust_parser {
                Some(parser) => parser,
                None => {
                    let mut parser = tree_sitter::Parser::new();
                    if parser
                        .set_language(&tree_sitter_rust::LANGUAGE.into())
                        .is_err()
                    {
                        // Grammar/ABI mismatch: no binding evidence is
                        // claimed rather than panicking the whole scan.
                        return (Vec::new(), Vec::new());
                    }
                    rust_parser.insert(parser)
                }
            };
            if let Some(tree) = parser.parse(&source, None) {
                collect_binding_exports(tree.root_node(), &source, &file.path, None, &mut exports);
            }
        }
    }
    if exports.is_empty() {
        return (exports, links);
    }
    let mut by_name = HashMap::new();
    for export in &exports {
        by_name
            .entry(export.swift_name.as_str())
            .or_insert_with(Vec::new)
            .push(export);
    }
    let mut parser = tree_sitter::Parser::new();
    if parser
        .set_language(&tree_sitter_swift::LANGUAGE.into())
        .is_err()
    {
        // Swift grammar unavailable: exports stay visible, no links claimed.
        return (exports, links);
    }
    for file in files
        .iter()
        .filter(|f| f.path.ends_with(".swift") && !f.is_generated)
    {
        let Some(source) = read(&file.path) else {
            continue;
        };
        if is_uniffi_generated_bridge(&source) {
            continue;
        }
        if let Some(tree) = parser.parse(&source, None) {
            let shadowed = file
                .exports
                .iter()
                .filter(|exp| {
                    !matches!(exp.kind.as_str(), "extension" | "var" | "let" | "protocol")
                })
                .map(|exp| exp.name.as_str())
                .collect();
            SwiftBindingCalls {
                path: &file.path,
                source: &source,
                by_name: &by_name,
                shadowed: &shadowed,
                variables: Vec::new(),
                links: &mut links,
            }
            .visit(tree.root_node());
        }
    }
    let mut seen = HashSet::new();
    links.retain(|link| seen.insert(link.clone()));
    (exports, links)
}

pub fn link_uniffi_exports(
    files: &[FileAnalysis],
    read: &dyn Fn(&str) -> Option<String>,
) -> Vec<UniffiLink> {
    binding_evidence(files, read).1
}

/// True = linked caller, false = external ABI with no observed Swift caller.
pub(super) fn uniffi_liveness(
    files: &[FileAnalysis],
    sources: &mut super::twins::TwinSources,
) -> HashMap<String, HashMap<(String, usize), bool>> {
    let (exports, links) = binding_evidence(files, |path| {
        sources
            .read(path)
            .filter(|source| !path.ends_with(".rs") || source.contains("uniffi"))
            .map(str::to_owned)
    });
    let linked: HashSet<_> = links
        .iter()
        .map(|link| {
            (
                link.rust_file.clone(),
                link.rust_symbol.clone(),
                link.rust_line,
            )
        })
        .collect();
    // Credit owner `#[derive(uniffi::Object)]` types whenever any method or
    // constructor on that owner is linked from Swift (even if constructed via
    // a factory function rather than `Owner(...)`).
    let mut linked_owners: HashSet<(String, String)> = HashSet::new();
    for export in &exports {
        let key = (export.file.clone(), export.symbol.clone(), export.line);
        if linked.contains(&key)
            && let Some(owner) = &export.owner
        {
            linked_owners.insert((export.file.clone(), owner.clone()));
        }
    }
    let mut by_file = HashMap::new();
    for export in exports {
        let is_owner_live = export.kind == UniffiKind::Type
            && linked_owners.contains(&(export.file.clone(), export.symbol.clone()));
        let key = (export.file, export.symbol, export.line);
        let live = linked.contains(&key) || is_owner_live;
        by_file
            .entry(key.0)
            .or_insert_with(HashMap::new)
            .insert((key.1, key.2), live);
    }
    by_file
}

/// True when the content looks like a UniFFI-generated Swift binding:
/// 1. the autogenerated header (`autogenerated` + `hand-written` in the head), or
/// 2. `FfiConverter` density at/above [`UNIFFI_FFICONVERTER_DENSITY_THRESHOLD`].
fn is_uniffi_generated_bridge(content: &str) -> bool {
    let head: String = content
        .lines()
        .take(12)
        .collect::<Vec<_>>()
        .join("\n")
        .to_ascii_lowercase();
    let has_autogen_header = head.contains("autogenerated") && head.contains("hand-written");
    if has_autogen_header {
        return true;
    }
    content.matches("FfiConverter").count() >= UNIFFI_FFICONVERTER_DENSITY_THRESHOLD
}

/// AppKit/UIKit lifecycle methods invoked by the framework, never "called by
/// identifier" in user code. They conform to NSApplicationDelegate /
/// UIApplicationDelegate / scene protocols, so an import-graph dead scan sees
/// 0 references and (before this) flagged them HIGH-confidence dead
/// (private contributor feedback (not exported), 2026-06-16). Curated, not exhaustive — `override` and
/// `@objc` cover the rest.
const SWIFT_FRAMEWORK_DISPATCH_METHODS: &[&str] = &[
    // NSApplicationDelegate
    "applicationDidFinishLaunching",
    "applicationWillFinishLaunching",
    "applicationWillTerminate",
    "applicationShouldTerminateAfterLastWindowClosed",
    "applicationShouldTerminate",
    "applicationSupportsSecureRestorableState",
    "applicationDidBecomeActive",
    "applicationWillBecomeActive",
    "applicationDidResignActive",
    "applicationWillResignActive",
    "applicationDidHide",
    "applicationDidUnhide",
    "applicationShouldHandleReopen",
    "applicationDockMenu",
    "applicationOpenUntitledFile",
    "applicationShouldOpenUntitledFile",
    "applicationDidChangeScreenParameters",
    // UIApplicationDelegate / scene lifecycle (method base name)
    "application",
    "sceneDidDisconnect",
    "sceneWillEnterForeground",
    "sceneDidEnterBackground",
    "sceneWillResignActive",
    "sceneDidBecomeActive",
    // `UIWindowSceneDelegate.scene(_:willConnectTo:options:)` and friends
    "scene",
    // App/Share/Action extensions: `NSExtensionRequestHandling.beginRequest(with:)`
    // is invoked by the extension host process, never by app code.
    "beginRequest",
    // `NSXPCListenerDelegate.listener(_:shouldAcceptNewConnection:)` is called
    // by the XPC runtime when a peer connects.
    "listener",
    // NSObject KVO / NSWindowDelegate (common)
    "observeValue",
    "windowWillClose",
    "windowDidResize",
    "windowShouldClose",
];

/// OS-facing protocols whose conformers are instantiated by the system, never
/// by an in-repo call site: app/scene delegates, extension request handlers and
/// XPC listener delegates.
const SWIFT_OS_ENTRY_PROTOCOLS: &[&str] = &[
    "NSApplicationDelegate",
    "UIApplicationDelegate",
    "UIWindowSceneDelegate",
    "NSExtensionRequestHandling",
    "NSXPCListenerDelegate",
];

/// Name of a `class`/`struct`/`actor` declared on this line when it conforms to
/// one of [`SWIFT_OS_ENTRY_PROTOCOLS`]. Matches the inheritance clause only
/// (text after the first `:` and before the opening `{`), so a protocol name
/// elsewhere on the line is not enough.
///
/// The caller credits the TYPE NAME as used - the system instantiates it - and
/// deliberately does NOT fence the whole file: crediting can only remove a dead
/// flag from this declaration, so genuinely dead helpers in the same file stay
/// detectable.
fn os_entry_conformer_name(trimmed: &str) -> Option<&str> {
    let mut tokens = trimmed.split_whitespace();
    let name = loop {
        let token = tokens.next()?;
        if matches!(token, "class" | "struct" | "actor") {
            break tokens.next()?;
        }
    };
    let name = name.split([':', '<', '{', '(']).next().unwrap_or(name);
    if name.is_empty() {
        return None;
    }
    let (_, inheritance) = trimmed.split_once(':')?;
    let clause = inheritance.split('{').next().unwrap_or(inheritance);
    let conforms = SWIFT_OS_ENTRY_PROTOCOLS.iter().any(|proto| {
        clause
            .split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '.'))
            .any(|word| word == *proto || word.rsplit('.').next() == Some(*proto))
    });
    conforms.then_some(name)
}

/// Detect Swift runtime reachability the import graph cannot see:
/// 1. Entry points — `@main` / `@NSApplicationMain` / `@UIApplicationMain`
///    attributes, or a top-level `NSApplicationMain(` / `UIApplicationMain(`
///    call — recorded in `entry_points` so the dead pipeline fences the file.
/// 2. Framework-dispatched methods — `override func`, `@objc func`, and known
///    AppKit/UIKit lifecycle methods — credited into `local_uses` so they are
///    not false dead. Crediting can only REMOVE a dead flag, never add one, so
///    genuine dead code stays detectable.
fn apply_runtime_dispatch_signals(content: &str, analysis: &mut FileAnalysis) {
    let mut is_entry = false;
    // `@objc` can sit on the line above the `func`; carry it forward one decl.
    let mut pending_objc = false;

    for raw_line in content.lines() {
        let line = strip_line_comment(raw_line);
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        // Entry-point attributes / top-level executable bootstrap.
        if trimmed.starts_with("@main")
            || trimmed.starts_with("@NSApplicationMain")
            || trimmed.starts_with("@UIApplicationMain")
            || trimmed.contains("NSApplicationMain(")
            || trimmed.contains("UIApplicationMain(")
        {
            is_entry = true;
        }

        // A type the OS instantiates (app/scene delegate, extension request
        // handler, XPC listener delegate) is used by construction. Credit the
        // type name only; no whole-file fence.
        if let Some(type_name) = os_entry_conformer_name(trimmed)
            && !analysis.local_uses.iter().any(|u| u == type_name)
        {
            analysis.local_uses.push(type_name.to_string());
        }

        if trimmed.starts_with("@objc") {
            pending_objc = true;
        }

        // Framework-dispatched method crediting.
        if let Some(caps) = RE_SWIFT_DECL.captures(line) {
            let is_func = caps.get(1).map(|m| m.as_str()) == Some("func");
            if is_func && let Some(name) = caps.get(2).map(|m| m.as_str()) {
                let has_override = trimmed.contains("override ");
                let has_objc = trimmed.contains("@objc") || pending_objc;
                let is_lifecycle = SWIFT_FRAMEWORK_DISPATCH_METHODS.contains(&name);
                if (has_override || has_objc || is_lifecycle)
                    && !analysis.local_uses.iter().any(|u| u == name)
                {
                    analysis.local_uses.push(name.to_string());
                }
            }
            // A declaration consumes any pending attribute carry.
            pending_objc = false;
        }
    }

    if is_entry && !analysis.entry_points.iter().any(|e| e == "swift-main") {
        analysis.entry_points.push("swift-main".to_string());
    }
}

/// Same-file uses of this file's OWN declarations. `parse_symbol_usages`
/// deliberately drops own-export names, so without this a Swift symbol read
/// only within its defining file (a property used by a sibling method, a
/// file-private helper) looks unused. We credit an export name that appears as
/// an identifier on any line OTHER than its declaration line — the declaration
/// occurrence itself never counts as a use. Dead detection consumes this via
/// `local_uses` exactly like the Go/Dart analyzers do.
fn parse_local_uses(content: &str, exports: &[ExportSymbol]) -> Vec<String> {
    use std::collections::{HashMap, HashSet};

    if exports.is_empty() {
        return Vec::new();
    }

    // export name -> the line(s) it is declared on (1-based); used to skip the
    // declaration occurrence so a never-referenced symbol stays a candidate.
    let mut decl_lines: HashMap<&str, HashSet<usize>> = HashMap::new();
    for e in exports {
        if let Some(line) = e.line {
            decl_lines.entry(e.name.as_str()).or_default().insert(line);
        }
    }
    let export_names: HashSet<&str> = exports.iter().map(|e| e.name.as_str()).collect();

    let mut used: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for (idx, line) in content.lines().enumerate() {
        let effective = strip_line_comment(line);
        if effective.trim().is_empty() {
            continue;
        }
        let lineno = idx + 1;
        for caps in RE_WORD.captures_iter(effective) {
            let Some(m) = caps.get(1) else { continue };
            let word = m.as_str();
            if !export_names.contains(word) {
                continue;
            }
            // Skip the declaration line for this exact symbol.
            if decl_lines
                .get(word)
                .is_some_and(|lines| lines.contains(&lineno))
            {
                continue;
            }
            if seen.insert(word.to_string()) {
                used.push(word.to_string());
            }
        }
    }
    used
}

fn parse_imports(content: &str) -> Vec<ImportEntry> {
    let mut imports: Vec<ImportEntry> = Vec::new();
    for (idx, line) in content.lines().enumerate() {
        let effective = strip_line_comment(line);
        if let Some(caps) = RE_IMPORT.captures(effective)
            && let Some(m) = caps.get(1)
        {
            let path = m.as_str().trim();
            if path.is_empty() {
                continue;
            }
            if imports.iter().any(|i| i.source == path) {
                continue;
            }
            let mut entry = ImportEntry::new(path.to_string(), ImportKind::Static);
            entry.line = Some(idx + 1);
            entry.resolution = ImportResolutionKind::Unknown;
            imports.push(entry);
        }
    }
    imports
}

fn parse_exports(masked: &str, owners: &mut HashMap<usize, String>) -> Vec<ExportSymbol> {
    let mut out: Vec<ExportSymbol> = Vec::new();
    // `depth` is the brace depth of the enclosing type body. A `{` that
    // opens a type pushes `(depth, access)` before the increment, and a
    // `}` pops once depth falls back to that value. Closures sit deeper
    // and do not pop the type.
    let mut stack: Vec<(i32, SwiftAccess, String)> = Vec::new();
    let mut brace_depth: i32 = 0;
    let mut pending: Option<(SwiftAccess, String)> = None;

    for (idx, line) in masked.lines().enumerate() {
        let in_declaration_scope = brace_depth >= 0 && brace_depth as usize == stack.len();
        if in_declaration_scope
            && let Some(caps) = RE_SWIFT_DECL.captures(line)
            && let Some(keyword_match) = caps.get(1)
            && let Some(name_match) = caps.get(2)
        {
            let keyword = keyword_match.as_str();
            let name = name_match.as_str();
            // A new declaration owns the next `{`. Drop a header that
            // never opened so `func` does not steal the previous type.
            pending = None;
            if !name.is_empty() {
                let explicit = explicit_swift_access(&line[..keyword_match.start()]);
                // No enclosing type means file scope. `Internal` on the stack
                // is a real enclosing type, not that sentinel: a nested type
                // defaults to internal even inside a public type, and a
                // file-level `public` stays public.
                let effective = match stack.last().map(|(_, access, _)| *access) {
                    Some(enclosing) => explicit.restrict(enclosing),
                    None => explicit,
                };
                if !out.iter().any(|e| e.name == name && e.kind == keyword) {
                    let mut export =
                        ExportSymbol::new(name.to_string(), keyword, "named", Some(idx + 1));
                    export.access = effective.stored().to_string();
                    if let Some((_, _, owner)) = stack.last() {
                        owners.insert(idx + 1, owner.clone());
                    }
                    out.push(export);
                }
                if is_swift_type_decl(keyword) {
                    pending = Some((effective, name.to_owned()));
                }
            }
        }
        for ch in line.chars() {
            if ch == '{' {
                if let Some((access, owner)) = pending.take() {
                    stack.push((brace_depth, access, owner));
                }
                brace_depth += 1;
            } else if ch == '}' {
                brace_depth = brace_depth.saturating_sub(1);
                while stack
                    .last()
                    .is_some_and(|(depth, _, _)| *depth >= brace_depth)
                {
                    stack.pop();
                }
            }
        }
    }
    out
}

/// Names this file declares. An `extension T` does not declare `T`.
fn names_declared_in_file(exports: &[ExportSymbol]) -> HashSet<&str> {
    exports
        .iter()
        .filter(|export| export.kind != "extension")
        .map(|export| export.name.as_str())
        .collect()
}

fn parse_symbol_usages(
    content: &str,
    masked: &str,
    exports: &[ExportSymbol],
) -> (Vec<SymbolUsage>, HashSet<String>) {
    let mut out: Vec<SymbolUsage> = Vec::new();
    let mut names: HashSet<String> = HashSet::new();
    let declared = names_declared_in_file(exports);

    for (idx, (line, masked_line)) in content.lines().zip(masked.lines()).enumerate() {
        let stripped = strip_line_comment(line);
        // Word matching uses the mask: `//`, nested `/* */`, and `"..."` /
        // `"""` bodies are spaces. `\( ... )` stays, because that is code.
        // `context` stays the `//`-stripped source line, same as before.
        if masked_line.trim().is_empty() {
            continue;
        }
        for caps in RE_WORD.captures_iter(masked_line) {
            if let Some(m) = caps.get(1) {
                let word = m.as_str();
                // Skip keywords and names this file itself declares.
                // `extension T` is not a declaration of `T`.
                if word.is_empty() || is_swift_keyword(word) || declared.contains(word) {
                    continue;
                }
                names.insert(word.to_string());
                out.push(SymbolUsage {
                    name: word.to_string(),
                    line: idx + 1,
                    context: stripped.trim().to_string(),
                });
            }
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name).then(a.line.cmp(&b.line)));
    out.dedup_by(|a, b| a.name == b.name && a.line == b.line);
    (out, names)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SwiftAccess {
    Open,
    Public,
    Package,
    Internal,
    Fileprivate,
    Private,
}

impl SwiftAccess {
    fn restrict(self, enclosing: Self) -> Self {
        if self.rank() <= enclosing.rank() {
            self
        } else {
            enclosing
        }
    }

    fn rank(self) -> u8 {
        match self {
            Self::Open => 5,
            Self::Public => 4,
            Self::Package => 3,
            Self::Internal => 2,
            Self::Fileprivate => 1,
            Self::Private => 0,
        }
    }

    /// Empty is internal: the snapshot field stays absent for the default.
    fn stored(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Public => "public",
            Self::Package => "package",
            Self::Internal => "",
            Self::Fileprivate => "fileprivate",
            Self::Private => "private",
        }
    }
}

fn is_swift_type_decl(keyword: &str) -> bool {
    matches!(
        keyword,
        "class" | "struct" | "enum" | "protocol" | "extension" | "actor"
    )
}

fn explicit_swift_access(prefix: &str) -> SwiftAccess {
    let mut access = SwiftAccess::Internal;
    for word in prefix.split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_') {
        access = match word {
            "private" => SwiftAccess::Private,
            "fileprivate" => SwiftAccess::Fileprivate,
            "public" => SwiftAccess::Public,
            "open" => SwiftAccess::Open,
            "package" => SwiftAccess::Package,
            "internal" => SwiftAccess::Internal,
            _ => access,
        };
    }
    access
}

#[derive(Clone, Copy)]
enum MaskFrame {
    Code,
    LineComment,
    Block {
        depth: u32,
    },
    String {
        hashes: u8,
        multiline: bool,
        /// `"""` is not a body until the newline after the opening delimiter.
        body: bool,
        at_bol: bool,
    },
    Interp {
        depth: u32,
    },
}

/// Spaces out `//`, nested `/* */`, and string literals, one output char per
/// input char, newlines kept. `\(` / `\#(` inside a string switches back to
/// code until the matching `)`. Brace counting and word scans then see only
/// code.
fn mask_swift_non_code(content: &str) -> String {
    let chars: Vec<char> = content.chars().collect();
    let mut out = String::with_capacity(content.len());
    let mut i = 0;
    let mut stack = vec![MaskFrame::Code];
    while i < chars.len() {
        let top = stack.last().copied().unwrap_or(MaskFrame::Code);
        i = match top {
            MaskFrame::Code | MaskFrame::Interp { .. } => {
                advance_mask_code(&chars, &mut out, &mut stack, i, top)
            }
            MaskFrame::LineComment => advance_mask_line_comment(&chars, &mut out, &mut stack, i),
            MaskFrame::Block { depth } => {
                advance_mask_block(&chars, &mut out, &mut stack, i, depth)
            }
            MaskFrame::String { .. } => advance_mask_string(&chars, &mut out, &mut stack, i, top),
        };
    }
    out
}

fn advance_mask_code(
    chars: &[char],
    out: &mut String,
    stack: &mut Vec<MaskFrame>,
    i: usize,
    top: MaskFrame,
) -> usize {
    if starts_with(chars, i, &['/', '/']) {
        push_spaces(out, 2);
        stack.push(MaskFrame::LineComment);
        return i + 2;
    }
    if starts_with(chars, i, &['/', '*']) {
        push_spaces(out, 2);
        stack.push(MaskFrame::Block { depth: 1 });
        return i + 2;
    }
    if let Some((frame, n)) = open_swift_string(chars, i) {
        push_spaces(out, n);
        stack.push(frame);
        return i + n;
    }
    if let MaskFrame::Interp { depth } = top
        && chars[i] == '('
    {
        out.push('(');
        replace_top(stack, MaskFrame::Interp { depth: depth + 1 });
        return i + 1;
    }
    if let MaskFrame::Interp { depth } = top
        && chars[i] == ')'
    {
        out.push(')');
        if depth <= 1 {
            stack.pop();
        } else {
            replace_top(stack, MaskFrame::Interp { depth: depth - 1 });
        }
        return i + 1;
    }
    out.push(chars[i]);
    i + 1
}

fn advance_mask_line_comment(
    chars: &[char],
    out: &mut String,
    stack: &mut Vec<MaskFrame>,
    i: usize,
) -> usize {
    let ch = chars[i];
    if ch == '\n' {
        stack.pop();
        out.push('\n');
    } else {
        out.push(if ch == '\r' { '\r' } else { ' ' });
    }
    i + 1
}

fn advance_mask_block(
    chars: &[char],
    out: &mut String,
    stack: &mut Vec<MaskFrame>,
    i: usize,
    depth: u32,
) -> usize {
    if starts_with(chars, i, &['/', '*']) {
        push_spaces(out, 2);
        replace_top(stack, MaskFrame::Block { depth: depth + 1 });
        return i + 2;
    }
    if starts_with(chars, i, &['*', '/']) {
        push_spaces(out, 2);
        if depth <= 1 {
            stack.pop();
        } else {
            replace_top(stack, MaskFrame::Block { depth: depth - 1 });
        }
        return i + 2;
    }
    let ch = chars[i];
    out.push(if ch == '\n' || ch == '\r' { ch } else { ' ' });
    i + 1
}

fn advance_mask_string(
    chars: &[char],
    out: &mut String,
    stack: &mut Vec<MaskFrame>,
    i: usize,
    frame: MaskFrame,
) -> usize {
    let MaskFrame::String {
        hashes,
        multiline,
        body,
        at_bol,
    } = frame
    else {
        return i + 1;
    };
    // An unclosed single-line string ends at the newline. Leave that newline
    // for the parent frame so the line break stays a line break.
    if !multiline && chars[i] == '\n' {
        stack.pop();
        return i;
    }
    if multiline && !body {
        return consume_multiline_opener(chars, out, stack, i, hashes);
    }
    if multiline && at_bol {
        return consume_multiline_bol(chars, out, stack, i, hashes, body);
    }
    if let Some(next) = consume_string_interpolation(chars, out, stack, i, hashes) {
        return next;
    }
    if let Some(next) = consume_string_escape(chars, out, stack, i, hashes, multiline, body) {
        return next;
    }
    if !multiline && let Some(n) = close_swift_string(chars, i, hashes, false) {
        push_spaces(out, n);
        stack.pop();
        return i + n;
    }
    blank_string_char(chars, out, stack, i, hashes, multiline, body);
    i + 1
}

fn consume_multiline_opener(
    chars: &[char],
    out: &mut String,
    stack: &mut [MaskFrame],
    i: usize,
    hashes: u8,
) -> usize {
    let ch = chars[i];
    out.push(if ch == '\n' || ch == '\r' { ch } else { ' ' });
    if ch == '\n' {
        replace_top(
            stack,
            MaskFrame::String {
                hashes,
                multiline: true,
                body: true,
                at_bol: true,
            },
        );
    }
    i + 1
}

fn consume_multiline_bol(
    chars: &[char],
    out: &mut String,
    stack: &mut Vec<MaskFrame>,
    i: usize,
    hashes: u8,
    body: bool,
) -> usize {
    let ch = chars[i];
    if ch == ' ' || ch == '\t' {
        out.push(' ');
        return i + 1;
    }
    if let Some(n) = close_swift_string(chars, i, hashes, true) {
        push_spaces(out, n);
        stack.pop();
        return i + n;
    }
    // Not a closer. Drop `at_bol` and read this same character as body text.
    replace_top(
        stack,
        MaskFrame::String {
            hashes,
            multiline: true,
            body,
            at_bol: false,
        },
    );
    i
}

fn consume_string_interpolation(
    chars: &[char],
    out: &mut String,
    stack: &mut Vec<MaskFrame>,
    i: usize,
    hashes: u8,
) -> Option<usize> {
    let n = open_interpolation(chars, i, hashes)?;
    push_spaces(out, n);
    stack.push(MaskFrame::Interp { depth: 1 });
    Some(i + n)
}

fn consume_string_escape(
    chars: &[char],
    out: &mut String,
    stack: &mut [MaskFrame],
    i: usize,
    hashes: u8,
    multiline: bool,
    body: bool,
) -> Option<usize> {
    if hashes != 0 || chars[i] != '\\' {
        return None;
    }
    out.push(' ');
    let mut next = i + 1;
    if next < chars.len() {
        let escaped = chars[next];
        out.push(if escaped == '\n' || escaped == '\r' {
            escaped
        } else {
            ' '
        });
        next += 1;
        if multiline && escaped == '\n' {
            replace_top(
                stack,
                MaskFrame::String {
                    hashes,
                    multiline,
                    body,
                    at_bol: true,
                },
            );
        }
    }
    Some(next)
}

fn blank_string_char(
    chars: &[char],
    out: &mut String,
    stack: &mut [MaskFrame],
    i: usize,
    hashes: u8,
    multiline: bool,
    body: bool,
) {
    let ch = chars[i];
    if ch == '\n' {
        out.push('\n');
        if multiline {
            replace_top(
                stack,
                MaskFrame::String {
                    hashes,
                    multiline,
                    body,
                    at_bol: true,
                },
            );
        }
    } else {
        out.push(if ch == '\r' { '\r' } else { ' ' });
    }
}

fn replace_top(stack: &mut [MaskFrame], frame: MaskFrame) {
    if let Some(top) = stack.last_mut() {
        *top = frame;
    }
}

fn push_spaces(out: &mut String, n: usize) {
    for _ in 0..n {
        out.push(' ');
    }
}

fn starts_with(chars: &[char], i: usize, needle: &[char]) -> bool {
    chars[i..].starts_with(needle)
}

fn open_swift_string(chars: &[char], i: usize) -> Option<(MaskFrame, usize)> {
    let mut hashes: u8 = 0;
    let mut j = i;
    while chars.get(j) == Some(&'#') {
        if hashes == 16 {
            return None;
        }
        hashes += 1;
        j += 1;
    }
    if chars.get(j) != Some(&'"') {
        return None;
    }
    let mut quotes = 0usize;
    while quotes < 3 && chars.get(j + quotes) == Some(&'"') {
        quotes += 1;
    }
    if quotes == 0 {
        return None;
    }
    let multiline = quotes == 3;
    let consumed = (j - i) + if multiline { 3 } else { 1 };
    Some((
        MaskFrame::String {
            hashes,
            multiline,
            body: !multiline,
            at_bol: false,
        },
        consumed,
    ))
}

fn close_swift_string(chars: &[char], i: usize, hashes: u8, multiline: bool) -> Option<usize> {
    let quotes = if multiline { 3 } else { 1 };
    for offset in 0..quotes {
        if chars.get(i + offset) != Some(&'"') {
            return None;
        }
    }
    let mut j = i + quotes;
    for _ in 0..hashes {
        if chars.get(j) != Some(&'#') {
            return None;
        }
        j += 1;
    }
    Some(j - i)
}

fn open_interpolation(chars: &[char], i: usize, hashes: u8) -> Option<usize> {
    if chars.get(i) != Some(&'\\') {
        return None;
    }
    let mut j = i + 1;
    for _ in 0..hashes {
        if chars.get(j) != Some(&'#') {
            return None;
        }
        j += 1;
    }
    if chars.get(j) != Some(&'(') {
        return None;
    }
    Some(j + 1 - i)
}

/// Replace the contents of `"..."` string-literal spans on a line with
/// spaces (keeping every byte offset intact), handling escaped quotes
/// (`\"`) so the scan doesn't end the span early. Only string bodies are
/// blanked, not the quotes themselves — irrelevant either way since RE_WORD
/// never matches `"`.
///
/// The file scan uses [`mask_swift_non_code`]. This helper stays for the
/// single-line cases the g8 tests assert directly.
#[cfg(test)]
fn blank_string_literals(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut in_str = false;
    let mut chars = line.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' if in_str => {
                // Escaped char inside a string: blank both the backslash and
                // the char it escapes so `\"` doesn't flip `in_str` early.
                out.push(' ');
                if let Some(next) = chars.next() {
                    out.push(if next == '\n' { '\n' } else { ' ' });
                }
            }
            '"' => {
                in_str = !in_str;
                out.push('"');
            }
            _ if in_str => out.push(if ch == '\n' { '\n' } else { ' ' }),
            _ => out.push(ch),
        }
    }
    out
}

fn strip_line_comment(line: &str) -> &str {
    let mut in_str = false;
    let bytes = line.as_bytes();
    let mut idx = 0;
    while idx + 1 < bytes.len() {
        let ch = bytes[idx] as char;
        match ch {
            '\\' => {
                idx += 2;
                continue;
            }
            '"' => in_str = !in_str,
            '/' if !in_str && bytes[idx + 1] == b'/' => {
                return &line[..idx];
            }
            _ => {}
        }
        idx += 1;
    }
    line
}

/// Type names a bare Swift identifier resolves to in the standard library,
/// Foundation, concurrency runtime, or SwiftUI — BEFORE any same-module type
/// of the same name. Repos routinely declare nested `enum Error`, `struct
/// State`, etc.; a bare cross-file usage of such a name can only mean the
/// stdlib/framework symbol (the nested one needs `Outer.Error` qualification),
/// so an `implicit_symbol` edge on these names is categorically noise.
/// Evidence: blinksh/blink — nested `enum Error` in `SSHDefaultAgent.swift`
/// turned 75 unrelated files into "importers" (private contributor feedback (not exported) 2026-07-25).
pub fn is_swift_shadowed_stdlib_name(word: &str) -> bool {
    matches!(
        word,
        // Core language / stdlib
        "Error"
            | "Result"
            | "Optional"
            | "Any"
            | "AnyObject"
            | "Void"
            | "Never"
            | "String"
            | "Substring"
            | "Character"
            | "Bool"
            | "Int"
            | "Int8"
            | "Int16"
            | "Int32"
            | "Int64"
            | "UInt"
            | "UInt8"
            | "UInt16"
            | "UInt32"
            | "UInt64"
            | "Float"
            | "Double"
            | "CGFloat"
            | "Array"
            | "Dictionary"
            | "Set"
            // Common conformance protocols
            | "Codable"
            | "Encodable"
            | "Decodable"
            | "Equatable"
            | "Hashable"
            | "Comparable"
            | "Identifiable"
            | "Sendable"
            | "CaseIterable"
            | "RawRepresentable"
            | "CustomStringConvertible"
            // Foundation
            | "Data"
            | "Date"
            | "Calendar"
            | "TimeZone"
            | "Locale"
            | "URL"
            | "URLRequest"
            | "UUID"
            | "Decimal"
            | "IndexPath"
            | "IndexSet"
            | "Notification"
            | "NotificationCenter"
            | "Bundle"
            | "FileManager"
            | "UserDefaults"
            | "JSONEncoder"
            | "JSONDecoder"
            | "Timer"
            | "Thread"
            | "DispatchQueue"
            | "OperationQueue"
            // Concurrency
            | "Task"
            | "MainActor"
            // SwiftUI ubiquitous surfaces
            | "State"
            | "Binding"
            | "Published"
            | "ObservedObject"
            | "ObservableObject"
            | "EnvironmentObject"
            | "Environment"
            | "View"
            | "Text"
            | "Image"
            | "Color"
            | "Font"
            | "Button"
            | "Label"
    )
}

fn is_swift_keyword(word: &str) -> bool {
    matches!(
        word,
        "import"
            | "struct"
            | "class"
            | "enum"
            | "protocol"
            | "extension"
            | "func"
            | "var"
            | "let"
            | "public"
            | "internal"
            | "private"
            | "fileprivate"
            | "open"
            | "final"
            | "override"
            | "static"
            | "mutating"
            | "nonmutating"
            | "lazy"
            | "weak"
            | "unowned"
            | "if"
            | "else"
            | "guard"
            | "switch"
            | "case"
            | "default"
            | "for"
            | "in"
            | "while"
            | "repeat"
            | "do"
            | "catch"
            | "throw"
            | "throws"
            | "rethrows"
            | "try"
            | "return"
            | "break"
            | "continue"
            | "fallthrough"
            | "defer"
            | "true"
            | "false"
            | "nil"
            | "self"
            | "super"
            | "init"
            | "deinit"
            | "subscript"
            | "typealias"
            | "associatedtype"
            | "String"
            | "Int"
            | "Bool"
            | "Double"
            | "Float"
            | "Optional"
            | "Array"
            | "Dictionary"
            | "Set"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uniffi_links_are_typed_and_exclude_generated_and_non_code_sites() {
        let rust = r#"
#[uniffi::export(name = "fetch_payload")]
pub fn load_item() {}
#[derive(Debug, uniffi::Object)]
pub struct Worker;
#[uniffi::export]
impl Worker {
    #[uniffi::constructor]
    pub fn new() -> Self { Self }
    #[uniffi::constructor]
    pub fn create() -> Self { Self }
    pub fn run_task(&self) {}
}
#[uniffi::export]
impl Other {
    pub fn run_task(&self) {}
}
#[uniffi::export]
pub fn glue_only() {}
#[derive(uniffi::Record)]
pub struct Payload;
#[derive(uniffi::Enum)]
pub enum State { Ready }
#[derive(uniffi::Error)]
pub enum CoreError { Boom }
#[uniffi::export(callback_interface)]
pub trait Listener {}
"#;
        let swift = r#"
func perform(_ payload: Payload, _ state: State, _ callback: Listener, _ error: CoreError) {
    fetchPayload()
    let worker = Worker()
    let spare = Worker.create()
    worker.runTask()
    // glueOnly()
    print("glueOnly()")
}
"#;
        let generated = "// autogenerated hand-written\nfunc bridge() { glueOnly() }";
        let sources = [
            ("core.rs", rust),
            ("Consumer.swift", swift),
            ("Bindings.swift", generated),
        ];
        let files = sources
            .iter()
            .map(|(path, _)| FileAnalysis::new((*path).into()))
            .collect::<Vec<_>>();
        let links = link_uniffi_exports(&files, &|path| {
            sources
                .iter()
                .find(|(file, _)| *file == path)
                .map(|(_, text)| (*text).into())
        });
        let lines: HashSet<_> = links
            .iter()
            .map(|l| (l.rust_symbol.as_str(), l.rust_line, l.swift_line))
            .collect();
        assert_eq!(
            lines,
            HashSet::from([
                ("load_item", 3, 3),
                // `Worker()` reaches the type and its default constructor
                // `fn new`; the named factory links only through the
                // generated static `Worker.create()` (claude 1c690726).
                ("Worker", 5, 4),
                ("new", 9, 4),
                ("Worker", 5, 5),
                ("create", 11, 5),
                ("run_task", 12, 6),
                ("Payload", 21, 2),
                ("State", 23, 2),
                ("CoreError", 25, 2),
                ("Listener", 27, 2),
            ])
        );
        assert!(links.iter().all(|l| l.swift_file == "Consumer.swift"));
    }

    #[test]
    fn ordinary_rust_does_not_read_swift_sources() {
        let files = ["core.rs", "App.swift"].map(|path| FileAnalysis::new(path.into()));
        assert!(
            link_uniffi_exports(&files, &|path| {
                assert_eq!(path, "core.rs");
                Some("pub fn hello() {}".into())
            })
            .is_empty()
        );
    }

    #[test]
    fn uniffi_bridge_is_flagged_generated_from_content() {
        let src = "// This file was autogenerated by some hand-written code.\n// Trust me, you don't want to mess with it!\nimport Foundation\n\npublic func lifted() {}\n";
        let analysis = analyze_swift_file(src, "macos/App/Bridge/app_ffi.swift".to_string());
        assert!(
            analysis.is_generated,
            "autogenerated UniFFI header must mark the file generated"
        );
        let hand = analyze_swift_file(
            "import Foundation\npublic func real() {}\n",
            "macos/App/Real.swift".to_string(),
        );
        assert!(!hand.is_generated, "hand-written Swift stays product code");
    }

    #[test]
    fn g8_string_literal_words_are_not_symbol_usages() {
        let src = r#"
struct Sidebar {
    func title() -> String {
        return "Split View"
    }
}
"#;
        let analysis = analyze_swift_file(src, "Sidebar.swift".to_string());
        assert!(
            !analysis.symbol_usages.iter().any(|u| u.name == "Split"),
            "words inside a string literal must not become symbol usages: {:?}",
            analysis.symbol_usages
        );
        assert!(
            !analysis.symbol_usages.iter().any(|u| u.name == "View"),
            "words inside a string literal must not become symbol usages: {:?}",
            analysis.symbol_usages
        );
    }

    #[test]
    fn g8_string_with_escaped_quote_still_blanks_fully() {
        // An escaped quote inside the literal must not end the blanked span
        // early and let the trailing word ("Editor") leak through as a
        // usage.
        let src = r#"let s = "quote \" then Editor""#;
        let blanked = blank_string_literals(src);
        assert!(
            !blanked.contains("Editor"),
            "escaped-quote string body must stay fully blanked: {blanked:?}"
        );
    }

    #[test]
    fn g8_code_outside_strings_still_scans_normally() {
        let src = r#"
struct Sidebar {
    func run() {
        HelperType.shared.doThing()
    }
}
"#;
        let analysis = analyze_swift_file(src, "Sidebar.swift".to_string());
        assert!(
            analysis
                .symbol_usages
                .iter()
                .any(|u| u.name == "HelperType"),
            "real code identifiers outside strings must still be scanned: {:?}",
            analysis.symbol_usages
        );
    }

    #[test]
    fn parses_swift_decls() {
        let src = r#"
import Foundation

public final class WorkspaceCacheStore {
    let id: String
    private var data: [String: Any]
    
    init() {}
}

struct DocumentRecord {}
protocol Searchable {}
extension WorkspaceCacheStore: Searchable {}
"#;
        let analysis = analyze_swift_file(src, "main.swift".to_string());

        let classes: Vec<_> = analysis
            .exports
            .iter()
            .filter(|e| e.kind == "class")
            .map(|e| e.name.clone())
            .collect();
        assert!(classes.contains(&"WorkspaceCacheStore".to_string()));

        let structs: Vec<_> = analysis
            .exports
            .iter()
            .filter(|e| e.kind == "struct")
            .map(|e| e.name.clone())
            .collect();
        assert!(structs.contains(&"DocumentRecord".to_string()));

        let extensions: Vec<_> = analysis
            .exports
            .iter()
            .filter(|e| e.kind == "extension")
            .map(|e| e.name.clone())
            .collect();
        assert!(extensions.contains(&"WorkspaceCacheStore".to_string()));
    }

    #[test]
    fn marks_nsapplicationmain_file_as_entry_point() {
        // private contributor feedback (not exported) (2026-06-16): main.swift drives the app via
        // NSApplicationMain; it is a runtime entry point, not dead.
        let src = "import AppKit\n\nlet delegate = AppDelegate()\nNSApplication.shared.delegate = delegate\n_ = NSApplicationMain(CommandLine.argc, CommandLine.unsafeArgv)\n";
        let analysis = analyze_swift_file(src, "main.swift".to_string());
        assert!(
            !analysis.entry_points.is_empty(),
            "a file calling NSApplicationMain must be a runtime entry point"
        );
    }

    #[test]
    fn marks_main_attribute_file_as_entry_point() {
        let src = "import SwiftUI\n\n@main\nstruct MyApp: App {\n    var body: some Scene { WindowGroup {} }\n}\n";
        let analysis = analyze_swift_file(src, "MyApp.swift".to_string());
        assert!(
            !analysis.entry_points.is_empty(),
            "a @main type must mark its file as an entry point"
        );
    }

    #[test]
    fn credits_appkit_lifecycle_and_override_methods_as_used() {
        // private contributor feedback (not exported) (2026-06-16): NSApplicationDelegate protocol methods
        // and `override`/`@objc` self-dispatched helpers are framework-invoked,
        // never "called by identifier" — they were FALSE HIGH-confidence dead.
        // Crediting them as local_uses removes the FP (can only ADD a use,
        // never mask genuine dead code).
        let src = "import AppKit\n\n@MainActor\nclass AppDelegate: NSObject, NSApplicationDelegate {\n    func applicationDidFinishLaunching(_ notification: Notification) {}\n    func applicationSupportsSecureRestorableState(_ app: NSApplication) -> Bool { true }\n    override func observeValue(forKeyPath keyPath: String?) {}\n    @objc func handleClick() {}\n    private func internalHelper() {}\n}\n";
        let analysis = analyze_swift_file(src, "AppDelegate.swift".to_string());

        for invoked in [
            "applicationDidFinishLaunching",
            "applicationSupportsSecureRestorableState",
            "observeValue",
            "handleClick",
        ] {
            assert!(
                analysis.local_uses.iter().any(|u| u == invoked),
                "framework-dispatched method `{invoked}` must be credited as used"
            );
        }
        // A plain private helper with no dispatch signal is NOT auto-credited
        // (so genuine dead code is still detectable).
        assert!(
            !analysis.local_uses.iter().any(|u| u == "internalHelper"),
            "plain private helper must not be force-credited"
        );
    }

    #[test]
    fn credits_uniffi_generated_glue_via_header() {
        // private contributor feedback (not exported) (2026-06-26): UniFFI-generated bridge glue is reached
        // only across the FFI boundary (C/Rust), has 0 in-Swift references, and
        // was flagged HIGH-confidence dead. The autogenerated header marks the
        // whole file as generated → every export is credited as used.
        let src = "// This file was autogenerated by some hand-written code.\n// Trust me, you don't want to mess with it!\nimport Foundation\n\npublic func uniffiTraitInterfaceCallWithError() {}\npublic let UNIFFI_CALLBACK_SUCCESS = 0\npublic struct FfiConverterTypeFoo {}\n";
        let analysis = analyze_swift_file(src, "vibecrafted_shell_ffi.swift".to_string());
        for credited in [
            "uniffiTraitInterfaceCallWithError",
            "UNIFFI_CALLBACK_SUCCESS",
            "FfiConverterTypeFoo",
        ] {
            assert!(
                analysis.local_uses.iter().any(|u| u == credited),
                "UniFFI generated symbol `{credited}` must be credited as used"
            );
        }
    }

    #[test]
    fn credits_uniffi_generated_glue_via_ffi_converter_density() {
        // Header stripped, but FfiConverter density alone is a precise UniFFI
        // signature (hand-written code virtually never reaches the threshold).
        let src = "import Foundation\n\npublic struct FfiConverterUInt8 {}\npublic struct FfiConverterString {}\npublic struct FfiConverterData {}\npublic struct FfiConverterBool {}\npublic func lift() {}\n";
        let analysis = analyze_swift_file(src, "bindings.swift".to_string());
        assert!(
            analysis.local_uses.iter().any(|u| u == "lift"),
            "a high-FfiConverter-density file must credit its exports as used"
        );
    }

    #[test]
    fn does_not_credit_hand_written_ffi_named_file() {
        // A hand-written file that merely sits at *_ffi.swift, with no UniFFI
        // header and no FfiConverter density, must NOT be fenced — genuine dead
        // code stays detectable (no overreaching generated-file detection).
        let src = "import Foundation\n\npublic func myHandWrittenHelper() {}\npublic struct FfiBridge {}\n";
        let analysis = analyze_swift_file(src, "custom_ffi.swift".to_string());
        assert!(
            !analysis
                .local_uses
                .iter()
                .any(|u| u == "myHandWrittenHelper"),
            "hand-written *_ffi.swift must not be force-credited as generated"
        );
    }

    #[test]
    fn credits_preview_provider_type_and_previews_requirement() {
        // LCT-G01 family (W9-A): Xcode enumerates PreviewProvider
        // conformances; neither the type nor its `previews` requirement is
        // ever referenced by identifier, yet both are live.
        let src = "import SwiftUI\n\nstruct ContentView_Previews: PreviewProvider {\n    static var previews: some View {\n        ContentView()\n    }\n}\n";
        let analysis = analyze_swift_file(src, "Previews.swift".to_string());
        for credited in ["ContentView_Previews", "previews"] {
            assert!(
                analysis.local_uses.iter().any(|u| u == credited),
                "preview surface `{credited}` must be credited as framework-reached"
            );
        }
    }

    #[test]
    fn credits_body_requirement_on_swiftui_conformance() {
        // `var body` on a View/App/Scene conformer is invoked only through
        // SwiftUI dispatch — never by identifier.
        let src = "import SwiftUI\n\nstruct ContentView: View {\n    var body: some View {\n        Text(\"hello\")\n    }\n}\n";
        let analysis = analyze_swift_file(src, "ContentView.swift".to_string());
        assert!(
            analysis.local_uses.iter().any(|u| u == "body"),
            "protocol-requirement `body` must be credited as framework-dispatched"
        );
        // The conforming type itself is NOT auto-credited: a genuinely
        // unreferenced View must stay a dead candidate.
        assert!(
            !analysis.local_uses.iter().any(|u| u == "ContentView"),
            "a View conformer must not be force-credited by conformance alone"
        );
    }

    #[test]
    fn does_not_credit_body_without_framework_conformance() {
        // A plain type with a `body` property has no SwiftUI dispatch —
        // genuine dead code stays detectable.
        let src = "import Foundation\n\nstruct Message {\n    var body: String\n}\n";
        let analysis = analyze_swift_file(src, "Message.swift".to_string());
        assert!(
            !analysis.local_uses.iter().any(|u| u == "body"),
            "`body` outside a framework conformance must not be credited"
        );
    }

    #[test]
    fn credits_xctest_subclass_and_runner_dispatched_methods() {
        // The XCTest runner discovers XCTestCase subclasses and invokes
        // test*/lifecycle methods reflectively.
        let src = "import XCTest\n\nfinal class FixtureTests: XCTestCase {\n    override func setUpWithError() throws {}\n    func testDormantFeature() {}\n    func helperNotATest() -> Int { 7 }\n}\n";
        let analysis = analyze_swift_file(src, "FixtureTests.swift".to_string());
        for credited in ["FixtureTests", "testDormantFeature", "setUpWithError"] {
            assert!(
                analysis.local_uses.iter().any(|u| u == credited),
                "XCTest surface `{credited}` must be credited as runner-reached"
            );
        }
        assert!(
            !analysis.local_uses.iter().any(|u| u == "helperNotATest"),
            "a non-test helper in a test class must not be force-credited"
        );
    }

    #[test]
    fn credits_body_via_extension_conformance() {
        // Conformance declared through an extension still makes `body` a
        // framework-dispatched requirement in this file.
        let src = "import SwiftUI\n\nstruct Panel {\n    var body: some View {\n        Text(\"panel\")\n    }\n}\n\nextension Panel: View {}\n";
        let analysis = analyze_swift_file(src, "Panel.swift".to_string());
        assert!(
            analysis.local_uses.iter().any(|u| u == "body"),
            "`body` must be credited when conformance arrives via extension"
        );
    }

    #[test]
    fn credits_appkit_toolbar_and_table_delegate_requirements() {
        // W9-B / private contributor feedback (not exported) (2026-07-23): NSToolbarDelegate /
        // NSTableViewDataSource requirements are AppKit-dispatched with zero
        // identifier references. Without protocol-gated credit they land as
        // dead-HIGH (vibecrafted MainWindowController).
        let src = r#"
import AppKit

final class MainWindowController: NSWindowController, NSToolbarDelegate, NSTableViewDataSource, NSTableViewDelegate {
    func toolbarDefaultItemIdentifiers(_ toolbar: NSToolbar) -> [NSToolbarItem.Identifier] { [] }
    func toolbarAllowedItemIdentifiers(_ toolbar: NSToolbar) -> [NSToolbarItem.Identifier] { [] }
    func numberOfRows(in tableView: NSTableView) -> Int { 0 }
    func tableViewSelectionDidChange(_ notification: Notification) {}
    private func layoutHelper() {}
}
"#;
        let analysis = analyze_swift_file(src, "MainWindowController.swift".to_string());
        for credited in [
            "toolbarDefaultItemIdentifiers",
            "toolbarAllowedItemIdentifiers",
            "numberOfRows",
            "tableViewSelectionDidChange",
        ] {
            assert!(
                analysis.local_uses.iter().any(|u| u == credited),
                "AppKit delegate requirement `{credited}` must be credited as framework-dispatched"
            );
        }
        assert!(
            !analysis.local_uses.iter().any(|u| u == "layoutHelper"),
            "a plain helper on a delegate type must not be force-credited"
        );
        // Conformance alone must not credit the type (same rule as View).
        assert!(
            !analysis
                .local_uses
                .iter()
                .any(|u| u == "MainWindowController"),
            "a delegate conformer must not be force-credited by conformance alone"
        );
    }

    #[test]
    fn credits_delegate_requirements_via_extension_conformance() {
        let src = r#"
import AppKit

final class PaletteController: NSObject {
    func toolbarDefaultItemIdentifiers(_ toolbar: NSToolbar) -> [NSToolbarItem.Identifier] { [] }
    func orphanCallback() {}
}

extension PaletteController: NSToolbarDelegate {}
"#;
        let analysis = analyze_swift_file(src, "PaletteController.swift".to_string());
        assert!(
            analysis
                .local_uses
                .iter()
                .any(|u| u == "toolbarDefaultItemIdentifiers"),
            "delegate requirement must be credited when conformance arrives via extension"
        );
        assert!(
            !analysis.local_uses.iter().any(|u| u == "orphanCallback"),
            "non-requirement methods must stay uncredited without other signals"
        );
    }

    #[test]
    fn does_not_credit_delegate_method_names_without_protocol() {
        // Same method names outside a curated protocol conformance are not
        // framework-dispatched and must stay dead candidates.
        let src = r#"
import Foundation

struct ToolbarCatalog {
    func toolbarDefaultItemIdentifiers() -> [String] { [] }
    func numberOfRows() -> Int { 0 }
}
"#;
        let analysis = analyze_swift_file(src, "ToolbarCatalog.swift".to_string());
        for name in ["toolbarDefaultItemIdentifiers", "numberOfRows"] {
            assert!(
                !analysis.local_uses.iter().any(|u| u == name),
                "`{name}` without AppKit delegate conformance must not be credited"
            );
        }
    }

    #[test]
    fn credits_delegate_requirements_across_multiline_conformance() {
        // Real AppKit controllers often wrap long conformance lists. The
        // trailing protocols (NSTableViewDelegate here) must still gate credit.
        let src = r#"
import AppKit

final class MainWindowController: NSWindowController,
    NSToolbarDelegate,
    NSTableViewDataSource,
    NSTableViewDelegate
{
    func toolbarDefaultItemIdentifiers(_ toolbar: NSToolbar) -> [NSToolbarItem.Identifier] { [] }
    func numberOfRows(in tableView: NSTableView) -> Int { 0 }
    func tableViewSelectionDidChange(_ notification: Notification) {}
    private func layoutHelper() {}
}
"#;
        let analysis = analyze_swift_file(src, "MainWindowController.swift".to_string());
        for credited in [
            "toolbarDefaultItemIdentifiers",
            "numberOfRows",
            "tableViewSelectionDidChange",
        ] {
            assert!(
                analysis.local_uses.iter().any(|u| u == credited),
                "multi-line conformance must still credit `{credited}`"
            );
        }
        assert!(
            !analysis.local_uses.iter().any(|u| u == "layoutHelper"),
            "helpers must stay uncredited under multi-line conformance"
        );
    }

    #[test]
    fn parses_swift_imports() {
        let src = r#"
import Foundation
@testable import MyApp
import struct Module.MyStruct
"#;
        let analysis = analyze_swift_file(src, "main.swift".to_string());
        let imports: Vec<_> = analysis.imports.iter().map(|i| i.source.clone()).collect();
        assert!(imports.contains(&"Foundation".to_string()));
        assert!(imports.contains(&"MyApp".to_string()));
        assert!(imports.contains(&"Module.MyStruct".to_string()));
    }

    #[test]
    fn coding_keys_require_a_coding_owner_and_key_conformance() {
        for (src, live) in [
            (
                "struct Payload: Codable {\n enum CodingKeys: String, CodingKey { case value }\n}",
                true,
            ),
            (
                "struct Payload: Codable {\n enum CodingKeys: String { case value }\n}",
                false,
            ),
            (
                "struct Payload {\n enum CodingKeys: String, CodingKey { case value }\n}",
                false,
            ),
            ("enum CodingKeys { case unused }", false),
        ] {
            let file = analyze_swift_file(src, "Payload.swift".into());
            let dead = crate::analyzer::dead_parrots::find_dead_exports(
                &[file],
                false,
                None,
                Default::default(),
            );
            assert_eq!(
                dead.iter().any(|d| d.symbol == "CodingKeys"),
                !live,
                "{src}"
            );
        }
    }

    #[test]
    fn separate_extension_credits_only_members_of_the_conforming_owner() {
        let files = [
            ("Protocol", "protocol Filter {\n func accept()\n func skip()\n}"),
            ("Impl", "struct MyFilter {\n func accept() {}\n func unused() {}\n}\nstruct Other {\n func skip() {}\n}"),
            ("Extension", "extension MyFilter: Filter {}"),
        ].map(|(file, src)| super::super::c_family_syntax::analyze_c_family_file(
            src, format!("Sources/App/{file}.swift"), "swift"));
        let credits = protocol_witness_credits(&files);
        assert!(credits["Sources/App/Impl.swift"].contains("accept"));
        assert!(!credits["Sources/App/Impl.swift"].contains("skip"));
        assert!(!credits["Sources/App/Impl.swift"].contains("unused"));
    }

    #[test]
    fn protocol_witness_credits_survive_fragment_move_and_sqlite_load() {
        let (_cache_dir, _cache_guard) = crate::snapshot::test_env::isolated_cache();
        let root = tempfile::TempDir::new().expect("Swift witness fixture");
        let files = [
            ("Protocol", "protocol Filter {\n func accept()\n func skip()\n}"),
            ("Impl", "struct MyFilter {\n func accept() {}\n func unused() {}\n}\nstruct Other {\n func skip() {}\n}"),
            ("Extension", "extension MyFilter: Filter {}"),
        ].map(|(name, source)| super::super::c_family_syntax::analyze_c_family_file(
            source, format!("Sources/App/{name}.swift"), "swift"));
        let expected = protocol_witness_credits(&files);
        assert!(expected["Sources/App/Impl.swift"].contains("accept"));
        assert!(!expected["Sources/App/Impl.swift"].contains("skip"));
        let mut snapshot = crate::Snapshot::new(vec![root.path().display().to_string()]);
        snapshot.files = files.into();
        snapshot.normalize_symbol_fragments();
        assert!(
            snapshot
                .files
                .iter()
                .all(|file| file.symbol_fragment.is_none())
        );
        assert_eq!(expected, protocol_witness_credits(&snapshot.files));
        snapshot.save(root.path()).expect("Swift witness fixture");
        let loaded = crate::Snapshot::load(root.path()).expect("Swift witness fixture");
        assert!(
            loaded
                .files
                .iter()
                .all(|file| file.symbol_fragment.is_none())
        );
        assert_eq!(expected, protocol_witness_credits(&loaded.files));
        assert_eq!(snapshot.symbol_graph, loaded.symbol_graph);
    }

    #[test]
    fn manifest_and_external_witness_controls() {
        let files = [
            analyze_swift_file("let unusedManifestValue = 3", "nested/Package.swift".into()),
            analyze_swift_file(
                "let unusedSourceValue = 3",
                "Sources/PackageHelpers.swift".into(),
            ),
            analyze_swift_file(
                "import MySDK\nextension Controller: MySDK.RemoteListener {\n func didReceiveUpdate() {}\n private func forgotten() {}\n}\nfunc freeHelper() {}",
                "Controller.swift".into(),
            ),
        ];
        let dead = crate::analyzer::dead_parrots::find_dead_exports(
            &files,
            false,
            None,
            Default::default(),
        );
        assert!(!dead.iter().any(|d| d.symbol == "unusedManifestValue"));
        assert!(
            dead.iter()
                .any(|d| d.symbol == "didReceiveUpdate" && d.confidence == "low")
        );
        for name in ["forgotten", "freeHelper", "unusedSourceValue"] {
            assert!(
                dead.iter()
                    .any(|d| d.symbol == name && d.confidence == "high"),
                "{name}"
            );
        }
    }

    #[test]
    fn w3_05_swift_protocol_witness_not_dead() {
        // Custom protocol is not on the curated AppKit/SwiftUI lists.
        // Witness lives in a different file so same-file identifier
        // coincidence (parse_local_uses seeing the impl as a "use" of the
        // requirement name) cannot mask a missing conformance credit.
        let proto = analyze_swift_file(
            r#"
protocol PayloadMatching {
    func matchesPayload(_ raw: String) -> Bool
    var glyph: String { get }
}
"#,
            "Sources/App/PayloadMatching.swift".to_string(),
        );
        let impls = analyze_swift_file(
            r#"
struct CarrierGuard: PayloadMatching {
    func matchesPayload(_ raw: String) -> Bool { true }
    var glyph: String { "x" }
    func unusedHelper() {}
}
"#,
            "Sources/App/CarrierGuard.swift".to_string(),
        );
        let ext = analyze_swift_file(
            r#"
struct PanelWitness {
    func unusedPanel() {}
}
extension PanelWitness: PayloadMatching {
    func matchesPayload(_ raw: String) -> Bool { true }
    var glyph: String { "y" }
}
"#,
            "Sources/App/PanelWitness.swift".to_string(),
        );

        let files = [proto, impls, ext];
        let credits = protocol_witness_credits(&files);
        let credited = credits
            .get("Sources/App/CarrierGuard.swift")
            .expect("conformance file must receive discovered-requirement credits");
        assert!(
            credited.contains("matchesPayload"),
            "custom protocol func requirement must be credited from the snapshot declaration"
        );
        assert!(
            credited.contains("glyph"),
            "custom protocol property requirement must be credited from the snapshot declaration"
        );
        assert!(
            !credited.contains("unusedHelper"),
            "non-requirement helpers must not ride the witness credit"
        );
        let ext_credited = credits
            .get("Sources/App/PanelWitness.swift")
            .expect("extension conformance file must receive discovered-requirement credits");
        assert!(
            ext_credited.contains("matchesPayload"),
            "extension X: P must credit P's func requirement"
        );
        assert!(
            ext_credited.contains("glyph"),
            "extension X: P must credit P's property requirement"
        );
        assert!(
            !ext_credited.contains("unusedPanel"),
            "non-requirement helpers on the type must not ride extension witness credit"
        );

        let dead = crate::analyzer::dead_parrots::find_dead_exports(
            &files,
            false,
            None,
            crate::analyzer::dead_parrots::DeadFilterConfig::default(),
        );
        let dead_of = |file: &str, symbol: &str| {
            dead.iter()
                .any(|d| d.file.contains(file) && d.symbol == symbol)
        };
        assert!(
            !dead_of("CarrierGuard.swift", "matchesPayload"),
            "custom protocol witness matchesPayload must not be dead; got {dead:?}"
        );
        assert!(
            !dead_of("CarrierGuard.swift", "glyph"),
            "custom protocol requirement property glyph must not be dead; got {dead:?}"
        );
        assert!(
            !dead_of("PayloadMatching.swift", "matchesPayload"),
            "protocol requirement matchesPayload is live API once a snapshot type conforms; got {dead:?}"
        );
        assert!(
            dead_of("CarrierGuard.swift", "unusedHelper"),
            "non-requirement helper must stay a dead candidate; got {dead:?}"
        );
        assert!(
            !dead_of("PanelWitness.swift", "matchesPayload"),
            "extension-conformance witness matchesPayload must not be dead; got {dead:?}"
        );
        assert!(
            !dead_of("PanelWitness.swift", "glyph"),
            "extension-conformance requirement property glyph must not be dead; got {dead:?}"
        );
        assert!(
            dead_of("PanelWitness.swift", "unusedPanel"),
            "non-requirement helper on extension-conforming type must stay dead; got {dead:?}"
        );
    }

    #[test]
    fn w3_05_swift_same_module_call_not_dead() {
        let callee = analyze_swift_file(
            "func runtimePackMatchesCarrier(_ pack: String) -> Bool { true }\nfunc unusedScratch() {}\n",
            "Sources/App/RuntimePackMenuPolicy.swift".to_string(),
        );
        let caller = analyze_swift_file(
            "func bootPolicy() {\n    _ = runtimePackMatchesCarrier(\"x\")\n}\n",
            "Sources/App/ProductUpdatePolicy.swift".to_string(),
        );
        let dead = crate::analyzer::dead_parrots::find_dead_exports(
            &[callee, caller],
            false,
            None,
            crate::analyzer::dead_parrots::DeadFilterConfig::default(),
        );
        let names: Vec<&str> = dead.iter().map(|d| d.symbol.as_str()).collect();
        assert!(
            !names.contains(&"runtimePackMatchesCarrier"),
            "same-module Swift call must not be dead; got {names:?}"
        );
        assert!(
            names.contains(&"unusedScratch"),
            "unreferenced sibling must stay dead; got {names:?}"
        );
    }

    #[test]
    fn parse_exports_ignores_locals_inside_function_computed_property_and_closures() {
        let src = r#"
public struct OuterView {
    public let title: String
    private var secretFlag: Bool = false

    struct NestedBadge {
        let count: Int
    }

    var body: String {
        let localBodyText = "hi"
        return localBodyText
    }

    func makeNSView() -> Int {
        let view = 1
        var inside = true
        func innerHelper() -> Int { 2 }
        struct LocalOnly {}
        let closure = {
            let capturedLocal = 3
            return capturedLocal
        }
        return view + innerHelper() + closure()
    }
}
"#;
        let analysis = analyze_swift_file(src, "Sources/OuterView.swift".to_string());
        let exported: Vec<(&str, &str, &str)> = analysis
            .exports
            .iter()
            .map(|e| (e.name.as_str(), e.kind.as_str(), e.access.as_str()))
            .collect();

        assert!(exported.contains(&("OuterView", "struct", "public")));
        assert!(exported.contains(&("title", "let", "public")));
        assert!(exported.contains(&("secretFlag", "var", "private")));
        assert!(exported.contains(&("NestedBadge", "struct", "")));
        assert!(exported.contains(&("count", "let", "")));
        assert!(exported.contains(&("body", "var", "")));
        assert!(exported.contains(&("makeNSView", "func", "")));

        for local in [
            "localBodyText",
            "view",
            "inside",
            "innerHelper",
            "LocalOnly",
            "closure",
            "capturedLocal",
        ] {
            assert!(
                analysis.exports.iter().all(|e| e.name != local),
                "local declaration `{local}` must not be exported: {exported:?}"
            );
        }
    }
}
