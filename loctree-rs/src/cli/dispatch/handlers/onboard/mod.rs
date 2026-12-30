//! `loct onboard` handler and first-run interactive onboarding guard.

pub mod content;
pub mod http;
pub mod integrations;
pub mod tui;

use std::io::IsTerminal;
use std::path::{Path, PathBuf};

use super::super::{DispatchResult, GlobalOptions};
use crate::cli::command::{Command, OnboardMode, OnboardOptions, OnboardScope, ParsedCommand};
use crate::cli::tty::is_non_interactive_env_with;
use crate::config::{
    ConfigScope, LoctreeConfig, OnboardingPreferences, is_onboarding_completed,
    project_config_path, reset_onboarding_flag, save_scoped_onboarding_config, user_config_dir,
    user_config_path,
};

use content::OnboardingInitialState;
use http::{HttpServerConfig, run_http_server};
use integrations::{
    IntegrationsOptions, McpInstallStatus, SkillInstallStatus, apply_integrations,
    inspect_integrations, resolve_home_dir,
};
use tui::{
    FirstRunChoice, TuiOutcome, print_integrations_section, print_quick_start_section,
    prompt_first_run_mode, run_tui_wizard,
};

/// Outcome of the first-run bare `loct` onboarding check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FirstRunAction {
    /// Onboarding ran (or user completed/cancelled it) — exit cleanly.
    Handled,
    /// User chose to skip or guard decided not to intercept — continue normal command.
    ContinueCommand,
}

fn resolve_project_root(project: Option<&Path>) -> PathBuf {
    project
        .map(Path::to_path_buf)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

fn build_initial_state(scope: OnboardScope, project_root: &Path) -> OnboardingInitialState {
    let config_scope = match scope {
        OnboardScope::User => ConfigScope::User,
        OnboardScope::Project => ConfigScope::Project,
    };
    let existing = match config_scope {
        ConfigScope::User => LoctreeConfig::load_user(),
        ConfigScope::Project => LoctreeConfig::load(project_root),
    };
    let user_path = user_config_path()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "~/.loctree/config.toml".to_string());
    let project_path = project_config_path(project_root).display().to_string();

    OnboardingInitialState {
        scope: config_scope,
        user_path,
        project_path,
        prefs: OnboardingPreferences::from_config(&existing),
    }
}

fn target_path_for_scope(scope: OnboardScope, project_root: &Path) -> Result<PathBuf, String> {
    match scope {
        OnboardScope::User => user_config_path().ok_or_else(|| {
            "Could not resolve ~/.loctree/config.toml (set LOCTREE_CONFIG_DIR or HOME)".to_string()
        }),
        OnboardScope::Project => Ok(project_config_path(project_root)),
    }
}

/// Dispatch `loct onboard`.
pub fn run(opts: &OnboardOptions, global: &GlobalOptions) -> DispatchResult {
    let project_root = resolve_project_root(opts.project.as_deref());

    if opts.reset {
        let target = match target_path_for_scope(opts.scope, &project_root) {
            Ok(path) => path,
            Err(err) => {
                eprintln!("[loct][onboard] {err}");
                return DispatchResult::Exit(1);
            }
        };
        if let Err(err) = reset_onboarding_flag(&target) {
            eprintln!(
                "[loct][onboard] Failed to reset {}: {err}",
                target.display()
            );
            return DispatchResult::Exit(1);
        }
        if global.json {
            let payload = serde_json::json!({
                "ok": true,
                "onboarding_completed": false,
                "path": target.display().to_string(),
            });
            println!("{payload}");
        } else if !global.quiet {
            println!("Reset onboarding_completed = false in {}", target.display());
        }
        return DispatchResult::Exit(0);
    }

    if opts.non_interactive {
        let target = match target_path_for_scope(opts.scope, &project_root) {
            Ok(path) => path,
            Err(err) => {
                eprintln!("[loct][onboard] {err}");
                return DispatchResult::Exit(1);
            }
        };
        let initial = build_initial_state(opts.scope, &project_root);
        match save_scoped_onboarding_config(initial.scope, &target, &initial.prefs, true) {
            Ok(written) => {
                let home = resolve_home_dir();
                let canonical_base = user_config_dir();
                let include_project_mcp = matches!(opts.scope, OnboardScope::Project);
                let applied = if opts.install_skill || opts.install_mcp {
                    Some(apply_integrations(
                        home.as_deref(),
                        canonical_base.as_deref(),
                        Some(&project_root),
                        IntegrationsOptions {
                            install_skill: opts.install_skill,
                            install_mcp: opts.install_mcp,
                            include_project_mcp,
                        },
                    ))
                } else {
                    None
                };
                let inspect = inspect_integrations(
                    home.as_deref(),
                    canonical_base.as_deref(),
                    Some(&project_root),
                    include_project_mcp,
                );
                let any_failed = applied.as_ref().is_some_and(|rep| {
                    rep.skill_outcomes
                        .iter()
                        .any(|o| o.status == SkillInstallStatus::Failed)
                        || rep
                            .mcp_outcomes
                            .iter()
                            .any(|o| o.status == McpInstallStatus::Failed)
                });
                if global.json {
                    let mut payload = serde_json::json!({
                        "ok": !any_failed,
                        "onboarding_completed": true,
                        "path": target.display().to_string(),
                        "toml": written,
                        "integrations_inspect": inspect,
                    });
                    if let Some(applied) = &applied {
                        payload["integrations"] = serde_json::json!(applied);
                    }
                    println!("{payload}");
                } else if !global.quiet {
                    print_quick_start_section(&target);
                    print_integrations_section(&inspect, applied.as_ref());
                }
                return DispatchResult::Exit(if any_failed { 1 } else { 0 });
            }
            Err(err) => {
                eprintln!(
                    "[loct][onboard] Failed to write {}: {err}",
                    target.display()
                );
                return DispatchResult::Exit(1);
            }
        }
    }

    let initial = build_initial_state(opts.scope, &project_root);
    let user_target = user_config_path();
    let project_target = project_config_path(&project_root);

    match opts.mode {
        OnboardMode::Http => {
            let server_cfg = HttpServerConfig {
                port: opts.port,
                open_browser: !opts.no_open,
                initial,
                user_target,
                project_target,
                project_root: project_root.clone(),
            };
            match run_http_server(server_cfg) {
                Ok(outcome) => {
                    if let Some(path) = outcome.saved_path
                        && !global.quiet
                        && !global.json
                    {
                        print_quick_start_section(&path);
                    }
                    DispatchResult::Exit(0)
                }
                Err(err) => {
                    eprintln!("[loct][onboard] HTTP server error: {err}");
                    DispatchResult::Exit(1)
                }
            }
        }
        OnboardMode::Tui => {
            if !crate::cli::stdin_is_interactive_human() || !std::io::stdout().is_terminal() {
                eprintln!(
                    "[loct][onboard] TUI requires an interactive terminal. Use `loct onboard --non-interactive` or `loct onboard --web`."
                );
                return DispatchResult::Exit(2);
            }
            match run_tui_wizard(
                initial,
                user_target.as_deref(),
                &project_target,
                &project_root,
            ) {
                Ok(TuiOutcome::Saved { .. }) => DispatchResult::Exit(0),
                Ok(TuiOutcome::Cancelled) => {
                    if !global.quiet {
                        eprintln!("[loct][onboard] Onboarding cancelled (config unchanged).");
                    }
                    DispatchResult::Exit(0)
                }
                Err(err) => {
                    eprintln!("[loct][onboard] TUI error: {err}");
                    DispatchResult::Exit(1)
                }
            }
        }
    }
}

fn is_truthy_no_onboard(val: &str) -> bool {
    let trimmed = val.trim();
    !trimmed.is_empty()
        && !matches!(
            trimmed.to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        )
}

/// Pure predicate deciding whether bare `loct` should trigger first-run onboarding
/// before consulting disk config files.
pub fn should_check_first_run_with<F>(
    raw_args: &[String],
    parsed_cmd: &ParsedCommand,
    stdin_tty: bool,
    stdout_tty: bool,
    lookup: F,
) -> bool
where
    F: Fn(&str) -> Option<String>,
{
    if !raw_args.is_empty() {
        return false;
    }
    if !matches!(parsed_cmd.command, Command::Auto(_)) {
        return false;
    }
    if parsed_cmd.global.json || parsed_cmd.global.quiet {
        return false;
    }
    if !stdin_tty || !stdout_tty {
        return false;
    }
    if is_non_interactive_env_with(&lookup) {
        return false;
    }
    !lookup("LOCTREE_NO_ONBOARD").is_some_and(|v| is_truthy_no_onboard(&v))
}

/// Check the first-run onboarding guard on bare interactive `loct` entry.
pub fn maybe_run_first_run_onboarding(
    raw_args: &[String],
    parsed_cmd: &ParsedCommand,
) -> std::io::Result<FirstRunAction> {
    let stdin_tty = std::io::stdin().is_terminal();
    let stdout_tty = std::io::stdout().is_terminal();
    if !should_check_first_run_with(raw_args, parsed_cmd, stdin_tty, stdout_tty, |k| {
        std::env::var(k).ok()
    }) {
        return Ok(FirstRunAction::ContinueCommand);
    }

    let cwd = resolve_project_root(None);
    if is_onboarding_completed(Some(&cwd)) {
        return Ok(FirstRunAction::ContinueCommand);
    }

    match prompt_first_run_mode()? {
        FirstRunChoice::Skip => Ok(FirstRunAction::ContinueCommand),
        FirstRunChoice::Tui => {
            let initial = build_initial_state(OnboardScope::User, &cwd);
            let user_target = user_config_path();
            let project_target = project_config_path(&cwd);
            let _ = run_tui_wizard(initial, user_target.as_deref(), &project_target, &cwd)?;
            Ok(FirstRunAction::Handled)
        }
        FirstRunChoice::Http => {
            let initial = build_initial_state(OnboardScope::User, &cwd);
            let user_target = user_config_path();
            let project_target = project_config_path(&cwd);
            let outcome = run_http_server(HttpServerConfig {
                port: 0,
                open_browser: true,
                initial,
                user_target,
                project_target,
                project_root: cwd,
            })?;
            if let Some(path) = outcome.saved_path {
                print_quick_start_section(&path);
            }
            Ok(FirstRunAction::Handled)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::command::AutoOptions;
    use std::collections::HashMap;

    fn should_auto_onboard_with<F>(
        raw_args: &[String],
        parsed_cmd: &ParsedCommand,
        stdin_tty: bool,
        stdout_tty: bool,
        lookup: F,
        already_completed: bool,
    ) -> bool
    where
        F: Fn(&str) -> Option<String>,
    {
        should_check_first_run_with(raw_args, parsed_cmd, stdin_tty, stdout_tty, lookup)
            && !already_completed
    }

    fn lookup<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        let map: HashMap<&str, &str> = pairs.iter().copied().collect();
        move |k| map.get(k).map(|v| (*v).to_string())
    }

    fn bare_auto_cmd() -> ParsedCommand {
        ParsedCommand::new(
            Command::Auto(AutoOptions::default()),
            GlobalOptions::default(),
        )
    }

    #[test]
    fn first_run_guard_triggers_only_on_bare_interactive_unboarded_tty() {
        let cmd = bare_auto_cmd();
        assert!(should_auto_onboard_with(
            &[],
            &cmd,
            true,
            true,
            lookup(&[]),
            false
        ));
    }

    #[test]
    fn first_run_guard_never_blocks_non_tty_ci_no_onboard_json_or_subcommands() {
        let cmd = bare_auto_cmd();
        assert!(!should_auto_onboard_with(
            &[],
            &cmd,
            false,
            true,
            lookup(&[]),
            false
        ));
        assert!(!should_auto_onboard_with(
            &[],
            &cmd,
            true,
            false,
            lookup(&[]),
            false
        ));
        assert!(!should_auto_onboard_with(
            &[],
            &cmd,
            true,
            true,
            lookup(&[("CI", "true")]),
            false
        ));
        assert!(!should_auto_onboard_with(
            &[],
            &cmd,
            true,
            true,
            lookup(&[("LOCTREE_NO_ONBOARD", "1")]),
            false
        ));
        assert!(!should_auto_onboard_with(
            &[],
            &cmd,
            true,
            true,
            lookup(&[]),
            true
        ));
        assert!(!should_auto_onboard_with(
            &["slice".to_string(), "src/lib.rs".to_string()],
            &cmd,
            true,
            true,
            lookup(&[]),
            false
        ));
        assert!(!should_auto_onboard_with(
            &["--json".to_string()],
            &cmd,
            true,
            true,
            lookup(&[]),
            false
        ));

        let mut json_cmd = bare_auto_cmd();
        json_cmd.global.json = true;
        assert!(!should_auto_onboard_with(
            &[],
            &json_cmd,
            true,
            true,
            lookup(&[]),
            false
        ));

        let mut quiet_cmd = bare_auto_cmd();
        quiet_cmd.global.quiet = true;
        assert!(!should_auto_onboard_with(
            &[],
            &quiet_cmd,
            true,
            true,
            lookup(&[]),
            false
        ));
    }
}
