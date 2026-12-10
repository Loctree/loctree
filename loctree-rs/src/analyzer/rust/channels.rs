//! Rust channel endpoint extraction: creation sites, sends and receives for
//! tokio / std / crossbeam / flume / async-channel channels.
//!
//! Rust syntax supplies physical coordinates, scope and literal/test fences.
//! Local creation identities are lexical observations; types and naming hints
//! remain inferred and never prove a shared cross-file runtime transport.
//! Whatever the file cannot resolve stays `channel:?<binding>`
//! and is reported, never paired (private contributor feedback (not exported) 2026-10-16: `loct events`
//! and `follow pipelines` saw Tauri bridges only, codescribe's mpsc/oneshot
//! fabric was invisible).

use std::collections::HashMap;
use std::sync::OnceLock;

use regex::Regex;

use crate::types::ChannelRef;

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("valid channel regex")
}

/// Typed endpoints anywhere: struct fields, parameters, `let tx: …`.
/// `foo_tx: mpsc::Sender<Take>`, `rx: &mut Receiver<Take>`,
/// `done: Option<oneshot::Sender<()>>`.
fn re_endpoint() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        regex(
            r"(?P<bind>[A-Za-z_][A-Za-z0-9_]*)\s*:\s*(?:&\s*(?:mut\s+)?)?(?:Option\s*<\s*)?(?P<path>(?:[A-Za-z_][A-Za-z0-9_]*::)*)(?P<kind>UnboundedSender|UnboundedReceiver|WeakUnboundedSender|WeakSender|SyncSender|Sender|Receiver)\s*<(?P<ty>[^<>;]*(?:<[^<>]*>)?[^<>;]*)>",
        )
    })
}

fn re_send() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        regex(
            r"(?P<bind>[A-Za-z_][A-Za-z0-9_]*)\s*\.\s*(?P<method>send_if_modified|send_modify|send_replace|send_timeout|send_async|blocking_send|try_send|send)\s*\(",
        )
    })
}

fn re_recv() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        regex(
            r"(?P<bind>[A-Za-z_][A-Za-z0-9_]*)\s*\.\s*(?P<method>recv_timeout|recv_many|recv_async|blocking_recv|try_recv|recv|changed|borrow_and_update|next)\s*\(",
        )
    })
}

const SENDER_SUFFIXES: &[&str] = &["_tx", "_sender", "_send", "_sndr", "_producer"];
const RECEIVER_SUFFIXES: &[&str] = &["_rx", "_receiver", "_recv", "_rcvr", "_consumer"];
const BARE_SENDERS: &[&str] = &["tx", "sender", "sndr", "producer"];
const BARE_RECEIVERS: &[&str] = &["rx", "receiver", "rcvr", "consumer"];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    Sender,
    Receiver,
}

/// `(side, stem)` when the binding follows a channel naming convention;
/// the stem is empty for a bare `tx` / `rx`.
fn binding_side(bind: &str) -> Option<(Side, String)> {
    let lower = bind.to_ascii_lowercase();
    for suffix in SENDER_SUFFIXES {
        if let Some(stem) = lower.strip_suffix(suffix)
            && !stem.is_empty()
        {
            return Some((Side::Sender, stem.to_string()));
        }
    }
    for suffix in RECEIVER_SUFFIXES {
        if let Some(stem) = lower.strip_suffix(suffix)
            && !stem.is_empty()
        {
            return Some((Side::Receiver, stem.to_string()));
        }
    }
    if BARE_SENDERS.contains(&lower.as_str()) {
        return Some((Side::Sender, String::new()));
    }
    if BARE_RECEIVERS.contains(&lower.as_str()) {
        return Some((Side::Receiver, String::new()));
    }
    None
}

/// `channel:<snake_case>` from the last type identifier: `Option<LiveTake>`
/// → `channel:live_take`; unit, lifetimes and single-letter generics give
/// nothing.
fn identity_from_type(ty: &str) -> Option<String> {
    let mut last: Option<&str> = None;
    for token in ty.split(|c: char| !(c.is_alphanumeric() || c == '_')) {
        if token.len() >= 2 && token.chars().next().is_some_and(|c| c.is_ascii_uppercase()) {
            last = Some(token);
        }
    }
    let ident = last?;
    if matches!(ident, "Option" | "Vec" | "Box" | "Arc" | "Result" | "Self") {
        return None;
    }
    let mut snake = String::new();
    let mut prev_lower = false;
    for ch in ident.chars() {
        if ch.is_ascii_uppercase() && prev_lower {
            snake.push('_');
        }
        snake.push(ch.to_ascii_lowercase());
        prev_lower = ch.is_ascii_lowercase() || ch.is_ascii_digit();
    }
    Some(format!("channel:{snake}"))
}

/// Argument text after an opening paren up to its matching close, bounded.
fn first_argument(content: &str, open_paren_end: usize) -> Option<String> {
    let rest = &content[open_paren_end..];
    let mut depth = 0usize;
    let mut out = String::new();
    for ch in rest.chars() {
        match ch {
            '(' | '[' | '{' => {
                depth += 1;
                out.push(ch);
            }
            ')' | ']' | '}' => {
                if depth == 0 {
                    break;
                }
                depth -= 1;
                out.push(ch);
            }
            '\n' => break,
            _ => out.push(ch),
        }
        if out.len() >= 80 {
            break;
        }
    }
    let trimmed = out.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

#[derive(Clone)]
struct Known {
    identity: String,
    flavor: &'static str,
    side: Option<Side>,
    inferred: bool,
    sync_sender: bool,
}

fn text<'a>(node: tree_sitter::Node<'_>, source: &'a str) -> &'a str {
    &source[node.byte_range()]
}

/// Resolve imports using the existing Rust grammar, including grouped uses and
/// aliases. This is lexical provenance, not type checking or runtime transport.
fn import_paths(
    node: tree_sitter::Node<'_>,
    source: &str,
    prefix: &str,
    out: &mut HashMap<String, String>,
) {
    match node.kind() {
        "scoped_use_list" => {
            let path = node
                .child_by_field_name("path")
                .map(|n| text(n, source))
                .unwrap_or("");
            let prefix = if prefix.is_empty() {
                path.to_string()
            } else {
                format!("{prefix}::{path}")
            };
            if let Some(list) = node.child_by_field_name("list") {
                import_paths(list, source, &prefix, out);
            }
        }
        "use_list" => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                import_paths(child, source, prefix, out);
            }
        }
        "use_as_clause" => {
            if let (Some(path), Some(alias)) = (
                node.child_by_field_name("path"),
                node.child_by_field_name("alias"),
            ) {
                let path = text(path, source);
                out.insert(
                    text(alias, source).to_string(),
                    if prefix.is_empty() {
                        path.to_string()
                    } else {
                        format!("{prefix}::{path}")
                    },
                );
            }
        }
        _ => {
            let path = text(node, source).trim();
            if path.contains(['{', '}', '*']) {
                return;
            }
            let full = if prefix.is_empty() {
                path.to_string()
            } else if path == "self" {
                prefix.to_string()
            } else {
                format!("{prefix}::{path}")
            };
            if let Some(name) = full.rsplit("::").next() {
                out.insert(name.to_string(), full.clone());
            }
        }
    }
}

fn qualified_path(path: &str, imports: &HashMap<String, String>) -> String {
    let path: String = path.chars().filter(|c| !c.is_whitespace()).collect();
    let (first, rest) = path.split_once("::").unwrap_or((&path, ""));
    match imports.get(first) {
        Some(prefix) if rest.is_empty() => prefix.clone(),
        Some(prefix) => format!("{prefix}::{rest}"),
        None => path,
    }
}

fn channel_flavor(path: &str) -> Option<&'static str> {
    match path.trim_end_matches("::") {
        "tokio::sync::mpsc" => Some("mpsc"),
        "tokio::sync::oneshot" => Some("oneshot"),
        "tokio::sync::broadcast" => Some("broadcast"),
        "tokio::sync::watch" => Some("watch"),
        "std::sync::mpsc" => Some("std_mpsc"),
        "crossbeam::channel" | "crossbeam_channel" => Some("crossbeam"),
        "flume" => Some("flume"),
        "async_channel" => Some("async_channel"),
        _ => None,
    }
}

fn channel_constructor(
    path: &str,
    ctor: &str,
    imports: &HashMap<String, String>,
) -> Option<&'static str> {
    let full = qualified_path(&format!("{path}{ctor}"), imports);
    let (module, ctor) = full.rsplit_once("::")?;
    let flavor = channel_flavor(module)?;
    let valid = match flavor {
        "mpsc" => matches!(ctor, "channel" | "unbounded_channel"),
        "std_mpsc" => matches!(ctor, "channel" | "sync_channel"),
        "crossbeam" | "flume" | "async_channel" => matches!(ctor, "bounded" | "unbounded"),
        _ => ctor == "channel",
    };
    valid.then_some(if ctor == "unbounded_channel" {
        "mpsc_unbounded"
    } else {
        flavor
    })
}

fn endpoint_name(
    bind: &str,
    ty: Option<&str>,
    flavor: &str,
    node: tree_sitter::Node<'_>,
) -> String {
    let stem = binding_side(bind).map(|(_, stem)| stem).unwrap_or_default();
    let base = if !stem.is_empty() {
        format!("channel:{stem}")
    } else {
        ty.and_then(identity_from_type)
            .unwrap_or_else(|| format!("channel:{flavor}"))
    };
    format!(
        "{base}@{}:{}",
        node.start_position().row + 1,
        node.start_position().column + 1
    )
}

fn typed_endpoint(
    node: tree_sitter::Node<'_>,
    source: &str,
    imports: &HashMap<String, String>,
    known: &mut HashMap<String, Known>,
) {
    if let Some(caps) = re_endpoint().captures(text(node, source)) {
        let bind = &caps["bind"];
        let kind = &caps["kind"];
        let path = qualified_path(caps.name("path").map(|m| m.as_str()).unwrap_or(""), imports);
        let flavor = channel_flavor(&path).unwrap_or("unknown");
        known.insert(
            bind.into(),
            Known {
                identity: endpoint_name(bind, Some(&caps["ty"]), flavor, node),
                flavor,
                side: Some(if kind.ends_with("Sender") {
                    Side::Sender
                } else {
                    Side::Receiver
                }),
                // A type names an endpoint API, never its remote transport peer.
                inferred: true,
                sync_sender: kind == "SyncSender",
            },
        );
    }
}

fn resolve(
    bind: &str,
    side: Side,
    method: &str,
    known: &HashMap<String, Known>,
) -> Option<(String, &'static str, bool)> {
    if let Some(k) = known.get(bind) {
        // A shadowed binding has no channel side. It must not rejoin the
        // identity this name used to have. An endpoint-shaped name stays an
        // uncertain observation; an ordinary iterator name is not a channel.
        if k.side.is_none() {
            let bare = bind.strip_prefix("self.").unwrap_or(bind);
            let (found, _) = binding_side(bare)?;
            return (found == side).then(|| (format!("channel:?{bind}"), "unknown", true));
        }
        // Compatibility of known creation APIs, not compiler type proof.
        // Unknown/custom trait methods retain their sites as inferred observations.
        let method_matches = match (k.flavor, side) {
            ("mpsc", Side::Sender) => matches!(
                method,
                "send" | "try_send" | "blocking_send" | "send_timeout"
            ),
            ("mpsc_unbounded" | "oneshot" | "broadcast", Side::Sender) => method == "send",
            ("watch", Side::Sender) => matches!(
                method,
                "send" | "send_replace" | "send_modify" | "send_if_modified"
            ),
            ("std_mpsc", Side::Sender) => {
                method == "send" || (k.sync_sender && method == "try_send")
            }
            ("crossbeam", Side::Sender) => matches!(method, "send" | "try_send" | "send_timeout"),
            ("flume", Side::Sender) => {
                matches!(method, "send" | "try_send" | "send_timeout" | "send_async")
            }
            ("async_channel", Side::Sender) => matches!(method, "send" | "try_send"),
            ("mpsc" | "mpsc_unbounded", Side::Receiver) => {
                matches!(method, "recv" | "try_recv" | "blocking_recv" | "recv_many")
            }
            ("oneshot", Side::Receiver) => matches!(method, "await" | "try_recv" | "blocking_recv"),
            ("broadcast", Side::Receiver) => {
                matches!(method, "recv" | "try_recv" | "blocking_recv")
            }
            ("watch", Side::Receiver) => matches!(method, "changed" | "borrow_and_update"),
            ("std_mpsc" | "crossbeam", Side::Receiver) => {
                matches!(method, "recv" | "try_recv" | "recv_timeout" | "for")
            }
            ("flume", Side::Receiver) => matches!(
                method,
                "recv" | "try_recv" | "recv_timeout" | "recv_async" | "for"
            ),
            ("async_channel", Side::Receiver) => matches!(method, "recv" | "try_recv"),
            _ => false,
        };
        if k.side == Some(side) {
            return Some((k.identity.clone(), k.flavor, k.inferred || !method_matches));
        }
        return Some((format!("channel:?{bind}"), "unknown", true));
    }
    let (found, _) = binding_side(bind.strip_prefix("self.").unwrap_or(bind))?;
    (found == side).then(|| (format!("channel:?{bind}"), "unknown", true))
}

fn observe(
    node: tree_sitter::Node<'_>,
    bind: &str,
    side: Side,
    method: &str,
    payload: Option<String>,
    known: &HashMap<String, Known>,
    ops: &mut Vec<ChannelRef>,
) {
    if let Some((name, flavor, inferred)) = resolve(bind, side, method, known) {
        ops.push(ChannelRef {
            name,
            op: if side == Side::Sender { "send" } else { "recv" }.into(),
            flavor: flavor.into(),
            binding: Some(bind.into()),
            method: Some(method.into()),
            line: node.start_position().row + 1,
            payload,
            inferred,
        });
    }
}

/// Parse once with the suite's Rust grammar. Strings, comments, macro token
/// trees and cfg(test) items are never operation syntax; original byte ranges
/// retain physical lines. Binding scopes and shadowing fence lexical identities.
pub(super) fn collect_channel_ops(content: &str) -> Vec<ChannelRef> {
    let mut parser = tree_sitter::Parser::new();
    if parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())
        .is_err()
    {
        return Vec::new();
    }
    let Some(tree) = parser.parse(content, None) else {
        return Vec::new();
    };
    let mut ops = Vec::new();
    walk(
        tree.root_node(),
        content,
        &mut HashMap::new(),
        &mut HashMap::new(),
        &mut ops,
    );
    ops.sort_by(|a, b| a.line.cmp(&b.line).then_with(|| a.op.cmp(&b.op)));
    ops
}

fn walk(
    node: tree_sitter::Node<'_>,
    source: &str,
    known: &mut HashMap<String, Known>,
    imports: &mut HashMap<String, String>,
    ops: &mut Vec<ChannelRef>,
) {
    match node.kind() {
        "line_comment" | "block_comment" | "string_literal" | "raw_string_literal"
        | "char_literal" | "token_tree" | "attribute_item" => return,
        "macro_invocation" => {
            // Select/join bodies carry executable expressions in token trees.
            // Reparse only these known control macros; quote/regex/other macro
            // text never becomes a channel. Recovery is explicitly inferred.
            let name = node
                .child_by_field_name("macro")
                .map(|n| text(n, source))
                .unwrap_or("");
            if matches!(
                name,
                "tokio::select"
                    | "tokio::join"
                    | "tokio::try_join"
                    | "select"
                    | "join"
                    | "try_join"
            ) {
                let mut cursor = node.walk();
                if let Some(tokens) = node
                    .named_children(&mut cursor)
                    .find(|n| n.kind() == "token_tree")
                {
                    // Normalize select arm arrows to same-width separators.
                    // The existing Rust grammar can then recover each future
                    // expression. Walk only its body so captured bindings remain
                    // available; all recovered sites stay explicitly inferred.
                    let prefix = "fn __loct_channel_macro() ";
                    let mut fragment = format!("{prefix}{}", text(tokens, source)).into_bytes();
                    if name.ends_with("join") {
                        fragment[prefix.len()] = b'{';
                        let end = fragment.len() - 1;
                        fragment[end] = b'}';
                        let mut cursor = tokens.walk();
                        for child in tokens.children(&mut cursor) {
                            if child.kind() == "," {
                                fragment[prefix.len() + child.start_byte() - tokens.start_byte()] =
                                    b';';
                            }
                        }
                    }
                    for index in 0..fragment.len().saturating_sub(1) {
                        if fragment[index..index + 2] == *b"=>" {
                            fragment[index] = b';';
                            fragment[index + 1] = b' ';
                        }
                    }
                    let fragment = String::from_utf8(fragment)
                        .expect("same-width ASCII replacement preserves UTF-8");
                    let mut parser = tree_sitter::Parser::new();
                    if parser
                        .set_language(&tree_sitter_rust::LANGUAGE.into())
                        .is_ok()
                        && let Some(tree) = parser.parse(&fragment, None)
                        && let Some(body) = tree
                            .root_node()
                            .named_child(0)
                            .and_then(|n| n.child_by_field_name("body"))
                    {
                        let start = ops.len();
                        walk(
                            body,
                            &fragment,
                            &mut known.clone(),
                            &mut imports.clone(),
                            ops,
                        );
                        for op in &mut ops[start..] {
                            op.inferred = true;
                            op.line += tokens.start_position().row;
                        }
                    }
                }
            }
            return;
        }
        "use_declaration" => {
            if let Some(argument) = node.child_by_field_name("argument") {
                import_paths(argument, source, "", imports);
            }
            return;
        }
        "struct_item" => {
            if let (Some(name), Some(body)) = (
                node.child_by_field_name("name"),
                node.child_by_field_name("body"),
            ) {
                let mut cursor = body.walk();
                for field in body.named_children(&mut cursor) {
                    let mut fields = HashMap::new();
                    typed_endpoint(field, source, imports, &mut fields);
                    for (bind, endpoint) in fields {
                        known.insert(format!("{}.{}", text(name, source), bind), endpoint);
                    }
                }
            }
            return;
        }
        "impl_item" => {
            let mut local = known.clone();
            if let Some(owner) = node.child_by_field_name("type") {
                let prefix = format!("{}.", text(owner, source));
                for (key, value) in known.iter() {
                    if let Some(field) = key.strip_prefix(&prefix) {
                        local.insert(format!("self.{field}"), value.clone());
                    }
                }
            }
            walk_children(node, source, &mut local, &mut imports.clone(), ops);
            return;
        }
        "function_item" | "closure_expression" | "block" | "match_arm" | "for_expression"
        | "if_expression" => {
            let mut local = if node.kind() == "function_item" {
                known
                    .iter()
                    .filter(|(key, _)| key.starts_with("self."))
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect()
            } else {
                known.clone()
            };
            let mut local_imports = imports.clone();
            if node.kind() == "for_expression"
                && let Some(value) = node.child_by_field_name("value")
            {
                let value = if value.kind() == "reference_expression" {
                    value.child_by_field_name("value").unwrap_or(value)
                } else {
                    value
                };
                if value.kind() == "identifier" {
                    observe(
                        value,
                        text(value, source),
                        Side::Receiver,
                        "for",
                        None,
                        known,
                        ops,
                    );
                }
            }
            if matches!(node.kind(), "for_expression" | "match_arm")
                && let Some(pattern) = node.child_by_field_name("pattern")
            {
                shadow(pattern, source, &mut local);
            }
            if node.kind() == "closure_expression"
                && let Some(params) = node.child_by_field_name("parameters")
            {
                shadow(params, source, &mut local);
            }
            walk_children(node, source, &mut local, &mut local_imports, ops);
            return;
        }
        "parameter" => {
            if let Some(pattern) = node.child_by_field_name("pattern") {
                shadow(pattern, source, known);
            }
            typed_endpoint(node, source, imports, known);
            return;
        }
        "let_condition" => {
            if let Some(value) = node.child_by_field_name("value") {
                walk(value, source, known, imports, ops);
            }
            if let Some(pattern) = node.child_by_field_name("pattern") {
                shadow(pattern, source, known);
            }
            return;
        }
        "let_declaration" => {
            // The RHS sees the old binding; the new pattern shadows it only
            // after initialization. Unknown locals are barriers too.
            if let Some(value) = node.child_by_field_name("value") {
                walk(value, source, known, imports, ops);
            }
            if let Some(pattern) = node.child_by_field_name("pattern") {
                shadow(pattern, source, known);
            }
            typed_endpoint(node, source, imports, known);
            if let (Some(pattern), Some(value)) = (
                node.child_by_field_name("pattern"),
                node.child_by_field_name("value"),
            ) && pattern.kind() == "tuple_pattern"
                && value.kind() == "call_expression"
                && let Some(function) = value.child_by_field_name("function")
            {
                let mut cursor = pattern.walk();
                let bindings: Vec<_> = pattern
                    .named_children(&mut cursor)
                    .filter(|n| n.kind() != "mutable_specifier")
                    .collect();
                if bindings.len() != 2 {
                    return;
                }
                let tx = text(bindings[0], source).trim_start_matches("mut ").trim();
                let rx = text(bindings[1], source).trim_start_matches("mut ").trim();
                let (function, ty) = if function.kind() == "generic_function" {
                    let ty = function.child_by_field_name("type_arguments").map(|t| {
                        text(t, source)
                            .strip_prefix('<')
                            .and_then(|t| t.strip_suffix('>'))
                            .unwrap_or(text(t, source))
                    });
                    (
                        function.child_by_field_name("function").unwrap_or(function),
                        ty,
                    )
                } else {
                    (function, None)
                };
                let method = text(function, source);
                let Some(flavor) = channel_constructor("", method, imports) else {
                    return;
                };
                let name = endpoint_name(
                    if binding_side(tx).is_some_and(|(_, s)| !s.is_empty()) {
                        tx
                    } else {
                        rx
                    },
                    ty,
                    flavor,
                    node,
                );
                for (bind, side) in [(tx, Side::Sender), (rx, Side::Receiver)] {
                    if bind != "_" {
                        known.insert(
                            bind.into(),
                            Known {
                                identity: name.clone(),
                                flavor,
                                side: Some(side),
                                inferred: false,
                                sync_sender: flavor == "std_mpsc"
                                    && qualified_path(method, imports).ends_with("::sync_channel"),
                            },
                        );
                    }
                }
                ops.push(ChannelRef {
                    name,
                    op: "create".into(),
                    flavor: flavor.into(),
                    binding: Some(format!("{tx}, {rx}")),
                    method: Some(method.into()),
                    line: node.start_position().row + 1,
                    payload: ty.map(str::to_string),
                    inferred: false,
                });
            }
            return;
        }
        "call_expression" => {
            if let Some(function) = node.child_by_field_name("function")
                && function.kind() == "field_expression"
                && let (Some(value), Some(field)) = (
                    function.child_by_field_name("value"),
                    function.child_by_field_name("field"),
                )
            {
                let method = text(field, source);
                let bind = text(value, source);
                // A foreign object's `object.tx` is not the local `tx`.
                let local_bind = if value.kind() == "identifier" {
                    Some(bind)
                } else {
                    bind.strip_prefix("self.")
                };
                if let Some(bind) = local_bind {
                    let side = if re_send().is_match(&format!("x.{method}(")) {
                        Some(Side::Sender)
                    } else if re_recv().is_match(&format!("x.{method}(")) {
                        Some(Side::Receiver)
                    } else {
                        None
                    };
                    if let Some(side) = side {
                        let payload = node
                            .child_by_field_name("arguments")
                            .and_then(|a| first_argument(source, a.start_byte() + 1));
                        // Fields are observations, not local variable aliases.
                        if value.kind() == "identifier" {
                            observe(node, bind, side, method, payload, known, ops);
                        } else {
                            observe(node, text(value, source), side, method, payload, known, ops);
                        }
                    }
                }
            }
        }
        "await_expression" => {
            if let Some(value) = node.named_child(0) {
                let raw = text(value, source);
                if value.kind() == "identifier"
                    || (raw.starts_with("self.") && value.kind() == "field_expression")
                {
                    observe(node, raw, Side::Receiver, "await", None, known, ops);
                }
            }
        }
        "assignment_expression" => {
            if let Some(right) = node.child_by_field_name("right") {
                walk(right, source, known, imports, ops);
            }
            if let Some(left) = node.child_by_field_name("left") {
                shadow(left, source, known);
            }
            return;
        }
        _ => {}
    }
    walk_children(node, source, known, imports, ops);
}

fn shadow(node: tree_sitter::Node<'_>, source: &str, known: &mut HashMap<String, Known>) {
    if node.kind() == "identifier" {
        known.insert(
            text(node, source).into(),
            Known {
                identity: format!("channel:?{}", text(node, source)),
                flavor: "unknown",
                side: None,
                inferred: true,
                sync_sender: false,
            },
        );
    }
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        shadow(child, source, known);
    }
}

fn walk_children(
    node: tree_sitter::Node<'_>,
    source: &str,
    known: &mut HashMap<String, Known>,
    imports: &mut HashMap<String, String>,
    ops: &mut Vec<ChannelRef>,
) {
    let mut preload = node.walk();
    for child in node.named_children(&mut preload) {
        if child.kind() == "use_declaration"
            && let Some(argument) = child.child_by_field_name("argument")
        {
            import_paths(argument, source, "", imports);
        }
    }
    let mut cursor = node.walk();
    let mut test_item = false;
    for child in node.named_children(&mut cursor) {
        if child.kind() == "attribute_item" {
            let masked = super::preprocess::strip_string_spans(text(child, source));
            let attr: String = masked.chars().filter(|c| !c.is_whitespace()).collect();
            test_item |= attr == "#[cfg(test)]"
                || attr == "#[test]"
                || (attr.starts_with("#[cfg(all(")
                    && attr
                        .split(|c: char| !c.is_alphanumeric() && c != '_')
                        .any(|token| token == "test"));
            continue;
        }
        if matches!(child.kind(), "line_comment" | "block_comment") {
            continue;
        }
        if test_item {
            test_item = false;
            continue;
        }
        walk(child, source, known, imports, ops);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn method_compatibility_std_sync_sender_keeps_try_send_without_crediting_sender() {
        for (ctor, inferred) in [
            ("sync_channel::<Take>(1)", false),
            ("channel::<Take>()", true),
        ] {
            let source = format!(
                "fn a() {{ let (tx, rx) = std::sync::mpsc::{ctor}; tx.try_send(take); rx.recv(); }}"
            );
            let ops = collect_channel_ops(&source);
            assert_eq!(
                ops.iter()
                    .find(|op| op.op == "send")
                    .expect("send site")
                    .inferred,
                inferred,
                "{ops:?}"
            );
            assert!(
                ops.iter().any(|op| op.op == "recv" && !op.inferred),
                "{ops:?}"
            );
        }
    }

    #[test]
    fn method_compatibility_real_mpsc_send_recv_stays_resolved() {
        let ops = collect_channel_ops(
            "fn a() { let (tx, mut rx) = tokio::sync::mpsc::channel::<Take>(1); tx.send(take); rx.recv(); }",
        );
        assert_eq!(ops.len(), 3, "{ops:?}");
        assert!(ops.iter().all(|op| !op.inferred), "{ops:?}");
    }

    #[test]
    fn method_compatibility_flume_async_sites_stay_resolved() {
        let ops = collect_channel_ops(
            "fn a() { let (tx, rx) = flume::unbounded::<Take>(); tx.send_async(take); rx.recv_async(); }",
        );
        assert_eq!(ops.len(), 3, "{ops:?}");
        assert!(ops.iter().all(|op| !op.inferred), "{ops:?}");
    }

    #[test]
    fn method_compatibility_watch_recv_is_only_an_observation() {
        let ops = collect_channel_ops(
            "fn a() { let (tx, mut rx) = tokio::sync::watch::channel(0); tx.send(1); rx.recv(); }",
        );
        let recv = ops
            .iter()
            .find(|op| op.op == "recv")
            .expect("navigation retained");
        assert!(
            recv.inferred,
            "watch has changed/borrow_and_update, not recv: {ops:?}"
        );
        assert!(ops.iter().any(|op| op.op == "send" && !op.inferred));
    }

    #[test]
    fn method_compatibility_mpsc_send_async_is_only_an_observation() {
        let ops = collect_channel_ops(
            "fn a() { let (tx, mut rx) = tokio::sync::mpsc::channel::<Take>(1); tx.send_async(take); rx.recv(); }",
        );
        let send = ops
            .iter()
            .find(|op| op.op == "send")
            .expect("navigation retained");
        assert!(send.inferred, "mpsc has send, not send_async: {ops:?}");
        assert!(ops.iter().any(|op| op.op == "recv" && !op.inferred));
    }

    #[test]
    fn reception_control_macros_keep_inferred_sites_but_quote_text_stays_out() {
        let source = r#"async fn a() {
 let (tx, mut rx) = tokio::sync::mpsc::channel::<Take>(1);
 tokio::select! { _ = tx.send(take) => {}, value = rx.recv() => {} }
 quote! { tx.send(fake); rx.recv(); }
}"#;
        for macro_name in ["tokio::join", "tokio::try_join"] {
            let joined = format!(
                "async fn a() {{\n let (tx, mut rx) = tokio::sync::mpsc::channel::<Take>(1);\n {macro_name}!(tx.send(take), rx.recv());\n}}"
            );
            let joined = collect_channel_ops(&joined);
            let sites: Vec<_> = joined.iter().filter(|op| op.op != "create").collect();
            assert_eq!(sites.len(), 2, "{joined:?}");
            assert!(
                sites.iter().all(|op| op.inferred && op.line == 3),
                "{joined:?}"
            );
        }
        let ops = collect_channel_ops(source);
        assert_eq!(
            ops.iter().filter(|op| op.op == "create").count(),
            1,
            "{ops:?}"
        );
        let sites: Vec<_> = ops.iter().filter(|op| op.op != "create").collect();
        assert_eq!(sites.len(), 2, "{ops:?}");
        assert!(
            sites.iter().all(|op| op.inferred && op.line == 3),
            "{ops:?}"
        );
    }

    #[test]
    fn reception_aliases_nested_payloads_and_supported_flavors_keep_sites() {
        for (ctor, send, recv) in [
            (
                "tokio::sync::mpsc::channel::<Vec<Take>>(1)",
                "send(take)",
                "recv()",
            ),
            (
                "tokio::sync::mpsc::unbounded_channel::<Take>()",
                "send(take)",
                "recv()",
            ),
            (
                "tokio::sync::oneshot::channel::<Take>()",
                "send(take)",
                "await",
            ),
            (
                "tokio::sync::watch::channel(take)",
                "send_replace(take)",
                "changed()",
            ),
            (
                "tokio::sync::broadcast::channel::<Take>(1)",
                "send(take)",
                "recv()",
            ),
            ("std::sync::mpsc::channel::<Take>()", "send(take)", "recv()"),
            (
                "crossbeam_channel::bounded::<Take>(1)",
                "send(take)",
                "recv()",
            ),
            ("flume::unbounded::<Take>()", "send(take)", "recv()"),
            ("async_channel::bounded::<Take>(1)", "send(take)", "recv()"),
        ] {
            let source =
                format!("async fn a() {{ let (tx, mut rx) = {ctor}; tx.{send}; rx.{recv}; }}");
            let ops = collect_channel_ops(&source);
            assert_eq!(ops.len(), 3, "{source}: {ops:?}");
            assert!(ops.iter().all(|op| !op.inferred), "{ops:?}");
        }
        let source = "use tokio::sync::{mpsc as bus, oneshot};\nfn a() { let (tx, rx) = bus::channel::<Vec<Take>>(1); tx.send(take); tx.send(take); rx.recv(); }";
        let ops = collect_channel_ops(source);
        assert_eq!(ops.len(), 4, "{ops:?}");
        assert_eq!(
            ops.iter()
                .find(|op| op.op == "create")
                .expect("creation")
                .payload
                .as_deref(),
            Some("Vec<Take>")
        );
    }

    #[test]
    fn reception_patterns_and_cfg_feature_names_do_not_certify_foreign_apis() {
        let source = r#"#[cfg(all(feature = "contest", unix))]
fn real() {
 let (tx, rx) = tokio::sync::mpsc::channel::<Take>(1);
 tx.send(take);
 let closure = |tx| { tx.send(other); };
 if let Some(tx) = client { tx.send(other); }
 for tx in items { tx.send(other); }
 tx.send(take);
}
"#;
        let ops = collect_channel_ops(source);
        assert_eq!(
            ops.iter().filter(|op| op.op == "create").count(),
            1,
            "{ops:?}"
        );
        assert_eq!(
            ops.iter()
                .filter(|op| op.op == "send" && !op.inferred)
                .count(),
            2,
            "{ops:?}"
        );
        assert_eq!(
            ops.iter()
                .filter(|op| op.op == "send" && op.inferred)
                .count(),
            3,
            "{ops:?}"
        );
    }

    #[test]
    fn reception_source_literals_and_cfg_keep_physical_lines() {
        let src = r###"fn demo() {
let text = r#"let (fake_tx, fake_rx) = mpsc::channel(1); fake_tx.send(1);"#;
let regex = "take_rx.recv()";
}
#[cfg(test)]
mod tests {
 fn hidden() { let (hidden_tx, hidden_rx) = mpsc::channel(1); hidden_tx.send(1); }
}
fn real() {
 let (take_tx, take_rx) = tokio::sync::mpsc::channel::<Take>(1);
 take_tx.send(take);
 take_rx.recv();
}
"###;
        let ops = collect_channel_ops(src);
        assert_eq!(ops.len(), 3, "{ops:?}");
        assert_eq!(
            ops.iter().map(|o| o.line).collect::<Vec<_>>(),
            vec![10, 11, 12]
        );
    }

    #[test]
    fn reception_directions_shadowing_and_disjoint_bindings() {
        let src = "fn a() { let (tx, rx) = tokio::sync::mpsc::channel::<A>(1); tx.send(1); tx.recv(); rx.recv(); { let tx = client; tx.send(2); } }\nfn b() { let (tx, rx) = tokio::sync::mpsc::channel::<B>(1); tx.send(2); rx.recv(); }";
        let ops = collect_channel_ops(src);
        assert_eq!(
            ops.iter().filter(|o| o.op == "send" && !o.inferred).count(),
            2,
            "{ops:?}"
        );
        assert!(
            !ops.iter()
                .any(|o| o.op == "recv" && o.binding.as_deref() == Some("tx") && !o.inferred),
            "{ops:?}"
        );
        let created: Vec<_> = ops.iter().filter(|o| o.op == "create").collect();
        assert_eq!(created.len(), 2);
        assert_ne!(created[0].name, created[1].name);
    }

    #[test]
    fn reception_unrelated_channel_constructor_cannot_resolve_endpoints() {
        let ops = collect_channel_ops(
            "fn a() { let (foo_tx, foo_rx) = foreign::channel(); foo_tx.send(1); foo_rx.recv(); }",
        );
        assert!(ops.iter().all(|o| o.inferred), "{ops:?}");
    }

    #[test]
    fn creation_binds_both_endpoints_and_names_by_stem() {
        let src = "let (take_tx, mut take_rx) = tokio::sync::mpsc::channel::<Take>(8);\ntake_tx.send(take).await?;\nwhile let Some(t) = take_rx.recv().await {}\n";
        let ops = collect_channel_ops(src);
        let names: Vec<(&str, &str)> = ops
            .iter()
            .map(|o| (o.op.as_str(), o.name.as_str()))
            .collect();
        assert_eq!(
            names,
            vec![
                ("create", "channel:take@1:1"),
                ("send", "channel:take@1:1"),
                ("recv", "channel:take@1:1"),
            ],
            "{ops:?}"
        );
        assert_eq!(ops[0].flavor, "mpsc");
        assert_eq!(ops[0].payload.as_deref(), Some("Take"));
        assert_eq!(ops[1].payload.as_deref(), Some("take"));
        assert!(ops.iter().all(|o| !o.inferred));
    }

    #[test]
    fn oneshot_await_and_typed_field_resolve() {
        let src = "struct Worker { done_tx: Option<oneshot::Sender<()>>, stop_rx: tokio::sync::oneshot::Receiver<Stop> }\nimpl Worker { fn run(&mut self) { if let Some(tx) = self.done_tx.take() { let _ = tx.send(()); } }\nasync fn wait(self) { let stop = self.stop_rx.await; } }\n";
        let ops = collect_channel_ops(src);
        let sends: Vec<&ChannelRef> = ops.iter().filter(|o| o.op == "send").collect();
        // `tx` is a bare sender not created here: unresolved, reported.
        assert_eq!(sends.len(), 1);
        assert_eq!(sends[0].name, "channel:?tx");
        let recvs: Vec<&ChannelRef> = ops.iter().filter(|o| o.op == "recv").collect();
        assert_eq!(recvs.len(), 1, "{ops:?}");
        assert!(recvs[0].name.starts_with("channel:stop@"));
        assert!(recvs[0].inferred);
        assert_eq!(recvs[0].flavor, "oneshot");
        assert_eq!(recvs[0].method.as_deref(), Some("await"));
    }

    #[test]
    fn cross_file_stems_remain_unresolved_observations() {
        let producer = collect_channel_ops(
            "fn push(&self, take: Take) { self.take_tx.try_send(take).ok(); }\n",
        );
        let consumer = collect_channel_ops(
            "async fn pump(mut take_rx: mpsc::Receiver<Take>) { for take in &mut take_rx {} }\n",
        );
        assert_eq!(producer.len(), 1);
        assert_eq!(producer[0].name, "channel:?self.take_tx");
        assert!(producer[0].inferred, "no creation or type in this file");
        assert_eq!(producer[0].flavor, "unknown");
        assert_eq!(consumer.len(), 1, "{consumer:?}");
        assert!(consumer[0].name.starts_with("channel:take@"));
        assert!(consumer[0].inferred, "type is not transport identity");
        assert_eq!(consumer[0].method.as_deref(), Some("for"));
    }

    #[test]
    fn foreign_send_and_next_are_not_channels() {
        let src = "let resp = client.get(url).send().await?;\nlet first = items.iter().next();\nself.state.await;\nfor x in list {}\n";
        assert!(collect_channel_ops(src).is_empty());
    }

    #[test]
    fn std_mpsc_and_anonymous_creation() {
        let src = "use std::sync::mpsc;\nlet (tx, rx) = mpsc::channel();\ntx.send(1).unwrap();\nlet v = rx.recv().unwrap();\n";
        let ops = collect_channel_ops(src);
        assert_eq!(ops.len(), 3, "{ops:?}");
        assert!(ops.iter().all(|o| o.flavor == "std_mpsc"));
        assert!(
            ops.iter().all(|o| o.name == "channel:std_mpsc@2:1"),
            "{ops:?}"
        );
    }
}
