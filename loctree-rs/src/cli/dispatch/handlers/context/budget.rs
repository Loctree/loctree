//! Section rendering utilities for the pill renderer.

/// Section constants retained for transitional callers; enforcement is lossless.
pub struct Budget;

impl Budget {
    pub const TLDR_CAP: usize = 30;
    pub const WHERE_CAP: usize = 40;
    pub const LIVE_CAP: usize = 40;
    pub const MEMORY_CAP: usize = 30;
    pub const ACTION_CAP: usize = 40;
    pub const AUTHORITY_CAP: usize = 20;
}

/// Preserve all `lines` losslessly. Retained as a pass-through helper for
/// callers migrated off section truncation.
pub fn truncate_with_tail(lines: Vec<String>, _cap: usize) -> Vec<String> {
    lines
}

/// Rank items by `score` descending (higher = more relevant) and render every
/// item without silent truncation.
pub fn rank_and_render<T>(
    mut items: Vec<T>,
    _cap: usize,
    score: impl Fn(&T) -> i64,
    render: impl Fn(&T) -> String,
) -> Vec<String> {
    items.sort_by_key(|item| -score(item));
    items.iter().map(&render).collect()
}

/// Count rendered markdown lines (1 line per `\n`-terminated segment, with
/// trailing partial line counted). Used for sanity checks in the renderer
/// and the unit tests.
pub fn count_lines(markdown: &str) -> usize {
    if markdown.is_empty() {
        return 0;
    }
    let mut n = markdown.matches('\n').count();
    if !markdown.ends_with('\n') {
        n += 1;
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_preserves_all_lines_losslessly() {
        let input: Vec<String> = (0..20).map(|i| format!("row-{i}")).collect();
        let out = truncate_with_tail(input.clone(), 5);
        assert_eq!(out, input);
        assert_eq!(truncate_with_tail(input.clone(), 0), input);
    }

    #[test]
    fn rank_and_render_sorts_descending_without_dropping() {
        struct Row {
            name: &'static str,
            score: i64,
        }
        let rows = vec![
            Row {
                name: "low",
                score: 1,
            },
            Row {
                name: "high",
                score: 10,
            },
            Row {
                name: "mid",
                score: 5,
            },
        ];
        let rendered = rank_and_render(rows, 2, |r| r.score, |r| r.name.to_string());
        assert_eq!(rendered, vec!["high", "mid", "low"]);
    }

    #[test]
    fn count_lines_matches_section_caps() {
        let body = (0..50)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        // 50 lines (no trailing newline) → 50 counted.
        assert_eq!(count_lines(&body), 50);
        let with_nl = format!("{body}\n");
        assert_eq!(count_lines(&with_nl), 50);
        assert_eq!(count_lines(""), 0);
    }
}
