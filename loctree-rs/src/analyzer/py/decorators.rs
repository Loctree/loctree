//! Python decorator parsing and framework detection.
//!
//! Handles:
//! - Framework decorator detection (pytest, FastAPI, Flask, Django, etc.)
//! - Route decorator parsing for web frameworks
//! - Type extraction from decorator parameters (response_model, Depends, etc.)
//!
//! 𝚅𝚒𝚋𝚎𝚌𝚛𝚊𝚏𝚝𝚎𝚍. with AI Agents by Vetcoders (c)2024-2026 LibraxisAI

use super::super::link_inputs;
use super::helpers::{bytes_match_keyword, extract_ascii_ident};

/// Extract type names from decorator parameters.
/// Detects patterns like:
/// - response_model=ClassName
/// - response_model=List[ClassName]
/// - Depends(ClassName)
/// - Depends(get_func)
pub(super) fn extract_decorator_type_usages(line: &str, local_uses: &mut Vec<String>) {
    if !line.contains('(') {
        return;
    }
    const SKIP_IDENTS: &[&str] = &[
        "None",
        "True",
        "False",
        "str",
        "int",
        "float",
        "bool",
        "bytes",
        "list",
        "dict",
        "set",
        "tuple",
        "frozenset",
        "type",
        "object",
        "Any",
        "Union",
        "Optional",
        "List",
        "Dict",
        "Set",
        "Tuple",
        "Callable",
        "Sequence",
        "Mapping",
        "Iterable",
        "Iterator",
        "Type",
        "self",
        "cls",
    ];
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    while i < len {
        // Check for response_model= or response_class= using byte comparison
        if bytes_match_keyword(bytes, i, b"response_model=")
            || bytes_match_keyword(bytes, i, b"response_class=")
        {
            // Skip to after the '=' (both "response_model=" and "response_class=" are 15 chars)
            i += 15;
            while i < len && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            extract_type_from_decorator(line, &mut i, local_uses, SKIP_IDENTS);
            continue;
        }
        if bytes_match_keyword(bytes, i, b"Depends(") {
            i += 8;
            while i < len && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < len && (bytes[i].is_ascii_alphabetic() || bytes[i] == b'_') {
                let start = i;
                while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                let ident = extract_ascii_ident(bytes, start, i);
                if !ident.is_empty()
                    && !SKIP_IDENTS.contains(&ident.as_str())
                    && !local_uses.contains(&ident)
                {
                    local_uses.push(ident);
                }
            }
            continue;
        }
        i += 1;
    }
}

fn extract_type_from_decorator(
    line: &str,
    pos: &mut usize,
    local_uses: &mut Vec<String>,
    skip_idents: &[&str],
) {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let i = *pos;
    if i >= len || !(bytes[i].is_ascii_alphabetic() || bytes[i] == b'_') {
        return;
    }
    let start = i;
    let mut j = i;
    while j < len && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
        j += 1;
    }
    let ident = extract_ascii_ident(bytes, start, j);
    *pos = j;
    if j < len && bytes[j] == b'[' {
        j += 1;
        let mut bracket_depth = 1;
        while j < len && bracket_depth > 0 {
            match bytes[j] {
                b'[' => bracket_depth += 1,
                b']' => bracket_depth -= 1,
                _ if bytes[j].is_ascii_alphabetic() || bytes[j] == b'_' => {
                    let inner_start = j;
                    while j < len && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                        j += 1;
                    }
                    let inner_ident = extract_ascii_ident(bytes, inner_start, j);
                    if !inner_ident.is_empty()
                        && !skip_idents.contains(&inner_ident.as_str())
                        && !local_uses.contains(&inner_ident)
                    {
                        local_uses.push(inner_ident);
                    }
                    continue;
                }
                _ => {}
            }
            j += 1;
        }
        *pos = j;
    } else if !ident.is_empty()
        && !skip_idents.contains(&ident.as_str())
        && !local_uses.contains(&ident)
    {
        local_uses.push(ident);
    }
}

/// Check if a decorator line indicates a framework that "uses" the decorated function.
/// Returns true for pytest fixtures, CLI decorators, web route handlers, etc.
pub(super) fn is_framework_decorator(line: &str) -> bool {
    let lower = line.to_lowercase();

    // pytest fixtures and parametrize
    if lower.contains("@pytest.fixture")
        || lower.contains("@fixture")
        || lower.contains("@pytest.mark")
        || lower.contains("@pytest.parametrize")
    {
        return true;
    }

    // Click/Typer CLI
    if lower.contains(".command")
        || lower.contains("@click.")
        || lower.contains("@app.command")
        || lower.contains("@typer.")
    {
        return true;
    }

    // FastAPI routes (including websocket + custom *_router variables)
    if lower.contains("@app.get")
        || lower.contains("@app.post")
        || lower.contains("@app.put")
        || lower.contains("@app.delete")
        || lower.contains("@app.patch")
        || lower.contains("@app.head")
        || lower.contains("@app.options")
        || lower.contains("@app.websocket")
        || lower.contains("@app.api_route")
        || lower.contains("@router.get")
        || lower.contains("@router.post")
        || lower.contains("@router.put")
        || lower.contains("@router.delete")
        || lower.contains("@router.patch")
        || lower.contains("@router.head")
        || lower.contains("@router.options")
        || lower.contains("@router.websocket")
        || lower.contains("@router.api_route")
        || lower.contains("@api_router.")
        || lower.contains("_router.get(")
        || lower.contains("_router.post(")
        || lower.contains("_router.put(")
        || lower.contains("_router.delete(")
        || lower.contains("_router.patch(")
        || lower.contains("_router.websocket(")
        || lower.contains("_router.api_route(")
    {
        return true;
    }

    // Flask routes
    if lower.contains("@app.route")
        || lower.contains("@blueprint.route")
        || lower.contains(".route(")
    {
        return true;
    }

    // Celery tasks
    if lower.contains("@celery.task")
        || lower.contains("@app.task")
        || lower.contains("@shared_task")
    {
        return true;
    }

    // Django
    if lower.contains("@admin.register")
        || lower.contains("@receiver")
        || lower.contains("@login_required")
        || lower.contains("@permission_required")
    {
        return true;
    }

    // arq worker
    if lower.contains("@cron") || lower.contains("@func") {
        return true;
    }

    // rumps (macOS menu bar apps)
    if lower.contains("@rumps.") || lower.contains(".timer(") {
        return true;
    }

    // Generic callback/event patterns
    lower.contains("@on_event")
        || lower.contains("@event_handler")
        || lower.contains("@callback")
        || lower.contains("@hook")
        || lower.contains("@register")
}

/// Inspect decorators and stdlib HTTP handlers attached to functions, never
/// decorator-like string text.
pub(super) fn collect_python_call_sites(
    source: &str,
    root: &std::path::Path,
    analysis: &mut crate::types::FileAnalysis,
) {
    if !source.contains('@')
        && !source.contains("lifespan")
        && !source.contains("run_path")
        && !source.contains("spec_from_file_location")
        && !source.contains("BaseHTTPRequestHandler")
        && !source.contains("SimpleHTTPRequestHandler")
        && !source.contains("APIRouter")
    {
        return;
    }
    let Ok(parsed) =
        loctree_ast::Parsers::new_default().parse_language("python", source.as_bytes())
    else {
        return;
    };

    let router_prefixes = collect_router_prefixes(parsed.tree.root_node(), source);

    let mut nodes = vec![parsed.tree.root_node()];
    while let Some(node) = nodes.pop() {
        if node.kind() == "call" && !node.has_error() {
            collect_loader_or_lifespan(node, source, root, analysis);
        }
        if node.kind() == "class_definition" && !node.has_error() {
            collect_base_http_handler_routes(node, source, analysis);
        }
        if node.kind() == "decorated_definition"
            && let Some(definition) = node.child_by_field_name("definition")
            && definition.kind() == "function_definition"
            && let Some(name) = definition.child_by_field_name("name")
        {
            let mut cursor = node.walk();
            for decorator in node
                .named_children(&mut cursor)
                .filter(|node| node.kind() == "decorator")
            {
                if let Some(mut route) = parse_route_decorator(decorator, source, &router_prefixes)
                {
                    route.name = Some(source[name.byte_range()].to_string());
                    analysis.routes.push(route);
                }
            }
        }
        let mut cursor = node.walk();
        nodes.extend(node.named_children(&mut cursor));
    }
    analysis.routes.sort_by_key(|route| route.line);
}

/// Collect `router_var = APIRouter(prefix="/...")` and intra-file
/// `app.include_router(router_var, prefix="/...")` prefix mappings.
fn collect_router_prefixes(
    root_node: tree_sitter::Node<'_>,
    source: &str,
) -> std::collections::HashMap<String, String> {
    let mut prefixes = std::collections::HashMap::new();
    let mut pending = vec![root_node];
    let mut includes: Vec<(String, String)> = Vec::new();

    while let Some(node) = pending.pop() {
        if node.kind() == "assignment"
            && !node.has_error()
            && let (Some(left), Some(right)) = (
                node.child_by_field_name("left"),
                node.child_by_field_name("right"),
            )
            && left.kind() == "identifier"
            && right.kind() == "call"
            && let Some(callee) = right.child_by_field_name("function")
        {
            let callee_name = &source[callee.byte_range()];
            let is_router_ctor = matches!(
                callee_name,
                "APIRouter" | "fastapi.APIRouter" | "FastAPI" | "fastapi.FastAPI"
            ) || callee_name.ends_with(".APIRouter");
            let is_blueprint = callee_name == "Blueprint" || callee_name.ends_with(".Blueprint");
            if is_router_ctor || is_blueprint {
                let var = source[left.byte_range()].to_string();
                let prefix_kw = if is_blueprint { "url_prefix" } else { "prefix" };
                let prefix = right
                    .child_by_field_name("arguments")
                    .and_then(|args| extract_call_keyword_string(args, source, prefix_kw))
                    .unwrap_or_default();
                prefixes.insert(var, prefix);
            }
        } else if node.kind() == "call"
            && !node.has_error()
            && let Some(callee) = node.child_by_field_name("function")
            && callee.kind() == "attribute"
            && let Some(attr) = callee.child_by_field_name("attribute")
            && &source[attr.byte_range()] == "include_router"
            && let Some(args) = node.child_by_field_name("arguments")
            && let Some((target_expr, mount_prefix)) = parse_include_router_args(args, source)
        {
            includes.push((target_expr, mount_prefix));
        }

        let mut cursor = node.walk();
        pending.extend(node.named_children(&mut cursor));
    }

    // Apply intra-file `include_router` prefixes when the target variable lives
    // in the same file.
    for (target, mount_prefix) in includes {
        let var = target.rsplit('.').next().unwrap_or(&target);
        if let Some(existing) = prefixes.get_mut(var) {
            *existing =
                crate::analyzer::swift::swift_routes::join_route_paths(&mount_prefix, existing);
        }
    }

    prefixes
}

/// Extract `(router_expr, prefix)` from `app.include_router(...)` calls in a
/// Python source file (for 2-level cross-file FastAPI prefix composition).
pub(crate) fn extract_include_router_mounts(source: &str) -> Vec<(String, String)> {
    if !source.contains("include_router") {
        return Vec::new();
    }
    let Ok(parsed) =
        loctree_ast::Parsers::new_default().parse_language("python", source.as_bytes())
    else {
        return Vec::new();
    };
    let mut mounts = Vec::new();
    let mut stack = vec![parsed.tree.root_node()];
    while let Some(node) = stack.pop() {
        if node.kind() == "call"
            && !node.has_error()
            && let Some(callee) = node.child_by_field_name("function")
            && callee.kind() == "attribute"
            && let Some(attr) = callee.child_by_field_name("attribute")
            && &source[attr.byte_range()] == "include_router"
            && let Some(args) = node.child_by_field_name("arguments")
            && let Some(pair) = parse_include_router_args(args, source)
        {
            mounts.push(pair);
        }
        let mut cursor = node.walk();
        stack.extend(node.named_children(&mut cursor));
    }
    mounts
}

/// Extract `router_var = APIRouter(prefix=...)` definitions from a Python file.
pub(crate) fn extract_api_router_prefixes(
    source: &str,
) -> std::collections::HashMap<String, String> {
    if !source.contains("APIRouter") && !source.contains("Blueprint") {
        return std::collections::HashMap::new();
    }
    let Ok(parsed) =
        loctree_ast::Parsers::new_default().parse_language("python", source.as_bytes())
    else {
        return std::collections::HashMap::new();
    };
    collect_router_prefixes(parsed.tree.root_node(), source)
}

fn parse_include_router_args(
    args: tree_sitter::Node<'_>,
    source: &str,
) -> Option<(String, String)> {
    let mut cursor = args.walk();
    let mut router_expr: Option<String> = None;
    let mut prefix: Option<String> = None;
    let mut positional = 0usize;
    for arg in args.named_children(&mut cursor) {
        if arg.kind() == "comment" {
            continue;
        }
        if arg.kind() == "keyword_argument" {
            let name = arg.child_by_field_name("name")?;
            let value = arg.child_by_field_name("value")?;
            match &source[name.byte_range()] {
                "router" => router_expr = Some(source[value.byte_range()].trim().to_string()),
                "prefix" => prefix = python_route_literal(value, source),
                _ => {}
            }
        } else {
            if positional == 0 {
                router_expr = Some(source[arg.byte_range()].trim().to_string());
            }
            positional += 1;
        }
    }
    Some((router_expr?, prefix.unwrap_or_default()))
}

fn extract_call_keyword_string(
    args: tree_sitter::Node<'_>,
    source: &str,
    keyword: &str,
) -> Option<String> {
    let mut cursor = args.walk();
    for arg in args.named_children(&mut cursor) {
        if arg.kind() == "keyword_argument"
            && let (Some(name), Some(value)) = (
                arg.child_by_field_name("name"),
                arg.child_by_field_name("value"),
            )
            && &source[name.byte_range()] == keyword
        {
            return python_route_literal(value, source);
        }
    }
    None
}

/// Extract routes from `BaseHTTPRequestHandler` / `SimpleHTTPRequestHandler`
/// subclasses (`do_GET`, `do_POST`, `do_PUT`, `do_DELETE`, `do_PATCH`).
fn collect_base_http_handler_routes(
    class_node: tree_sitter::Node<'_>,
    source: &str,
    analysis: &mut crate::types::FileAnalysis,
) {
    let Some(supers) = class_node.child_by_field_name("superclasses") else {
        return;
    };
    let super_text = &source[supers.byte_range()];
    if !super_text.contains("BaseHTTPRequestHandler")
        && !super_text.contains("SimpleHTTPRequestHandler")
    {
        return;
    }
    let Some(body) = class_node.child_by_field_name("body") else {
        return;
    };
    let mut cursor = body.walk();
    for item in body.named_children(&mut cursor) {
        if item.kind() != "function_definition" {
            continue;
        }
        let Some(fn_name_node) = item.child_by_field_name("name") else {
            continue;
        };
        let fn_name = &source[fn_name_node.byte_range()];
        let Some(http_method) = fn_name.strip_prefix("do_") else {
            continue;
        };
        if !matches!(
            http_method,
            "GET" | "POST" | "PUT" | "DELETE" | "PATCH" | "HEAD" | "OPTIONS"
        ) {
            continue;
        }
        let mut extracted_paths: Vec<(String, usize)> = Vec::new();
        let mut fn_stack = vec![item];
        while let Some(n) = fn_stack.pop() {
            if n.kind() == "comparison_operator" {
                let text = &source[n.byte_range()];
                if text.contains("path") {
                    let mut c = n.walk();
                    for child in n.named_children(&mut c) {
                        if let Some(lit) = python_route_literal(child, source)
                            && lit.starts_with('/')
                        {
                            extracted_paths.push((
                                crate::analyzer::swift::swift_routes::normalize_route_path(&lit),
                                n.start_position().row + 1,
                            ));
                        }
                    }
                }
            } else if n.kind() == "call"
                && let Some(callee) = n.child_by_field_name("function")
                && callee.kind() == "attribute"
                && let Some(attr) = callee.child_by_field_name("attribute")
                && matches!(
                    &source[attr.byte_range()],
                    "startswith" | "endswith" | "match"
                )
                && let Some(obj) = callee.child_by_field_name("object")
                && source[obj.byte_range()].contains("path")
                && let Some(args) = n.child_by_field_name("arguments")
            {
                let mut c = args.walk();
                for arg in args.named_children(&mut c) {
                    if let Some(lit) = python_route_literal(arg, source)
                        && lit.starts_with('/')
                    {
                        extracted_paths.push((
                            crate::analyzer::swift::swift_routes::normalize_route_path(&lit),
                            n.start_position().row + 1,
                        ));
                    }
                }
            }
            let mut c = n.walk();
            fn_stack.extend(n.named_children(&mut c));
        }

        if extracted_paths.is_empty() {
            analysis.routes.push(crate::types::RouteInfo {
                framework: "stdlib_http".to_string(),
                method: http_method.to_string(),
                path: Some("/".to_string()),
                name: Some(fn_name.to_string()),
                line: fn_name_node.start_position().row + 1,
            });
        } else {
            extracted_paths.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
            extracted_paths.dedup_by(|a, b| a.0 == b.0 && a.1 == b.1);
            for (path, line) in extracted_paths {
                analysis.routes.push(crate::types::RouteInfo {
                    framework: "stdlib_http".to_string(),
                    method: http_method.to_string(),
                    path: Some(path),
                    name: Some(fn_name.to_string()),
                    line,
                });
            }
        }
    }
}

fn collect_loader_or_lifespan(
    call: tree_sitter::Node<'_>,
    source: &str,
    root: &std::path::Path,
    analysis: &mut crate::types::FileAnalysis,
) {
    use crate::types::{ImportEntry, ImportKind, ImportResolutionKind};

    let (Some(callee), Some(args)) = (
        call.child_by_field_name("function"),
        call.child_by_field_name("arguments"),
    ) else {
        return;
    };
    let (position, keyword) = match &source[callee.byte_range()] {
        "FastAPI" | "fastapi.FastAPI" | "Starlette" | "starlette.applications.Starlette" => {
            (usize::MAX, "lifespan")
        }
        "runpy.run_path" => (0, "path_name"),
        "importlib.util.spec_from_file_location" => (1, "location"),
        _ => return,
    };
    let mut cursor = args.walk();
    let mut positional = 0;
    for arg in args.named_children(&mut cursor) {
        let value = match arg.kind() {
            "comment" => continue,
            "keyword_argument" => {
                if !arg
                    .child_by_field_name("name")
                    .is_some_and(|n| &source[n.byte_range()] == keyword)
                {
                    continue;
                }
                let Some(v) = arg.child_by_field_name("value") else {
                    continue;
                };
                v
            }
            _ => {
                positional += 1;
                if positional - 1 != position {
                    continue;
                }
                arg
            }
        };
        if keyword == "lifespan" {
            match value.kind() {
                "identifier" => analysis
                    .local_uses
                    .push(source[value.byte_range()].to_owned()),
                // A dotted callable credits both forms: the full path and the
                // base object it is read from
                "attribute" => {
                    let text = &source[value.byte_range()];
                    if let Some(base) = text.split('.').next() {
                        analysis.local_uses.push(base.to_owned());
                    }
                    analysis.local_uses.push(text.to_owned());
                }
                _ => {}
            }
        } else if let Some(literal) = python_route_literal(value, source) {
            let mut entry = ImportEntry::new(literal.clone(), ImportKind::Dynamic);
            entry.line = Some(call.start_position().row + 1);
            entry.is_bare = false;
            entry.resolution = ImportResolutionKind::Dynamic;
            // Relative loader arguments resolve next to the calling file
            // first, then against the scan root as the launch directory
            // Both stay confined to the root.
            let beside = std::path::Path::new(&analysis.path)
                .parent()
                .filter(|dir| !dir.as_os_str().is_empty())
                .map(|dir| root.join(dir).join(&literal));
            for candidate in beside.into_iter().chain([root.join(&literal)]) {
                if link_inputs::is_file(&candidate)
                    && link_inputs::canonicalize(&candidate).is_ok()
                    && let Ok(path) = crate::fs_utils::SanitizedPath::within(root, &candidate)
                    && let Ok(base) = root.canonicalize()
                    && let Ok(relative) = path.as_path().strip_prefix(base)
                {
                    entry.resolved_path = Some(relative.to_string_lossy().into_owned());
                    entry.resolution = ImportResolutionKind::Local;
                    break;
                }
            }
            analysis
                .dynamic_imports
                .push(entry.resolved_path.clone().unwrap_or(literal));
            analysis.imports.push(entry);
        }
        break;
    }
}

fn parse_route_decorator(
    decorator: tree_sitter::Node<'_>,
    source: &str,
    router_prefixes: &std::collections::HashMap<String, String>,
) -> Option<crate::types::RouteInfo> {
    let call = decorator.named_child(0)?;
    if call.kind() != "call" || call.has_error() {
        return None;
    }
    let callee = call.child_by_field_name("function")?;
    if callee.kind() != "attribute" {
        return None;
    }
    let object = callee.child_by_field_name("object")?;
    let attribute = callee.child_by_field_name("attribute")?;
    let receiver = &source[object.byte_range()];
    let method = &source[attribute.byte_range()];
    let is_fastapi_receiver = matches!(receiver, "app" | "router" | "api_router")
        || router_prefixes.contains_key(receiver)
        || receiver.ends_with("_router")
        || receiver.ends_with("router");
    let framework = if method == "route" {
        // Flask's existing receiver-name-independent .route convention.
        "flask"
    } else if is_fastapi_receiver
        && matches!(
            method,
            "get"
                | "post"
                | "put"
                | "delete"
                | "patch"
                | "head"
                | "options"
                | "trace"
                | "websocket"
                | "api_route"
        )
    {
        "fastapi"
    } else {
        return None;
    };
    let arguments = call.child_by_field_name("arguments")?;
    let mut cursor = arguments.walk();
    let mut path = None;
    let mut methods = None;
    let mut positional = 0;
    for argument in arguments.named_children(&mut cursor) {
        if argument.kind() == "comment" {
            continue;
        }
        if argument.kind() == "keyword_argument" {
            let name = argument.child_by_field_name("name")?;
            let value = argument.child_by_field_name("value")?;
            match &source[name.byte_range()] {
                "path" if framework == "fastapi" => {
                    path = Some(python_route_literal(value, source)?)
                }
                "rule" if framework == "flask" => path = Some(python_route_literal(value, source)?),
                "methods" if matches!(framework, "flask" | "fastapi") => {
                    if !matches!(value.kind(), "list" | "tuple") {
                        return None;
                    }
                    let mut cursor = value.walk();
                    let values: Option<Vec<_>> = value
                        .named_children(&mut cursor)
                        .filter(|node| node.kind() != "comment")
                        .map(|node| {
                            python_route_literal(node, source).map(|method| method.to_uppercase())
                        })
                        .collect();
                    let values = values?;
                    if values.is_empty() {
                        return None;
                    }
                    methods = Some(values.join(","));
                }
                _ => {}
            }
        } else {
            if positional == 0 {
                path = Some(python_route_literal(argument, source)?);
            }
            positional += 1;
        }
    }
    let subpath = path?;
    let router_prefix = router_prefixes
        .get(receiver)
        .map(String::as_str)
        .unwrap_or("");
    let composed_path =
        crate::analyzer::swift::swift_routes::join_route_paths(router_prefix, &subpath);
    let method_label = if framework == "flask" {
        methods.unwrap_or_else(|| "route".to_string())
    } else if method == "api_route" {
        methods.unwrap_or_else(|| "ANY".to_string())
    } else {
        method.to_uppercase()
    };
    Some(crate::types::RouteInfo {
        framework: framework.to_string(),
        method: method_label,
        path: Some(composed_path),
        name: None,
        line: decorator.start_position().row + 1,
    })
}

fn python_route_literal(node: tree_sitter::Node<'_>, source: &str) -> Option<String> {
    if node.kind() != "string" || node.has_error() {
        return None;
    }
    let text = &source[node.byte_range()];
    let quote = text.find(['\'', '"'])?;
    let prefix = text[..quote].to_ascii_lowercase();
    if !matches!(prefix.as_str(), "" | "r" | "u") {
        return None;
    }
    let delimiter = if text[quote..].starts_with("\"\"\"") || text[quote..].starts_with("'''") {
        3
    } else {
        1
    };
    let body = &text[quote + delimiter..text.len() - delimiter];
    if prefix == "r" || !body.contains('\\') {
        return Some(body.to_string());
    }
    // Decode the common literal escapes; dynamic/interpolated strings stay out.
    let mut value = String::new();
    let mut chars = body.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            value.push(ch);
            continue;
        }
        match chars.next()? {
            '\\' => value.push('\\'),
            '\'' => value.push('\''),
            '"' => value.push('"'),
            'n' => value.push('\n'),
            'r' => value.push('\r'),
            't' => value.push('\t'),
            '\n' => {}
            _ => return None,
        }
    }
    Some(value)
}
