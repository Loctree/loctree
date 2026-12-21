//! Scope-local Python import diagnostics for source buffers.
use crate::fs_utils::{SanitizedPath, read_dir_within};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};

use tree_sitter::Node;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LegbFinding {
    pub rule: &'static str,
    pub reason: &'static str,
    pub name: String,
    /// 1-based read or failing import site.
    pub line: usize,
    pub import_line: usize,
}

struct Binding<'a> {
    local: &'a str,
    module: &'a str,
    member: Option<&'a str>,
    line: usize,
    offset: usize,
}

fn imports<'a>(node: Node<'_>, source: &'a str) -> Vec<Binding<'a>> {
    let from = node
        .child_by_field_name("module_name")
        .map(|n| &source[n.byte_range()]);
    let mut cursor = node.walk();
    node.children_by_field_name("name", &mut cursor)
        .map(|child| {
            let name = &source[child
                .child_by_field_name("name")
                .unwrap_or(child)
                .byte_range()];
            let alias = child
                .child_by_field_name("alias")
                .map(|n| &source[n.byte_range()]);
            Binding {
                local: alias.unwrap_or_else(|| name.split('.').next().unwrap_or(name)),
                module: from.unwrap_or(name),
                member: from.map(|_| name),
                line: node.start_position().row + 1,
                offset: node.start_byte(),
            }
        })
        .collect()
}

fn definition_name<'a>(node: Node<'_>, source: &'a str) -> Option<&'a str> {
    let item = node.child_by_field_name("definition").unwrap_or(node);
    item.child_by_field_name("name")
        .map(|n| &source[n.byte_range()])
}

/// Evidence from a regular package on disk only. An unresolved external
/// dependency, a namespace package, or an unreadable directory is unknown.
struct WorkspaceFile<'a> {
    root: &'a Path,
    file: PathBuf,
}

impl WorkspaceFile<'_> {
    fn in_root(&self, path: &Path) -> Option<SanitizedPath> {
        SanitizedPath::within(self.root, path).ok()
    }

    fn file_exists(&self, path: &Path) -> bool {
        self.in_root(path).is_some_and(|p| p.as_path().is_file())
    }
}

fn local_module_base(workspace: &WorkspaceFile<'_>, module: &str) -> Option<PathBuf> {
    let parent = workspace
        .file
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let dots = module.len() - module.trim_start_matches('.').len();
    let mut base = workspace.in_root(parent)?.as_path().to_owned();
    if dots > 0 {
        if !workspace.file_exists(&base.join("__init__.py")) {
            return None;
        }
        for _ in 1..dots {
            base = base.parent()?.to_owned();
            if !workspace.file_exists(&base.join("__init__.py")) {
                return None;
            }
        }
        let suffix = module[dots..].replace('.', "/");
        return Some(base.join(suffix));
    }
    while workspace.file_exists(&base.join("__init__.py")) {
        base = workspace.in_root(base.parent()?)?.as_path().to_owned();
    }
    let head = module.split('.').next()?;
    if !workspace.file_exists(&base.join(head).join("__init__.py"))
        && !workspace.file_exists(&base.join(head).with_extension("py"))
    {
        return None;
    }
    Some(base.join(module.replace('.', "/")))
}

fn absent_child(workspace: &WorkspaceFile<'_>, path: &Path) -> bool {
    let (Some(parent), Some(stem)) = (path.parent(), path.file_name().and_then(|s| s.to_str()))
    else {
        return false;
    };
    if !workspace.file_exists(&parent.join("__init__.py")) {
        return false;
    }
    let prefix = format!("{stem}.");
    let Ok(mut entries) = read_dir_within(workspace.root, parent) else {
        return false;
    };
    entries.all(|entry| {
        entry.ok().is_some_and(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            name != stem && !name.starts_with(&prefix)
        })
    })
}

/// Some(true) is a proven binding, Some(false) is a missing workspace
/// target. Open module namespaces and failed reads provide no evidence.
fn target_present(binding: &Binding<'_>, workspace: &WorkspaceFile<'_>) -> Option<bool> {
    let base = local_module_base(workspace, binding.module)?;
    let is_package = workspace
        .in_root(&base)
        .is_some_and(|p| p.as_path().is_dir());
    let module_file = if is_package {
        base.join("__init__.py")
    } else {
        base.with_extension("py")
    };
    if !workspace.file_exists(&module_file) {
        return absent_child(workspace, &base).then_some(false);
    }
    let Some(member) = binding.member else {
        return Some(true);
    };
    if member.starts_with("__") {
        return None;
    }
    if is_package {
        let child = base.join(member);
        if workspace.file_exists(&child.with_extension("py"))
            || workspace.file_exists(&child.join("__init__.py"))
        {
            return Some(true);
        }
        if !absent_child(workspace, &child) {
            return None;
        }
    }
    // Use the dead-export source review budget for this secondary source.
    const MAX_MODULE_BYTES: u64 = 2 * 1024 * 1024;
    let path = workspace.in_root(&module_file)?;
    let handle = std::fs::File::open(path.as_path()).ok()?;
    let metadata = handle.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > MAX_MODULE_BYTES {
        return None;
    }
    let mut text = String::new();
    handle
        .take(MAX_MODULE_BYTES + 1)
        .read_to_string(&mut text)
        .ok()?;
    if text.len() as u64 > MAX_MODULE_BYTES {
        return None;
    }
    let parsed = loctree_ast::Parsers::default()
        .parse_language("python", text.as_bytes())
        .ok()?;
    let root = parsed.tree.root_node();
    if root.has_error() {
        return None;
    }
    let mut closed = true;
    let mut cursor = root.walk();
    for n in root.named_children(&mut cursor) {
        match n.kind() {
            "decorated_definition" | "function_definition" | "class_definition" => {
                let name = definition_name(n, &text)?;
                if name == member {
                    return Some(true);
                }
                closed &= name != "__getattr__" && n.kind() != "decorated_definition";
            }
            "pass_statement" | "comment" => {}
            "expression_statement" => {
                let expr = n.named_child(0)?;
                if expr.kind() == "string" {
                    continue;
                }
                if expr.kind() == "assignment"
                    && let Some(lhs) = expr.child_by_field_name("left")
                    && lhs.kind() == "identifier"
                    && let Some(rhs) = expr.child_by_field_name("right")
                {
                    if &text[lhs.byte_range()] == member {
                        return Some(true);
                    }
                    if matches!(
                        rhs.kind(),
                        "integer" | "float" | "string" | "true" | "false" | "none"
                    ) {
                        continue;
                    }
                }
                closed = false;
            }
            _ => closed = false,
        }
    }
    closed.then_some(false)
}

fn walk<'tree>(root: Node<'tree>, mut visit: impl FnMut(Node<'tree>) -> bool) {
    let mut cursor = root.walk();
    loop {
        if visit(cursor.node()) && cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return;
            }
        }
    }
}

fn analyze_scope(
    function: Node<'_>,
    source: &str,
    workspace: &WorkspaceFile<'_>,
    module_names: &HashSet<&str>,
    findings: &mut Vec<LegbFinding>,
) {
    let Some(body) = function.child_by_field_name("body") else {
        return;
    };
    let mut bound = HashSet::new();
    let mut exempt = HashSet::new();
    let mut reads = HashMap::new();
    let mut declarations = Vec::new();
    if let Some(params) = function.child_by_field_name("parameters") {
        let mut cursor = params.walk();
        for p in params.named_children(&mut cursor) {
            let name = p
                .child_by_field_name("name")
                .or_else(|| p.named_child(0))
                .unwrap_or(p);
            bound.insert(&source[name.byte_range()]);
        }
    }
    walk(body, |n| {
        match n.kind() {
            "function_definition" | "class_definition" | "decorated_definition" => {
                if let Some(name) = definition_name(n, source) {
                    bound.insert(name);
                }
                return false;
            }
            "lambda"
            | "list_comprehension"
            | "dictionary_comprehension"
            | "set_comprehension"
            | "generator_expression" => return false,
            "nonlocal_statement" | "global_statement" => {
                let mut cursor = n.walk();
                exempt.extend(
                    n.named_children(&mut cursor)
                        .map(|c| &source[c.byte_range()]),
                );
                return false;
            }
            "import_statement" | "import_from_statement" => {
                for b in imports(n, source) {
                    bound.insert(b.local);
                    declarations.push(b);
                }
                return false;
            }
            "identifier" => {
                let Some(parent) = n.parent() else {
                    return false;
                };
                let name = &source[n.byte_range()];
                let is_field = |field| parent.child_by_field_name(field) == Some(n);
                if (matches!(parent.kind(), "assignment" | "for_statement") && is_field("left"))
                    || (parent.kind() == "named_expression" && is_field("name"))
                    || parent.kind() == "as_pattern_target"
                {
                    if parent.kind() != "assignment"
                        || parent.child_by_field_name("right").is_some()
                    {
                        bound.insert(name);
                    }
                } else if !(bound.contains(name)
                    || parent.kind() == "attribute" && is_field("attribute")
                    || parent.kind() == "keyword_argument" && is_field("name"))
                {
                    reads
                        .entry(name)
                        .or_insert((n.start_byte(), n.start_position().row + 1));
                }
            }
            _ => {}
        }
        true
    });
    let mut reported = HashSet::new();
    for b in declarations {
        if exempt.contains(b.local) {
            continue;
        }
        let mut emit = |reason, line| {
            if reported.insert((b.local, reason, line)) {
                findings.push(LegbFinding {
                    rule: "py/legb-shadowed-import",
                    reason,
                    name: b.local.into(),
                    line,
                    import_line: b.line,
                });
            }
        };
        if let Some(&(offset, line)) = reads.get(b.local)
            && offset < b.offset
        {
            emit("read_before_local_import", line);
        }
        if module_names.contains(b.local) && target_present(&b, workspace) == Some(false) {
            emit("missing_local_import_target", b.line);
        }
    }
}

/// Inspect the current buffer, using cwd as the workspace for import evidence.
pub fn legb_findings(source: &str, rel_path: &str) -> Vec<LegbFinding> {
    legb_findings_in_workspace(source, Path::new(rel_path), Path::new("."))
}

/// For multi-workspace callers the trusted root is explicit. Paths outside
/// that root provide no filesystem evidence. Lexical diagnostics still work.
pub fn legb_findings_in_workspace(source: &str, file: &Path, root: &Path) -> Vec<LegbFinding> {
    if !source.contains("import") {
        return Vec::new();
    }
    let Ok(parsed) = loctree_ast::Parsers::default().parse_language("python", source.as_bytes())
    else {
        return Vec::new();
    };
    let workspace = &WorkspaceFile {
        root,
        file: root.join(file),
    };
    let root = parsed.tree.root_node();
    let mut module_names = HashSet::new();
    let mut cursor = root.walk();
    for item in root.named_children(&mut cursor) {
        match item.kind() {
            "decorated_definition" | "function_definition" | "class_definition" => {
                if let Some(name) = definition_name(item, source) {
                    module_names.insert(name);
                }
            }
            "import_statement" | "import_from_statement" => {
                for b in imports(item, source) {
                    if target_present(&b, workspace) == Some(true) {
                        module_names.insert(b.local);
                    }
                }
            }
            _ => {}
        }
    }
    let mut findings = Vec::new();
    walk(root, |n| {
        if n.kind() == "function_definition" && !n.has_error() {
            analyze_scope(n, source, workspace, &module_names, &mut findings);
        }
        true
    });
    findings
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lexical_reads_exclude_bindings_attributes_and_other_scopes() {
        let src = "def f():\n    obj.fn()\n    log('fn')\n    def nested(): return fn()\n    fn()\n    from other import fn\ndef g(fn):\n    fn()\n    import other as fn\ndef h():\n    global fn\n    fn()\n    import other as fn\n";
        let findings = legb_findings(src, "example.py");
        assert_eq!(findings.len(), 1);
        assert_eq!((findings[0].line, findings[0].import_line), (5, 6));
    }

    #[test]
    fn missing_regular_package_member_and_module_are_deferred_failures() {
        let tmp = tempfile::tempdir().unwrap();
        let pkg = tmp.path().join("pkg");
        std::fs::create_dir(&pkg).unwrap();
        std::fs::write(pkg.join("__init__.py"), "").unwrap();
        std::fs::write(pkg.join("ok.py"), "def other(): pass\n").unwrap();
        let src = "def fn(): pass\ndef a():\n    from pkg.ok import fn\ndef b():\n    import pkg.missing as fn\ndef c():\n    from third_party import fn\ndef d():\n    from pkg.ok import other as fn\n";
        let file = tmp.path().join("app.py");
        let findings = legb_findings_in_workspace(src, &file, tmp.path());
        assert_eq!(findings.iter().map(|f| f.line).collect::<Vec<_>>(), [3, 5]);
    }
    // Band 2 Cut 2.2 falsifiers ported from claude 193747fb onto the codex
    // LEGB API. Claude's namespace-package absence criterion is intentionally
    // not ported (three-professor synthesis).

    #[test]
    fn read_before_local_import_is_unbound_local() {
        let src = "from pkg.util import helper\n\ndef run(x):\n    value = helper(x)\n    from pkg.util import helper\n    return value\n";
        let findings = legb_findings(src, "pkg/app.py");
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!(findings[0].reason, "read_before_local_import");
        assert_eq!(findings[0].name, "helper");
        assert_eq!((findings[0].line, findings[0].import_line), (4, 5));
    }

    #[test]
    fn alias_import_attribute_base_read_fires_once() {
        let src = "import json\ndef load(p):\n    data = fast.loads(p)\n    text = json.dumps(data)\n    import orjson as json\n    return text\n";
        let findings = legb_findings(src, "m.py");
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!(findings[0].name, "json");
        assert_eq!((findings[0].line, findings[0].import_line), (4, 5));
    }

    #[test]
    fn lazy_global_nonlocal_noise_nested_rebound_and_docstring_controls() {
        let lazy = "def run():\n    from pkg.util import helper\n    return helper()\n";
        assert!(legb_findings(lazy, "a.py").is_empty());
        let global_src =
            "def run():\n    global helper\n    helper()\n    from pkg import helper\n";
        assert!(legb_findings(global_src, "b.py").is_empty());
        let nonlocal_src = "def outer():\n    from pkg import helper\n    def inner():\n        nonlocal helper\n        helper()\n        import other as helper\n    return inner\n";
        assert!(legb_findings(nonlocal_src, "c.py").is_empty());
        let noise = "def run(obj):\n    # helper() in a comment\n    s = \"helper()\"\n    obj.helper()\n    call(helper=1)\n    from pkg import helper\n    return helper\n";
        assert!(
            legb_findings(noise, "d.py").is_empty(),
            "{:?}",
            legb_findings(noise, "d.py")
        );
        let nested = "def outer():\n    def inner():\n        return helper()\n    from pkg import helper\n    return inner\n";
        assert!(legb_findings(nested, "e.py").is_empty());
        let rebound = "def run():\n    helper = make()\n    helper()\n    from pkg import helper\n";
        assert!(legb_findings(rebound, "f.py").is_empty());
        let doc = "def run():\n    \"\"\"Call helper() lazily.\n    helper()\n    \"\"\"\n    from pkg import helper\n    return helper()\n";
        assert!(legb_findings(doc, "g.py").is_empty());
    }

    fn pkg_workspace(legacy: &str) -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        let pkg = tmp.path().join("pkg");
        std::fs::create_dir(&pkg).unwrap();
        std::fs::write(pkg.join("__init__.py"), "").unwrap();
        std::fs::write(pkg.join("util.py"), "def helper():\n    return 1\n").unwrap();
        std::fs::write(pkg.join("legacy.py"), legacy).unwrap();
        tmp
    }

    #[test]
    fn local_import_missing_symbol_in_workspace_module_is_deferred() {
        let tmp = pkg_workspace("def other():\n    return 2\n");
        let src = "from pkg.util import helper\n\ndef run():\n    from pkg.legacy import helper\n    return helper()\n";
        let findings = legb_findings_in_workspace(src, Path::new("pkg/app.py"), tmp.path());
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!(findings[0].reason, "missing_local_import_target");
        assert_eq!(findings[0].import_line, 4);
    }

    #[test]
    fn valid_shadowing_and_third_party_absence_are_not_deferred() {
        let tmp = pkg_workspace("def helper():\n    return 2\n");
        let src = "from pkg.util import helper\nimport requests\n\ndef run():\n    from pkg.legacy import helper\n    from requests import missing_thing as requests\n    return helper()\n";
        assert!(legb_findings_in_workspace(src, Path::new("pkg/app.py"), tmp.path()).is_empty());
    }

    #[test]
    fn relative_local_import_of_missing_module_is_deferred() {
        let tmp = pkg_workspace("def other():\n    return 2\n");
        let src = "from .util import helper\ndef run():\n    from .gone import helper\n    return helper()\n";
        let findings = legb_findings_in_workspace(src, Path::new("pkg/app.py"), tmp.path());
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!(findings[0].reason, "missing_local_import_target");
        assert_eq!(findings[0].import_line, 3);
    }

    #[cfg(unix)]
    #[test]
    fn external_symlinks_and_oversize_modules_give_no_absence_evidence() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let pkg = root.path().join("pkg");
        std::fs::create_dir(&pkg).unwrap();
        std::fs::write(pkg.join("__init__.py"), "").unwrap();
        let external = outside.path().join("other.py");
        std::fs::write(&external, "def unrelated(): pass\n").unwrap();
        std::os::unix::fs::symlink(external, pkg.join("linked.py")).unwrap();
        std::fs::write(pkg.join("large.py"), vec![b' '; 2 * 1024 * 1024 + 1]).unwrap();
        let source = "def fn(): pass\ndef a():\n    from pkg.linked import fn\ndef b():\n    from pkg.large import fn\n";
        assert!(legb_findings_in_workspace(source, Path::new("app.py"), root.path()).is_empty());
    }
}
