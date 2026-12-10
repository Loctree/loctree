use assert_cmd::cargo::cargo_bin_cmd;
use serde_json::Value;
use std::path::Path;

fn fixture(root: &Path) {
    let source = r#"import AppKit
import SwiftUI
final class CursorHost<T: View>: NSHostingView<T> {
    override func cursorUpdate(with event: NSEvent) {}
}
final class PrimaryPanel: NSPanel {}
final class SecondaryPanel: NSPanel {}
class PanelFamily: NSWindow {}
class OtherPanel: PanelFamily {}
func makeHost(window: NSWindow) {
    let raw = NSHostingView(rootView: Text("a"))
    let typed = NSHostingView<Text>(rootView: Text("b"))
    let qualified = SwiftUI.NSHostingView.init(rootView: Text("c"))
    let generic = SwiftUI.NSHostingView<Text>(rootView: Text("d"))
    let wrapped = CursorHost(rootView: Text("c"))
    let controller = NSHostingController(rootView: Text("e"))
    if let panel = window as? PrimaryPanel { consume(panel) }
    if let other = window as? OtherPanel { consume(other) }
    let comment = "NSHostingView(rootView: ignored)"
    // NSHostingView(rootView: ignored)
    let extra: NSCursor = .crosshair
    func cursorCustomMarker() {}
}
"#;
    let repo = git2::Repository::init(root).expect("fixture git repository");
    let mut index = repo.index().expect("fixture git index");
    for (name, body) in [
        ("Sources/Hosts.swift", source),
        (
            "macos/AppTests/Helpers.swift",
            "func cursorUpdate() { NSHostingView(rootView: view) }",
        ),
        ("macos/AppUITests/Helpers.swift", "func cursorUpdate() {}"),
        ("OtherTests.swift", "func cursorUpdate() {}"),
        ("OtherSpec.swift", "func cursorUpdate() {}"),
    ] {
        let path = root.join(name);
        std::fs::create_dir_all(path.parent().expect("fixture parent")).expect("fixture directory");
        std::fs::write(path, body).expect("fixture source");
        index.add_path(Path::new(name)).expect("track fixture");
    }
    index.write().expect("write fixture index");
    let tree = repo
        .find_tree(index.write_tree().expect("fixture tree id"))
        .expect("fixture tree");
    let signature = git2::Signature::now("Fixture", "fixture@example.invalid").expect("signature");
    repo.commit(Some("HEAD"), &signature, &signature, "fixture", &tree, &[])
        .expect("fixture commit");
}

#[test]
fn preset_audits_swift_independently_of_match_paging() {
    let root = tempfile::tempdir().expect("fixture root");
    let cache = tempfile::tempdir().expect("fixture cache");
    fixture(root.path());
    let run = |args: &[&str]| {
        let result = cargo_bin_cmd!("loct")
            .current_dir(root.path())
            .env("LOCT_CACHE_DIR", cache.path())
            .args(args)
            .arg("--json")
            .assert()
            .success();
        serde_json::from_slice::<Value>(&result.get_output().stdout).expect("valid find JSON")
    };
    let literal = run(&[
        "find",
        "--preset",
        "cursor",
        "--limit",
        "1",
        "--exclude-tests",
        "cursorCustomMarker",
    ]);
    assert!(
        literal["query"]
            .as_str()
            .expect("literal query")
            .contains("cursorCustomMarker")
    );
    assert_eq!(literal["matches"]["emitted"], 1);
    assert_eq!(literal["matches"]["tests_skipped"], 5);
    assert_eq!(literal["matches"]["files_matched"], 1);
    let authority = &literal["surface_authority"];
    assert_eq!(authority["coverage"]["parsed_swift_files"], 1);
    let bypasses = authority["wrapper_bypasses"]
        .as_array()
        .expect("wrapper bypass groups");
    let bypass = bypasses
        .iter()
        .find(|group| group["framework_type"] == "NSHostingView")
        .expect("raw hosting view group");
    let controller = bypasses
        .iter()
        .find(|group| group["framework_type"] == "NSHostingController")
        .expect("raw hosting controller group");
    assert_eq!(controller["callsites"][0]["line"], 16);
    assert_eq!(controller["wrappers"][0]["name"], "CursorHost");
    assert_eq!(bypass["wrappers"][0]["name"], "CursorHost");
    assert_eq!(
        bypass["callsites"]
            .as_array()
            .expect("bypass callsites")
            .len(),
        4
    );

    let casts = authority["cast_asymmetries"]
        .as_array()
        .expect("cast groups");
    let primary = casts
        .iter()
        .find(|cast| cast["target_panel"]["name"] == "PrimaryPanel")
        .expect("primary cast");
    assert_eq!(primary["callsites"][0]["line"], 17);
    assert!(
        primary["excluded_siblings"]
            .as_array()
            .expect("siblings")
            .iter()
            .any(|panel| panel["name"] == "SecondaryPanel")
    );
    let other = casts
        .iter()
        .find(|cast| cast["target_panel"]["name"] == "OtherPanel")
        .expect("indirect window subclass");
    assert!(
        other["excluded_siblings"]
            .as_array()
            .expect("siblings")
            .iter()
            .all(|panel| panel["name"] != "PanelFamily")
    );

    let regex = run(&[
        "find",
        "--preset",
        "cursor",
        "--regex",
        "--exclude-tests",
        "cursorCustom.*",
    ]);
    assert_eq!(regex["matches"]["files_matched"], 1);
    assert_eq!(regex["surface_authority"], *authority);
    let discover = run(&[
        "find",
        "--preset",
        "cursor",
        "--discover",
        "--exclude-tests",
        "cursorCustomMarker",
    ]);
    assert_eq!(discover["surface_authority"], *authority);
    assert!(
        discover["symbol_matches"]
            .to_string()
            .contains("cursorCustomMarker")
    );
    assert!(
        !discover["symbol_matches"]
            .to_string()
            .contains("Tests.swift")
    );

    let unfiltered = run(&["occurrences", "cursorUpdate"]);
    assert_eq!(
        unfiltered["scope_classifications"]
            .as_array()
            .expect("scope counts")
            .len(),
        2
    );
    assert_eq!(unfiltered["files_matched"], 5);
    for args in [
        &["occurrences", "cursorUpdate", "--exclude-tests", "--regex"][..],
        &["occurrences", "cursorUpdate", "--exclude-tests"][..],
    ] {
        let filtered = run(args);
        assert_eq!(filtered["total"], 1);
        assert_eq!(filtered["tests_skipped"], 4);
    }
}
