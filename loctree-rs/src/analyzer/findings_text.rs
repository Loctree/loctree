//! Human text view of the canonical findings artifact.
//!
//! `loct findings` is the machine-truth surface and emits 43-471 KB of JSON.
//! A person running it without `--json` wants the shape of the answer, not the
//! roster. This module renders that shape in a hard-capped [`FINDINGS_TEXT_MAX_BYTES`]:
//! headline counts by category, the first few items of each, and the exact
//! commands for everything omitted. `--json` keeps the full artifact byte for byte.

use std::fmt::Write as _;

use super::findings::Findings;
use super::health_inputs::{AUDIT_BASIS, STRUCTURAL_BASIS};

/// Hard ceiling for the default text view.
pub const FINDINGS_TEXT_MAX_BYTES: usize = 4096;

/// Items listed per category before the `+N more` tail.
const TOP_ITEMS: usize = 5;

/// Longest single line; long monorepo paths are cut with an ellipsis.
const MAX_LINE_CHARS: usize = 118;

const LINTING_NOTE: &str = "Note: generic JS/TS/Rust syntax & style linting is delegated to `oxlint` (JS/TS) and `clippy` (Rust); Loctree focuses on structural truth.";
const FOOTER: &str = "Full roster: `loct findings --json` · counts only: `loct findings --summary` · drill down: `loct dead`, `loct cycles`, `loct twins`";

/// Cut `line` to at most `MAX_LINE_CHARS` characters, ending in `...`.
fn clip(line: &str) -> String {
    if line.chars().count() <= MAX_LINE_CHARS {
        return line.to_string();
    }
    let kept: String = line.chars().take(MAX_LINE_CHARS - 3).collect();
    format!("{kept}...")
}

fn more_tail(shown: usize, total: usize, drill: &str) -> Option<String> {
    let rest = total.saturating_sub(shown);
    (rest > 0).then(|| format!("  ... (+{rest} more; {drill})"))
}

/// Render the findings artifact as a short human summary, at most
/// [`FINDINGS_TEXT_MAX_BYTES`] bytes.
pub fn render_findings_text(findings: &Findings) -> String {
    let summary = &findings.summary;
    let mut sections: Vec<Vec<String>> = Vec::new();

    // Headline: always kept.
    let mut head = vec![format!(
        "loct findings · {} files · {} LOC · loctree {}",
        summary.files, summary.loc, findings.loctree
    )];
    match (summary.health_score, summary.health_reason.as_deref()) {
        (Some(score), _) => head.push(format!("Health: {score}/100")),
        (None, Some(reason)) => head.push(format!("Health: n/a ({reason})")),
        (None, None) => head.push("Health: n/a".to_string()),
    }
    head.push(clip(&format!("Scope: {STRUCTURAL_BASIS}.")));
    head.push(clip(&format!(
        "`loct audit` scores {AUDIT_BASIS}: a narrower number, not comparable."
    )));
    sections.push(head);

    // Counts by category.
    let cycles = &summary.cycles;
    sections.push(vec![
        "Counts".to_string(),
        format!("  dead exports      {}", summary.dead_parrots),
        format!("  shadow exports    {}", summary.shadow_exports),
        format!("  duplicate groups  {}", summary.duplicate_groups),
        format!(
            "  cycles            {} (breaking {} · structural {} · diamond {} · lazy {})",
            cycles.breaking + cycles.structural + cycles.diamond + cycles.lazy,
            cycles.breaking,
            cycles.structural,
            cycles.diamond,
            cycles.lazy
        ),
        format!("  barrel chaos      {}", summary.barrel_chaos),
    ]);

    // Top dead exports: high confidence first, entry points last.
    if !findings.dead_parrots.is_empty() {
        let mut dead: Vec<_> = findings.dead_parrots.iter().collect();
        dead.sort_by_key(|item| {
            (
                item.entrypoint,
                !matches!(item.confidence.as_str(), "high" | "very-high"),
            )
        });
        let mut block = vec![format!(
            "Dead exports (top {} of {})",
            TOP_ITEMS.min(dead.len()),
            dead.len()
        )];
        for item in dead.iter().take(TOP_ITEMS) {
            let place = match item.line {
                Some(line) if line > 0 => format!("{}:{line}", item.file),
                _ => item.file.clone(),
            };
            block.push(clip(&format!(
                "  {} {} [{}]",
                place, item.symbol, item.confidence
            )));
        }
        block.extend(more_tail(TOP_ITEMS, dead.len(), "`loct dead`"));
        sections.push(block);
    }

    if !findings.cycles.is_empty() {
        let mut block = vec![format!(
            "Cycles (top {} of {})",
            TOP_ITEMS.min(findings.cycles.len()),
            findings.cycles.len()
        )];
        for cycle in findings.cycles.iter().take(TOP_ITEMS) {
            let chain = cycle.files.join(" -> ");
            block.push(clip(&format!("  {}: {chain}", cycle.cycle_type)));
        }
        block.extend(more_tail(TOP_ITEMS, findings.cycles.len(), "`loct cycles`"));
        sections.push(block);
    }

    if !findings.duplicates.is_empty() {
        let mut block = vec![format!(
            "Duplicate groups (top {} of {})",
            TOP_ITEMS.min(findings.duplicates.len()),
            findings.duplicates.len()
        )];
        for group in findings.duplicates.iter().take(TOP_ITEMS) {
            let class = group.class.as_deref().unwrap_or("-");
            block.push(clip(&format!(
                "  {} · {} files · {} · canonical {}",
                group.symbol,
                group.files.len(),
                class,
                group.canonical
            )));
        }
        block.extend(more_tail(
            TOP_ITEMS,
            findings.duplicates.len(),
            "`loct twins`",
        ));
        sections.push(block);
    }

    if !findings.quick_wins.is_empty() {
        let mut block = vec![format!(
            "Quick wins (top {} of {})",
            3.min(findings.quick_wins.len()),
            findings.quick_wins.len()
        )];
        for win in findings.quick_wins.iter().take(3) {
            let target = match &win.symbol {
                Some(symbol) => format!("{}::{symbol}", win.file),
                None => win.file.clone(),
            };
            block.push(clip(&format!("  {}: {target}", win.action)));
        }
        block.extend(more_tail(
            3,
            findings.quick_wins.len(),
            "`loct findings --json`",
        ));
        sections.push(block);
    }

    // Assemble section by section; drop whole trailing sections rather than
    // cutting one mid-line. The linting note + footer are reserved up front so they always fit.
    let reserve = LINTING_NOTE.len() + FOOTER.len() + 4;
    let mut out = String::new();
    for (index, section) in sections.iter().enumerate() {
        let mut block = String::new();
        for line in section {
            let _ = writeln!(block, "{line}");
        }
        let separator = usize::from(index > 0);
        if out.len() + separator + block.len() + reserve > FINDINGS_TEXT_MAX_BYTES {
            if index == 0 {
                // The headline alone is oversized only on pathological input;
                // keep what fits instead of emitting nothing.
                let mut cut = FINDINGS_TEXT_MAX_BYTES.saturating_sub(reserve);
                while cut > 0 && !block.is_char_boundary(cut) {
                    cut -= 1;
                }
                out.push_str(&block[..cut]);
                out.push('\n');
            }
            break;
        }
        if index > 0 {
            out.push('\n');
        }
        out.push_str(&block);
    }
    out.push('\n');
    out.push_str(LINTING_NOTE);
    out.push('\n');
    out.push_str(FOOTER);
    out.push('\n');
    out
}
