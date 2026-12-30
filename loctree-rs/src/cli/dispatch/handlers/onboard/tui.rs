//! Terminal UI (TUI) 5-section onboarding wizard using `console` + `colored`.

use std::io::{self, BufRead, Write};
use std::path::Path;

use console::{Key, Term, style};

use super::content::{
    MAX_SIZE_PRESETS, MCP_SNIPPET_JSON, OLDER_THAN_PRESETS, OnboardingInitialState, PARSER_PRESETS,
    QUICK_START_COMMANDS, RERUN_COMMANDS, SECTION_1_POINTS, SECTION_1_SUBTITLE, SECTION_1_TITLE,
    SECTION_2_STAGES, SECTION_2_SUBTITLE, SECTION_2_TITLE, SECTION_3_SUBTITLE, SECTION_3_TITLE,
    SECTION_4_SUBTITLE, SECTION_4_TITLE, SECTION_5_SUBTITLE, SECTION_5_TITLE,
};
use super::integrations::{
    IntegrationsApplyReport, IntegrationsInspectReport, IntegrationsOptions, McpInspectState,
    McpInstallStatus, SkillInspectState, SkillInstallStatus, apply_integrations,
    inspect_integrations, resolve_home_dir,
};
use crate::config::{
    ConfigScope, OnboardingPreferences, parse_cache_age, parse_cache_size,
    render_scoped_onboarding_toml, save_scoped_onboarding_config, user_config_dir,
};

/// Choice returned by the first-run bare `loct` prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FirstRunChoice {
    Tui,
    Http,
    Skip,
}

/// Outcome of the TUI wizard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TuiOutcome {
    Saved { path: String, toml: String },
    Cancelled,
}

/// Prompt the user once when bare `loct` runs interactively before onboarding
/// has been completed.
pub fn prompt_first_run_mode() -> io::Result<FirstRunChoice> {
    let mut out = io::stdout();
    writeln!(out)?;
    writeln!(
        out,
        "{} {}",
        style("loct").cyan().bold(),
        style("— First-time setup (onboarding not yet completed)").bold()
    )?;
    writeln!(
        out,
        "  Choose how to run the 5-section onboarding configurator:"
    )?;
    writeln!(
        out,
        "    {} Terminal wizard (TUI) {}",
        style("[1]").cyan().bold(),
        style("(default)").dim()
    )?;
    writeln!(
        out,
        "    {} Local offline browser UI (127.0.0.1 HTTP)",
        style("[2]").cyan().bold()
    )?;
    writeln!(
        out,
        "    {} Skip for now (run `loct onboard` anytime)",
        style("[q]").yellow().bold()
    )?;
    write!(out, "  Select [1/2/q]: ")?;
    out.flush()?;

    let mut line = String::new();
    io::stdin().lock().read_line(&mut line)?;
    let choice = match line.trim().to_ascii_lowercase().as_str() {
        "" | "1" | "tui" => FirstRunChoice::Tui,
        "2" | "http" | "web" => FirstRunChoice::Http,
        "q" | "quit" | "skip" | "n" | "no" => FirstRunChoice::Skip,
        _ => FirstRunChoice::Tui,
    };
    Ok(choice)
}

/// Render Section 4 Quick Start commands to stdout after writing `config.toml`.
pub fn print_quick_start_section(saved_path: &Path) {
    println!();
    println!(
        "{} {}",
        style(SECTION_4_TITLE).green().bold(),
        style(format!("— {SECTION_4_SUBTITLE}")).dim()
    );
    println!(
        "  {} {}",
        style("Saved config:").bold(),
        style(saved_path.display()).cyan()
    );
    #[cfg(unix)]
    println!(
        "  {} {}",
        style("Permissions:").bold(),
        style("0600 (onboarding_completed = true)").dim()
    );
    println!();
    println!("  {}", style("Next commands to run right now:").bold());
    for (cmd, desc) in QUICK_START_COMMANDS {
        println!("    {:<28} {}", style(cmd).cyan().bold(), style(desc).dim());
    }
    println!();
    println!("  {}", style("MCP server snippet (loctree-mcp):").bold());
    for line in MCP_SNIPPET_JSON.lines() {
        println!("    {}", style(line).dim());
    }
    println!();
    println!("  {}", style("Re-run onboarding anytime:").bold());
    for (cmd, desc) in RERUN_COMMANDS {
        println!("    {:<28} {}", style(cmd).cyan(), style(desc).dim());
    }
    println!();
}

/// Render Section 5 Skill + MCP integration status/report to stdout.
pub fn print_integrations_section(
    inspect: &IntegrationsInspectReport,
    applied: Option<&IntegrationsApplyReport>,
) {
    println!(
        "{} {}",
        style(SECTION_5_TITLE).cyan().bold(),
        style(format!("— {SECTION_5_SUBTITLE}")).dim()
    );
    if let Some(applied) = applied {
        if applied.skill_requested {
            println!("  {}", style("Skill installation results:").bold());
            for outcome in &applied.skill_outcomes {
                let badge = match outcome.status {
                    SkillInstallStatus::Installed => style("installed").green().bold(),
                    SkillInstallStatus::UpdatedWithBackup => {
                        style("updated+backup").yellow().bold()
                    }
                    SkillInstallStatus::AlreadyUpToDate => style("up-to-date").cyan(),
                    SkillInstallStatus::SkippedNotDetected => style("skipped").dim(),
                    SkillInstallStatus::Failed => style("failed").red().bold(),
                };
                println!(
                    "    [{badge}] {:<8} {} ({})",
                    outcome.agent, outcome.path, outcome.detail
                );
                if let Some(backup) = &outcome.backup_path {
                    println!("      {} {}", style("backup:").yellow(), backup);
                }
            }
        }
        if applied.mcp_requested {
            println!(
                "  {}",
                style("MCP registration results (loctree-mcp):").bold()
            );
            for outcome in &applied.mcp_outcomes {
                let badge = match outcome.status {
                    McpInstallStatus::Installed => style("installed").green().bold(),
                    McpInstallStatus::AlreadyConfigured => style("configured").cyan(),
                    McpInstallStatus::SkippedNotDetected => style("skipped").dim(),
                    McpInstallStatus::SkippedInvalidFormat => style("skipped-invalid").yellow(),
                    McpInstallStatus::Failed => style("failed").red().bold(),
                };
                println!(
                    "    [{badge}] {:<18} {} ({})",
                    outcome.client, outcome.path, outcome.detail
                );
            }
        }
    } else {
        println!(
            "  {}",
            style("Detected Skill & MCP targets (optional — run with --install-skill / --install-mcp / --install-all):").dim()
        );
        for target in &inspect.skill_targets {
            let state = match target.state {
                SkillInspectState::UpToDate => style("up-to-date").cyan(),
                SkillInspectState::Missing => style("missing").yellow(),
                SkillInspectState::NonCanonical => style("non-canonical (will backup)").yellow(),
                SkillInspectState::NotDetected => style("not detected").dim(),
            };
            println!("    skill  {:<8} [{state}] {}", target.agent, target.path);
        }
        for target in &inspect.mcp_targets {
            let state = match target.state {
                McpInspectState::Configured => style("configured").cyan(),
                McpInspectState::Missing => style("missing").yellow(),
                McpInspectState::InvalidFormat => style("invalid format").red(),
                McpInspectState::NotDetected => style("not detected").dim(),
            };
            println!("    mcp    {:<18} [{state}] {}", target.client, target.path);
        }
    }
    println!();
}

/// Run the interactive 5-section TUI onboarding wizard.
pub fn run_tui_wizard(
    initial: OnboardingInitialState,
    user_target: Option<&Path>,
    project_target: &Path,
    project_root: &Path,
) -> io::Result<TuiOutcome> {
    let term = Term::stdout();
    let mut scope = initial.scope;
    let mut prefs = initial.prefs;
    let mut step: usize = 0; // 0 = What, 1 = How, 2 = Preferences, 3 = Quick Start, 4 = Skill + MCP
    let mut selected_row: usize = 0; // 0..=5 preference rows, 6 = Save & Continue
    let mut s5_row: usize = 0; // 0..=4 in Section 5
    let mut install_skill = true;
    let mut install_mcp = true;
    let mut include_project_mcp = matches!(scope, ConfigScope::Project);
    let mut status_msg: Option<String> = None;
    let mut saved_config: Option<(String, String, std::path::PathBuf)> = None;
    let mut applied_integrations: Option<IntegrationsApplyReport> = None;

    loop {
        let _ = term.clear_screen();
        render_step_header(step);

        match step {
            0 => {
                render_section_1();
                println!(
                    "  {}",
                    style("[Enter / Space -> Next]   [q -> Cancel]").dim()
                );
                let _ = io::stdout().flush();
                match term.read_key()? {
                    Key::Enter | Key::Char(' ') | Key::ArrowRight | Key::Char('n') => {
                        step = 1;
                    }
                    Key::Char('q') | Key::Escape => return Ok(TuiOutcome::Cancelled),
                    _ => {}
                }
            }
            1 => {
                render_section_2();
                println!(
                    "  {}",
                    style("[Enter / Space -> Configure Preferences]   [b -> Back]   [q -> Cancel]")
                        .dim()
                );
                let _ = io::stdout().flush();
                match term.read_key()? {
                    Key::Enter | Key::Char(' ') | Key::ArrowRight | Key::Char('n') => {
                        step = 2;
                    }
                    Key::Char('b') | Key::ArrowLeft => step = 0,
                    Key::Char('q') | Key::Escape => return Ok(TuiOutcome::Cancelled),
                    _ => {}
                }
            }
            2 => {
                let target_path = match scope {
                    ConfigScope::User => user_target.unwrap_or(project_target),
                    ConfigScope::Project => project_target,
                };
                render_section_3(
                    scope,
                    &initial.user_path,
                    &initial.project_path,
                    &prefs,
                    selected_row,
                    status_msg.as_deref(),
                );
                status_msg = None;

                match term.read_key()? {
                    Key::ArrowUp | Key::Char('k') => {
                        selected_row = selected_row.saturating_sub(1);
                    }
                    Key::ArrowDown | Key::Char('j') => {
                        selected_row = (selected_row + 1).min(6);
                    }
                    Key::Char('1') => selected_row = 0,
                    Key::Char('2') => selected_row = 1,
                    Key::Char('3') => selected_row = 2,
                    Key::Char('4') => selected_row = 3,
                    Key::Char('5') => selected_row = 4,
                    Key::Char('6') => selected_row = 5,
                    Key::Char('b') => step = 1,
                    Key::Char('q') | Key::Escape => return Ok(TuiOutcome::Cancelled),
                    Key::Char('f') | Key::Char('F') => {
                        match save_scoped_onboarding_config(scope, target_path, &prefs, true) {
                            Ok(toml) => {
                                saved_config = Some((
                                    target_path.display().to_string(),
                                    toml,
                                    target_path.to_path_buf(),
                                ));
                                include_project_mcp = matches!(scope, ConfigScope::Project);
                                step = 3;
                            }
                            Err(err) => {
                                status_msg = Some(format!("Save error: {err}"));
                            }
                        }
                    }
                    Key::Char('e') | Key::Char('E') if selected_row == 2 || selected_row == 3 => {
                        if let Some(custom) = prompt_custom_value(
                            if selected_row == 2 {
                                "Enter cache.max_size (e.g. 2GB, 500MB)"
                            } else {
                                "Enter cache.older_than (e.g. 7d, 14d, 30d)"
                            },
                            if selected_row == 2 {
                                &prefs.max_size
                            } else {
                                &prefs.older_than
                            },
                        )? {
                            if selected_row == 2 {
                                if parse_cache_size(&custom).is_some() {
                                    prefs.max_size = custom;
                                } else {
                                    status_msg = Some(format!(
                                        "Invalid size '{custom}' (expected e.g. 1GB, 2GB, 500MB)"
                                    ));
                                }
                            } else if parse_cache_age(&custom).is_some() {
                                prefs.older_than = custom;
                            } else {
                                status_msg = Some(format!(
                                    "Invalid age '{custom}' (expected days like 7d, 14d, 30d)"
                                ));
                            }
                        }
                    }
                    Key::Enter | Key::Char(' ') | Key::ArrowLeft | Key::ArrowRight => {
                        if selected_row == 6 {
                            match save_scoped_onboarding_config(scope, target_path, &prefs, true) {
                                Ok(toml) => {
                                    saved_config = Some((
                                        target_path.display().to_string(),
                                        toml,
                                        target_path.to_path_buf(),
                                    ));
                                    include_project_mcp = matches!(scope, ConfigScope::Project);
                                    step = 3;
                                }
                                Err(err) => {
                                    status_msg = Some(format!("Save error: {err}"));
                                }
                            }
                        } else {
                            cycle_row(selected_row, &mut scope, &mut prefs, user_target.is_some());
                        }
                    }
                    _ => {}
                }
            }
            3 => {
                let saved_path = saved_config
                    .as_ref()
                    .map(|(_, _, p)| p.as_path())
                    .unwrap_or(project_target);
                print_quick_start_section(saved_path);
                println!(
                    "  {}",
                    style("[Enter / Space / n -> Next: Section 5 (Install Skill + MCP)]   [b -> Back]   [f / q -> Finish]")
                        .dim()
                );
                let _ = io::stdout().flush();
                match term.read_key()? {
                    Key::Enter | Key::Char(' ') | Key::ArrowRight | Key::Char('n') => {
                        step = 4;
                    }
                    Key::Char('b') | Key::ArrowLeft => step = 2,
                    Key::Char('f') | Key::Char('F') | Key::Char('q') | Key::Escape => {
                        if let Some((path, toml, _)) = saved_config {
                            return Ok(TuiOutcome::Saved { path, toml });
                        }
                        return Ok(TuiOutcome::Cancelled);
                    }
                    _ => {}
                }
            }
            _ => {
                let home = resolve_home_dir();
                let canonical_base = user_config_dir();
                let inspect = inspect_integrations(
                    home.as_deref(),
                    canonical_base.as_deref(),
                    Some(project_root),
                    include_project_mcp,
                );
                render_section_5(
                    install_skill,
                    install_mcp,
                    include_project_mcp,
                    s5_row,
                    &inspect,
                    applied_integrations.as_ref(),
                );
                match term.read_key()? {
                    Key::ArrowUp | Key::Char('k') => {
                        s5_row = s5_row.saturating_sub(1);
                    }
                    Key::ArrowDown | Key::Char('j') => {
                        s5_row = (s5_row + 1).min(4);
                    }
                    Key::Char('1') => {
                        s5_row = 0;
                        install_skill = !install_skill;
                    }
                    Key::Char('2') => {
                        s5_row = 1;
                        install_mcp = !install_mcp;
                    }
                    Key::Char('3') => {
                        s5_row = 2;
                        include_project_mcp = !include_project_mcp;
                    }
                    Key::Char('a') | Key::Char('A') => {
                        applied_integrations = Some(apply_integrations(
                            home.as_deref(),
                            canonical_base.as_deref(),
                            Some(project_root),
                            IntegrationsOptions {
                                install_skill,
                                install_mcp,
                                include_project_mcp,
                            },
                        ));
                    }
                    Key::Char('b') | Key::ArrowLeft => step = 3,
                    Key::Char('q') | Key::Escape => {
                        if let Some((path, toml, _)) = saved_config {
                            return Ok(TuiOutcome::Saved { path, toml });
                        }
                        return Ok(TuiOutcome::Cancelled);
                    }
                    Key::Enter | Key::Char(' ') => match s5_row {
                        0 => install_skill = !install_skill,
                        1 => install_mcp = !install_mcp,
                        2 => include_project_mcp = !include_project_mcp,
                        3 => {
                            applied_integrations = Some(apply_integrations(
                                home.as_deref(),
                                canonical_base.as_deref(),
                                Some(project_root),
                                IntegrationsOptions {
                                    install_skill,
                                    install_mcp,
                                    include_project_mcp,
                                },
                            ));
                        }
                        _ => {
                            if let Some((path, toml, _)) = saved_config {
                                let _ = term.clear_screen();
                                print_quick_start_section(Path::new(&path));
                                print_integrations_section(&inspect, applied_integrations.as_ref());
                                return Ok(TuiOutcome::Saved { path, toml });
                            }
                            return Ok(TuiOutcome::Cancelled);
                        }
                    },
                    _ => {}
                }
            }
        }
    }
}

fn cycle_row(
    row: usize,
    scope: &mut ConfigScope,
    prefs: &mut OnboardingPreferences,
    has_user_scope: bool,
) {
    match row {
        0 => {
            if has_user_scope {
                *scope = match scope {
                    ConfigScope::User => ConfigScope::Project,
                    ConfigScope::Project => ConfigScope::User,
                };
            }
        }
        1 => prefs.auto_clean = !prefs.auto_clean,
        2 => prefs.max_size = next_preset(&prefs.max_size, MAX_SIZE_PRESETS),
        3 => prefs.older_than = next_preset(&prefs.older_than, OLDER_THAN_PRESETS),
        4 => prefs.parser = next_preset(&prefs.parser, PARSER_PRESETS),
        5 => prefs.library_mode = !prefs.library_mode,
        _ => {}
    }
}

fn next_preset(current: &str, presets: &[&str]) -> String {
    let idx = presets
        .iter()
        .position(|p| p.eq_ignore_ascii_case(current.trim()));
    match idx {
        Some(pos) => presets[(pos + 1) % presets.len()].to_string(),
        None => presets.first().copied().unwrap_or(current).to_string(),
    }
}

fn prompt_custom_value(prompt: &str, current: &str) -> io::Result<Option<String>> {
    print!("\n  {prompt} [{current}]: ");
    io::stdout().flush()?;
    let mut buf = String::new();
    io::stdin().lock().read_line(&mut buf)?;
    let trimmed = buf.trim();
    if trimmed.is_empty() {
        Ok(None)
    } else {
        Ok(Some(trimmed.to_string()))
    }
}

fn render_step_header(step: usize) {
    let steps = [
        "1. What",
        "2. How",
        "3. Preferences",
        "4. Quick Start",
        "5. Skill & MCP",
    ];
    let bar: Vec<String> = steps
        .iter()
        .enumerate()
        .map(|(i, label)| {
            if i == step {
                style(format!("[{label}]")).cyan().bold().to_string()
            } else if i < step {
                style((*label).to_string()).green().to_string()
            } else {
                style((*label).to_string()).dim().to_string()
            }
        })
        .collect();
    println!();
    println!("  {}  {}", style("loct onboard").bold(), bar.join("  ->  "));
    println!("  {}", style("─".repeat(68)).dim());
    println!();
}

fn render_section_1() {
    println!(
        "  {} {}",
        style(SECTION_1_TITLE).cyan().bold(),
        style(format!("— {SECTION_1_SUBTITLE}")).dim()
    );
    println!();
    for (title, body) in SECTION_1_POINTS {
        println!("  {} {}", style("•").cyan().bold(), style(title).bold());
        println!("    {}", style(body).dim());
        println!();
    }
}

fn render_section_2() {
    println!(
        "  {} {}",
        style(SECTION_2_TITLE).cyan().bold(),
        style(format!("— {SECTION_2_SUBTITLE}")).dim()
    );
    println!();
    println!(
        "  {}",
        style("AST Scan  ──▶  SQLite Snapshot Cache  ──▶  CLI (loct) & MCP (loctree-mcp)")
            .green()
            .bold()
    );
    println!();
    for (title, body) in SECTION_2_STAGES {
        println!("  {} {}", style("•").green().bold(), style(title).bold());
        println!("    {}", style(body).dim());
        println!();
    }
}

fn render_section_3(
    scope: ConfigScope,
    user_path: &str,
    project_path: &str,
    prefs: &OnboardingPreferences,
    selected_row: usize,
    status_msg: Option<&str>,
) {
    println!(
        "  {} {}",
        style(SECTION_3_TITLE).cyan().bold(),
        style(format!("— {SECTION_3_SUBTITLE}")).dim()
    );
    println!();

    let scope_value = match scope {
        ConfigScope::User => format!("user ({user_path})"),
        ConfigScope::Project => format!("project ({project_path})"),
    };
    if scope == ConfigScope::Project {
        println!("  Cache retention applies only in user configuration.");
    }
    let rows = [
        ("1. Config scope", scope_value),
        ("2. cache.auto_clean", prefs.auto_clean.to_string()),
        (
            "3. cache.max_size",
            format!("{}  (e = custom)", prefs.max_size),
        ),
        (
            "4. cache.older_than",
            format!("{}  (e = custom)", prefs.older_than),
        ),
        ("5. analyzer.parser", prefs.parser.clone()),
        ("6. library_mode", prefs.library_mode.to_string()),
    ];

    for (idx, (label, val)) in rows.iter().enumerate() {
        let marker = if idx == selected_row {
            style("▸").cyan().bold().to_string()
        } else {
            " ".to_string()
        };
        let label_fmt = if idx == selected_row {
            style(format!("{label:<22}")).bold().to_string()
        } else {
            format!("{label:<22}")
        };
        println!("  {marker} {label_fmt} {}", style(val).cyan());
    }

    let finish_marker = if selected_row == 6 {
        style("▸").green().bold().to_string()
    } else {
        " ".to_string()
    };
    println!();
    println!(
        "  {finish_marker} {}",
        if selected_row == 6 {
            style("[ Finish & Save config.toml ]").green().bold()
        } else {
            style("[ Finish & Save config.toml ]").green()
        }
    );

    if let Some(msg) = status_msg {
        println!();
        println!("  {}", style(msg).red().bold());
    }

    if let Ok(preview) = render_scoped_onboarding_toml(scope, None, prefs, true) {
        println!();
        println!("  {}", style("Live config.toml preview:").dim());
        for line in preview.lines() {
            println!("    {}", style(line).dim());
        }
    }

    println!();
    println!(
        "  {}",
        style(
            "[Up/Down: move] [Space/Enter: change/save] [f: Finish & Save] [b: Back] [q: Cancel]"
        )
        .dim()
    );
    let _ = io::stdout().flush();
}

fn render_section_5(
    install_skill: bool,
    install_mcp: bool,
    include_project_mcp: bool,
    selected_row: usize,
    inspect: &IntegrationsInspectReport,
    applied: Option<&IntegrationsApplyReport>,
) {
    println!(
        "  {} {}",
        style(SECTION_5_TITLE).cyan().bold(),
        style(format!("— {SECTION_5_SUBTITLE}")).dim()
    );
    println!();

    let rows = [
        (
            "1. Install/update loctree skill",
            if install_skill {
                "[x] enabled"
            } else {
                "[ ] skipped"
            },
        ),
        (
            "2. Register loctree-mcp",
            if install_mcp {
                "[x] enabled"
            } else {
                "[ ] skipped"
            },
        ),
        (
            "3. Include project .mcp.json",
            if include_project_mcp {
                "[x] enabled"
            } else {
                "[ ] skipped"
            },
        ),
    ];

    for (idx, (label, val)) in rows.iter().enumerate() {
        let marker = if idx == selected_row {
            style("▸").cyan().bold().to_string()
        } else {
            " ".to_string()
        };
        println!(
            "  {marker} {:<32} {}",
            if idx == selected_row {
                style(*label).bold().to_string()
            } else {
                (*label).to_string()
            },
            style(*val).cyan()
        );
    }

    println!();
    let apply_marker = if selected_row == 3 {
        style("▸").green().bold().to_string()
    } else {
        " ".to_string()
    };
    println!(
        "  {apply_marker} {}",
        if selected_row == 3 {
            style("[ Apply Selected Integrations ]").green().bold()
        } else {
            style("[ Apply Selected Integrations ]").green()
        }
    );
    let done_marker = if selected_row == 4 {
        style("▸").cyan().bold().to_string()
    } else {
        " ".to_string()
    };
    println!(
        "  {done_marker} {}",
        if selected_row == 4 {
            style("[ Done & Finish ]").bold()
        } else {
            style("[ Done & Finish ]").dim()
        }
    );

    println!();
    print_integrations_section(inspect, applied);

    println!(
        "  {}",
        style("[Up/Down: move] [Space/Enter: toggle/run] [a: Apply] [b: Back] [q: Finish]").dim()
    );
    let _ = io::stdout().flush();
}
