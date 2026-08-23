//! Lightweight Swift (.swift) analyzer.
//!
//! Regex-based parser that extracts public declarations (`class`, `struct`, `enum`, `protocol`, `func`, `var`, `let`, `extension`),
//! `@import` / `import` statements, and symbol usages.

use once_cell::sync::Lazy;
use regex::Regex;

use crate::types::{
    ExportSymbol, FileAnalysis, ImportEntry, ImportKind, ImportResolutionKind, SymbolUsage,
};

// Public declarations:   public final class NAME / struct NAME / func NAME / protocol NAME / extension NAME
static RE_SWIFT_DECL: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"^\s*(?:@objc\s*(?:\([^)]+\)\s*)?)?(?:(?:public|internal|private|fileprivate|open|final|override|static|class|mutating|nonmutating|lazy|weak|unowned)\s+)*(class|struct|enum|protocol|extension|func|var|let)\s+([A-Za-z_][A-Za-z0-9_]*)",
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
    analysis.exports = parse_exports(content);
    analysis.symbol_usages = parse_symbol_usages(content, &analysis.exports);
    analysis.local_uses = parse_local_uses(content, &analysis.exports);
    apply_runtime_dispatch_signals(content, &mut analysis);
    apply_framework_conformance_credits(content, &mut analysis);
    credit_uniffi_generated_glue(content, &mut analysis);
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
/// The detector previously credited SwiftUI `body` and `previews`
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
fn iter_swift_conformance_clauses(content: &str) -> Vec<(String, String)> {
    let lines: Vec<&str> = content.lines().collect();
    let mut out: Vec<(String, String)> = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = strip_line_comment(lines[i]);
        let Some(caps) = RE_SWIFT_CONFORMANCE.captures(line) else {
            i += 1;
            continue;
        };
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

        out.push((type_name, clause));
    }
    out
}

/// Credit framework-reached declarations the identifier scan cannot see
/// in the following cases:
/// - a type conforming to [`SWIFT_ENUMERATED_CONFORMANCES`] plus its
///   requirement members (`previews`, `test*`/lifecycle methods),
/// - `var body` when the file declares a conformance to a
///   [`SWIFT_BODY_REQUIREMENT_PROTOCOLS`] protocol (directly or via
///   `extension`),
/// - `func` members matching curated requirements of AppKit/UIKit
///   delegate/datasource protocols present in the same file
///   ([`SWIFT_PROTOCOL_DISPATCH_REQUIREMENTS`]).
///
/// Gating is file-level, matching the analyzer's line-oriented shape: a
/// `body`/`previews`/delegate-requirement declaration is only credited when
/// the same file carries the triggering conformance, so unrelated symbols of
/// the same name in plain files stay detectable. Multi-line inheritance
/// clauses are folded so real AppKit controller headers are
/// not half-blind. Crediting can only REMOVE a dead flag, never add one.
fn apply_framework_conformance_credits(content: &str, analysis: &mut FileAnalysis) {
    use std::collections::HashSet;

    let mut credited: Vec<String> = Vec::new();
    let mut has_body_protocol = false;
    let mut has_preview = false;
    let mut has_xctest = false;
    let mut protocol_dispatch_methods: HashSet<&'static str> = HashSet::new();

    for (type_name, clause) in iter_swift_conformance_clauses(content) {
        for piece in clause.split(',') {
            // `View where T: Equatable` → `View`; `SwiftUI.App` → `App`.
            let Some(head) = piece.split_whitespace().next() else {
                continue;
            };
            let proto = head.split('<').next().unwrap_or(head);
            let proto = proto.rsplit('.').next().unwrap_or(proto);
            if SWIFT_ENUMERATED_CONFORMANCES.contains(&proto) {
                if proto == "PreviewProvider" {
                    has_preview = true;
                }
                if proto == "XCTestCase" {
                    has_xctest = true;
                }
                if !type_name.is_empty() {
                    credited.push(type_name.clone());
                }
            }
            if SWIFT_BODY_REQUIREMENT_PROTOCOLS.contains(&proto) {
                has_body_protocol = true;
            }
            if let Some(methods) = protocol_dispatch_requirement_methods(proto) {
                protocol_dispatch_methods.extend(methods.iter().copied());
            }
        }
    }

    if !(has_body_protocol || has_preview || has_xctest || !protocol_dispatch_methods.is_empty()) {
        return;
    }

    for exp in &analysis.exports {
        let name = exp.name.as_str();
        let dispatched = match exp.kind.as_str() {
            "var" | "let" => {
                (has_body_protocol && name == "body") || (has_preview && name == "previews")
            }
            "func" => {
                (has_xctest && is_xctest_dispatch_method(name))
                    || protocol_dispatch_methods.contains(name)
            }
            _ => false,
        };
        if dispatched {
            credited.push(name.to_string());
        }
    }

    for name in credited {
        if !analysis.local_uses.iter().any(|u| u == &name) {
            analysis.local_uses.push(name);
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
/// loctree-fail.md (2026-06-26): `loct dead --full` flagged ~50 symbols in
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
/// (loctree-fail.md, 2026-06-16). Curated, not exhaustive — `override` and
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
    // NSObject KVO / NSWindowDelegate (common)
    "observeValue",
    "windowWillClose",
    "windowDidResize",
    "windowShouldClose",
];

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

fn parse_exports(content: &str) -> Vec<ExportSymbol> {
    let mut out: Vec<ExportSymbol> = Vec::new();
    for (idx, line) in content.lines().enumerate() {
        let effective = strip_line_comment(line);
        if let Some(caps) = RE_SWIFT_DECL.captures(effective) {
            let keyword = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            let name = caps.get(2).map(|m| m.as_str()).unwrap_or("").to_string();
            if name.is_empty() {
                continue;
            }
            if !out.iter().any(|e| e.name == name && e.kind == keyword) {
                out.push(ExportSymbol::new(name, keyword, "named", Some(idx + 1)));
            }
        }
    }
    out
}

fn parse_symbol_usages(content: &str, exports: &[ExportSymbol]) -> Vec<SymbolUsage> {
    let mut out: Vec<SymbolUsage> = Vec::new();
    let export_names: std::collections::HashSet<&str> =
        exports.iter().map(|e| e.name.as_str()).collect();

    for (idx, line) in content.lines().enumerate() {
        let effective = strip_line_comment(line);
        if effective.trim().is_empty() {
            continue;
        }
        for caps in RE_WORD.captures_iter(effective) {
            if let Some(m) = caps.get(1) {
                let word = m.as_str();
                // Avoid self-references (exports) or basic keywords
                if word.is_empty() || is_swift_keyword(word) || export_names.contains(word) {
                    continue;
                }
                // Cap to a reasonable number to avoid noise
                if out.len() >= 1500 {
                    return out;
                }
                out.push(SymbolUsage {
                    name: word.to_string(),
                    line: idx + 1,
                    context: effective.trim().to_string(),
                });
            }
        }
    }
    // Deduplicate symbol usages
    out.sort_by(|a, b| a.name.cmp(&b.name).then(a.line.cmp(&b.line)));
    out.dedup_by(|a, b| a.name == b.name && a.line == b.line);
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
/// turned 75 unrelated files into "importers" (loctree-fail.md 2026-07-25).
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
        // loctree-fail.md (2026-06-16): main.swift drives the app via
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
        // loctree-fail.md (2026-06-16): NSApplicationDelegate protocol methods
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
        // loctree-fail.md (2026-06-26): UniFFI-generated bridge glue is reached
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
        // Protocol witness: Xcode enumerates PreviewProvider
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
        // NSToolbarDelegate and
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
}
