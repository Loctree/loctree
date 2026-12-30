//! A file that did not change can still get other links, or stop being a test,
//! because of another file. An ordinary question must then give the same graph
//! as a scan with an empty cache.

use crate::support::*;
use serde_json::Value;
use std::fs;
use std::path::Path;

/// Everything the scan derived, without the times of the files.
const GRAPH: &str = "{files: [.files[] | del(.mtime)], edges, barrels, export_index, symbol_graph}";

type Files = &'static [(&'static str, &'static str)];

fn write(root: &Path, name: &str, text: &str) {
    let path = root.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn remove(root: &Path, name: &str) {
    fs::remove_file(root.join(name)).unwrap();
}

fn rename(root: &Path, from: &str, to: &str) {
    fs::create_dir_all(root.join(to).parent().unwrap()).unwrap();
    fs::rename(root.join(from), root.join(to)).unwrap();
}

fn sort(value: &mut Value) {
    match value {
        Value::Array(items) => {
            items.iter_mut().for_each(sort);
            items.sort_by_key(|item| item.to_string());
        }
        Value::Object(fields) => fields.values_mut().for_each(sort),
        _ => {}
    }
}

fn differences(at: &str, quick: &Value, empty: &Value, found: &mut Vec<String>) {
    match (quick, empty) {
        (Value::Object(a), Value::Object(b)) => {
            for key in a.keys().chain(b.keys().filter(|key| !a.contains_key(*key))) {
                let (a, b) = (a.get(key), b.get(key));
                let null = Value::Null;
                let (a, b) = (a.unwrap_or(&null), b.unwrap_or(&null));
                differences(&format!("{at}.{key}"), a, b, found);
            }
        }
        (Value::Array(a), Value::Array(b)) if a.len() == b.len() => {
            for (index, (a, b)) in a.iter().zip(b).enumerate() {
                differences(&format!("{at}[{index}]"), a, b, found);
            }
        }
        _ if quick != empty => found.push(format!("{at}: quick {quick}, empty cache {empty}")),
        _ => {}
    }
}

fn graph(lab: &Lab, root: &Path, cache: &Path) -> Value {
    let mut graph = lab
        .run_with(root, &[GRAPH], &[("LOCT_CACHE_DIR", cache)])
        .json();
    sort(&mut graph);
    let files = graph["files"].take();
    let by_path = files.as_array().unwrap().iter();
    graph["files"] = by_path
        .map(|file| (file["path"].as_str().unwrap().to_owned(), file.clone()))
        .collect::<serde_json::Map<_, _>>()
        .into();
    graph
}

/// Ask, change the project, ask again. Returns both graphs of an empty cache.
fn check(files: Files, change: impl Fn(&Path)) -> (Value, Value) {
    let lab = Lab::new();
    let root = lab.path("project");
    for (name, text) in files {
        write(&root, name, text);
    }
    git(&root, &["init", "-q", "-b", "main"]);
    commit(&root, "one");
    let before = graph(&lab, &root, &lab.path("quick"));

    change(&root);
    let quick = graph(&lab, &root, &lab.path("quick"));
    let after = graph(&lab, &root, &lab.path("empty"));
    let mut found = Vec::new();
    differences("", &quick, &after, &mut found);
    assert!(found.is_empty(), "{}", found.join("\n"));
    (before, after)
}

fn targets(graph: &Value, from: &str) -> Vec<String> {
    let mut found: Vec<String> = graph["edges"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|edge| edge["from"] == from)
        .map(|edge| edge["to"].as_str().unwrap().to_owned())
        .collect();
    found.sort();
    found.dedup();
    found
}

/// The change must really move a link of `from`, otherwise the test shows
/// nothing.
fn check_moved(files: Files, from: &str, change: impl Fn(&Path)) {
    let (before, after) = check(files, change);
    assert_ne!(targets(&before, from), targets(&after, from), "{from}");
}

fn is_test(graph: &Value, path: &str) -> bool {
    graph["files"][path]["is_test"].as_bool().unwrap()
}

const CARGO: &str = "[package]\nname = \"one\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
const PATHS: &str = r#"{"compilerOptions":{"baseUrl":".","paths":{"@x/*":["lib/*"]}}}"#;

const TS: Files = &[
    ("package.json", "{}"),
    ("tsconfig.json", "{}"),
    ("src/foo.ts", "export const f = 1;\n"),
    (
        "src/a.ts",
        "import { f } from './foo';\nexport const a = f;\n",
    ),
    ("src/index.ts", "export { f } from './foo';\n"),
];

const RUST: Files = &[
    ("Cargo.toml", CARGO),
    ("src/lib.rs", "pub mod foo;\npub mod a;\n"),
    ("src/foo.rs", "pub fn f() {}\n"),
    ("src/a.rs", "use crate::foo::f;\npub fn a() {\n    f()\n}\n"),
    ("src/main.rs", "use one::foo::f;\nfn main() {\n    f()\n}\n"),
];

const NESTED: Files = &[
    ("package.json", "{}"),
    ("tsconfig.json", "{}"),
    ("packages/sub/lib/foo.ts", "export const f = 1;\n"),
    ("packages/sub/other/foo.ts", "export const f = 2;\n"),
    (
        "packages/sub/a.ts",
        "import { f } from '@x/foo';\nexport const a = f;\n",
    ),
    ("packages/sub/b.ts", "export { f } from '@x/foo';\n"),
    ("packages/sub/tsconfig.json", PATHS),
];

const PYTHON: Files = &[
    ("pyproject.toml", "[project]\nname = \"one\"\n"),
    ("pkg/__init__.py", ""),
    ("pkg/foo.py", "def f():\n    return 1\n"),
    ("pkg/a.py", "from .foo import f\n\nA = f()\n"),
    ("main.py", "from pkg.foo import f\n\nf()\n"),
];

const HELPER: &str = "pub fn h() {}\n";

#[test]
fn a_typescript_file_moved_to_an_index() {
    check_moved(TS, "src/a.ts", |root| {
        rename(root, "src/foo.ts", "src/foo/index.ts")
    });
}

#[test]
fn a_typescript_index_moved_to_a_file() {
    const FILES: Files = &[
        ("package.json", "{}"),
        ("tsconfig.json", "{}"),
        ("src/foo/index.ts", "export const f = 1;\n"),
        (
            "src/a.ts",
            "import { f } from './foo';\nexport const a = f;\n",
        ),
    ];
    check_moved(FILES, "src/a.ts", |root| {
        rename(root, "src/foo/index.ts", "src/foo.ts")
    });
}

/// The old target still exists, so its presence proves nothing.
#[test]
fn a_new_file_that_wins_over_the_old_target() {
    const FILES: Files = &[
        ("package.json", "{}"),
        ("tsconfig.json", "{}"),
        ("src/foo/index.ts", "export const f = 1;\n"),
        (
            "src/a.ts",
            "import { f } from './foo';\nexport const a = f;\n",
        ),
    ];
    check_moved(FILES, "src/a.ts", |root| {
        write(root, "src/foo.ts", "export const f = 2;\n")
    });
}

#[test]
fn a_missing_typescript_target_that_appears() {
    const FILES: Files = &[
        ("package.json", "{}"),
        ("tsconfig.json", "{}"),
        (
            "src/a.ts",
            "import { f } from './foo';\nexport const a = f;\n",
        ),
    ];
    check_moved(FILES, "src/a.ts", |root| {
        write(root, "src/foo.ts", "export const f = 1;\n")
    });
}

#[test]
fn a_deleted_typescript_target() {
    check_moved(TS, "src/a.ts", |root| remove(root, "src/foo.ts"));
}

#[test]
fn a_deleted_nested_tsconfig() {
    check_moved(NESTED, "packages/sub/a.ts", |root| {
        remove(root, "packages/sub/tsconfig.json")
    });
}

#[test]
fn a_new_nested_tsconfig() {
    check_moved(
        NESTED.split_last().unwrap().1,
        "packages/sub/a.ts",
        |root| write(root, "packages/sub/tsconfig.json", PATHS),
    );
}

#[test]
fn a_nested_tsconfig_with_other_paths() {
    check_moved(NESTED, "packages/sub/a.ts", |root| {
        write(
            root,
            "packages/sub/tsconfig.json",
            &PATHS.replace("lib/", "other/"),
        )
    });
}

#[test]
fn a_root_tsconfig_with_other_paths() {
    const FILES: Files = &[
        ("package.json", "{}"),
        ("tsconfig.json", PATHS),
        ("lib/foo.ts", "export const f = 1;\n"),
        ("other/foo.ts", "export const f = 2;\n"),
        ("a.ts", "import { f } from '@x/foo';\nexport const a = f;\n"),
    ];
    check_moved(FILES, "a.ts", |root| {
        write(root, "tsconfig.json", &PATHS.replace("lib/", "other/"))
    });
}

#[test]
fn a_renamed_cargo_package() {
    check_moved(RUST, "src/main.rs", |root| {
        write(root, "Cargo.toml", &CARGO.replace("one", "other"))
    });
}

#[test]
fn a_cargo_package_renamed_to_the_imported_name() {
    const FILES: Files = &[
        (
            "Cargo.toml",
            "[package]\nname = \"other\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        ("src/lib.rs", "pub mod foo;\n"),
        ("src/foo.rs", "pub fn f() {}\n"),
        ("src/main.rs", "use one::foo::f;\nfn main() {\n    f()\n}\n"),
    ];
    check_moved(FILES, "src/main.rs", |root| {
        write(root, "Cargo.toml", CARGO)
    });
}

#[test]
fn a_rust_module_moved_to_its_directory() {
    check_moved(RUST, "src/a.rs", |root| {
        rename(root, "src/foo.rs", "src/foo/mod.rs")
    });
}

#[test]
fn a_deleted_rust_module() {
    check_moved(RUST, "src/a.rs", |root| remove(root, "src/foo.rs"));
}

#[test]
fn a_python_module_moved_to_a_package() {
    check_moved(PYTHON, "pkg/a.py", |root| {
        rename(root, "pkg/foo.py", "pkg/foo/__init__.py")
    });
}

#[test]
fn a_deleted_python_module() {
    check_moved(PYTHON, "main.py", |root| remove(root, "pkg/foo.py"));
}

const REEXPORT: Files = &[
    ("Cargo.toml", CARGO),
    (
        "src/lib.rs",
        "pub mod left;\npub mod right;\npub mod foo;\npub mod a;\n",
    ),
    ("src/left.rs", "pub struct Item;\n"),
    ("src/right.rs", "pub struct Item;\n"),
    ("src/foo.rs", "pub use crate::left::Item;\n"),
    ("src/a.rs", "use crate::foo::Item;\npub fn a(_: Item) {}\n"),
];

/// No file comes or goes. Only a module between the two files changes.
#[test]
fn a_rust_reexport_of_another_module() {
    check_moved(REEXPORT, "src/a.rs", |root| {
        write(root, "src/foo.rs", "pub use crate::right::Item;\n")
    });
}

#[test]
fn a_rust_reexport_that_becomes_a_definition() {
    check_moved(REEXPORT, "src/a.rs", |root| {
        write(root, "src/foo.rs", "pub struct Item;\n")
    });
}

#[test]
fn a_moved_module_behind_a_rust_reexport() {
    check_moved(REEXPORT, "src/a.rs", |root| {
        rename(root, "src/left.rs", "src/left/mod.rs")
    });
}

#[test]
fn a_rust_module_with_another_path_attribute() {
    const FILES: Files = &[
        ("Cargo.toml", CARGO),
        (
            "src/lib.rs",
            "#[path = \"one.rs\"]\npub mod foo;\npub mod a;\n",
        ),
        ("src/one.rs", "pub fn f() {}\n"),
        ("src/two.rs", "pub fn f() {}\n"),
        ("src/a.rs", "use crate::foo::f;\npub fn a() {\n    f()\n}\n"),
    ];
    check_moved(FILES, "src/a.rs", |root| {
        write(
            root,
            "src/lib.rs",
            "#[path = \"two.rs\"]\npub mod foo;\npub mod a;\n",
        )
    });
}

const TWO: &str = "[package]\nname = \"two\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\none = { path = \"../one\" }\n";

#[test]
fn a_path_dependency_in_another_directory() {
    const FILES: Files = &[
        ("one/Cargo.toml", CARGO),
        ("one/src/lib.rs", "pub mod foo;\n"),
        ("one/src/foo.rs", "pub fn f() {}\n"),
        ("next/Cargo.toml", CARGO),
        ("next/src/lib.rs", "pub mod foo;\n"),
        ("next/src/foo.rs", "pub fn f() {}\n"),
        ("two/Cargo.toml", TWO),
        (
            "two/src/lib.rs",
            "use one::foo::f;\npub fn b() {\n    f()\n}\n",
        ),
    ];
    check_moved(FILES, "two/src/lib.rs", |root| {
        write(root, "two/Cargo.toml", &TWO.replace("../one", "../next"))
    });
}

const TEST_MODULE: Files = &[
    ("Cargo.toml", CARGO),
    ("src/lib.rs", "#[cfg(test)]\nmod helper;\npub mod foo;\n"),
    ("src/helper.rs", HELPER),
    ("src/foo.rs", "pub fn f() {}\n"),
];

#[test]
fn a_module_that_stops_being_for_tests() {
    let (before, after) = check(TEST_MODULE, |root| {
        write(root, "src/lib.rs", "mod helper;\npub mod foo;\n")
    });
    assert!(is_test(&before, "src/helper.rs"));
    assert!(!is_test(&after, "src/helper.rs"));
}

#[test]
fn a_module_that_becomes_a_test() {
    let (before, after) = check(TEST_MODULE, |root| {
        write(
            root,
            "src/lib.rs",
            "mod helper;\n#[cfg(test)]\npub mod foo;\n",
        )
    });
    assert!(!is_test(&before, "src/foo.rs"));
    assert!(is_test(&after, "src/foo.rs"));
}

/// Several changes in a row must not leave anything from an earlier state.
#[test]
fn a_change_and_its_reversal() {
    let lab = Lab::new();
    let root = lab.path("project");
    for (name, text) in NESTED {
        write(&root, name, text);
    }
    git(&root, &["init", "-q", "-b", "main"]);
    commit(&root, "one");
    let quick = lab.path("quick");
    let first = graph(&lab, &root, &quick);
    remove(&root, "packages/sub/tsconfig.json");
    rename(
        &root,
        "packages/sub/lib/foo.ts",
        "packages/sub/lib/foo/index.ts",
    );
    graph(&lab, &root, &quick);
    write(&root, "packages/sub/tsconfig.json", PATHS);
    rename(
        &root,
        "packages/sub/lib/foo/index.ts",
        "packages/sub/lib/foo.ts",
    );

    let mut found = Vec::new();
    differences("", &graph(&lab, &root, &quick), &first, &mut found);
    assert!(found.is_empty(), "{}", found.join("\n"));
}

/// A second worktree starts from the analyses of the first one.
#[test]
fn a_sibling_worktree_with_another_layout() {
    let lab = Lab::new();
    let root = lab.path("project");
    for (name, text) in TS.iter().chain(TEST_MODULE) {
        write(&root, name, text);
    }
    git(&root, &["init", "-q", "-b", "main"]);
    commit(&root, "one");
    let cache = lab.path("quick");
    graph(&lab, &root, &cache);

    let other = lab.path("other");
    let name = other.to_str().unwrap();
    git(&root, &["worktree", "add", "-q", "-b", "other", name]);
    rename(&other, "src/foo.ts", "src/foo/index.ts");
    write(&other, "src/lib.rs", "mod helper;\npub mod foo;\n");
    commit(&other, "two");

    let quick = graph(&lab, &other, &cache);
    let mut found = Vec::new();
    differences(
        "",
        &quick,
        &graph(&lab, &other, &lab.path("empty")),
        &mut found,
    );
    assert!(found.is_empty(), "{}", found.join("\n"));
    assert!(!is_test(&quick, "src/helper.rs"));
}

fn reused(lab: &Lab, root: &Path) -> String {
    let ran = lab.run(root, &["scan", "--verbose"]);
    assert!(ran.ok(), "{}", ran.text());
    let text = ran.text();
    let line = text.lines().find(|line| line.contains(" cached, "));
    let line = line.unwrap_or_else(|| panic!("no reuse line: {text}"));
    line.split("[incremental] ").last().unwrap().to_owned()
}

/// Correct links must not cost a full read of the project after every edit.
#[test]
fn unchanged_files_are_not_parsed_again() {
    let lab = Lab::new();
    let root = lab.path("project");
    for (name, text) in RUST.iter().chain(TS) {
        write(&root, name, text);
    }
    git(&root, &["init", "-q", "-b", "main"]);
    commit(&root, "one");
    assert!(lab.run(&root, &["scan"]).ok());
    let files = lab.run(&root, &[".files | length"]).json();
    let files = files.as_u64().unwrap();

    append(&root.join("src/a.ts"), "export const more = 2;\n");
    let line = reused(&lab, &root);
    assert_eq!(
        line,
        format!("{} cached, 1 fresh ({files} total files)", files - 1)
    );

    write(&root, "src/new.ts", "export const fresh = 1;\n");
    let line = reused(&lab, &root);
    assert_eq!(
        line,
        format!("{files} cached, 1 fresh ({} total files)", files + 1)
    );
}

const SERVICES: Files = &[
    ("main.py", "import shared.tool\nfrom app import core\n"),
    ("shared/tool.py", "def tool():\n    return 1\n"),
    ("api/app/core.py", "def core():\n    return 2\n"),
];

/// Tools and people leave caches and notes in a project. None of them can
/// change a link, so the index must stay current.
#[test]
fn an_unrelated_new_entry_keeps_the_index_current() {
    let lab = Lab::new();
    let root = lab.path("project");
    for (name, text) in SERVICES {
        write(&root, name, text);
    }
    git(&root, &["init", "-q", "-b", "main"]);
    commit(&root, "one");
    assert!(lab.run(&root, &["scan"]).ok());

    write(&root, ".tool-cache/state.bin", "x");
    write(&root, "shared/__pycache__/tool.bin", "x");
    write(&root, "api/app/__pycache__/core.bin", "x");
    let ran = lab.run(&root, &["--no-scan", "twins", "--json"]);
    assert!(ran.ok(), "{}", ran.text());
}

/// People keep many projects in one directory. Work on another one must not
/// make this index stale.
#[test]
fn work_next_to_the_project_keeps_the_index_current() {
    for manifest in [true, false] {
        let lab = Lab::new();
        let root = lab.path("projects/ours");
        if manifest {
            write(&root, "Cargo.toml", "[package]\nname = \"ours\"\n");
        }
        write(&root, "src/lib.rs", "pub mod one;\npub mod two;\n");
        write(
            &root,
            "src/one.rs",
            "use crate::two::f;\npub fn a() { f() }\n",
        );
        write(&root, "src/two.rs", "pub fn f() {}\n");
        git(&root, &["init", "-q", "-b", "main"]);
        commit(&root, "one");
        assert!(lab.run(&root, &["scan"]).ok());

        write(&lab.path("projects/theirs"), "notes.txt", "x");
        let ran = lab.run(&root, &["--no-scan", "twins", "--json"]);
        assert!(ran.ok(), "manifest: {manifest}\n{}", ran.text());
    }
}

/// A module outside the project is watched itself, not everything around it.
#[test]
fn only_the_module_outside_the_project_is_watched() {
    let lab = Lab::new();
    let root = lab.path("projects/ours");
    write(
        &root,
        "src/lib.rs",
        "#[path = \"../../shared/tool.rs\"]\npub mod tool;\npub mod one;\n",
    );
    write(
        &root,
        "src/one.rs",
        "use crate::tool::f;\npub fn a() { f() }\n",
    );
    let shared = lab.path("projects/shared");
    write(&shared, "tool.rs", "pub fn f() {}\n");
    git(&root, &["init", "-q", "-b", "main"]);
    commit(&root, "one");
    assert!(lab.run(&root, &["scan"]).ok());

    write(&shared, "other.txt", "x");
    let ran = lab.run(&root, &["--no-scan", "twins", "--json"]);
    assert!(ran.ok(), "{}", ran.text());

    let before = graph(&lab, &root, &lab.path("before"));
    remove(&shared, "tool.rs");
    let after = graph(&lab, &root, &lab.path("before"));
    let empty = graph(&lab, &root, &lab.path("empty"));
    let mut found = Vec::new();
    differences("", &after, &empty, &mut found);
    assert!(found.is_empty(), "{found:?}\nbefore {before}");
}

/// The counterpart: an entry that does add a Python root must move the link.
#[test]
fn a_directory_that_becomes_a_python_service() {
    check_moved(SERVICES, "main.py", |root| {
        write(root, "api/pyproject.toml", "[project]\nname = \"api\"\n")
    });
}

/// Only its first line says that `run` is Python.
const SCRIPT: Files = &[
    (
        "run",
        "#!/usr/bin/env python3\nimport demo_mod\n\ndemo_mod.demo()\n",
    ),
    ("aaa/demo_mod.py", "def demo():\n    return 1\n"),
    ("src/demo_mod.py", "def demo():\n    return 2\n"),
];

fn add_python_root(root: &Path) {
    write(
        root,
        "aaa/setup.py",
        "from setuptools import setup\nsetup()\n",
    );
}

#[test]
fn a_new_python_root_for_a_script_without_an_extension() {
    check_moved(SCRIPT, "run", add_python_root);
}

/// A watch keeps its own copy of what it parsed.
#[test]
fn a_new_python_root_for_a_script_in_a_watched_project() {
    let lab = Lab::new();
    let root = lab.path("project");
    for (name, text) in SCRIPT {
        write(&root, name, text);
    }
    git(&root, &["init", "-q", "-b", "main"]);
    commit(&root, "one");
    let cache = lab.path("cache");
    // `--no-rescan` shows what the watch published, never a scan of its own.
    let published = || -> Vec<String> {
        ["aaa/demo_mod.py", "src/demo_mod.py"]
            .into_iter()
            .filter(|target| {
                let ran = lab.run_with(
                    &root,
                    &["impact", target, "--no-rescan"],
                    &[("LOCT_CACHE_DIR", cache.as_path())],
                );
                ran.ok() && ran.out.contains("  run (import)")
            })
            .map(str::to_owned)
            .collect()
    };
    let mut command = lab.loct(&root);
    command
        .arg("watch")
        .env("LOCT_CACHE_DIR", &cache)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let _watch = Running(command.spawn().unwrap());
    let wait = |expected: &[String]| {
        let started = std::time::Instant::now();
        while published() != expected {
            assert!(
                started.elapsed() < std::time::Duration::from_secs(60),
                "expected {expected:?}, published {:?}",
                published()
            );
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    };
    let before = targets(&graph(&lab, &root, &lab.path("empty-1")), "run");
    wait(&before);
    add_python_root(&root);
    let after = targets(&graph(&lab, &root, &lab.path("empty-2")), "run");
    assert_ne!(before, after);
    wait(&after);
}

struct Running(std::process::Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn a_python_directory_that_stops_being_a_package() {
    check(
        &[
            ("main.py", "import shared\n"),
            ("shared/tool.py", "def tool():\n    return 1\n"),
        ],
        |root| rename(root, "shared/tool.py", "shared/tool.txt"),
    );
}

const PLAIN: Files = &[
    ("src/foo.ts", "export const f = 1;\n"),
    (
        "src/a.ts",
        "import { f } from \"./foo\";\nexport const a = f;\n",
    ),
    ("src/lib.rs", "pub fn lib() {}\n"),
    ("tool.toml", "name = \"tool\"\n"),
    ("run.sh", "#!/bin/sh\necho run\n"),
    ("pkg/one.py", "def one():\n    return 1\n"),
];

fn sibling(lab: &Lab, place: &str) -> std::path::PathBuf {
    let root = lab.path("project");
    for (name, text) in PLAIN {
        write(&root, name, text);
    }
    git(&root, &["init", "-q", "-b", "main"]);
    commit(&root, "one");
    assert!(lab.run(&root, &["scan"]).ok());
    let other = lab.path(place);
    fs::create_dir_all(other.parent().unwrap()).unwrap();
    let name = other.to_str().unwrap();
    git(&root, &["worktree", "add", "-q", "-b", "other", name]);
    other
}

/// This project has no tsconfig.json and no Cargo.toml, and neither has any
/// directory above it. A worktree elsewhere can use every analysis again.
#[test]
fn a_worktree_in_another_directory_reuses_every_file() {
    let lab = Lab::new();
    let other = sibling(&lab, "far/away/other");
    let files = PLAIN.len();
    assert_eq!(
        reused(&lab, &other),
        format!("{files} cached, 0 fresh ({files} total files)")
    );
}

/// The counterpart: a configuration above the second worktree applies there.
#[test]
fn a_worktree_below_another_configuration() {
    let lab = Lab::new();
    let above = r#"{"compilerOptions":{"baseUrl":".","paths":{"./foo":["other/src/lib.rs"],"@x/*":["other/src/*"]}}}"#;
    write(&lab.path("far"), "tsconfig.json", above);
    write(
        &lab.path("far"),
        "Cargo.toml",
        "[workspace]\nmembers = [\"other\"]\n",
    );
    let other = sibling(&lab, "far/other");
    write(
        &other,
        "src/b.ts",
        "import { f } from \"@x/foo\";\nexport const b = f;\n",
    );
    commit(&other, "two");
    let cache = lab.path("shared");
    graph(&lab, &lab.path("project"), &cache);
    let quick = graph(&lab, &other, &cache);
    let empty = graph(&lab, &other, &lab.path("empty"));
    let mut found = Vec::new();
    differences("", &quick, &empty, &mut found);
    assert!(found.is_empty(), "{}", found.join("\n"));
}

/// Imports that lead nowhere yet.
const NOWHERE: Files = &[
    ("package.json", "{}"),
    ("tsconfig.json", "{}"),
    (
        "src/a.ts",
        "import { f } from './later';\nimport { g } from './deep/er/later';\nimport pkg from 'package';\nexport const a = [f, g, pkg];\n",
    ),
    ("src/later-on.ts", "export const near = 1;\n"),
];

/// Every way a missing file can appear must reach the unchanged importer.
#[test]
fn a_file_that_an_import_was_missing() {
    for name in [
        "src/later.ts",
        "src/later.vue",
        "src/later/index.tsx",
        "src/deep/er/later.js",
        "src/deep/er/later/index.ts",
    ] {
        check_moved(NOWHERE, "src/a.ts", |root| {
            write(root, name, "export const f = 1;\nexport const g = 2;\n")
        });
    }
    // A declaration beside it is not a match by itself. Two files are.
    check(NOWHERE, |root| {
        write(root, "src/later.d.ts", "export const f: number;\n")
    });
    check_moved(NOWHERE, "src/a.ts", |root| {
        write(root, "src/later.css", "a {}\n");
        write(root, "src/later.ts", "export const f = 1;\n");
    });
    // On a file system that ignores case this one is found as well.
    check(NOWHERE, |root| {
        write(root, "src/LATER.ts", "export const f = 1;\n")
    });
    // Names outside ASCII take the slower path. It has to agree.
    check_moved(NOWHERE, "src/a.ts", |root| {
        write(root, "src/größe.ts", "export const z = 1;\n");
        write(root, "src/later.ts", "export const f = 1;\n");
    });
}

#[cfg(unix)]
#[test]
fn a_link_that_an_import_was_missing() {
    check_moved(NOWHERE, "src/a.ts", |root| {
        std::os::unix::fs::symlink("later-on.ts", root.join("src/later.ts")).unwrap()
    });
    // A link to nowhere resolves once its target appears.
    let lab = Lab::new();
    let root = lab.path("project");
    for (name, text) in NOWHERE {
        write(&root, name, text);
    }
    std::os::unix::fs::symlink("target.ts", root.join("src/later.ts")).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    commit(&root, "one");
    graph(&lab, &root, &lab.path("quick"));
    write(&root, "src/target.ts", "export const f = 1;\n");
    let quick = graph(&lab, &root, &lab.path("quick"));
    let empty = graph(&lab, &root, &lab.path("empty"));
    let mut found = Vec::new();
    differences("", &quick, &empty, &mut found);
    assert!(found.is_empty(), "{}", found.join("\n"));
}
