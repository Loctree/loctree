//! Summary advice must carry the evidence it actually measures.
use loctree::analyzer::health_inputs::{AUDIT_BASIS, STRUCTURAL_BASIS};
use loctree::analyzer::insights::collect_ai_insights;
use loctree::types::FileAnalysis;
use serde_json::Value;
use std::{fs, path::Path, process::Command};
use tempfile::TempDir;

fn write(root: &Path, name: &str, content: &str) {
    let path = root.join(name);
    fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    fs::write(path, content).expect("fixture");
}

fn run(root: &Path, cache: &Path, args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_loct"))
        .current_dir(root)
        .env("LOCT_CACHE_DIR", cache)
        .env("LOCT_NO_GITIGNORE", "1")
        .env("LOCT_OPEN_BROWSER", "0")
        .env(loctree::snapshot::LOCT_ALLOW_NON_GIT_ROOT_ENV, "1")
        .args(args)
        .output()
        .expect("CLI");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).expect("UTF-8")
}

fn json(root: &Path, cache: &Path, args: &[&str]) -> Value {
    serde_json::from_str(&run(root, cache, args)).expect("JSON")
}

#[test]
fn large_source_advice_keeps_three_languages_and_fences_non_source_roles() {
    for (ext, open, line, close) in [
        (
            "rs",
            "pub fn sizeable() -> usize {\nlet mut total = 0;\n",
            "total += 1;\n",
            "total\n}\n",
        ),
        (
            "py",
            "def sizeable():\n    total = 0\n",
            "    total += 1\n",
            "    return total\n",
        ),
        (
            "ts",
            "export function sizeable(): number {\nlet total = 0;\n",
            "total += 1;\n",
            "return total;\n}\n",
        ),
    ] {
        let root = TempDir::new().expect("project");
        let cache = TempDir::new().expect("cache");
        let source = format!("{open}{}{close}", line.repeat(2100));
        let path = format!("src/large.{ext}");
        write(root.path(), &path, &source);
        for name in [
            format!("vendor/foreign.{ext}"),
            format!("tests/fixtures/input.{ext}"),
            format!("__generated__/api.{ext}"),
            format!("src/sample.{ext}.template"),
        ] {
            write(root.path(), &name, &source);
        }
        write(
            root.path(),
            "CHANGELOG.md",
            &"release history\n".repeat(2200),
        );
        write(
            root.path(),
            "pnpm-lock.yaml",
            &"lock_entry: value\n".repeat(2200),
        );
        write(
            root.path(),
            "package-lock.json",
            &format!("[{}0]", "1,\n".repeat(2200)),
        );
        let actual = json(root.path(), cache.path(), &["insights", "--json"]);
        let huge = actual
            .as_array()
            .expect("insights")
            .iter()
            .find(|i| i["title"] == "Huge source files detected")
            .expect("source warning");
        let message = huge["message"].as_str().expect("message");
        assert!(message.contains("Found 1 source files"), "{actual}");
        assert!(message.contains(&path), "{message}");
        assert!(
            message.contains(if ext == "py" { "2103 LOC" } else { "2104 LOC" }),
            "exact measured location/LOC: {message}"
        );
        for excluded in [
            "CHANGELOG",
            "pnpm-lock",
            "package-lock",
            "vendor/",
            "fixtures/",
            "__generated__/",
        ] {
            assert!(!message.contains(excluded), "{message}");
        }
        assert_eq!(
            actual,
            json(
                root.path(),
                cache.path(),
                &["--no-scan", "insights", "--json"]
            )
        );
    }
}

#[test]
fn content_generated_and_resource_metadata_also_fence_large_source_advice() {
    let mut generated = FileAnalysis::new("src/api.rs".into());
    generated.language = "rs".into();
    generated.loc = 3000;
    generated.is_generated = true;
    let mut resource = generated.clone();
    resource.path = "src/translations.ts".into();
    resource.language = "ts".into();
    resource.is_generated = false;
    resource.resource_kind = Some("locale".into());
    assert!(collect_ai_insights(&[generated, resource], &[], &[], &[], &[]).is_empty());
}

#[test]
fn repeated_names_are_observations_and_genuine_twins_remain_reviewable() {
    let root = TempDir::new().expect("project");
    let cache = TempDir::new().expect("cache");
    let mut source = String::new();
    for i in 0..15 {
        source.push_str(&format!(
            "pub fn calculate_{i}(amount: InvoiceInput) -> InvoiceTotal {{ InvoiceTotal::from(amount) }}\n"
        ));
    }
    write(root.path(), "src/a.rs", &source);
    write(root.path(), "src/b.rs", &source);
    let insights = json(root.path(), cache.path(), &["insights", "--json"]);
    let observation = insights
        .as_array()
        .expect("insights")
        .iter()
        .find(|i| i["title"] == "Repeated export names (observational)")
        .expect("name observation");
    assert_eq!(observation["severity"], "info");
    let message = observation["message"].as_str().expect("message");
    for evidence in [
        "15 raw repeated export-name groups",
        "not proof",
        "loct twins",
        "review bodies",
    ] {
        assert!(message.contains(evidence), "{message}");
    }
    assert!(!message.contains("Consider refactoring"));
    let twins = json(root.path(), cache.path(), &["twins", "--json"]);
    let groups = twins["exact_twins"].as_array().expect("canonical groups");
    assert_eq!(groups.len(), 15, "{twins}");
    assert!(
        groups
            .iter()
            .all(|g| g["class"] == "EXACT" && g["exclude_from_score"] == false),
        "owned shape evidence must remain actionable: {twins}"
    );
    assert!(
        groups
            .iter()
            .all(|g| g["locations"].as_array().expect("locations").len() == 2)
    );
}

#[test]
fn audit_json_and_markdown_name_identical_narrow_basis_without_erasing_broader_score() {
    let root = TempDir::new().expect("project");
    let cache = TempDir::new().expect("cache");
    // Re-export cascades/barrels are observed by findings, outside audit's vector.
    write(root.path(), "src/value.ts", "export const value = 1;\n");
    for i in 0..30 {
        let target = if i == 0 {
            "value".to_string()
        } else {
            format!("layer{}", i - 1)
        };
        write(
            root.path(),
            &format!("src/layer{i}/index.ts"),
            &format!("export {{ value }} from '../{target}';\n"),
        );
    }
    let audit = json(root.path(), cache.path(), &["audit", "--json"]);
    run(root.path(), cache.path(), &["audit", "--no-open"]);
    let markdown = walkdir::WalkDir::new(cache.path())
        .into_iter()
        .map(|entry| entry.expect("audit cache entry"))
        .find(|entry| entry.file_type().is_file() && entry.file_name() == "audit_report.md")
        .map(|entry| fs::read_to_string(entry.path()).expect("saved Markdown"))
        .expect("audit must save the Markdown artifact");
    let summary = &audit["summary"];
    assert_eq!(summary["health_basis"], AUDIT_BASIS);
    assert_eq!(summary["health_scope"]["broader_basis"], STRUCTURAL_BASIS);
    assert_eq!(
        summary["health_scope"]["broader_command"],
        "loct findings --summary"
    );
    assert!(
        summary["health_scope"]["note"]
            .as_str()
            .expect("scope note")
            .contains("not directly comparable")
    );
    assert!(markdown.contains(AUDIT_BASIS) && markdown.contains(STRUCTURAL_BASIS));
    let score = summary["health_score"]
        .as_u64()
        .expect("nonempty audit score");
    assert!(
        markdown.contains(&format!("| Health Score (audit basis) | {score}/100 |")),
        "{markdown}"
    );
    let findings = json(
        root.path(),
        cache.path(),
        &["findings", "--summary", "--json"],
    );
    assert!(
        findings["barrel_chaos"].as_u64().expect("barrel count") > 0,
        "{findings}"
    );
    assert!(
        score > findings["health_score"].as_u64().expect("broader score"),
        "{summary} vs {findings}"
    );
}
