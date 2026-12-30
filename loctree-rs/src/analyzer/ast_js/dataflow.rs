//! Scope-resolved IPC flow summaries. A parameter slot belongs to a particular
//! declaration; only an individual call can supply a literal to that slot.
use crate::types::{CommandRef, EventRef, FileAnalysis};
use oxc_allocator::Allocator;
use oxc_ast::{AstKind, ast::*};
use oxc_parser::Parser;
use oxc_semantic::{Semantic, SemanticBuilder};
use oxc_span::{GetSpan, SourceType};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub enum Callee {
    Local(u32),
    Imported(String, String),
}

#[derive(Clone, Debug)]
pub struct FlowSummary {
    pub module: String,
    pub function: String,
    pub binding: u32,
    // (parameter index, target, target argument index)
    pub forwards: Vec<(usize, Callee, usize)>,
}

#[derive(Default, Debug)]
pub struct PropagationReport {
    pub files_read: usize,
    pub resolved_calls: usize,
    pub resolved_events: usize,
}

/// A gathered cross-module constant reference: (file index, line, call
/// target, argument index, source spec, imported name, member key).
type ConstRef = (usize, usize, Callee, usize, String, String, Option<String>);

#[derive(Default)]
struct Module {
    functions: Vec<FlowSummary>,
    exports: HashMap<String, Callee>,
    stars: Vec<String>,
    literals: Vec<(usize, String, Callee, usize)>,
    /// Exported `const NAME = "value"` strings, by exported name.
    exported_constants: HashMap<String, String>,
    /// Exported read-only `const TABLE = { key: "value" }` tables.
    exported_tables: HashMap<String, HashMap<String, String>>,
    /// A call argument that reads an imported constant: the value lives in
    /// another module. (line, call target, argument index, source spec,
    /// imported name, member key).
    const_refs: Vec<(usize, Callee, usize, String, String, Option<String>)>,
}

fn binding(id: &IdentifierReference<'_>, sem: &Semantic<'_>) -> Option<u32> {
    let symbol = sem
        .scoping()
        .get_reference(id.reference_id.get()?)
        .symbol_id()?;
    (!sem.scoping().symbol_is_mutated(symbol)).then(|| sem.scoping().symbol_span(symbol).start)
}

fn property<'s, 'a>(expr: &'s Expression<'a>) -> Option<(&'s IdentifierReference<'a>, String)> {
    let (obj, key) = match expr.get_inner_expression() {
        Expression::StaticMemberExpression(m) => (&m.object, m.property.name.to_string()),
        Expression::ComputedMemberExpression(m) => {
            let Expression::StringLiteral(key) = m.expression.get_inner_expression() else {
                return None;
            };
            (&m.object, key.value.to_string())
        }
        _ => return None,
    };
    let Expression::Identifier(id) = obj.get_inner_expression() else {
        return None;
    };
    Some((id, key))
}

// A const binding does not freeze its object's properties. Accept tables
// only while all references read a member directly, with no writes or escape.
fn readonly_table(id: &BindingIdentifier<'_>, sem: &Semantic<'_>) -> bool {
    let Some(symbol) = id.symbol_id.get() else {
        return false;
    };
    let nodes = sem.nodes();
    sem.symbol_references(symbol).all(|reference| {
        let member = nodes.parent_node(reference.node_id());
        if !matches!(
            member.kind(),
            AstKind::StaticMemberExpression(_) | AstKind::ComputedMemberExpression(_)
        ) {
            return false;
        }
        match nodes.parent_kind(member.id()) {
            AstKind::AssignmentExpression(assign) => assign.left.span() != member.kind().span(),
            AstKind::UpdateExpression(_) | AstKind::UnaryExpression(_) => false,
            AstKind::CallExpression(call) => call.callee.span() != member.kind().span(),
            _ => true,
        }
    })
}

fn awaited<'s, 'a>(expr: &'s Expression<'a>) -> &'s Expression<'a> {
    match expr.get_inner_expression() {
        Expression::AwaitExpression(wait) => wait.argument.get_inner_expression(),
        expr => expr,
    }
}

fn dynamic_package<'s, 'a>(expr: &'s Expression<'a>) -> Option<&'s str> {
    let Expression::ImportExpression(import) = awaited(expr) else {
        return None;
    };
    let Expression::StringLiteral(name) = import.source.get_inner_expression() else {
        return None;
    };
    Some(name.value.as_str())
}

fn import_pattern(pattern: &BindingPattern<'_>, package: &str, imports: &mut HashMap<u32, Callee>) {
    if let BindingPattern::ObjectPattern(pattern) = pattern {
        for prop in &pattern.properties {
            if !prop.computed
                && let Some(local) = prop.value.get_binding_identifier()
                && let Some(name) = prop.key.static_name()
                && sink(package, &name).is_some()
            {
                imports.insert(
                    local.span.start,
                    Callee::Imported(package.into(), name.into_owned()),
                );
            }
        }
    } else if let Some(local) = pattern.get_binding_identifier() {
        imports.insert(
            local.span.start,
            Callee::Imported(package.into(), "*".into()),
        );
    }
}

/// Follow a lazy API import through an optional single-assignment cache and
/// a getter without mistaking arbitrary `getInvoke`-style helpers for Tauri IPC.
fn lazy_tauri_bindings(sem: &Semantic<'_>, imports: &mut HashMap<u32, Callee>) {
    let nodes = sem.nodes();
    for node in nodes.iter() {
        match node.kind() {
            AstKind::VariableDeclarator(var) if var.kind == VariableDeclarationKind::Const => {
                if let Some(package) = var.init.as_ref().and_then(dynamic_package) {
                    import_pattern(&var.id, package, imports);
                }
            }
            AstKind::CallExpression(call) => {
                if let Expression::StaticMemberExpression(member) =
                    call.callee.get_inner_expression()
                    && member.property.name == "then"
                    && let Some(package) = dynamic_package(&member.object)
                    && let Some(Argument::ArrowFunctionExpression(callback)) =
                        call.arguments.first()
                    && let Some(param) = callback.params.items.first()
                {
                    import_pattern(&param.pattern, package, imports);
                }
            }
            _ => {}
        }
    }
    let mut caches = HashMap::new();
    for node in nodes.iter() {
        let AstKind::AssignmentExpression(assign) = node.kind() else {
            continue;
        };
        if !assign.operator.is_assign() {
            continue;
        }
        let AssignmentTarget::AssignmentTargetIdentifier(cache) = &assign.left else {
            continue;
        };
        let Expression::Identifier(api) = assign.right.get_inner_expression() else {
            continue;
        };
        let Some(target) = binding(api, sem).and_then(|id| imports.get(&id)) else {
            continue;
        };
        let Some(symbol) = cache
            .reference_id
            .get()
            .and_then(|id| sem.scoping().get_reference(id).symbol_id())
        else {
            continue;
        };
        let AstKind::VariableDeclarator(decl) = sem.symbol_declaration(symbol).kind() else {
            continue;
        };
        if decl
            .init
            .as_ref()
            .is_some_and(|init| !matches!(init.get_inner_expression(), Expression::NullLiteral(_)))
            || sem
                .symbol_references(symbol)
                .filter(|r| r.is_write())
                .count()
                != 1
        {
            continue;
        }
        caches.insert(sem.scoping().symbol_span(symbol).start, target.clone());
    }
    let mut getters: HashMap<u32, Option<Callee>> = HashMap::new();
    for node in nodes.iter() {
        let AstKind::ReturnStatement(ret) = node.kind() else {
            continue;
        };
        let Some(owner) = nodes.ancestors(node.id()).find(|n| {
            matches!(
                n.kind(),
                AstKind::Function(_) | AstKind::ArrowFunctionExpression(_)
            )
        }) else {
            continue;
        };
        let AstKind::Function(function) = owner.kind() else {
            continue;
        };
        let Some(id) = &function.id else { continue };
        let target = ret.argument.as_ref().and_then(|expr| {
            let Expression::Identifier(value) = awaited(expr) else {
                return None;
            };
            let symbol = sem
                .scoping()
                .get_reference(value.reference_id.get()?)
                .symbol_id()?;
            let slot = sem.scoping().symbol_span(symbol).start;
            caches
                .get(&slot)
                .or_else(|| binding(value, sem).and_then(|id| imports.get(&id)))
                .cloned()
        });
        getters
            .entry(id.span.start)
            .and_modify(|previous| {
                if *previous != target {
                    *previous = None;
                }
            })
            .or_insert(target);
    }
    for node in nodes.iter() {
        let AstKind::VariableDeclarator(var) = node.kind() else {
            continue;
        };
        if var.kind != VariableDeclarationKind::Const {
            continue;
        }
        let (Some(local), Some(Expression::CallExpression(call))) = (
            var.id.get_binding_identifier(),
            var.init.as_ref().map(awaited),
        ) else {
            continue;
        };
        let Expression::Identifier(getter) = call.callee.get_inner_expression() else {
            continue;
        };
        if call.arguments.is_empty()
            && let Some(Some(target)) = binding(getter, sem).and_then(|id| getters.get(&id))
        {
            imports.insert(local.span.start, target.clone());
        }
    }
}

fn source_literal(
    expr: &Expression<'_>,
    sem: &Semantic<'_>,
    constants: &HashMap<(u32, Option<String>), String>,
) -> Option<String> {
    match expr.get_inner_expression() {
        Expression::StringLiteral(s) => Some(s.value.to_string()),
        Expression::TemplateLiteral(template)
            if template.expressions.is_empty() && template.quasis.len() == 1 =>
        {
            template.quasis[0]
                .value
                .cooked
                .as_ref()
                .map(ToString::to_string)
        }
        Expression::Identifier(id) => constants.get(&(binding(id, sem)?, None)).cloned(),
        other => {
            let (id, name) = property(other)?;
            constants.get(&(binding(id, sem)?, Some(name))).cloned()
        }
    }
}

fn parse(path: &str, source: &str) -> Module {
    let mut module = Module::default();
    let Ok(ty) = SourceType::from_path(Path::new(path)) else {
        return module;
    };
    let alloc = Allocator::default();
    let parsed = Parser::new(&alloc, source, ty).parse();
    if parsed.panicked || !parsed.errors.is_empty() {
        return module;
    }
    let built = SemanticBuilder::new().build(&parsed.program);
    let sem = built.semantic;
    let nodes = sem.nodes();
    let mut imports = HashMap::new();
    let mut constants = HashMap::new();
    let mut owners = HashMap::new();
    let mut parameters = HashMap::new();
    for node in nodes.iter() {
        match node.kind() {
            AstKind::ImportDeclaration(decl) if decl.import_kind != ImportOrExportKind::Type => {
                for spec in decl.specifiers.iter().flatten() {
                    let (local, name) = match spec {
                        ImportDeclarationSpecifier::ImportSpecifier(s)
                            if s.import_kind != ImportOrExportKind::Type =>
                        {
                            (&s.local, s.imported.name().to_string())
                        }
                        ImportDeclarationSpecifier::ImportDefaultSpecifier(s) => {
                            (&s.local, "default".into())
                        }
                        ImportDeclarationSpecifier::ImportNamespaceSpecifier(s) => {
                            (&s.local, "*".into())
                        }
                        _ => continue,
                    };
                    imports.insert(
                        local.span.start,
                        Callee::Imported(decl.source.value.to_string(), name),
                    );
                }
            }
            AstKind::VariableDeclarator(var) if var.kind == VariableDeclarationKind::Const => {
                let (Some(id), Some(init)) = (var.id.get_binding_identifier(), &var.init) else {
                    continue;
                };
                // `export const NAME = ...` carries no specifiers; register the
                // binding here so exported constants resolve across modules.
                if nodes
                    .ancestors(node.id())
                    .any(|ancestor| matches!(ancestor.kind(), AstKind::ExportNamedDeclaration(_)))
                {
                    module
                        .exports
                        .insert(id.name.to_string(), Callee::Local(id.span.start));
                }
                match init.get_inner_expression() {
                    Expression::StringLiteral(value) => {
                        constants.insert((id.span.start, None), value.value.to_string());
                    }
                    Expression::ObjectExpression(object) if readonly_table(id, &sem)
                        && object.properties.iter().all(|p| matches!(p, ObjectPropertyKind::ObjectProperty(p) if !p.computed
                            && matches!(p.value.get_inner_expression(), Expression::StringLiteral(_)))) => {
                        for prop in &object.properties {
                            let ObjectPropertyKind::ObjectProperty(p) = prop else {
                                continue;
                            };
                            if !p.computed
                                && let Some(key) = p.key.static_name()
                                && let Expression::StringLiteral(s) = p.value.get_inner_expression()
                            {
                                constants.insert(
                                    (id.span.start, Some(key.into_owned())),
                                    s.value.to_string(),
                                );
                            }
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        let (function_id, params) = match node.kind() {
            AstKind::Function(f) => (f.id.as_ref(), &f.params),
            AstKind::ArrowFunctionExpression(f) => (None, &f.params),
            _ => continue,
        };
        let variable = match nodes.parent_kind(node.id()) {
            AstKind::VariableDeclarator(v) => v.id.get_binding_identifier(),
            _ => None,
        };
        let (name, slot) = match variable.or(function_id) {
            Some(id) => (id.name.to_string(), id.span.start),
            None if matches!(
                nodes.parent_kind(node.id()),
                AstKind::ExportDefaultDeclaration(_)
            ) =>
            {
                ("default".into(), node.kind().span().start)
            }
            None => continue,
        };
        let index = module.functions.len();
        owners.insert(node.id(), index);
        for (i, p) in params.items.iter().enumerate() {
            if let Some(param) = p.pattern.get_binding_identifier() {
                parameters.insert(param.span.start, (index, i));
            }
        }
        module.functions.push(FlowSummary {
            module: path.into(),
            function: name.clone(),
            binding: slot,
            forwards: Vec::new(),
        });
        let mut ancestor = nodes.ancestors(node.id());
        if let Some(export) = ancestor.find(|n| {
            !matches!(
                n.kind(),
                AstKind::VariableDeclarator(_) | AstKind::VariableDeclaration(_)
            )
        }) {
            match export.kind() {
                AstKind::ExportNamedDeclaration(_) => {
                    module.exports.insert(name, Callee::Local(slot));
                }
                AstKind::ExportDefaultDeclaration(_) => {
                    module.exports.insert("default".into(), Callee::Local(slot));
                }
                _ => {}
            }
        }
    }
    let newlines: Vec<_> = source.match_indices('\n').map(|(i, _)| i).collect();
    lazy_tauri_bindings(&sem, &mut imports);
    for node in nodes.iter() {
        match node.kind() {
            AstKind::ExportAllDeclaration(decl)
                if decl.export_kind == ImportOrExportKind::Value && decl.exported.is_none() =>
            {
                module.stars.push(decl.source.value.to_string())
            }
            AstKind::ExportNamedDeclaration(decl)
                if decl.export_kind == ImportOrExportKind::Value =>
            {
                for spec in decl
                    .specifiers
                    .iter()
                    .filter(|s| s.export_kind == ImportOrExportKind::Value)
                {
                    let target = if let Some(src) = &decl.source {
                        Some(Callee::Imported(
                            src.value.to_string(),
                            spec.local.name().to_string(),
                        ))
                    } else if let ModuleExportName::IdentifierReference(id) = &spec.local {
                        binding(id, &sem)
                            .map(|slot| imports.get(&slot).cloned().unwrap_or(Callee::Local(slot)))
                    } else {
                        None
                    };
                    if let Some(target) = target {
                        module
                            .exports
                            .insert(spec.exported.name().to_string(), target);
                    }
                }
            }
            _ => {}
        }
        let AstKind::CallExpression(call) = node.kind() else {
            continue;
        };
        let target = match call.callee.get_inner_expression() {
            Expression::Identifier(id) => {
                let Some(slot) = binding(id, &sem) else {
                    continue;
                };
                imports.get(&slot).cloned().unwrap_or(Callee::Local(slot))
            }
            other => {
                let Some((id, member)) = property(other) else {
                    continue;
                };
                let Some(Callee::Imported(module, star)) =
                    binding(id, &sem).and_then(|b| imports.get(&b))
                else {
                    continue;
                };
                if star != "*" {
                    continue;
                }
                Callee::Imported(module.clone(), member)
            }
        };
        let owner = nodes
            .ancestors(node.id())
            .find_map(|ancestor| {
                if !matches!(
                    ancestor.kind(),
                    AstKind::Function(_) | AstKind::ArrowFunctionExpression(_)
                ) {
                    return None;
                }
                // React runs these callbacks on behalf of the containing hook.
                // A nested, uncalled function does not inherit that guarantee.
                if let AstKind::CallExpression(effect) = nodes.parent_kind(ancestor.id())
                    && let Expression::Identifier(id) = effect.callee.get_inner_expression()
                    && let Some(Callee::Imported(pkg, name)) =
                        binding(id, &sem).and_then(|b| imports.get(&b))
                    && pkg == "react"
                    && matches!(name.as_str(), "useEffect" | "useLayoutEffect")
                {
                    return None;
                }
                Some(owners.get(&ancestor.id()))
            })
            .flatten();
        let line = newlines.partition_point(|&offset| offset < call.span.start as usize) + 1;
        for (k, arg) in call.arguments.iter().enumerate() {
            let Some(expr) = arg.as_expression() else {
                continue;
            };
            if let Expression::Identifier(id) = expr.get_inner_expression()
                && let Some(&(scope, param)) = binding(id, &sem).and_then(|b| parameters.get(&b))
                && Some(&scope) == owner
            {
                module.functions[scope]
                    .forwards
                    .push((param, target.clone(), k));
            } else if let Some(value) = source_literal(expr, &sem, &constants) {
                module.literals.push((line, value, target.clone(), k));
            } else if let Some((spec, name, key)) = imported_const_ref(expr, &sem, &imports) {
                // The value lives in another module; resolved by the graph.
                module
                    .const_refs
                    .push((line, target.clone(), k, spec, name, key));
            }
        }
    }
    // Exported constants: `export { NAME }` registers Callee::Local(slot) in
    // the exports map; the slot keys the local constants gathered above.
    for (name, callee) in &module.exports {
        let Callee::Local(slot) = callee else {
            continue;
        };
        if let Some(value) = constants.get(&(*slot, None)) {
            module
                .exported_constants
                .insert(name.clone(), value.clone());
        }
        let table: HashMap<String, String> = constants
            .iter()
            .filter(|((s, key), _)| s == slot && key.is_some())
            .filter_map(|((_, key), value)| key.clone().map(|k| (k, value.clone())))
            .collect();
        if !table.is_empty() {
            module.exported_tables.insert(name.clone(), table);
        }
    }
    module
}

/// A call argument that reads an imported binding: `(source spec, imported
/// name, member key)`. A namespace member (`ns.CONST`) reads the export named
/// by the member itself.
fn imported_const_ref(
    expr: &Expression<'_>,
    sem: &Semantic<'_>,
    imports: &HashMap<u32, Callee>,
) -> Option<(String, String, Option<String>)> {
    match expr.get_inner_expression() {
        Expression::Identifier(id) => match binding(id, sem).and_then(|b| imports.get(&b))? {
            Callee::Imported(spec, name) if name != "*" => Some((spec.clone(), name.clone(), None)),
            _ => None,
        },
        other => {
            let (id, key) = property(other)?;
            match binding(id, sem).and_then(|b| imports.get(&b))? {
                Callee::Imported(spec, name) if name == "*" => Some((spec.clone(), key, None)),
                Callee::Imported(spec, name) => Some((spec.clone(), name.clone(), Some(key))),
                _ => None,
            }
        }
    }
}

pub fn summarize_module(rel_path: &str, source: &str) -> Vec<FlowSummary> {
    let module = parse(rel_path, source);
    module
        .functions
        .into_iter()
        .filter(|f| {
            module
                .exports
                .values()
                .any(|target| *target == Callee::Local(f.binding))
        })
        .collect()
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
enum Sink {
    Invoke,
    Emit,
    Listen,
}

/// The sink a Tauri API name reaches and the argument slot that carries the
/// command/event name (`emitTo(target, event, ..)` names the event at 1).
fn sink(package: &str, name: &str) -> Option<(Sink, usize)> {
    match (package, name) {
        ("@tauri-apps/api/core" | "@tauri-apps/api/tauri" | "tauri", "invoke") => {
            Some((Sink::Invoke, 0))
        }
        (
            "@tauri-apps/api/event" | "@tauri-apps/api/window" | "@tauri-apps/api/webviewWindow",
            "emit",
        ) => Some((Sink::Emit, 0)),
        (
            "@tauri-apps/api/event" | "@tauri-apps/api/window" | "@tauri-apps/api/webviewWindow",
            "emitTo",
        ) => Some((Sink::Emit, 1)),
        (
            "@tauri-apps/api/event" | "@tauri-apps/api/window" | "@tauri-apps/api/webviewWindow",
            "listen" | "once",
        ) => Some((Sink::Listen, 0)),
        _ => None,
    }
}

type Slots = BTreeMap<(usize, u32, usize), BTreeSet<Sink>>;

struct Graph {
    modules: HashMap<usize, Module>,
    paths: HashMap<(usize, String), usize>,
}

impl Graph {
    /// Re-export-only modules do not consume a parameter hop. Traverse their
    /// aliases with independent cycle detection before reading their importers.
    fn exports_flow(&self, file: usize, slots: &Slots) -> bool {
        let mut pending = vec![(file, None::<String>)];
        let mut visited = HashSet::new();
        while let Some((i, wanted)) = pending.pop() {
            if !visited.insert((i, wanted.clone())) {
                continue;
            }
            let matches = |name: &str| wanted.as_deref().is_none_or(|w| w == name);
            let mut imports = Vec::new();
            if let Some(module) = self.modules.get(&i) {
                for (name, target) in &module.exports {
                    if !matches(name) {
                        continue;
                    }
                    match target {
                        Callee::Local(id)
                            if slots
                                .range((i, *id, 0)..=(i, *id, usize::MAX))
                                .next()
                                .is_some() =>
                        {
                            return true;
                        }
                        Callee::Imported(src, export) => imports.push((src, Some(export.clone()))),
                        _ => {}
                    }
                }
            }
            if wanted.as_deref() != Some("default")
                && let Some(module) = self.modules.get(&i)
            {
                imports.extend(module.stars.iter().map(|src| (src, wanted.clone())));
            }
            for (src, symbol) in imports {
                if symbol.as_deref().map_or_else(
                    || {
                        ["invoke", "listen", "emit", "emitTo"]
                            .iter()
                            .any(|name| sink(src, name).is_some())
                    },
                    |name| sink(src, name).is_some(),
                ) {
                    return true;
                }
                if let Some(&j) = self.paths.get(&(i, src.clone())) {
                    pending.push((j, symbol));
                }
            }
        }
        false
    }

    fn targets(&self, file: usize, target: &Callee, arg: usize, slots: &Slots) -> BTreeSet<Sink> {
        let mut pending = vec![(file, target.clone())];
        let mut seen = HashSet::new();
        let mut sinks = BTreeSet::new();
        while let Some((i, callee)) = pending.pop() {
            if !seen.insert((i, callee.clone())) {
                continue;
            }
            match callee {
                Callee::Local(id) => {
                    if let Some(reached) = slots.get(&(i, id, arg)) {
                        sinks.extend(reached);
                    }
                }
                Callee::Imported(src, name) => {
                    if let Some((s, slot)) = sink(&src, &name) {
                        if arg == slot {
                            sinks.insert(s);
                        }
                        continue;
                    }
                    let Some(&j) = self.paths.get(&(i, src)) else {
                        continue;
                    };
                    if let Some(target) = self.modules.get(&j).and_then(|m| m.exports.get(&name)) {
                        pending.push((j, target.clone()));
                        continue;
                    }
                    if name != "default"
                        && let Some(module) = self.modules.get(&j)
                    {
                        pending.extend(
                            module
                                .stars
                                .iter()
                                .map(|src| (j, Callee::Imported(src.clone(), name.clone()))),
                        );
                    }
                }
            }
        }
        sinks
    }
}

pub fn propagate_ipc_calls(
    analyses: &mut [FileAnalysis],
    read: &dyn Fn(&str) -> Option<String>,
) -> PropagationReport {
    let mut report = PropagationReport::default();
    let mut graph = Graph {
        modules: HashMap::new(),
        paths: HashMap::new(),
    };
    let by_path: HashMap<_, _> = analyses
        .iter()
        .enumerate()
        .map(|(i, f)| (f.path.as_str(), i))
        .collect();
    let mut candidates = HashSet::new();
    let mut parents: HashMap<usize, Vec<usize>> = HashMap::new();
    for (i, f) in analyses.iter().enumerate() {
        for (src, resolved) in f
            .imports
            .iter()
            .filter(|e| e.kind != crate::types::ImportKind::Type)
            .map(|e| (&e.source_raw, &e.resolved_path))
            .chain(f.reexports.iter().map(|e| (&e.source, &e.resolved)))
        {
            if [
                "@tauri-apps/api/core",
                "@tauri-apps/api/tauri",
                "@tauri-apps/api/event",
                "@tauri-apps/api/window",
                "@tauri-apps/api/webviewWindow",
                "tauri",
            ]
            .contains(&src.as_str())
            {
                candidates.insert(i);
            }
            if let Some(&j) = resolved.as_ref().and_then(|p| by_path.get(p.as_str())) {
                graph.paths.insert((i, src.clone()), j);
                parents.entry(j).or_default().push(i);
            }
        }
    }
    let mut seen = HashSet::new();
    let mut slots = Slots::new();
    for hop in 0..=8 {
        loop {
            for i in candidates.drain() {
                if seen.insert(i)
                    && let Some(source) = read(&analyses[i].path)
                {
                    report.files_read += 1;
                    graph.modules.insert(i, parse(&analyses[i].path, &source));
                }
            }
            for &i in graph.modules.keys() {
                if graph.exports_flow(i, &slots)
                    && let Some(next) = parents.get(&i)
                {
                    candidates.extend(next.iter().copied().filter(|j| !seen.contains(j)));
                }
            }
            if candidates.is_empty() {
                break;
            }
        }
        if hop == 8 {
            break;
        }
        let mut gained = Slots::new();
        for (&i, module) in &graph.modules {
            for f in &module.functions {
                for (p, target, k) in &f.forwards {
                    let found = graph.targets(i, target, *k, &slots);
                    let key = (i, f.binding, *p);
                    for s in found {
                        if !slots.get(&key).is_some_and(|known| known.contains(&s)) {
                            gained.entry(key).or_default().insert(s);
                        }
                    }
                }
            }
        }
        for (key, values) in gained.iter() {
            slots.entry(*key).or_default().extend(values);
        }
        if gained.is_empty() {
            break;
        }
    }
    // Imported constants: the value lives in the exporting module. Walk the
    // import/re-export chain (bounded), loading modules on demand, and treat
    // a resolved value exactly like a literal at the referencing call site.
    let const_refs: Vec<ConstRef> = graph
        .modules
        .iter()
        .flat_map(|(&i, module)| {
            module
                .const_refs
                .iter()
                .map(move |(line, target, k, spec, name, key)| {
                    (
                        i,
                        *line,
                        target.clone(),
                        *k,
                        spec.clone(),
                        name.clone(),
                        key.clone(),
                    )
                })
        })
        .collect();
    let mut const_hits = Vec::new();
    for (i, line, target, k, spec, name, key) in const_refs {
        let mut cursor = (i, spec, name);
        let mut value = None;
        let mut visited = HashSet::new();
        for _ in 0..=8 {
            let (from, spec, name) = cursor;
            let Some(&j) = graph.paths.get(&(from, spec.clone())) else {
                break;
            };
            if !visited.insert((j, name.clone())) {
                break;
            }
            if seen.insert(j)
                && let Some(source) = read(&analyses[j].path)
            {
                report.files_read += 1;
                graph.modules.insert(j, parse(&analyses[j].path, &source));
            }
            let Some(module) = graph.modules.get(&j) else {
                break;
            };
            value = match &key {
                None => module.exported_constants.get(&name).cloned(),
                Some(prop) => module
                    .exported_tables
                    .get(&name)
                    .and_then(|table| table.get(prop))
                    .cloned(),
            };
            if value.is_some() {
                break;
            }
            match module.exports.get(&name) {
                Some(Callee::Imported(src, original)) => {
                    cursor = (j, src.clone(), original.clone());
                }
                _ => {
                    let next = module
                        .stars
                        .iter()
                        .find(|src| graph.paths.contains_key(&(j, (*src).clone())))
                        .cloned();
                    match next {
                        Some(src) => cursor = (j, src, name),
                        None => break,
                    }
                }
            }
        }
        if let Some(value) = value {
            const_hits.push((i, line, value, target, k));
        }
    }
    let mut hits = BTreeSet::new();
    for (&i, module) in &graph.modules {
        for (line, value, callee, k) in &module.literals {
            for sink in graph.targets(i, callee, *k, &slots) {
                hits.insert((i, *line, value.clone(), sink));
            }
        }
    }
    for (i, line, value, target, k) in const_hits {
        for sink in graph.targets(i, &target, k, &slots) {
            hits.insert((i, line, value.clone(), sink));
        }
    }
    for (i, line, value, sink) in hits {
        let file = &mut analyses[i];
        if let Some(inputs) = &mut file.scan_reuse {
            match sink {
                Sink::Invoke => {
                    inputs
                        .command_calls
                        .get_or_insert_with(|| file.command_calls.clone());
                }
                Sink::Listen => {
                    inputs
                        .event_listens
                        .get_or_insert_with(|| file.event_listens.clone());
                }
                Sink::Emit => {
                    inputs
                        .event_emits
                        .get_or_insert_with(|| file.event_emits.clone());
                }
            }
        }
        if sink == Sink::Invoke {
            let (plugin, name) = value
                .strip_prefix("plugin:")
                .and_then(|v| v.split_once('|'))
                .map_or((None, value.as_str()), |(ns, name)| {
                    (Some(ns.to_owned()), name)
                });
            if let Some(call) = file
                .command_calls
                .iter_mut()
                .find(|c| c.line == line && c.name == name && c.plugin_name == plugin)
            {
                if call.unconfirmed_import {
                    call.unconfirmed_import = false;
                    report.resolved_calls += 1;
                }
            } else {
                file.command_calls.push(CommandRef {
                    name: name.into(),
                    line,
                    plugin_name: plugin,
                    unconfirmed_import: false,
                    exposed_name: None,
                    payload: None,
                    generic_type: None,
                });
                report.resolved_calls += 1;
            }
        } else {
            let (events, kind) = if sink == Sink::Listen {
                (&mut file.event_listens, "listen_tauri_literal")
            } else {
                (&mut file.event_emits, "emit_tauri_literal")
            };
            if let Some(event) = events
                .iter_mut()
                .find(|e| e.line == line && e.name == value)
            {
                if !event.kind.contains("tauri") {
                    event.kind = kind.into();
                    report.resolved_events += 1;
                }
            } else {
                events.push(EventRef {
                    name: value,
                    line,
                    kind: kind.into(),
                    raw_name: None,
                    awaited: false,
                    payload: None,
                    receiver: None,
                    is_dynamic: false,
                });
                report.resolved_events += 1;
            }
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{ImportEntry, ImportKind};

    #[test]
    fn inter_file_calls_bind_their_own_slots_and_keep_sink_kind() {
        let inputs = [
            (
                "ipc.ts",
                "import { invoke as run } from '@tauri-apps/api/core'; import { listen } from '@tauri-apps/api/event'; const dispatch = (x:string) => run(x); export const helper = (x:string) => dispatch(x); export function useTauriEvent(n:string, cb:any) { listen(n, cb); }",
            ),
            (
                "api.ts",
                "import { forward as helper } from './barrel'; export function route(unused:string, name:string) { helper(name); }",
            ),
            (
                "ui.ts",
                "import { route } from './api'; import { useTauriEvent } from './ipc'; const names = { start: 'start_job' } as const; route('decoy', names.start); useTauriEvent('progress', () => {}); function unrelated(route:any) { route('ignore','wrong'); }",
            ),
            ("untouched.ts", "export const x = 1;"),
            ("barrel.ts", "export { helper as forward } from './ipc';"),
        ];
        let mut files: Vec<_> = inputs
            .iter()
            .map(|(p, _)| FileAnalysis::new((*p).into()))
            .collect();
        for (i, spec, path) in [
            (0, "@tauri-apps/api/core", None),
            (0, "@tauri-apps/api/event", None),
            (1, "./barrel", Some("barrel.ts")),
            (2, "./api", Some("api.ts")),
            (2, "./ipc", Some("ipc.ts")),
        ] {
            let mut import = ImportEntry::new(spec.into(), ImportKind::Static);
            import.resolved_path = path.map(str::to_owned);
            files[i].imports.push(import);
        }
        files[4].reexports.push(crate::types::ReexportEntry {
            source: "./ipc".into(),
            kind: crate::types::ReexportKind::Named(vec![("helper".into(), "forward".into())]),
            resolved: Some("ipc.ts".into()),
        });
        let read = |path: &str| {
            assert_ne!(path, "untouched.ts");
            inputs
                .iter()
                .find(|(p, _)| *p == path)
                .map(|(_, text)| text.to_string())
        };
        let report = propagate_ipc_calls(&mut files, &read);
        assert_eq!(report.files_read, 4);
        assert_eq!(files[2].command_calls.len(), 1);
        assert_eq!(files[2].command_calls[0].name, "start_job");
        assert_eq!(files[2].event_listens[0].name, "progress");
        assert_eq!(propagate_ipc_calls(&mut files, &read).resolved_calls, 0);
    }

    fn fixture(
        inputs: &[(&str, &str)],
        imports: &[(usize, &str, Option<&str>)],
    ) -> Vec<FileAnalysis> {
        let mut files: Vec<_> = inputs
            .iter()
            .map(|(p, _)| FileAnalysis::new((*p).into()))
            .collect();
        for &(i, spec, path) in imports {
            let mut import = ImportEntry::new(spec.into(), ImportKind::Static);
            import.resolved_path = path.map(str::to_owned);
            files[i].imports.push(import);
        }
        files
    }

    fn reader(inputs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |path: &str| {
            inputs
                .iter()
                .find(|(p, _)| *p == path)
                .map(|(_, text)| text.to_string())
        }
    }

    #[test]
    fn emit_to_names_the_event_at_argument_one() {
        static INPUTS: [(&str, &str); 1] = [(
            "ui.ts",
            "import { emitTo } from '@tauri-apps/api/event'; emitTo('main', 'job-done', {});",
        )];
        let mut files = fixture(&INPUTS, &[(0, "@tauri-apps/api/event", None)]);
        let report = propagate_ipc_calls(&mut files, &reader(&INPUTS));
        assert_eq!(report.resolved_events, 1);
        assert_eq!(files[0].event_emits.len(), 1);
        assert_eq!(
            files[0].event_emits[0].name, "job-done",
            "emitTo names the event at argument 1, not the window label at 0"
        );
    }

    #[test]
    fn imported_constant_table_resolves_across_modules() {
        static INPUTS: [(&str, &str); 2] = [
            (
                "ui.ts",
                "import { invoke } from '@tauri-apps/api/core'; import { COMMANDS } from './constants'; invoke(COMMANDS.run);",
            ),
            (
                "constants.ts",
                "export const COMMANDS = { run: 'run_job' } as const;",
            ),
        ];
        let mut files = fixture(
            &INPUTS,
            &[
                (0, "@tauri-apps/api/core", None),
                (0, "./constants", Some("constants.ts")),
            ],
        );
        let report = propagate_ipc_calls(&mut files, &reader(&INPUTS));
        assert_eq!(
            report.files_read, 2,
            "the constants module is read on demand"
        );
        assert_eq!(files[0].command_calls.len(), 1);
        assert_eq!(files[0].command_calls[0].name, "run_job");
    }

    #[test]
    fn imported_constant_follows_a_reexport_chain() {
        static INPUTS: [(&str, &str); 3] = [
            (
                "ui.ts",
                "import { emit } from '@tauri-apps/api/event'; import { EVT_DONE } from './barrel'; emit(EVT_DONE, {});",
            ),
            ("barrel.ts", "export { EVT_DONE } from './constants';"),
            ("constants.ts", "export const EVT_DONE = 'done';"),
        ];
        let mut files = fixture(
            &INPUTS,
            &[
                (0, "@tauri-apps/api/event", None),
                (0, "./barrel", Some("barrel.ts")),
                (1, "./constants", Some("constants.ts")),
            ],
        );
        files[1].reexports.push(crate::types::ReexportEntry {
            source: "./constants".into(),
            kind: crate::types::ReexportKind::Named(vec![("EVT_DONE".into(), "EVT_DONE".into())]),
            resolved: Some("constants.ts".into()),
        });
        let mut files2 = files.clone();
        let report = propagate_ipc_calls(&mut files2, &reader(&INPUTS));
        assert_eq!(report.resolved_events, 1);
        assert_eq!(files2[0].event_emits[0].name, "done");
    }

    #[test]
    fn local_shadow_wins_over_an_imported_constant() {
        static INPUTS: [(&str, &str); 2] = [
            (
                "ui.ts",
                "import { emit } from '@tauri-apps/api/event'; import { EVT } from './constants'; export function fire() { const EVT = 'local_evt'; emit(EVT, {}); }",
            ),
            ("constants.ts", "export const EVT = 'remote_evt';"),
        ];
        let mut files = fixture(
            &INPUTS,
            &[
                (0, "@tauri-apps/api/event", None),
                (0, "./constants", Some("constants.ts")),
            ],
        );
        let report = propagate_ipc_calls(&mut files, &reader(&INPUTS));
        assert_eq!(report.resolved_events, 1);
        assert_eq!(
            files[0].event_emits[0].name, "local_evt",
            "a scope-resolved local constant shadows the import"
        );
    }
}
