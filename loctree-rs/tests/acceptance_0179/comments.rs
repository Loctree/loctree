//! Rust comments next to command attributes and exports.

use crate::support::*;
use serde_json::{Value, json};
use std::fs;
use std::path::PathBuf;

fn project(lab: &Lab, rust: &str) -> PathBuf {
    let root = lab.path("project");
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("src-tauri/src")).unwrap();
    fs::write(
        root.join("src/a.ts"),
        "import { invoke } from \"@tauri-apps/api/core\";\ninvoke(\"shown_name\");\n",
    )
    .unwrap();
    fs::write(
        root.join("src-tauri/Cargo.toml"),
        "[package]\nname = \"x\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(root.join("src-tauri/src/lib.rs"), rust).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    root
}

fn facts(lab: &Lab, rust: &str) -> Value {
    let root = project(lab, rust);
    let query = "{commands: [.command_bridges[] | [.name, .has_handler, .is_called]], \
                 exports: [.files[] | select(.path | endswith(\"lib.rs\")) | .exports[] | [.name, .line]]}";
    lab.run(&root, &[query]).json()
}

fn command(attribute: &str) -> String {
    format!("use tauri;\n{attribute}\npub fn inner_name() {{}}\npub fn after_it() {{}}\n")
}

#[test]
fn a_renamed_command_is_matched_through_every_comment_form() {
    let lab = Lab::new();
    let deep = format!("{}{}", "/*".repeat(20_000), "*/".repeat(20_000));
    for comment in [
        "",
        "/* a /* b */ c */",
        "/* a /* b /* c */ d */ e */",
        "/*/ still a comment */",
        "/**/",
        "/***/",
        "/* // not a line comment */",
        "/* größe /* 🦀 */ übung */",
        "/* a */ /* b /* c */ */",
        "// /* not a block\n",
        &deep,
    ] {
        let rust = command(&format!(
            "#[tauri::command({comment} rename = \"shown_name\")]"
        ));
        let line = 3 + comment.matches('\n').count();
        let form: String = comment.chars().take(40).collect();
        let found = facts(&lab, &rust);
        assert_eq!(
            found["commands"],
            json!([["shown_name", true, true]]),
            "{form}"
        );
        let expected = json!([["inner_name", line], ["after_it", line + 1]]);
        assert_eq!(found["exports"], expected, "{form}");
    }
}

#[test]
fn comment_marks_in_strings_and_an_unclosed_comment_hide_no_command() {
    let lab = Lab::new();
    let tail = command("#[tauri::command(rename = \"shown_name\")]");
    for rust in [
        format!("const G: &str = \"src/*.rs\";\n{tail}/* c */\n"),
        format!("const G: &str = r#\"{{\"include\": \"src/*\"}}\"#;\n/* note */\n{tail}"),
        format!("const G: &str = r#\"{{\"a\": \"src/**/*.ts\"}}\"#;\n{tail}"),
        format!("const G: &str = r\"C:\\\";\n/* a /* b */ c */\n{tail}"),
        format!("const G: &str = \"https://example.invalid\";\n{tail}"),
        format!("{tail}/* never closed /* x */\n"),
    ] {
        let found = facts(&lab, &rust);
        assert_eq!(
            found["commands"],
            json!([["shown_name", true, true]]),
            "{rust}"
        );
    }
}

#[test]
fn a_command_inside_a_nested_comment_is_not_a_handler() {
    let lab = Lab::new();
    let found = facts(
        &lab,
        "/* /* old */\n#[tauri::command(rename = \"shown_name\")]\npub fn ghost() {}\n*/\n",
    );
    assert_eq!(found["commands"], json!([["shown_name", false, true]]));
}

#[test]
fn an_item_inside_a_block_comment_is_not_an_export() {
    let lab = Lab::new();
    for rust in [
        "/* pub fn ghost() {} */\npub fn real() {}\n",
        "/* a /* b */ pub fn ghost() {} */\npub fn real() {}\n",
    ] {
        let found = facts(&lab, rust);
        assert_eq!(found["exports"], json!([["real", 2]]), "{rust}");
    }
}

/// `[source, line]` of every import and `[function, line]` of every signature.
fn lines(lab: &Lab, rust: &str) -> Value {
    let root = project(lab, rust);
    let query = "[.files[] | select(.path | endswith(\"lib.rs\"))][0] \
                 | {imports: [.imports[] | [.source, .line]], \
                    signatures: [.signature_uses[] | [.function, .line]]}";
    lab.run(&root, &[query]).json()
}

/// A comment is not part of the item below it.
#[test]
fn an_import_below_a_comment_keeps_its_line() {
    let lab = Lab::new();
    for comment in [
        "//! About this file.\n//! More about it.\n",
        "// one\n// two\n",
        "/* one\n * two\n */\n",
    ] {
        let line = 1 + comment.matches('\n').count();
        let rust = format!("{comment}use std::fmt;\n{comment}pub use std::io;\n");
        let found = lines(&lab, &rust);
        let expected = json!([["std::fmt", line], ["std::io", 2 * line]]);
        assert_eq!(found["imports"], expected, "{rust}");
    }
}

#[test]
fn a_signature_below_a_comment_keeps_its_line() {
    let lab = Lab::new();
    let rust = "pub struct Kept;\n/// One.\n/// Two.\npub fn make(kept: Kept) {}\n";
    let found = lines(&lab, rust);
    assert_eq!(found["signatures"], json!([["make", 4]]), "{rust}");
}

/// The same holds for empty lines.
#[test]
fn an_import_below_an_empty_line_keeps_its_line() {
    let lab = Lab::new();
    let found = lines(&lab, "use std::fmt;\n\n\nuse std::io;\n");
    let expected = json!([["std::fmt", 1], ["std::io", 4]]);
    assert_eq!(found["imports"], expected);
}

/// Text that looks like a comment or a string to a careless reader.
#[test]
fn literals_with_comment_and_quote_marks_hide_no_item() {
    let lab = Lab::new();
    for before in [
        "const A: char = '\"';",
        "const A: char = '\\'';",
        "const A: [char; 2] = ['/', '*'];",
        "const A: u8 = b'\"';",
        "const A: &[u8] = b\"/*\";",
        "const A: &[u8] = br#\"\"/*\"#;",
        "const A: &str = \"\\\"/*\";",
        "const A: &str = r##\"\"# /* \"##;",
        "const A: &std::ffi::CStr = c\"/*\";",
        "const A: &std::ffi::CStr = cr#\"/*\"#;",
        "const A: char = '\\u{2F}';",
        "const A: char = 'ü'; // it's",
        "fn a<'a>(x: &'a str) -> &'a str { x } // 'a",
        "fn r#type() {} /* \" */",
        "const A: i32 = 4 / 2; /* ' */",
        "// \"",
        "/* größe \" 🦀 */",
    ] {
        let found = facts(&lab, &format!("{before}\npub fn real() {{}}\n"));
        assert_eq!(found["exports"], json!([["real", 2]]), "{before}");
    }
}

/// A re-export has a line in the index, but its body is where it points.
#[test]
fn a_body_is_the_definition_and_not_its_reexport() {
    let lab = Lab::new();
    for export in ["pub use", "pub(crate) use"] {
        let root = project(
            &lab,
            &format!(
                "mod imp {{\n    pub fn thing() -> u8 {{\n        1\n    }}\n}}\n{export} imp::thing;\n"
            ),
        );
        let ran = lab.run(&root, &["body", "thing", "--json"]);
        assert!(ran.ok(), "{}", ran.text());
        assert_eq!(ran.out.matches("\"extent\"").count(), 1, "{}", ran.text());
        assert!(ran.out.contains("\"brace\""), "{}", ran.text());
    }
}

#[test]
fn every_spelling_of_a_quote_character_ends_where_it_should() {
    let lab = Lab::new();
    let long = format!(r"'\u{{2{}7}}'", "_".repeat(40));
    for quote in [r"'\x27'", r"'\''", r"'\u{27}'", r"b'\x27'", r"b'\''", &long] {
        let other = if quote.starts_with('b') {
            "b'\"'"
        } else {
            "'\"'"
        };
        let rust = format!(
            "pub fn before_it() {{}}\npub fn list() {{ let _ = [{quote},{other}]; }}\npub fn after_it() {{}}\n"
        );
        let facts = facts(&lab, &rust);
        assert_eq!(
            facts["exports"],
            json!([["before_it", 1], ["list", 2], ["after_it", 3]]),
            "{quote}"
        );
    }
}
