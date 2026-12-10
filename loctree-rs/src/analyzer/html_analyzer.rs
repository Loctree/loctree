use std::collections::HashSet;
use std::path::Path;

use crate::types::{FileAnalysis, ImportEntry, ImportKind, ImportResolutionKind};

use super::ast_js;
use super::resolvers::TsPathResolver;

/// Represents a script block extracted from HTML
#[derive(Debug, Clone)]
pub struct ScriptBlock {
    pub content: String,
    pub src: Option<String>,
    /// Original 1-based line containing the first byte of inline content
    /// (or the opening tag for an external script). JS line 1 maps here.
    pub line_offset: usize,
}

/// Extract script blocks from HTML content
pub fn extract_script_blocks(html: &str) -> Vec<ScriptBlock> {
    let mut blocks = Vec::new();
    let mut current_line = 1;

    // Simple regex-based extraction for <script> tags
    // This is intentionally simple - no full HTML parser needed for this use case
    let mut chars = html.char_indices().peekable();

    while let Some((idx, ch)) = chars.next() {
        if ch == '\n' {
            current_line += 1;
        }

        // Look for opening <script tag
        if ch == '<' {
            // Check if this is a script tag
            let remaining = &html[idx..];
            if remaining.starts_with("<script") {
                // Extract the full opening tag
                if let Some(tag_end_idx) = find_tag_end(remaining) {
                    let tag = &remaining[..tag_end_idx];

                    // Parse src attribute from the opening tag
                    let src = parse_src_attribute(tag);

                    // If it has a src attribute, it's an external script reference
                    if let Some(src_path) = src.clone() {
                        blocks.push(ScriptBlock {
                            content: String::new(),
                            src: Some(src_path),
                            line_offset: current_line,
                        });
                    }

                    // Find the closing </script> tag
                    let after_tag = &html[idx + tag_end_idx..];
                    // Bytes to skip past the ENTIRE script element (opening tag +
                    // body + closing tag), so the outer char iterator below never
                    // re-walks characters already accounted for here. Previously
                    // only the opening tag was skipped (see old `skip` below),
                    // so the main loop's `if ch == '\n' { current_line += 1; }`
                    // re-counted every newline inside the script body a second
                    // time, on top of the explicit count that used to live here
                    // — a drift that compounds across every script block in the
                    // file (observed +1351 lines on real repos).
                    let consumed_len = if let Some(close_idx) = after_tag.find("</script>") {
                        let content = &after_tag[..close_idx];

                        // Only extract inline scripts (no src attribute)
                        if src.is_none() && !content.trim().is_empty() {
                            blocks.push(ScriptBlock {
                                content: content.to_string(),
                                src: None,
                                // Opening tags may span several physical lines.
                                // The skip loop remains the sole owner of advancing
                                // current_line; this only locates the body start.
                                line_offset: current_line
                                    + tag.bytes().filter(|b| *b == b'\n').count(),
                            });
                        }

                        tag_end_idx + close_idx + "</script>".len()
                    } else {
                        // No closing tag found (malformed HTML) - only the
                        // opening tag was consumed, matching prior behavior.
                        tag_end_idx
                    };

                    // Skip past the entire consumed span (opening tag + body +
                    // closing tag when present). This loop is now the SINGLE
                    // place that advances `current_line` for characters inside
                    // the script element - nothing else double-counts them.
                    //
                    // `consumed_len` is a BYTE length, but `chars` below yields
                    // one Unicode scalar per iteration - skipping byte-many
                    // chars overshoots on any non-ASCII script body and can
                    // swallow the markup (even the next <script>) that follows
                    // the element. Convert the span to a character count first,
                    // excluding the `<` the outer loop already consumed.
                    let skip = html[idx + '<'.len_utf8()..idx + consumed_len]
                        .chars()
                        .count();
                    for _ in 0..skip {
                        if let Some((_, ch)) = chars.next()
                            && ch == '\n'
                        {
                            current_line += 1;
                        }
                    }
                }
            }
        }
    }

    blocks
}

/// Find the end of an HTML tag (the '>' character)
fn find_tag_end(tag_str: &str) -> Option<usize> {
    tag_str.find('>').map(|i| i + 1)
}

/// Parse the src attribute from a script tag
fn parse_src_attribute(tag: &str) -> Option<String> {
    if let Some(src_start) = tag.find("src=") {
        let after_eq = &tag[src_start + 4..];
        if let Some(quote) = after_eq.chars().next()
            && (quote == '"' || quote == '\'')
        {
            let src_value = after_eq[1..].split(quote).next().unwrap_or("").trim();

            if !src_value.is_empty() {
                return Some(src_value.to_string());
            }
        }
    }

    None
}

/// Analyze HTML file - extract scripts and parse them as JavaScript
pub(crate) fn analyze_html_file(
    content: &str,
    path: &Path,
    root: &Path,
    extensions: Option<&HashSet<String>>,
    ts_resolver: Option<&TsPathResolver>,
    relative: String,
    command_cfg: &super::ast_js::CommandDetectionConfig,
) -> FileAnalysis {
    let mut combined_analysis = FileAnalysis {
        path: relative.clone(),
        language: "html".to_string(),
        ..Default::default()
    };

    let script_blocks = extract_script_blocks(content);

    for block in script_blocks {
        // Handle external script references (src attribute)
        if let Some(src_path) = block.src {
            // Create an import entry for external scripts
            combined_analysis.imports.push(ImportEntry {
                line: None,
                source: src_path.clone(),
                source_raw: src_path.clone(),
                kind: ImportKind::SideEffect,
                resolved_path: None, // Will be resolved later by the resolver
                is_bare: !src_path.starts_with('.') && !src_path.starts_with('/'),
                symbols: vec![],
                resolution: ImportResolutionKind::Unknown, // External script, resolution unknown
                is_type_checking: false,
                is_lazy: false,
                is_crate_relative: false,
                is_super_relative: false,
                is_self_relative: false,
                raw_path: src_path,
                is_mod_declaration: false,
            });
            continue;
        }

        // Parse inline script content as JavaScript
        if !block.content.trim().is_empty() {
            let script_analysis = ast_js::analyze_js_file_ast(
                &block.content,
                path,
                root,
                extensions,
                ts_resolver,
                relative.clone(),
                command_cfg,
            );

            // Merge the analysis results
            merge_analysis(&mut combined_analysis, script_analysis, block.line_offset);
        }
    }

    combined_analysis
}

/// Merge script analysis into the combined HTML analysis
/// Adjusts line numbers based on the script block's position in the HTML
fn merge_analysis(target: &mut FileAnalysis, source: FileAnalysis, line_offset: usize) {
    // Both the content-start coordinate and JS facts are 1-based. Leading
    // newlines in the body are already counted by the JS position owner.
    let line_offset = line_offset - 1;
    // Merge imports
    for mut imp in source.imports {
        imp.line = imp.line.map(|line| line + line_offset);
        target.imports.push(imp);
    }

    // Merge exports (adjust line numbers)
    for mut exp in source.exports {
        if let Some(line) = exp.line {
            exp.line = Some(line + line_offset);
        }
        target.exports.push(exp);
    }

    // Merge reexports
    for re in source.reexports {
        target.reexports.push(re);
    }

    // Merge dynamic imports
    for dyn_imp in source.dynamic_imports {
        target.dynamic_imports.push(dyn_imp);
    }

    // Merge command calls (adjust line numbers)
    for mut cmd in source.command_calls {
        cmd.line += line_offset;
        target.command_calls.push(cmd);
    }

    // Merge event emits/listens (adjust line numbers)
    for mut evt in source.event_emits {
        evt.line += line_offset;
        target.event_emits.push(evt);
    }

    for mut evt in source.event_listens {
        evt.line += line_offset;
        target.event_listens.push(evt);
    }

    // Merge event constants
    target.event_consts.extend(source.event_consts);

    // Merge signature uses (adjust line numbers)
    for mut sig in source.signature_uses {
        sig.line = sig.line.map(|l| l + line_offset);
        target.signature_uses.push(sig);
    }

    // Merge string literals (adjust line numbers)
    for mut lit in source.string_literals {
        lit.line += line_offset;
        target.string_literals.push(lit);
    }

    // Preserve the JS symbol and usage facts as physical HTML locations too.
    for mut symbol in source.local_symbols {
        symbol.line = symbol.line.map(|line| line + line_offset);
        target.local_symbols.push(symbol);
    }
    for mut usage in source.symbol_usages {
        usage.line += line_offset;
        target.symbol_usages.push(usage);
    }
    for mut casing in source.command_payload_casing {
        casing.line += line_offset;
        target.command_payload_casing.push(casing);
    }

    // Merge local uses (critical for dead code detection)
    for usage in source.local_uses {
        if !target.local_uses.contains(&usage) {
            target.local_uses.push(usage);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn d33_same_line_artifact_sites_do_not_replace_authored_sites() {
        let bundle = format!(
            "const padding = '{}'; emit('shared'); listen('shared', () => {{}});",
            "x".repeat(6000)
        );
        let authored = "emit('shared'); listen('shared', () => {});";
        for (first, second) in [(authored, bundle.as_str()), (bundle.as_str(), authored)] {
            let html = format!("<script>{first}</script><script>{second}</script>");
            let file = analyze_html_file(
                &html,
                Path::new("page.html"),
                Path::new("."),
                None,
                None,
                "page.html".into(),
                &ast_js::CommandDetectionConfig::default(),
            );
            assert_eq!(file.event_emits.len(), 2);
            assert_eq!(
                file.event_listens.len(),
                2,
                "bare listen is a supported AST call"
            );
            let mut bridges = vec![crate::snapshot::EventBridge {
                name: "shared".into(),
                emits: file
                    .event_emits
                    .iter()
                    .map(|e| (file.path.clone(), e.line, e.kind.clone()))
                    .collect(),
                listens: file
                    .event_listens
                    .iter()
                    .map(|e| (file.path.clone(), e.line))
                    .collect(),
                is_fe_sync: false,
                same_file_sync: false,
            }];
            let files = [file];
            let excluded = crate::analyzer::classify::filter_event_bridges(&mut bridges, &files);
            assert_eq!(excluded.vendored, 2);
            assert_eq!(bridges.len(), 1);
            assert_eq!(bridges[0].emits.len(), 1);
            assert_eq!(bridges[0].listens.len(), 1);
            assert!(!bridges[0].emits[0].2.contains("artifact"));
            crate::analyzer::classify::filter_event_bridges(&mut bridges, &files);
            assert_eq!(bridges[0].emits.len(), 1);
            assert_eq!(bridges[0].listens.len(), 1);
        }
    }

    #[test]
    fn d33_inline_coordinates_are_physical_source_lines() {
        let script = "import { value } from './dep.js';\n\
export { value as forwarded } from './dep.js';\n\
export function transform(input: Payload): Payload { return input; }\n\
const local = transform(value);\n\
invoke('load_data');\n\
emit('zażółć🚀');\n\
listen('zażółć🚀', () => {});\n\
import('./lazy.js');";
        let path = Path::new("page.html");
        let cfg = ast_js::CommandDetectionConfig::default();
        let analyze = |html: &str| {
            analyze_html_file(
                html,
                path,
                Path::new("."),
                None,
                None,
                "page.html".into(),
                &cfg,
            )
        };
        let direct = ast_js::analyze_js_file_ast(
            script,
            path,
            Path::new("."),
            None,
            None,
            "page.html".into(),
            &cfg,
        );
        assert_eq!(direct.imports.len(), 2);
        assert_eq!(direct.reexports.len(), 1);
        assert!(!direct.dynamic_imports.is_empty());
        assert!(!direct.exports.is_empty());
        assert!(!direct.local_symbols.is_empty());
        assert!(!direct.symbol_usages.is_empty());
        assert_eq!(direct.command_calls.len(), 1);
        assert_eq!(direct.event_emits.len(), 1);
        assert_eq!(direct.event_listens.len(), 1);
        assert_eq!(direct.signature_uses.len(), 2);
        assert!(!direct.string_literals.is_empty());

        for (prefix, suffix) in [
            ("<script>", "</script>"),
            ("<!doctype html>\n<script>\n", "\n</script>"),
            ("<script\n type=\"module\"\n>", "</script>"),
            (
                "żółw🚀\r\n<script\r\n type=\"module\"\r\n>\r\n",
                "\r\n</script>",
            ),
        ] {
            let html = format!("{prefix}{script}{suffix}");
            let mapped = analyze(&html);
            let offset = prefix.bytes().filter(|b| *b == b'\n').count();
            // All populated line fields must shift by the exact physical prefix.
            // This also asserts nonzero facts and preservation of unknown lines.
            for field in [
                "imports",
                "exports",
                "local_symbols",
                "symbol_usages",
                "command_calls",
                "event_emits",
                "event_listens",
                "signature_uses",
                "string_literals",
            ] {
                let raw = serde_json::to_value(&direct).expect("direct JS facts");
                let got = serde_json::to_value(&mapped).expect("mapped HTML facts");
                let raw = raw[field].as_array().expect("fact array");
                let got = got[field].as_array().expect("fact array");
                assert_eq!(got.len(), raw.len(), "{field}: {prefix:?}");
                for (raw, got) in raw.iter().zip(got) {
                    let expected = raw["line"].as_u64().map(|l| l + offset as u64);
                    assert_eq!(got["line"].as_u64(), expected, "{field}: {prefix:?}: {got}");
                    if let Some(line) = expected {
                        assert!((1..=html.lines().count() as u64).contains(&line));
                    }
                }
            }
            assert_eq!(mapped.reexports.len(), 1);
            assert_eq!(mapped.dynamic_imports, direct.dynamic_imports);
        }

        for html in [
            "<script>emit('first');</script><script>emit('second');</script>",
            "zażółć🚀<script>emit('first');</script><script>emit('second');</script>",
        ] {
            let mapped = analyze(html);
            assert_eq!(mapped.event_emits.len(), 2);
            assert!(mapped.event_emits.iter().all(|e| e.line == 1));
        }
        let mapped =
            analyze("<script>emit('first');</script>\r\n<script\r\n>emit('second');</script>");
        assert_eq!(
            mapped
                .event_emits
                .iter()
                .map(|e| e.line)
                .collect::<Vec<_>>(),
            vec![1, 3]
        );
    }

    #[test]
    fn test_extract_basic_script() {
        let html = r#"
<!DOCTYPE html>
<html>
<head>
    <script>
        console.log("Hello");
    </script>
</head>
</html>
        "#;

        let blocks = extract_script_blocks(html);
        assert_eq!(blocks.len(), 1);
        assert!(blocks[0].content.contains("console.log"));
    }

    #[test]
    fn test_extract_module_script() {
        let html = r#"
<script type="module">
    import { foo } from './bar.js';
</script>
        "#;

        let blocks = extract_script_blocks(html);
        assert_eq!(blocks.len(), 1);
        assert!(blocks[0].content.contains("import"));
    }

    #[test]
    fn test_extract_external_script() {
        let html = r#"
<script src="./external.js"></script>
<script src="/absolute/path.js"></script>
<script src="https://cdn.example.com/lib.js"></script>
        "#;

        let blocks = extract_script_blocks(html);
        assert_eq!(blocks.len(), 3);
        assert_eq!(blocks[0].src, Some("./external.js".to_string()));
        assert_eq!(blocks[1].src, Some("/absolute/path.js".to_string()));
        assert_eq!(
            blocks[2].src,
            Some("https://cdn.example.com/lib.js".to_string())
        );
    }

    #[test]
    fn test_extract_mixed_scripts() {
        let html = r#"
<html>
<script src="external.js"></script>
<script>
    const x = 1;
</script>
<script type="module">
    import { y } from './y.js';
</script>
</html>
        "#;

        let blocks = extract_script_blocks(html);
        assert_eq!(blocks.len(), 3);

        // First: external script
        assert!(blocks[0].src.is_some());

        // Second: inline JavaScript
        assert!(blocks[1].src.is_none());
        assert!(blocks[1].content.contains("const x"));

        // Third: inline module
        assert!(blocks[2].src.is_none());
        assert!(blocks[2].content.contains("import"));
    }

    #[test]
    fn test_empty_script_ignored() {
        let html = r#"
<script></script>
<script>   </script>
        "#;

        let blocks = extract_script_blocks(html);
        // Empty scripts should be filtered out
        assert_eq!(blocks.len(), 0);
    }

    #[test]
    fn test_line_offset_tracking() {
        let html = r#"<!DOCTYPE html>
<html>
<head>
    <script>
        const x = 1;
    </script>
</head>
</html>"#;

        let blocks = extract_script_blocks(html);
        assert_eq!(blocks.len(), 1);
        // Script starts on line 4 (after <!DOCTYPE>, <html>, <head>, <script>)
        assert_eq!(blocks[0].line_offset, 4);
    }

    /// H3(c) RED: a second script block's line_offset must not be inflated
    /// by newlines inside an earlier block's content getting counted twice
    /// (once explicitly, once again when the outer char loop re-walked
    /// content it had not actually skipped past).
    #[test]
    fn test_multiple_script_blocks_no_double_counted_lines() {
        let html = "<!DOCTYPE html>\n\
<html>\n\
<head>\n\
<script>\n\
line1\n\
line2\n\
line3\n\
</script>\n\
</head>\n\
<body>\n\
<script>\n\
console.log('second');\n\
</script>\n\
</body>\n\
</html>";

        let blocks = extract_script_blocks(html);
        assert_eq!(blocks.len(), 2);
        // First <script> opens on line 4.
        assert_eq!(blocks[0].line_offset, 4);
        // Second <script> opens on line 11 by plain manual line counting.
        // The pre-fix code drifted this forward by the newline count of the
        // first block's content (here +4, landing on 15).
        assert_eq!(
            blocks[1].line_offset, 11,
            "second script block's line_offset must not be inflated by \
             double-counted newlines from an earlier block's content"
        );
    }

    /// A non-ASCII script body must not make the skip loop overshoot: the
    /// consumed span is measured in bytes, the outer loop walks chars, and
    /// skipping byte-many chars used to eat the markup after the element -
    /// including a following <script>, which then silently disappeared.
    #[test]
    fn test_non_ascii_script_body_does_not_swallow_next_script() {
        let html = "<html>\n\
<head>\n\
<script>\n\
const powitanie = 'zażółć gęślą jaźń — 🚀🚀🚀';\n\
</script>\n\
<script>\n\
console.log('survivor');\n\
</script>\n\
</head>\n\
</html>";

        let blocks = extract_script_blocks(html);
        assert_eq!(
            blocks.len(),
            2,
            "the script after a non-ASCII body must still be extracted"
        );
        assert!(blocks[0].content.contains("zażółć"));
        assert!(blocks[1].content.contains("survivor"));
        assert_eq!(blocks[0].line_offset, 3);
        assert_eq!(blocks[1].line_offset, 6);
    }
}
