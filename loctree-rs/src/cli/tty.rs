//! Interactive TTY and non-interactive agent/CI environment detection.
//!
//! Agent harnesses and PTY-backed terminal multiplexers routinely run shell
//! commands inside a PTY where `std::io::IsTerminal::is_terminal()` returns
//! `true`, even though no human operator is present to answer stdin prompts or
//! watch interactive animations. Centralize both checks here so CLI handlers
//! never mistake an automated harness PTY for a human terminal.

use std::io::IsTerminal;

/// Environment variables whose truthy presence marks the process as running
/// inside CI, an automated harness, or an AI agent session.
const NON_INTERACTIVE_ENV_VARS: &[&str] = &[
    // Explicit overrides & CI runners
    "LOCT_NON_INTERACTIVE",
    "NONINTERACTIVE",
    "CI",
    // AI agent harnesses
    "CLAUDECODE",
    "CLAUDE_CODE_ENTRYPOINT",
    "CODEX_CI",
    "CODEX_THREAD_ID",
    "CODEX_SANDBOX",
    "CODEX_MANAGED_BY_NPM",
    "ANTIGRAVITY_AGENT",
    "AGY_SESSION_ID",
    "GEMINI_CLI",
    "CURSOR_AGENT",
    "AIDER",
    "OPENCODE",
    "VC_AGENT_RUN_ID",
    "VIBECRAFTED_RUN_ID",
];

fn is_truthy_env(val: &str) -> bool {
    let trimmed = val.trim();
    if trimmed.is_empty() {
        return false;
    }
    !matches!(
        trimmed.to_ascii_lowercase().as_str(),
        "0" | "false" | "no" | "off"
    )
}

/// Returns `true` when the environment lookup indicates CI, an agent harness,
/// or a dumb/non-interactive terminal.
pub fn is_non_interactive_env_with<F>(lookup: F) -> bool
where
    F: Fn(&str) -> Option<String>,
{
    if NON_INTERACTIVE_ENV_VARS
        .iter()
        .any(|var| lookup(var).is_some_and(|val| is_truthy_env(&val)))
    {
        return true;
    }

    lookup("TERM").is_some_and(|term| term.trim().eq_ignore_ascii_case("dumb"))
}

/// Returns `true` when the current process environment indicates CI, an agent
/// harness, or a dumb/non-interactive terminal.
pub fn is_non_interactive_env() -> bool {
    is_non_interactive_env_with(|key| std::env::var(key).ok())
}

/// Returns `true` only when `stdin` is attached to a terminal and no agent/CI
/// non-interactive environment marker is active.
pub fn stdin_is_interactive_human() -> bool {
    std::io::stdin().is_terminal() && !is_non_interactive_env()
}

/// Returns `true` only when `stderr` is attached to a terminal and no agent/CI
/// non-interactive environment marker is active.
pub fn stderr_is_interactive_human() -> bool {
    std::io::stderr().is_terminal() && !is_non_interactive_env()
}

/// Returns `true` only when both `stdout` and `stderr` are attached to
/// terminals and no agent/CI non-interactive environment marker is active.
pub fn stdout_and_stderr_are_interactive_human() -> bool {
    std::io::stdout().is_terminal() && std::io::stderr().is_terminal() && !is_non_interactive_env()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn lookup_from<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        let map: HashMap<&str, &str> = pairs.iter().copied().collect();
        move |key| map.get(key).map(|value| (*value).to_string())
    }

    #[test]
    fn clean_human_terminal_is_interactive() {
        assert!(!is_non_interactive_env_with(lookup_from(&[(
            "TERM",
            "xterm-256color"
        )])));
        assert!(!is_non_interactive_env_with(lookup_from(&[])));
    }

    #[test]
    fn agent_and_ci_markers_and_dumb_term_disable_interactivity() {
        let cases = [
            ("CLAUDECODE", "1"),
            ("CLAUDE_CODE_ENTRYPOINT", "cli"),
            ("CODEX_THREAD_ID", "abc"),
            ("CODEX_CI", "1"),
            ("CODEX_SANDBOX", "seatbelt"),
            ("CODEX_MANAGED_BY_NPM", "1"),
            ("ANTIGRAVITY_AGENT", "1"),
            ("AGY_SESSION_ID", "session-123"),
            ("GEMINI_CLI", "1"),
            ("CURSOR_AGENT", "1"),
            ("AIDER", "1"),
            ("OPENCODE", "1"),
            ("VC_AGENT_RUN_ID", "run-1"),
            ("VIBECRAFTED_RUN_ID", "run-2"),
            ("CI", "true"),
            ("NONINTERACTIVE", "1"),
            ("LOCT_NON_INTERACTIVE", "1"),
            ("TERM", "dumb"),
            ("TERM", " DUMB "),
        ];

        for (key, value) in cases {
            assert!(
                is_non_interactive_env_with(lookup_from(&[(key, value)])),
                "expected {key}={value} to mark env non-interactive"
            );
        }
    }

    #[test]
    fn explicit_falsy_markers_remain_interactive() {
        let cases = [
            ("CI", "0"),
            ("CLAUDECODE", "false"),
            ("CLAUDECODE", "FALSE"),
            ("LOCT_NON_INTERACTIVE", ""),
            ("LOCT_NON_INTERACTIVE", "   "),
            ("NONINTERACTIVE", "no"),
            ("ANTIGRAVITY_AGENT", "off"),
        ];

        for (key, value) in cases {
            assert!(
                !is_non_interactive_env_with(lookup_from(&[(key, value)])),
                "expected falsy {key}={value:?} not to trigger non-interactive mode"
            );
        }
    }
}
