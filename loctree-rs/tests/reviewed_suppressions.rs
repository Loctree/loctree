//! Reviewed findings are query views, never edits to raw snapshot facts.
use serde_json::Value;
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

fn initialize_fixture(root: &Path) {
    for args in [
        vec!["init", "-q"],
        vec!["add", "."],
        vec![
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "-qm",
            "fixture",
        ],
    ] {
        let output = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .output()
            .expect("fixture Git");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

fn run(root: &Path, cwd: &Path, cache: &Path, args: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_loct"));
    command
        .current_dir(cwd)
        .env("LOCT_CACHE_DIR", cache)
        .env("LOCT_NO_GITIGNORE", "1")
        .arg("--quiet")
        .args(args);
    if args.contains(&"suppress") {
        command.arg("--path");
    } else if args.contains(&"dead") {
        // `dead PATH` is a display filter; --root selects the scan owner.
        command.arg("--root");
    }
    command.arg(root).output().expect("CLI")
}

fn json(root: &Path, cwd: &Path, cache: &Path, args: &[&str]) -> Value {
    let out = run(root, cwd, cache, args);
    assert!(
        out.status.success(),
        "args={args:?} root={} cwd={} stderr={}",
        root.display(),
        cwd.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("JSON")
}
fn suppress(root: &Path, cwd: &Path, cache: &Path, kind: &str, name: &str, file: Option<&str>) {
    let mut args = vec!["suppress", kind, name];
    if let Some(file) = file {
        args.extend(["--file", file]);
    }
    let out = run(root, cwd, cache, &args);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
fn rules(root: &Path, text: &str) {
    fs::create_dir_all(root.join(".loctree")).expect("config");
    fs::write(root.join(".loctree/suppressions.toml"), text).expect("rules");
}

#[test]
fn reviewed_locations_across_three_parsers_and_foreign_cwds() {
    for (ext, source) in [
        (
            "rs",
            "pub fn calculate_invoice_total(value: i64) -> i64 { value + 10 }\n",
        ),
        (
            "py",
            "def calculate_invoice_total(value: int) -> int:\n    return value + 10\n",
        ),
        (
            "ts",
            "export function calculate_invoice_total(value: number): number { return value + 10; }\n",
        ),
    ] {
        let root = tempfile::tempdir().expect("project");
        let cache = tempfile::tempdir().expect("cache");
        let foreign = tempfile::tempdir().expect("foreign cwd");
        for n in ["a", "b", "c"] {
            fs::write(root.path().join(format!("invoice_{n}.{ext}")), source).expect("source");
        }
        initialize_fixture(root.path());
        let name = "calculate_invoice_total";
        let a = format!("invoice_a.{ext}");
        let b = format!("invoice_b.{ext}");
        let full = json(
            root.path(),
            foreign.path(),
            cache.path(),
            &["twins", "--json", "--ignore-conventions"],
        );
        assert_eq!(full["summary"]["twin_groups"], 1, "{ext}: positive control");
        assert_eq!(
            full["exact_twins"][0]["locations"]
                .as_array()
                .expect("locations")
                .len(),
            3
        );
        // A foreign project's global rule must never hide the requested project.
        rules(
            foreign.path(),
            "[[suppress]]\ntype='twins'\nsymbol='calculate_invoice_total'\nadded='2026-10-16'\n",
        );
        suppress(
            root.path(),
            foreign.path(),
            cache.path(),
            "twins",
            name,
            Some(&a),
        );
        let filtered = json(
            root.path(),
            foreign.path(),
            cache.path(),
            &["--no-scan", "twins", "--json", "--ignore-conventions"],
        );
        let locs = filtered["exact_twins"][0]["locations"]
            .as_array()
            .expect("surviving group");
        assert_eq!(locs.len(), 2, "{ext}: only reviewed location disappears");
        assert!(locs.iter().all(|loc| loc["file"] != a));
        assert_eq!(
            locs.iter().filter(|loc| loc["canonical"] == true).count(),
            1
        );
        let rules_before = fs::read(root.path().join(".loctree/suppressions.toml")).expect("rules");
        let restored = json(
            root.path(),
            foreign.path(),
            cache.path(),
            &[
                "--no-scan",
                "twins",
                "--json",
                "--ignore-conventions",
                "--include-suppressed",
            ],
        );
        assert_eq!(full, restored, "{ext}: raw restoration without rescan");
        assert_eq!(
            rules_before,
            fs::read(root.path().join(".loctree/suppressions.toml")).expect("unchanged rules")
        );
        suppress(
            root.path(),
            foreign.path(),
            cache.path(),
            "twins",
            name,
            Some(&b),
        );
        let pair = json(
            root.path(),
            foreign.path(),
            cache.path(),
            &["--no-scan", "twins", "--json", "--ignore-conventions"],
        );
        assert_eq!(
            pair["summary"]["twin_groups"], 0,
            "one active location is no twin"
        );
        for kind in ["dead_export", "dead_parrot"] {
            rules(root.path(), "");
            suppress(
                root.path(),
                foreign.path(),
                cache.path(),
                kind,
                name,
                Some(&a),
            );
            let dead = json(
                root.path(),
                foreign.path(),
                cache.path(),
                &["--no-scan", "dead", "--json"],
            );
            let locations = dead.as_array().expect("dead findings");
            assert_eq!(locations.len(), 2, "{ext}/{kind}: exact active count");
            // Cross-check reasons may still cite raw source addresses. Only
            // finding locations are reviewed; source evidence stays intact.
            assert!(
                locations.iter().all(|location| location["file"] != a),
                "{ext}/{kind}: reviewed dead location survives: {dead}"
            );
            assert!(
                locations.iter().any(|location| location["file"] == b),
                "{ext}/{kind}: unrelated namesake erased"
            );
            let findings = json(
                root.path(),
                foreign.path(),
                cache.path(),
                &["--no-scan", "findings", "--json"],
            );
            assert_eq!(findings["dead_parrots"].as_array().expect("dead").len(), 2);
            assert_eq!(findings["summary"]["dead_parrots"], 2);
            let twins = json(
                root.path(),
                foreign.path(),
                cache.path(),
                &["--no-scan", "twins", "--json", "--ignore-conventions"],
            );
            assert_eq!(twins["summary"]["dead_parrots"], 2);
            let health = json(
                root.path(),
                foreign.path(),
                cache.path(),
                &["--no-scan", "health", "--json"],
            );
            assert_eq!(health["dead_exports"]["total"], 2);
        }
    }
}

#[test]
fn circular_identity_is_exact_and_invalid_entries_are_rejected() {
    let root = tempfile::tempdir().expect("project");
    let cache = tempfile::tempdir().expect("cache");
    for (file, other) in [("a", "b"), ("b", "a"), ("x", "y"), ("y", "x")] {
        fs::write(
            root.path().join(format!("{file}.ts")),
            format!("import {{ {other} }} from './{other}';\nexport const {file} = {other};\n"),
        )
        .expect("source");
    }
    initialize_fixture(root.path());
    let full = json(
        root.path(),
        root.path(),
        cache.path(),
        &["cycles", "--json"],
    );
    assert!(serde_json::to_string(&full).expect("json").contains("a.ts"));
    let out = run(
        root.path(),
        root.path(),
        cache.path(),
        &["suppress", "circular", "arbitrary"],
    );
    assert!(
        !out.status.success(),
        "inert circular identity must not be saved"
    );
    assert!(!root.path().join(".loctree/suppressions.toml").exists());
    suppress(
        root.path(),
        root.path(),
        cache.path(),
        "circular",
        "a.ts -> b.ts",
        Some("a.ts"),
    );
    let filtered = json(
        root.path(),
        root.path(),
        cache.path(),
        &["--no-scan", "cycles", "--json"],
    );
    let text = serde_json::to_string(&filtered).expect("json");
    assert!(
        !text.contains("a.ts"),
        "exact reviewed cycle survives: {text}"
    );
    assert!(text.contains("x.ts"), "unrelated cycle was hidden");
    let before = fs::read(root.path().join(".loctree/suppressions.toml")).expect("rules");
    let out = run(
        root.path(),
        root.path(),
        cache.path(),
        &["suppress", "twins", ""],
    );
    assert!(!out.status.success());
    assert_eq!(
        before,
        fs::read(root.path().join(".loctree/suppressions.toml")).expect("unchanged")
    );
    rules(
        root.path(),
        "[[suppress]]\ntype='unsupported'\nsymbol='a'\nadded='today'\n",
    );
    let out = run(
        root.path(),
        root.path(),
        cache.path(),
        &["suppress", "twins", "foo"],
    );
    assert!(
        !out.status.success(),
        "malformed configuration must not be overwritten with success"
    );
}
