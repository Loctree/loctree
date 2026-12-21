//! Helper functions for command parsing.
//!
//! This module contains utility functions used across multiple command parsers:
//! - Color mode parsing
//! - JQ filter detection
//! - Command suggestion via Levenshtein distance

use std::path::Path;

use strsim::levenshtein;

use crate::cli::command::Command;
use crate::types::ColorMode;

const LEGACY_POSITIONAL_COMMANDS: &[&str] = &["tauri", "styles", "init", "search", "git", "for-ai"];

/// Check if an argument looks like a new-style subcommand.
pub fn is_subcommand(arg: &str) -> bool {
    Command::canonical_subcommand(arg).is_some()
}

pub(super) fn should_treat_unknown_as_subcommand(args: &[String], input: &str) -> bool {
    if input.is_empty()
        || input.starts_with('-')
        || is_jq_filter(input)
        || is_subcommand(input)
        || LEGACY_POSITIONAL_COMMANDS.contains(&input)
        || Path::new(input).exists()
    {
        return false;
    }

    let help_requested = args
        .iter()
        .any(|arg| matches!(arg.as_str(), "--help" | "-h"));

    help_requested || !looks_path_like(input)
}

/// Suggest a similar command using Levenshtein distance.
/// Returns Some(suggestion) if a close match is found.
pub(super) fn suggest_similar_command(input: &str) -> Option<&'static str> {
    let input_lower = input.to_lowercase();
    let mut best_match: Option<(&str, usize)> = None;
    let max_distance = if input_lower.len() >= 5 { 3 } else { 2 };

    for cmd in Command::subcommand_names() {
        let distance = levenshtein(&input_lower, cmd);
        if distance > 0 && distance <= max_distance {
            if let Some((best_cmd, best_dist)) = best_match {
                if distance < best_dist
                    || (distance == best_dist
                        && (cmd.len() < best_cmd.len()
                            || (cmd.len() == best_cmd.len() && cmd < best_cmd)))
                {
                    best_match = Some((cmd, distance));
                }
            } else {
                best_match = Some((cmd, distance));
            }
        }
    }

    best_match.map(|(cmd, _)| cmd)
}

pub(super) fn format_unknown_subcommand_error(input: &str) -> String {
    let mut message = format!("unknown subcommand '{}'", input);
    if let Some(suggestion) = suggest_similar_command(input) {
        message.push_str(&format!(", did you mean '{}'?", suggestion));
    } else {
        message.push('.');
    }
    message.push_str(
        "\nCommands include: auto, scan, tree, slice, context, repo-view, find, occurrences, findings, dead, cycles, trace, impact, focus, follow, doctor.\nRun 'loct --help' for available commands.",
    );
    message
}

/// Help-topic refusal: parser-rejected names (retired `sniff`/`zombie`, typos)
/// must not look like a live command. Suggest a live neighbour when one is close.
pub(crate) fn format_unknown_help_topic(topic: &str) -> String {
    let retirement = Command::retired_command_message(topic);
    let suggestion = match topic {
        "sniff" | "zombie" => Some("findings"),
        "crowd" => Some("twins"),
        _ => suggest_similar_command(topic),
    };
    let mut message = format!("unknown topic '{topic}'");
    if let Some(suggestion) = suggestion {
        message.push_str(&format!(", did you mean '{suggestion}'?"));
    } else {
        message.push('.');
    }
    if let Some(retirement) = retirement {
        message.push('\n');
        message.push_str(retirement.trim_end());
    }
    message.push_str("\nRun 'loct --help' for available commands.");
    message
}

/// Shared unknown-flag refusal for slice/impact so `--markdown` (context-only)
/// and other strays name the real vocabulary instead of a bare "Unknown option".
pub(crate) fn format_unknown_analysis_option(command: &str, arg: &str, accepted: &str) -> String {
    match arg {
        "--markdown" | "--md" => format!(
            "Unknown option '{arg}' for '{command}' command. did you mean `loct context --markdown`, or global `--json`? Accepted: {accepted}."
        ),
        _ => format!("Unknown option '{arg}' for '{command}' command. Accepted: {accepted}."),
    }
}

/// Check if argument looks like a jq filter expression
pub(super) fn is_jq_filter(arg: &str) -> bool {
    let trimmed = arg.trim();
    if trimmed.is_empty() {
        return false;
    }

    // Starts with . [ or { = jq filter
    if trimmed.starts_with('.') || trimmed.starts_with('[') || trimmed.starts_with('{') {
        // But not path-like ./foo or .\foo
        if trimmed.starts_with("./") || trimmed.starts_with(".\\") {
            return false;
        }
        // If it's a dotfile that exists on disk, treat as path
        if trimmed.starts_with('.')
            && !trimmed.contains('[')
            && !trimmed.contains('|')
            && std::path::Path::new(trimmed).exists()
        {
            return false;
        }
        return true;
    }
    false
}

fn looks_path_like(input: &str) -> bool {
    input == "."
        || input == ".."
        || input.starts_with('~')
        || input.contains('/')
        || input.contains('\\')
        || Path::new(input).extension().is_some()
}

/// Parse color mode from string value.
pub(super) fn parse_color_mode(value: &str) -> Result<ColorMode, String> {
    match value.to_lowercase().as_str() {
        "auto" => Ok(ColorMode::Auto),
        "always" | "yes" | "true" => Ok(ColorMode::Always),
        "never" | "no" | "false" => Ok(ColorMode::Never),
        _ => Err(format!(
            "Invalid color mode '{}'. Use: auto, always, or never.",
            value
        )),
    }
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_subcommand() {
        assert!(is_subcommand("auto"));
        assert!(is_subcommand("scan"));
        assert!(is_subcommand("tree"));
        assert!(is_subcommand("slice"));
        assert!(is_subcommand("prism"));
        assert!(is_subcommand("dead"));
        assert!(is_subcommand("findings"));
        assert!(is_subcommand("trace"));
        assert!(!is_subcommand("--tree"));
        assert!(!is_subcommand("-A"));
        assert!(!is_subcommand("unknown"));
    }

    #[test]
    fn test_is_jq_filter() {
        // Valid jq filters
        assert!(is_jq_filter(".metadata"));
        assert!(is_jq_filter(".files[]"));
        assert!(is_jq_filter(".files[0]"));
        assert!(is_jq_filter("[.files]"));
        assert!(is_jq_filter("{foo: .bar}"));
        assert!(is_jq_filter(".foo | .bar"));

        // Not jq filters
        assert!(!is_jq_filter("./foo"));
        assert!(!is_jq_filter(".\\foo"));
        assert!(!is_jq_filter("scan"));
        assert!(!is_jq_filter("--help"));
        assert!(!is_jq_filter(""));
    }

    #[test]
    fn test_parse_color_mode() {
        assert!(matches!(parse_color_mode("auto"), Ok(ColorMode::Auto)));
        assert!(matches!(parse_color_mode("always"), Ok(ColorMode::Always)));
        assert!(matches!(parse_color_mode("yes"), Ok(ColorMode::Always)));
        assert!(matches!(parse_color_mode("never"), Ok(ColorMode::Never)));
        assert!(matches!(parse_color_mode("no"), Ok(ColorMode::Never)));
        assert!(parse_color_mode("invalid").is_err());
    }

    #[test]
    fn every_live_parser_name_has_topic_help_and_full_reference_entry() {
        use crate::cli::command::Command;

        let full = Command::format_help_full();
        for name in Command::subcommand_names() {
            let text = Command::format_command_help(name)
                .unwrap_or_else(|| panic!("live parser name {name} has no topic help"));
            assert!(text.contains("USAGE:"), "{name}: {text}");
            assert!(
                full.lines().any(|line| {
                    line.trim()
                        .strip_prefix("loct ")
                        .and_then(|rest| rest.split_whitespace().next())
                        == Some(name)
                }),
                "live parser name {name} is missing from full reference"
            );
            for args in [
                vec![name.into(), "--help".into()],
                vec!["help".into(), name.into()],
            ] {
                let parsed = super::super::core::parse_command(&args)
                    .expect("live command help parses")
                    .expect("new command syntax is recognized");
                assert!(
                    matches!(parsed.command, Command::Help(_)),
                    "{name} executes an action"
                );
            }
        }
    }

    #[test]
    fn retired_help_explains_migration_without_claiming_live_support() {
        for name in ["sniff", "zombie"] {
            let message = format_unknown_help_topic(name);
            assert!(message.contains("has been retired"), "{message}");
            assert!(message.contains("loct findings"), "{message}");
            assert!(suggest_similar_command(name).is_none_or(|suggestion| suggestion != name));
        }
    }

    #[test]
    fn w4_01_help_matches_parser_vocabulary() {
        use crate::cli::command::Command;

        for dead in ["sniff", "zombie"] {
            assert!(
                Command::format_command_help(dead).is_none(),
                "help must not advertise parser-rejected command {dead}"
            );
            let msg = format_unknown_help_topic(dead);
            assert!(
                msg.contains("unknown topic"),
                "help {dead} must be unknown topic: {msg}"
            );
            assert!(
                msg.contains("did you mean"),
                "help {dead} must include did-you-mean: {msg}"
            );
        }

        let extra_topics = ["jq", "sniff", "zombie"];
        for topic in Command::subcommand_names().chain(extra_topics) {
            let Some(text) = Command::format_command_help(topic) else {
                continue;
            };
            assert!(
                !text.contains("loct sniff"),
                "{topic} help advertises retired sniff"
            );
            assert!(
                !text.contains("loct zombie"),
                "{topic} help advertises retired zombie"
            );
            if topic == "jq" {
                continue;
            }
            assert!(
                is_subcommand(topic),
                "help advertises '{topic}' but parser SUBCOMMANDS does not include it"
            );
        }
    }
}
