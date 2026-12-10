//! Source-level AppKit cursor authority for the opt-in find preset.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::Serialize;
use tree_sitter::{Node, Parser};

use crate::analyzer::occurrences::{ScopeClassification, scope_classification};
use crate::semantic::io::read_validated_semantic_input_from_root;
use crate::snapshot::Snapshot;

const FRAMEWORK_BASES: &[&str] = &[
    "NSHostingView",
    "NSHostingController",
    "NSPanel",
    "NSWindow",
    "NSTextView",
    "NSTextField",
];

const CURSOR_OVERRIDES: &[&str] = &[
    "cursorUpdate",
    "resetCursorRects",
    "hitTest",
    "sendEvent",
    "updateTrackingAreas",
    "mouseEntered",
    "mouseExited",
    "mouseMoved",
    "pressureChange",
    "drawInsertionPoint",
];

/// Identifiers shared by the literal, regex and discovery find surfaces.
pub const CURSOR_IDENTIFIERS: &str = "NSCursor|cursorUpdate|resetCursorRects|addCursorRect|discardCursorRects|invalidateCursorRects|disableCursorRects|pointingHand|iBeam|openHand|closedHand|crosshair|pointerStyle|PointerBridge|NSHostingView|NSHostingController|NSTrackingArea|onHover|onContinuousHover|NSTouch|pressureChange|insertionPointColor|selectedTextAttributes|OverlayCaret|TranscriptActivityUnderline";

/// Use search terms meaningful to the history index for a domain-wide query.
pub const CURSOR_HISTORY_QUERY: &str =
    "NSCursor cursorUpdate resetCursorRects NSHostingView cursor hover caret";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FindPreset {
    Cursor,
}

impl std::str::FromStr for FindPreset {
    type Err = String;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        match name {
            "cursor" => Ok(Self::Cursor),
            _ => Err(format!(
                "unknown find preset {name:?}; supported preset: cursor"
            )),
        }
    }
}

impl FindPreset {
    /// Use exact OR for literal search and grouped alternation for pattern modes.
    pub fn expand(self, query: &str, pattern: bool) -> String {
        let terms = match self {
            Self::Cursor => CURSOR_IDENTIFIERS,
        };
        match (query.trim().is_empty(), pattern) {
            (true, false) => terms.to_owned(),
            (false, false) => format!("{terms}|{query}"),
            (true, true) => format!(r"\b(?:{terms})\b"),
            (false, true) => format!(r"\b(?:{terms})\b|(?:{query})"),
        }
    }

    pub fn history_query(self) -> &'static str {
        match self {
            Self::Cursor => CURSOR_HISTORY_QUERY,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
struct Site {
    file: String,
    line: usize,
    column: usize,
}

impl Site {
    fn new(file: &str, node: Node<'_>) -> Self {
        let start = node.start_position();
        Self {
            file: file.into(),
            line: start.row + 1,
            column: start.column + 1,
        }
    }
}

#[derive(Debug, Serialize)]
struct Class {
    name: String,
    superclass: String,
    #[serde(flatten)]
    site: Site,
    overrides: Vec<String>,
}

#[derive(Debug, Serialize)]
struct WrapperBypasses<'a> {
    framework_type: &'a str,
    wrappers: Vec<&'a Class>,
    callsites: &'a [Site],
}

#[derive(Debug, Serialize)]
struct CastAsymmetries<'a> {
    target_panel: &'a Class,
    excluded_siblings: Vec<&'a Class>,
    callsites: &'a [Site],
}

#[derive(Default)]
struct Facts {
    classes: Vec<Class>,
    constructors: BTreeMap<String, Vec<Site>>,
    casts: BTreeMap<String, Vec<Site>>,
}

#[derive(Debug, Default, Serialize)]
struct Coverage {
    indexed_swift_files: usize,
    parsed_swift_files: usize,
    files_with_parse_errors: usize,
    unreadable_swift_files: usize,
}

#[derive(Serialize)]
struct SurfaceAuthority<'a> {
    scope: &'static str,
    evidence: &'static str,
    coverage: Coverage,
    wrapper_bypasses: Vec<WrapperBypasses<'a>>,
    cast_asymmetries: Vec<CastAsymmetries<'a>>,
}

/// Audit indexed production Swift independently of the occurrence page and file
/// filter. Results describe source-level construction and type compatibility.
pub fn cursor_surface_authority(snapshot: &Snapshot) -> serde_json::Value {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_swift::LANGUAGE.into())
        .expect("bundled Swift grammar");
    let mut facts = Facts::default();
    let mut coverage = Coverage::default();
    for file in &snapshot.files {
        if !file.path.ends_with(".swift")
            || file.is_generated
            || file.is_test
            || scope_classification(&file.path, None) != ScopeClassification::Production
        {
            continue;
        }
        coverage.indexed_swift_files += 1;
        let source = snapshot.metadata.roots.iter().find_map(|root| {
            read_validated_semantic_input_from_root(Path::new(root), &file.path).ok()
        });
        let Some(source) = source else {
            coverage.unreadable_swift_files += 1;
            continue;
        };
        if let Some(tree) = parser.parse(&source, None) {
            coverage.parsed_swift_files += 1;
            coverage.files_with_parse_errors += usize::from(tree.root_node().has_error());
            facts.collect(&file.path, &source, tree.root_node(), &mut parser);
        }
    }
    serde_json::json!(facts.authority(coverage))
}

fn text<'a>(node: Node<'_>, source: &'a str) -> &'a str {
    source.get(node.byte_range()).unwrap_or_default()
}

fn child_of_kind<'tree>(node: Node<'tree>, kind: &str) -> Option<Node<'tree>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor)
        .find(|child| child.kind() == kind)
}

fn type_name<'a>(node: Node<'_>, source: &'a str) -> &'a str {
    // Drop generic arguments and preserve any qualifier for validation.
    text(node, source)
        .split('<')
        .next()
        .unwrap_or_default()
        .trim()
}

fn framework_name(name: &str) -> Option<&str> {
    let name = name
        .strip_prefix("AppKit.")
        .or_else(|| name.strip_prefix("SwiftUI."))
        .unwrap_or(name);
    FRAMEWORK_BASES.contains(&name).then_some(name)
}

// A raw hosting controller can own a SwiftUI root that never uses a repo's
// hosting view wrapper, and a raw view can likewise bypass a controller's hooks.
fn same_wrapper_family(wrapper_base: &str, call_base: &str) -> bool {
    wrapper_base == call_base
        || matches!(
            (wrapper_base, call_base),
            ("NSHostingView", "NSHostingController") | ("NSHostingController", "NSHostingView")
        )
}

fn collect_class(node: Node<'_>, file: &str, source: &str) -> Option<Class> {
    let kind = node.child_by_field_name("declaration_kind")?;
    if text(kind, source) != "class" {
        return None;
    }
    let name = node.child_by_field_name("name")?;
    let inheritance = child_of_kind(node, "inheritance_specifier")?;
    let superclass = type_name(inheritance.child_by_field_name("inherits_from")?, source);
    let body = node.child_by_field_name("body")?;
    let mut cursor = body.walk();
    let overrides = body
        .named_children(&mut cursor)
        .filter(|child| child.kind() == "function_declaration")
        .filter(|method| {
            child_of_kind(*method, "modifiers").is_some_and(|modifiers| {
                let mut cursor = modifiers.walk();
                modifiers
                    .named_children(&mut cursor)
                    .any(|modifier| text(modifier, source) == "override")
            })
        })
        .filter_map(|method| method.child_by_field_name("name"))
        .map(|name| text(name, source))
        .filter(|name| CURSOR_OVERRIDES.contains(name))
        .map(str::to_owned)
        .collect();
    Some(Class {
        name: text(name, source).into(),
        superclass: framework_name(superclass).unwrap_or(superclass).into(),
        site: Site::new(file, name),
        overrides,
    })
}

fn constructor_name<'tree, 'a>(
    node: Node<'tree>,
    source: &'a str,
) -> Option<(&'a str, Node<'tree>)> {
    let callee = match node.kind() {
        "constructor_expression" => node.child_by_field_name("constructed_type")?,
        "call_expression" => node.named_child(0)?,
        _ => return None,
    };
    let name = type_name(callee, source);
    let name = name.strip_suffix(".init").unwrap_or(name);
    framework_name(name).map(|name| (name, callee))
}

/// The Swift grammar parses module-qualified generic calls as comparisons.
/// Reparse the same expression without its known module qualifier to establish
/// a complete constructor node before reporting a callsite.
fn qualified_generic_constructor<'tree, 'a>(
    node: Node<'tree>,
    source: &'a str,
    parser: &mut Parser,
) -> Option<(&'a str, Node<'tree>)> {
    if node.kind() != "comparison_expression" {
        return None;
    }
    let lhs = node.child_by_field_name("lhs")?;
    let (module, base) = text(lhs, source).split_once('.')?;
    if !matches!(module, "AppKit" | "SwiftUI") || !FRAMEWORK_BASES.contains(&base) {
        return None;
    }
    let source = text(node, source).get(module.len() + 1..)?;
    let tree = parser.parse(source, None)?;
    let expression = tree.root_node().named_child(0)?;
    (expression.kind() == "constructor_expression"
        && expression.end_byte() == source.len()
        && !expression.has_error())
    .then_some((base, lhs))
}

fn window_cast<'tree, 'a>(node: Node<'tree>, source: &'a str) -> Option<(&'a str, Node<'tree>)> {
    let operator = child_of_kind(node, "as_operator")?;
    if !matches!(text(operator, source), "as?" | "as!") {
        return None;
    }
    let expr = node.child_by_field_name("expr")?;
    let receiver = text(expr, source);
    if receiver != "window" && !receiver.ends_with(".window") {
        return None;
    }
    let target = node
        .child_by_field_name("name")
        .or_else(|| node.child_by_field_name("type"))?;
    Some((type_name(target, source), target))
}

impl Facts {
    fn collect(&mut self, file: &str, source: &str, root: Node<'_>, parser: &mut Parser) {
        let mut pending = vec![root];
        while let Some(node) = pending.pop() {
            if node.is_error() || node.is_missing() {
                continue;
            }
            if node.kind() == "class_declaration"
                && let Some(class) = collect_class(node, file, source)
            {
                self.classes.push(class);
            }
            if let Some((base, callee)) = constructor_name(node, source)
                .or_else(|| qualified_generic_constructor(node, source, parser))
            {
                self.constructors
                    .entry(base.into())
                    .or_default()
                    .push(Site::new(file, callee));
            }
            if node.kind() == "as_expression"
                && let Some((target, site)) = window_cast(node, source)
            {
                self.casts
                    .entry(target.into())
                    .or_default()
                    .push(Site::new(file, site));
            }
            let mut cursor = node.walk();
            let children = node.named_children(&mut cursor).collect::<Vec<_>>();
            pending.extend(children.into_iter().rev());
        }
    }

    fn authority(&self, coverage: Coverage) -> SurfaceAuthority<'_> {
        let mut classes = BTreeMap::new();
        for class in &self.classes {
            // A name collision cannot prove which declaration a cast names.
            classes
                .entry(class.name.as_str())
                .and_modify(|entry| *entry = None)
                .or_insert(Some(class));
        }
        let lineage = |class: &Class| {
            let mut ancestors = BTreeSet::new();
            let mut base = class.superclass.as_str();
            while !FRAMEWORK_BASES.contains(&base) && ancestors.insert(base.to_owned()) {
                let Some(Some(parent)) = classes.get(base) else {
                    break;
                };
                base = &parent.superclass;
            }
            (framework_name(base).map(str::to_owned), ancestors)
        };
        let lineages: BTreeMap<_, _> = classes
            .values()
            .flatten()
            .map(|class| (class.name.as_str(), lineage(class)))
            .collect();
        let wrapper_bypasses =
            self.constructors
                .iter()
                .filter_map(|(base, callsites)| {
                    let wrappers: Vec<_> = classes
                        .values()
                        .flatten()
                        .copied()
                        .filter(|class| {
                            !class.overrides.is_empty()
                                && lineages[class.name.as_str()].0.as_deref().is_some_and(
                                    |wrapper_base| same_wrapper_family(wrapper_base, base),
                                )
                        })
                        .collect();
                    (!wrappers.is_empty()).then_some(WrapperBypasses {
                        framework_type: base,
                        wrappers,
                        callsites,
                    })
                })
                .collect();

        let panels: Vec<_> = classes
            .values()
            .flatten()
            .copied()
            .filter(|class| {
                matches!(
                    lineages[class.name.as_str()].0.as_deref(),
                    Some("NSPanel" | "NSWindow")
                )
            })
            .collect();
        let cast_asymmetries = panels
            .iter()
            .filter_map(|&target_panel| {
                let callsites = self.casts.get(&target_panel.name)?;
                let excluded_siblings: Vec<_> = panels
                    .iter()
                    .copied()
                    .filter(|sibling| {
                        sibling.name != target_panel.name
                            && !lineages[sibling.name.as_str()]
                                .1
                                .contains(&target_panel.name)
                            && !lineages[target_panel.name.as_str()]
                                .1
                                .contains(&sibling.name)
                    })
                    .collect();
                (!excluded_siblings.is_empty()).then_some(CastAsymmetries {
                    target_panel,
                    excluded_siblings,
                    callsites,
                })
            })
            .collect();
        SurfaceAuthority {
            scope: "indexed_production_swift",
            evidence: "swift_syntax_and_local_inheritance",
            coverage,
            wrapper_bypasses,
            cast_asymmetries,
        }
    }
}
