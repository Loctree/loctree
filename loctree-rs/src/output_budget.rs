//! Shared stdout budget for chatty human-facing commands.
//!
//! `loct twins`, `commands`, `occurrences` and `focus` used to print every
//! finding they had: 1.14 MB on a large monorepo, 60 KB on a mid-sized app. A
//! reader (or an agent) pays for those bytes whether or not it needed them. The
//! rule here is small and uniform:
//!
//! * a default view stays under [`TEXT_SOFT_BYTES`];
//! * nothing the default view prints ever exceeds [`TEXT_HARD_BYTES`];
//! * whatever was cut is *named* — `... (+N more groups; pass --all or
//!   --limit <N>)` — so a truncated view can never pass for the whole.
//!
//! Machine output (`--json`) is not capped here; callers opt into it and page
//! it with `--limit`/`--offset`.

/// Default text views aim to stay below this many bytes.
pub const TEXT_SOFT_BYTES: usize = 32_768;

/// No default text view may print more than this many bytes, ever.
pub const TEXT_HARD_BYTES: usize = 51_200;

/// How many consumers / dependencies an inline list names before `(+N more)`.
pub const INLINE_LIST_MAX: usize = 8;

/// How many `suggested next:` commands a view offers.
pub const NEXT_COMMANDS_MAX: usize = 5;

/// `... (+N more <noun>; <hint>)` when something was omitted, else `None`.
///
/// ```
/// use loctree::output_budget::more_tail;
/// assert_eq!(
///     more_tail(7, "groups", "pass --all or --limit <N>").as_deref(),
///     Some("... (+7 more groups; pass --all or --limit <N>)")
/// );
/// assert_eq!(more_tail(0, "groups", "pass --all"), None);
/// ```
pub fn more_tail(omitted: usize, noun: &str, hint: &str) -> Option<String> {
    (omitted > 0).then(|| format!("... (+{omitted} more {noun}; {hint})"))
}

/// First `max` items joined by `, `, followed by ` (+N more)` for the rest.
///
/// ```
/// use loctree::output_budget::inline_top;
/// let items: Vec<String> = (1..=10).map(|n| format!("f{n}")).collect();
/// assert_eq!(inline_top(&items, 3), "f1, f2, f3 (+7 more)");
/// assert_eq!(inline_top(&items[..2], 3), "f1, f2");
/// ```
pub fn inline_top<S: AsRef<str>>(items: &[S], max: usize) -> String {
    let shown = items.len().min(max);
    let mut out = items[..shown]
        .iter()
        .map(AsRef::as_ref)
        .collect::<Vec<_>>()
        .join(", ");
    if items.len() > shown {
        out.push_str(&format!(" (+{} more)", items.len() - shown));
    }
    out
}

/// Fit `text` into `soft` bytes on a line boundary and never past `hard`.
///
/// Text at or under `soft` is returned unchanged. Longer text keeps whole
/// lines while they fit, then ends with a line naming how many lines were cut.
/// A single line longer than `hard` is cut on a char boundary as a last resort.
pub fn cap_to(text: &str, soft: usize, hard: usize) -> String {
    if text.len() <= soft {
        return text.to_string();
    }
    // Leave room for the tail line so the total never passes `hard`.
    let budget = soft.min(hard.saturating_sub(160));
    let mut kept = String::new();
    let mut kept_lines = 0usize;
    let total_lines = text.lines().count();
    for line in text.lines() {
        if kept.len() + line.len() + 1 > budget {
            break;
        }
        kept.push_str(line);
        kept.push('\n');
        kept_lines += 1;
    }
    if kept_lines == 0 {
        // One monstrous first line: keep a prefix rather than printing nothing.
        let mut cut = budget.min(text.len());
        while cut > 0 && !text.is_char_boundary(cut) {
            cut -= 1;
        }
        kept.push_str(&text[..cut]);
        kept.push('\n');
    }
    let omitted = total_lines.saturating_sub(kept_lines);
    if omitted > 0 {
        kept.push_str(&format!(
            "... (+{omitted} more lines cut by the {soft}-byte output budget; narrow the query or pass --all)\n"
        ));
    }
    kept
}

/// [`cap_to`] with the shared [`TEXT_SOFT_BYTES`] / [`TEXT_HARD_BYTES`].
pub fn cap(text: &str) -> String {
    cap_to(text, TEXT_SOFT_BYTES, TEXT_HARD_BYTES)
}
