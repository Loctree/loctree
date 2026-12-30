//! Local offline HTTP `config.toml` configurator (`loct onboard --web`).
//!
//! Binds strictly to `127.0.0.1:<port>`, generates a per-session random CSRF
//! token, serves a self-contained example Mineral Editorial 5-section HTML
//! wizard (zero CDN links), atomically writes `config.toml` (`0600`) on
//! `POST /api/config`, and optionally installs Section 5 Skill + MCP entries on
//! `POST /api/integrations`.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::content::{
    MCP_SNIPPET_JSON, OnboardingInitialState, QUICK_START_COMMANDS, RERUN_COMMANDS,
    SECTION_1_POINTS, SECTION_1_SUBTITLE, SECTION_1_TITLE, SECTION_2_STAGES, SECTION_2_SUBTITLE,
    SECTION_2_TITLE, SECTION_3_SUBTITLE, SECTION_3_TITLE, SECTION_4_SUBTITLE, SECTION_4_TITLE,
    SECTION_5_SUBTITLE, SECTION_5_TITLE,
};
use super::integrations::{
    IntegrationsInspectReport, IntegrationsOptions, apply_integrations, inspect_integrations,
    resolve_home_dir,
};
use crate::config::{
    ConfigScope, OnboardingPreferences, parse_cache_age, parse_cache_size,
    render_scoped_onboarding_toml, save_scoped_onboarding_config, user_config_dir,
};

const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_BODY_BYTES: usize = 64 * 1024;

#[derive(Debug, Deserialize)]
struct SaveConfigRequest {
    #[serde(default)]
    scope: Option<String>,
    auto_clean: bool,
    max_size: String,
    older_than: String,
    parser: String,
    library_mode: bool,
    #[serde(default)]
    keep_open: bool,
    #[serde(default)]
    csrf_token: Option<String>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize)]
struct ApplyIntegrationsRequest {
    #[serde(default = "default_true")]
    install_skill: bool,
    #[serde(default = "default_true")]
    install_mcp: bool,
    #[serde(default)]
    include_project_mcp: bool,
    #[serde(default)]
    close: bool,
    #[serde(default)]
    csrf_token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CloseRequest {
    #[serde(default)]
    csrf_token: Option<String>,
}

#[derive(Debug, Serialize)]
struct InitialStatePayload {
    scope: String,
    user_path: String,
    project_path: String,
    has_user_scope: bool,
    auto_clean: bool,
    max_size: String,
    older_than: String,
    parser: String,
    library_mode: bool,
    quick_start: Vec<QuickStartItem>,
    mcp_snippet: &'static str,
    rerun_commands: Vec<QuickStartItem>,
    integrations: IntegrationsInspectReport,
}

#[derive(Debug, Serialize)]
struct QuickStartItem {
    command: &'static str,
    description: &'static str,
}

/// Server configuration for the local offline onboarding HTTP UI.
pub struct HttpServerConfig {
    pub port: u16,
    pub open_browser: bool,
    pub initial: OnboardingInitialState,
    pub user_target: Option<PathBuf>,
    pub project_target: PathBuf,
    pub project_root: PathBuf,
}

/// Summary returned after the local HTTP server completes and shuts down.
#[derive(Debug, Clone)]
pub struct HttpServerOutcome {
    pub saved_path: Option<PathBuf>,
}

/// Run the local `127.0.0.1` HTTP onboarding server until configuration is saved,
/// `/api/close` is requested, or the accept loop is interrupted.
pub fn run_http_server(cfg: HttpServerConfig) -> io::Result<HttpServerOutcome> {
    let listener = TcpListener::bind(("127.0.0.1", cfg.port))?;
    let bound_addr = listener.local_addr()?;
    let url = format!("http://127.0.0.1:{}/", bound_addr.port());

    let csrf_token = generate_csrf_token();
    let html = render_onboarding_html(&cfg, &csrf_token);

    println!("Listening on {url}");
    io::stdout().flush()?;

    if cfg.open_browser && !browser_auto_open_disabled() {
        launch_browser(&url);
    }

    listener.set_nonblocking(true)?;
    let shutdown = Arc::new(AtomicBool::new(false));
    let mut saved_path: Option<PathBuf> = None;

    while !shutdown.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((mut stream, _peer)) => {
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

                if let Some(outcome_path) =
                    handle_connection(&mut stream, &html, &csrf_token, &cfg, &shutdown)
                {
                    saved_path = Some(outcome_path);
                }
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(err) => return Err(err),
        }
    }

    Ok(HttpServerOutcome { saved_path })
}

fn generate_csrf_token() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (lhs, rhs) in a.iter().zip(b.iter()) {
        diff |= lhs ^ rhs;
    }
    diff == 0
}

fn browser_auto_open_disabled() -> bool {
    match std::env::var("LOCT_OPEN_BROWSER") {
        Ok(raw) => matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        ),
        Err(_) => false,
    }
}

fn launch_browser(url: &str) {
    if !url.starts_with("http://127.0.0.1:") || url.bytes().any(|b| b < 0x20) {
        return;
    }
    #[cfg(target_os = "macos")]
    let launch = std::process::Command::new("open").arg(url).spawn();
    #[cfg(target_os = "windows")]
    let launch = std::process::Command::new("powershell")
        .args(["-NoProfile", "-Command", "Start-Process", "-FilePath", url])
        .spawn();
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    let launch = std::process::Command::new("xdg-open").arg(url).spawn();

    if let Err(err) = launch {
        eprintln!("[loct][onboard] Could not auto-open browser ({url}): {err}");
    }
}

struct ParsedHttpRequest {
    method: String,
    path: String,
    csrf_header: Option<String>,
    body: Vec<u8>,
}

enum ReadRequestError {
    BadRequest(&'static str),
    PayloadTooLarge,
    Io,
}

fn read_http_request(stream: &mut TcpStream) -> Result<ParsedHttpRequest, ReadRequestError> {
    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();
    let n = reader
        .read_line(&mut request_line)
        .map_err(|_| ReadRequestError::Io)?;
    if n == 0 {
        return Err(ReadRequestError::BadRequest("empty request"));
    }

    let mut parts = request_line
        .trim_end_matches(['\r', '\n'])
        .split_whitespace();
    let method = parts
        .next()
        .ok_or(ReadRequestError::BadRequest("missing method"))?
        .to_ascii_uppercase();
    let raw_target = parts
        .next()
        .ok_or(ReadRequestError::BadRequest("missing path"))?;
    let path = raw_target
        .split('?')
        .next()
        .unwrap_or(raw_target)
        .to_string();

    let mut total_header_bytes = request_line.len();
    let mut content_length: usize = 0;
    let mut csrf_header: Option<String> = None;

    loop {
        let mut line = String::new();
        let bytes = reader
            .read_line(&mut line)
            .map_err(|_| ReadRequestError::Io)?;
        if bytes == 0 {
            break;
        }
        total_header_bytes += bytes;
        if total_header_bytes > MAX_HEADER_BYTES {
            return Err(ReadRequestError::BadRequest("headers too large"));
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            let name_lower = name.trim().to_ascii_lowercase();
            let val_trimmed = value.trim();
            if name_lower == "content-length" {
                content_length = val_trimmed
                    .parse::<usize>()
                    .map_err(|_| ReadRequestError::BadRequest("invalid content-length"))?;
                if content_length > MAX_BODY_BYTES {
                    return Err(ReadRequestError::PayloadTooLarge);
                }
            } else if name_lower == "x-loctree-csrf" {
                csrf_header = Some(val_trimmed.to_string());
            }
        }
    }

    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        reader
            .read_exact(&mut body)
            .map_err(|_| ReadRequestError::Io)?;
    }

    Ok(ParsedHttpRequest {
        method,
        path,
        csrf_header,
        body,
    })
}

fn handle_connection(
    stream: &mut TcpStream,
    html: &str,
    csrf_token: &str,
    cfg: &HttpServerConfig,
    shutdown: &AtomicBool,
) -> Option<PathBuf> {
    let req = match read_http_request(stream) {
        Ok(req) => req,
        Err(ReadRequestError::PayloadTooLarge) => {
            write_json_response(
                stream,
                "413 Payload Too Large",
                &serde_json::json!({"error": "payload too large"}),
            );
            return None;
        }
        Err(ReadRequestError::BadRequest(msg)) => {
            write_json_response(
                stream,
                "400 Bad Request",
                &serde_json::json!({"error": msg}),
            );
            return None;
        }
        Err(ReadRequestError::Io) => return None,
    };

    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/" | "/index.html") => {
            write_response(
                stream,
                "200 OK",
                "text/html; charset=utf-8",
                html.as_bytes(),
                true,
            );
            None
        }
        ("HEAD", "/" | "/index.html") => {
            write_response(
                stream,
                "200 OK",
                "text/html; charset=utf-8",
                html.as_bytes(),
                false,
            );
            None
        }
        ("GET", "/api/state") => {
            let payload = build_initial_payload(cfg);
            write_json_response(stream, "200 OK", &payload);
            None
        }
        ("GET", "/api/integrations") => {
            let inspect = current_integrations_inspect(
                cfg,
                matches!(cfg.initial.scope, ConfigScope::Project),
            );
            write_json_response(stream, "200 OK", &inspect);
            None
        }
        ("POST", "/api/config") => {
            let parsed: SaveConfigRequest = match serde_json::from_slice(&req.body) {
                Ok(v) => v,
                Err(err) => {
                    // Still enforce CSRF before leaking schema details if token is absent/wrong.
                    if !is_valid_csrf(req.csrf_header.as_deref(), None, csrf_token) {
                        write_json_response(
                            stream,
                            "403 Forbidden",
                            &serde_json::json!({"error": "invalid or missing CSRF token"}),
                        );
                        return None;
                    }
                    write_json_response(
                        stream,
                        "400 Bad Request",
                        &serde_json::json!({"error": format!("invalid JSON payload: {err}")}),
                    );
                    return None;
                }
            };

            if !is_valid_csrf(
                req.csrf_header.as_deref(),
                parsed.csrf_token.as_deref(),
                csrf_token,
            ) {
                write_json_response(
                    stream,
                    "403 Forbidden",
                    &serde_json::json!({"error": "invalid or missing CSRF token"}),
                );
                return None;
            }

            let scope = match parsed.scope.as_deref().unwrap_or("user") {
                "project" => ConfigScope::Project,
                "user" => ConfigScope::User,
                other => {
                    write_json_response(
                        stream,
                        "400 Bad Request",
                        &serde_json::json!({"error": format!("invalid scope '{other}': expected 'user' or 'project'")}),
                    );
                    return None;
                }
            };

            let target_path = match scope {
                ConfigScope::User => match cfg.user_target.as_ref() {
                    Some(path) => path.clone(),
                    None => {
                        write_json_response(
                            stream,
                            "400 Bad Request",
                            &serde_json::json!({"error": "could not resolve user config directory"}),
                        );
                        return None;
                    }
                },
                ConfigScope::Project => cfg.project_target.clone(),
            };

            let prefs = OnboardingPreferences {
                auto_clean: parsed.auto_clean,
                max_size: parsed.max_size,
                older_than: parsed.older_than,
                parser: parsed.parser,
                library_mode: parsed.library_mode,
            };

            if scope == ConfigScope::User && prefs.auto_clean {
                if parse_cache_size(&prefs.max_size).is_none() {
                    write_json_response(
                        stream,
                        "400 Bad Request",
                        &serde_json::json!({"error": format!("invalid cache.max_size '{}'", prefs.max_size)}),
                    );
                    return None;
                }
                if parse_cache_age(&prefs.older_than).is_none() {
                    write_json_response(
                        stream,
                        "400 Bad Request",
                        &serde_json::json!({"error": format!("invalid cache.older_than '{}'", prefs.older_than)}),
                    );
                    return None;
                }
            }

            match save_scoped_onboarding_config(scope, &target_path, &prefs, true) {
                Ok(written_toml) => {
                    write_json_response(
                        stream,
                        "200 OK",
                        &serde_json::json!({
                            "ok": true,
                            "onboarding_completed": true,
                            "scope": match scope { ConfigScope::User => "user", ConfigScope::Project => "project" },
                            "path": target_path.display().to_string(),
                            "toml": written_toml,
                            "keep_open": parsed.keep_open,
                        }),
                    );
                    if !parsed.keep_open {
                        shutdown.store(true, Ordering::Relaxed);
                    }
                    Some(target_path)
                }
                Err(err) => {
                    write_json_response(
                        stream,
                        "400 Bad Request",
                        &serde_json::json!({"error": err.to_string()}),
                    );
                    None
                }
            }
        }
        ("POST", "/api/integrations") => {
            let parsed: ApplyIntegrationsRequest = match serde_json::from_slice(&req.body) {
                Ok(v) => v,
                Err(err) => {
                    if !is_valid_csrf(req.csrf_header.as_deref(), None, csrf_token) {
                        write_json_response(
                            stream,
                            "403 Forbidden",
                            &serde_json::json!({"error": "invalid or missing CSRF token"}),
                        );
                        return None;
                    }
                    write_json_response(
                        stream,
                        "400 Bad Request",
                        &serde_json::json!({"error": format!("invalid JSON payload: {err}")}),
                    );
                    return None;
                }
            };

            if !is_valid_csrf(
                req.csrf_header.as_deref(),
                parsed.csrf_token.as_deref(),
                csrf_token,
            ) {
                write_json_response(
                    stream,
                    "403 Forbidden",
                    &serde_json::json!({"error": "invalid or missing CSRF token"}),
                );
                return None;
            }

            let home = resolve_home_dir();
            let canonical_base = user_config_dir();
            let report = apply_integrations(
                home.as_deref(),
                canonical_base.as_deref(),
                Some(&cfg.project_root),
                IntegrationsOptions {
                    install_skill: parsed.install_skill,
                    install_mcp: parsed.install_mcp,
                    include_project_mcp: parsed.include_project_mcp,
                },
            );
            let inspect = inspect_integrations(
                home.as_deref(),
                canonical_base.as_deref(),
                Some(&cfg.project_root),
                parsed.include_project_mcp,
            );
            write_json_response(
                stream,
                "200 OK",
                &serde_json::json!({
                    "ok": true,
                    "report": report,
                    "inspect": inspect,
                }),
            );
            if parsed.close {
                shutdown.store(true, Ordering::Relaxed);
            }
            None
        }
        ("POST", "/api/close") => {
            let body_token = serde_json::from_slice::<CloseRequest>(&req.body)
                .ok()
                .and_then(|c| c.csrf_token);
            if !is_valid_csrf(
                req.csrf_header.as_deref(),
                body_token.as_deref(),
                csrf_token,
            ) {
                write_json_response(
                    stream,
                    "403 Forbidden",
                    &serde_json::json!({"error": "invalid or missing CSRF token"}),
                );
                return None;
            }
            write_json_response(
                stream,
                "200 OK",
                &serde_json::json!({"ok": true, "closed": true}),
            );
            shutdown.store(true, Ordering::Relaxed);
            None
        }
        _ => {
            write_json_response(
                stream,
                "404 Not Found",
                &serde_json::json!({"error": "not found"}),
            );
            None
        }
    }
}

fn is_valid_csrf(header_token: Option<&str>, body_token: Option<&str>, expected: &str) -> bool {
    let candidate = header_token.or(body_token);
    candidate.is_some_and(|token| constant_time_eq(token.trim().as_bytes(), expected.as_bytes()))
}

fn write_json_response(stream: &mut TcpStream, status: &str, payload: &impl Serialize) {
    let body = serde_json::to_vec(payload).unwrap_or_else(|_| b"{}".to_vec());
    write_response(
        stream,
        status,
        "application/json; charset=utf-8",
        &body,
        true,
    );
}

fn write_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
    include_body: bool,
) {
    let header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(header.as_bytes());
    if include_body {
        let _ = stream.write_all(body);
    }
    let _ = stream.flush();
    let _ = stream.shutdown(Shutdown::Both);
}

fn current_integrations_inspect(
    cfg: &HttpServerConfig,
    include_project_mcp: bool,
) -> IntegrationsInspectReport {
    let home = resolve_home_dir();
    let canonical_base = user_config_dir();
    inspect_integrations(
        home.as_deref(),
        canonical_base.as_deref(),
        Some(&cfg.project_root),
        include_project_mcp,
    )
}

fn build_initial_payload(cfg: &HttpServerConfig) -> InitialStatePayload {
    let initial = &cfg.initial;
    let has_user_scope = cfg.user_target.is_some();
    let integrations =
        current_integrations_inspect(cfg, matches!(initial.scope, ConfigScope::Project));
    InitialStatePayload {
        scope: match initial.scope {
            ConfigScope::User => "user".to_string(),
            ConfigScope::Project => "project".to_string(),
        },
        user_path: initial.user_path.clone(),
        project_path: initial.project_path.clone(),
        has_user_scope,
        auto_clean: initial.prefs.auto_clean,
        max_size: initial.prefs.max_size.clone(),
        older_than: initial.prefs.older_than.clone(),
        parser: initial.prefs.parser.clone(),
        library_mode: initial.prefs.library_mode,
        quick_start: QUICK_START_COMMANDS
            .iter()
            .map(|(command, description)| QuickStartItem {
                command,
                description,
            })
            .collect(),
        mcp_snippet: MCP_SNIPPET_JSON,
        rerun_commands: RERUN_COMMANDS
            .iter()
            .map(|(command, description)| QuickStartItem {
                command,
                description,
            })
            .collect(),
        integrations,
    }
}

fn escape_html(raw: &str) -> String {
    raw.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn render_cards_html(items: &[(&str, &str)]) -> String {
    let mut out = String::new();
    for (title, body) in items {
        out.push_str("<div class=\"item-card\"><h3>");
        out.push_str(&escape_html(title));
        out.push_str("</h3><p>");
        out.push_str(&escape_html(body));
        out.push_str("</p></div>");
    }
    out
}

fn render_quickstart_cards_html() -> String {
    let mut out = String::new();
    for (cmd, desc) in QUICK_START_COMMANDS {
        out.push_str("<div class=\"cmd-row\"><div class=\"cmd-meta\"><code class=\"cmd-code\">");
        out.push_str(&escape_html(cmd));
        out.push_str("</code><span class=\"cmd-desc\">");
        out.push_str(&escape_html(desc));
        out.push_str("</span></div><button type=\"button\" class=\"btn-copy\" data-copy=\"");
        out.push_str(&escape_html(cmd));
        out.push_str("\">Copy</button></div>");
    }
    out
}

fn render_rerun_html() -> String {
    let mut out = String::new();
    for (cmd, desc) in RERUN_COMMANDS {
        out.push_str("<div class=\"cmd-row\"><div class=\"cmd-meta\"><code class=\"cmd-code\">");
        out.push_str(&escape_html(cmd));
        out.push_str("</code><span class=\"cmd-desc\">");
        out.push_str(&escape_html(desc));
        out.push_str("</span></div><button type=\"button\" class=\"btn-copy\" data-copy=\"");
        out.push_str(&escape_html(cmd));
        out.push_str("\">Copy</button></div>");
    }
    out
}

/// Render the self-contained 100% offline example Mineral Editorial HTML page.
pub fn render_onboarding_html(cfg: &HttpServerConfig, csrf_token: &str) -> String {
    let payload = build_initial_payload(cfg);
    let state_json = serde_json::to_string(&payload)
        .unwrap_or_else(|_| "{}".to_string())
        .replace("</", "<\\/");
    let default_preview =
        render_scoped_onboarding_toml(cfg.initial.scope, None, &cfg.initial.prefs, true)
            .unwrap_or_else(|_| String::new());

    HTML_TEMPLATE
        .replace("__CSRF_TOKEN__", &escape_html(csrf_token))
        .replace("__INITIAL_STATE_JSON__", &state_json)
        .replace("__SECTION_1_TITLE__", &escape_html(SECTION_1_TITLE))
        .replace("__SECTION_1_SUBTITLE__", &escape_html(SECTION_1_SUBTITLE))
        .replace("__SECTION_1_CARDS__", &render_cards_html(SECTION_1_POINTS))
        .replace("__SECTION_2_TITLE__", &escape_html(SECTION_2_TITLE))
        .replace("__SECTION_2_SUBTITLE__", &escape_html(SECTION_2_SUBTITLE))
        .replace("__SECTION_2_CARDS__", &render_cards_html(SECTION_2_STAGES))
        .replace("__SECTION_3_TITLE__", &escape_html(SECTION_3_TITLE))
        .replace("__SECTION_3_SUBTITLE__", &escape_html(SECTION_3_SUBTITLE))
        .replace("__SECTION_4_TITLE__", &escape_html(SECTION_4_TITLE))
        .replace("__SECTION_4_SUBTITLE__", &escape_html(SECTION_4_SUBTITLE))
        .replace("__SECTION_5_TITLE__", &escape_html(SECTION_5_TITLE))
        .replace("__SECTION_5_SUBTITLE__", &escape_html(SECTION_5_SUBTITLE))
        .replace("__USER_PATH__", &escape_html(&cfg.initial.user_path))
        .replace("__PROJECT_PATH__", &escape_html(&cfg.initial.project_path))
        .replace("__DEFAULT_PREVIEW__", &escape_html(&default_preview))
        .replace("__QUICKSTART_ROWS__", &render_quickstart_cards_html())
        .replace("__MCP_SNIPPET__", &escape_html(MCP_SNIPPET_JSON))
        .replace("__RERUN_ROWS__", &render_rerun_html())
}

const HTML_TEMPLATE: &str = r##"<!doctype html>
<html lang="en" data-shade="travertine">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <meta name="loctree-csrf" content="__CSRF_TOKEN__">
  <title>Loctree Onboarding · config.toml Configurator</title>
  <style>
    :root {
      --font-display: "Fraunces", "Iowan Old Style", "Palatino Linotype", Georgia, serif;
      --font-sans: "Manrope", -apple-system, BlinkMacSystemFont, "SF Pro Text", "Segoe UI", system-ui, sans-serif;
      --font-mono: "JetBrains Mono", "SF Mono", ui-monospace, Menlo, Consolas, monospace;
      --radius-card: 14px;
      --radius-ctrl: 10px;
      --radius-pill: 999px;
      --max-w: 1120px;
    }
    :root[data-shade="travertine"] {
      color-scheme: light;
      --bg: #d9d3cd; --surface: #e5e0da; --surface-2: #cec7c0;
      --border: #bdb5ad; --border-strong: #9e958c;
      --ink: #0d0d0c; --ink-2: #3f3930; --ink-3: #635c4f;
      --accent: #816628; --accent-text: #654d19; --accent-wash: rgba(129, 102, 40, 0.13); --accent-line: rgba(129, 102, 40, 0.38);
      --teal: #27635c; --teal-wash: rgba(39, 99, 92, 0.12); --teal-line: rgba(39, 99, 92, 0.35);
      --terra: #864435; --terra-wash: rgba(134, 68, 53, 0.12); --terra-line: rgba(134, 68, 53, 0.36);
      --primary: #171513; --on-primary: #f4efe4;
      --code-bg: rgba(13, 13, 12, 0.065); --topbar-bg: rgba(217, 211, 205, 0.94);
    }
    :root[data-shade="limestone"] {
      color-scheme: light;
      --bg: #ded9d3; --surface: #eae6e1; --surface-2: #d4cec7;
      --border: #c3bcb4; --border-strong: #a39b92;
      --ink: #0d0d0c; --ink-2: #433d34; --ink-3: #665f53;
      --accent: #816628; --accent-text: #654d19; --accent-wash: rgba(129, 102, 40, 0.12); --accent-line: rgba(129, 102, 40, 0.36);
      --teal: #28655d; --teal-wash: rgba(40, 101, 93, 0.11); --teal-line: rgba(40, 101, 93, 0.34);
      --terra: #874536; --terra-wash: rgba(135, 69, 54, 0.11); --terra-line: rgba(135, 69, 54, 0.35);
      --primary: #171513; --on-primary: #f4efe4;
      --code-bg: rgba(13, 13, 12, 0.06); --topbar-bg: rgba(222, 217, 211, 0.94);
    }
    :root[data-shade="soft-graphite"] {
      color-scheme: dark;
      --bg: #1b1b1d; --surface: #232326; --surface-2: #2b2b2f;
      --border: #333338; --border-strong: #4a4a52;
      --ink: #f4efe4; --ink-2: #cfc8ba; --ink-3: #a49e93;
      --accent: #c9a554; --accent-text: #e4c66d; --accent-wash: rgba(201, 165, 84, 0.15); --accent-line: rgba(201, 165, 84, 0.38);
      --teal: #65b5ab; --teal-wash: rgba(93, 168, 158, 0.16); --teal-line: rgba(93, 168, 158, 0.38);
      --terra: #df917b; --terra-wash: rgba(217, 138, 116, 0.16); --terra-line: rgba(217, 138, 116, 0.40);
      --primary: #f4efe4; --on-primary: #151412;
      --code-bg: rgba(244, 239, 228, 0.08); --topbar-bg: rgba(27, 27, 29, 0.94);
    }
    :root[data-shade="warm-charcoal"] {
      color-scheme: dark;
      --bg: #201f1e; --surface: #282624; --surface-2: #312f2c;
      --border: #3a3733; --border-strong: #544f48;
      --ink: #f4efe4; --ink-2: #d3cbbe; --ink-3: #a89f92;
      --accent: #ccaa5a; --accent-text: #e7c973; --accent-wash: rgba(204, 170, 90, 0.15); --accent-line: rgba(204, 170, 90, 0.38);
      --teal: #68b8ae; --teal-wash: rgba(104, 184, 174, 0.16); --teal-line: rgba(104, 184, 174, 0.38);
      --terra: #e2957f; --terra-wash: rgba(226, 149, 127, 0.16); --terra-line: rgba(226, 149, 127, 0.40);
      --primary: #f4efe4; --on-primary: #171513;
      --code-bg: rgba(244, 239, 228, 0.08); --topbar-bg: rgba(32, 31, 30, 0.94);
    }

    * { box-sizing: border-box; }
    body {
      margin: 0;
      background: var(--bg);
      color: var(--ink);
      font-family: var(--font-sans);
      line-height: 1.55;
      -webkit-font-smoothing: antialiased;
    }
    .topbar {
      position: sticky;
      top: 0;
      z-index: 20;
      background: var(--topbar-bg);
      border-bottom: 1px solid var(--border);
      backdrop-filter: blur(8px);
    }
    .topbar-inner {
      max-width: var(--max-w);
      margin: 0 auto;
      padding: 14px 22px;
      display: flex;
      flex-wrap: wrap;
      gap: 12px;
      align-items: center;
      justify-content: space-between;
    }
    .brand {
      display: flex;
      align-items: baseline;
      gap: 12px;
    }
    .brand-title {
      font-family: var(--font-display);
      font-size: 1.25rem;
      font-weight: 600;
      letter-spacing: -0.01em;
    }
    .brand-badge {
      font-family: var(--font-mono);
      font-size: 0.75rem;
      padding: 2px 10px;
      border-radius: var(--radius-pill);
      border: 1px solid var(--teal-line);
      background: var(--teal-wash);
      color: var(--teal);
    }
    .shade-bar {
      display: flex;
      gap: 6px;
      align-items: center;
      flex-wrap: wrap;
    }
    .shade-btn {
      border: 1px solid var(--border);
      background: var(--surface);
      color: var(--ink-2);
      font-family: var(--font-sans);
      font-size: 0.78rem;
      padding: 5px 11px;
      border-radius: var(--radius-pill);
      cursor: pointer;
    }
    .shade-btn[aria-pressed="true"] {
      border-color: var(--accent-line);
      background: var(--accent-wash);
      color: var(--accent-text);
      font-weight: 600;
    }
    .wrap {
      max-width: var(--max-w);
      margin: 0 auto;
      padding: 26px 22px 56px;
    }
    .stepper {
      display: grid;
      grid-template-columns: repeat(5, minmax(0, 1fr));
      gap: 10px;
      margin-bottom: 22px;
    }
    .step-tab {
      text-align: left;
      border: 1px solid var(--border);
      background: var(--surface);
      color: var(--ink-2);
      border-radius: var(--radius-ctrl);
      padding: 11px 14px;
      cursor: pointer;
      font-family: var(--font-sans);
    }
    .step-tab[aria-selected="true"] {
      border-color: var(--accent-line);
      background: var(--accent-wash);
      color: var(--ink);
    }
    .step-num {
      display: block;
      font-family: var(--font-mono);
      font-size: 0.72rem;
      color: var(--ink-3);
      margin-bottom: 2px;
    }
    .step-name {
      font-weight: 600;
      font-size: 0.9rem;
    }
    .panel {
      border: 1px solid var(--border);
      background: var(--surface);
      border-radius: var(--radius-card);
      padding: 26px;
    }
    .panel[hidden] { display: none; }
    .section-head h1, .section-head h2 {
      font-family: var(--font-display);
      font-size: 1.7rem;
      margin: 0 0 6px;
      font-weight: 600;
      letter-spacing: -0.015em;
    }
    .section-sub {
      margin: 0 0 22px;
      color: var(--ink-2);
      font-size: 0.98rem;
    }
    .cards-grid {
      display: grid;
      grid-template-columns: repeat(auto-fit, minmax(250px, 1fr));
      gap: 14px;
      margin-bottom: 22px;
    }
    .item-card {
      border: 1px solid var(--border);
      background: var(--bg);
      border-radius: var(--radius-ctrl);
      padding: 16px;
    }
    .item-card h3 {
      margin: 0 0 6px;
      font-size: 0.98rem;
      font-weight: 600;
    }
    .item-card p {
      margin: 0;
      font-size: 0.9rem;
      color: var(--ink-2);
    }
    .flow-strip {
      display: flex;
      flex-wrap: wrap;
      align-items: center;
      gap: 10px;
      padding: 13px 16px;
      border-radius: var(--radius-ctrl);
      border: 1px solid var(--teal-line);
      background: var(--teal-wash);
      font-family: var(--font-mono);
      font-size: 0.85rem;
      color: var(--teal);
      margin-bottom: 18px;
    }
    .config-layout {
      display: grid;
      grid-template-columns: minmax(0, 1.25fr) minmax(0, 1fr);
      gap: 20px;
    }
    @media (max-width: 820px) {
      .stepper { grid-template-columns: repeat(2, minmax(0, 1fr)); }
      .config-layout { grid-template-columns: 1fr; }
    }
    .field {
      border: 1px solid var(--border);
      background: var(--bg);
      border-radius: var(--radius-ctrl);
      padding: 14px 16px;
      margin-bottom: 12px;
    }
    .field-label {
      display: flex;
      justify-content: space-between;
      align-items: center;
      font-weight: 600;
      font-size: 0.92rem;
      margin-bottom: 6px;
    }
    .field-key {
      font-family: var(--font-mono);
      font-size: 0.78rem;
      color: var(--accent-text);
    }
    .field-help {
      margin: 0 0 10px;
      font-size: 0.84rem;
      color: var(--ink-3);
    }
    .pill-group {
      display: flex;
      flex-wrap: wrap;
      gap: 8px;
      align-items: center;
    }
    .pill {
      border: 1px solid var(--border);
      background: var(--surface);
      color: var(--ink-2);
      border-radius: var(--radius-pill);
      padding: 6px 13px;
      font-size: 0.83rem;
      font-family: var(--font-mono);
      cursor: pointer;
    }
    .pill[aria-pressed="true"] {
      border-color: var(--accent-line);
      background: var(--accent-wash);
      color: var(--accent-text);
      font-weight: 600;
    }
    .text-input {
      font-family: var(--font-mono);
      font-size: 0.84rem;
      padding: 6px 10px;
      border-radius: var(--radius-ctrl);
      border: 1px solid var(--border-strong);
      background: var(--surface);
      color: var(--ink);
      width: 112px;
    }
    .preview-box {
      border: 1px solid var(--border);
      background: var(--bg);
      border-radius: var(--radius-ctrl);
      padding: 16px;
      display: flex;
      flex-direction: column;
      gap: 10px;
    }
    .preview-title {
      font-family: var(--font-mono);
      font-size: 0.78rem;
      color: var(--ink-3);
      text-transform: uppercase;
      letter-spacing: 0.04em;
    }
    pre {
      margin: 0;
      padding: 14px;
      border-radius: var(--radius-ctrl);
      background: var(--code-bg);
      border: 1px solid var(--border);
      font-family: var(--font-mono);
      font-size: 0.82rem;
      overflow-x: auto;
      white-space: pre-wrap;
    }
    .actions {
      display: flex;
      flex-wrap: wrap;
      justify-content: space-between;
      align-items: center;
      gap: 12px;
      margin-top: 22px;
      padding-top: 18px;
      border-top: 1px solid var(--border);
    }
    .btn-row { display: flex; gap: 10px; flex-wrap: wrap; }
    .btn {
      border: 1px solid var(--border-strong);
      background: var(--surface-2);
      color: var(--ink);
      padding: 10px 18px;
      border-radius: var(--radius-ctrl);
      font-family: var(--font-sans);
      font-size: 0.9rem;
      font-weight: 600;
      cursor: pointer;
    }
    .btn-primary {
      background: var(--primary);
      color: var(--on-primary);
      border-color: var(--primary);
    }
    .btn-copy {
      border: 1px solid var(--border);
      background: var(--surface);
      color: var(--ink-2);
      padding: 5px 12px;
      border-radius: var(--radius-pill);
      font-family: var(--font-mono);
      font-size: 0.75rem;
      cursor: pointer;
    }
    .status-banner {
      padding: 12px 14px;
      border-radius: var(--radius-ctrl);
      margin-bottom: 16px;
      font-size: 0.9rem;
      border: 1px solid var(--teal-line);
      background: var(--teal-wash);
      color: var(--teal);
    }
    .status-banner.error {
      border-color: var(--terra-line);
      background: var(--terra-wash);
      color: var(--terra);
    }
    .cmd-list { display: flex; flex-direction: column; gap: 10px; margin-bottom: 18px; }
    .cmd-row {
      display: flex;
      justify-content: space-between;
      align-items: center;
      gap: 12px;
      padding: 11px 14px;
      border: 1px solid var(--border);
      border-radius: var(--radius-ctrl);
      background: var(--bg);
    }
    .cmd-meta { display: flex; flex-direction: column; gap: 2px; }
    .cmd-code { font-family: var(--font-mono); font-size: 0.88rem; font-weight: 600; }
    .cmd-desc { font-size: 0.83rem; color: var(--ink-3); }
    .footer-note {
      margin-top: 18px;
      font-size: 0.8rem;
      color: var(--ink-3);
      font-family: var(--font-mono);
    }
  </style>
</head>
<body>
  <header class="topbar">
    <div class="topbar-inner">
      <div class="brand">
        <span class="brand-title">Loctree · Onboarding</span>
        <span class="brand-badge">100% offline · 127.0.0.1</span>
      </div>
      <div class="shade-bar" role="group" aria-label="Mineral shade theme">
        <button type="button" class="shade-btn" data-shade-btn="travertine" aria-pressed="true">Travertine</button>
        <button type="button" class="shade-btn" data-shade-btn="limestone" aria-pressed="false">Limestone</button>
        <button type="button" class="shade-btn" data-shade-btn="soft-graphite" aria-pressed="false">Soft Graphite</button>
        <button type="button" class="shade-btn" data-shade-btn="warm-charcoal" aria-pressed="false">Warm Charcoal</button>
      </div>
    </div>
  </header>

  <main class="wrap">
    <nav class="stepper" aria-label="Onboarding steps">
      <button type="button" class="step-tab" data-step-tab="0" aria-selected="true">
        <span class="step-num">SECTION 1</span>
        <span class="step-name">What Loctree Is</span>
      </button>
      <button type="button" class="step-tab" data-step-tab="1" aria-selected="false">
        <span class="step-num">SECTION 2</span>
        <span class="step-name">How It Works</span>
      </button>
      <button type="button" class="step-tab" data-step-tab="2" aria-selected="false">
        <span class="step-num">SECTION 3</span>
        <span class="step-name">Preferences</span>
      </button>
      <button type="button" class="step-tab" data-step-tab="3" aria-selected="false">
        <span class="step-num">SECTION 4</span>
        <span class="step-name">Quick Start</span>
      </button>
      <button type="button" class="step-tab" data-step-tab="4" aria-selected="false">
        <span class="step-num">SECTION 5</span>
        <span class="step-name">Skill &amp; MCP</span>
      </button>
    </nav>

    <section class="panel" data-step-panel="0">
      <div class="section-head">
        <h1>__SECTION_1_TITLE__</h1>
        <p class="section-sub">__SECTION_1_SUBTITLE__</p>
      </div>
      <div class="cards-grid">__SECTION_1_CARDS__</div>
      <div class="actions">
        <button type="button" class="btn" id="btn-close-0">Close</button>
        <div class="btn-row">
          <button type="button" class="btn btn-primary" data-goto="1">Next: How It Works &rarr;</button>
        </div>
      </div>
    </section>

    <section class="panel" data-step-panel="1" hidden>
      <div class="section-head">
        <h2>__SECTION_2_TITLE__</h2>
        <p class="section-sub">__SECTION_2_SUBTITLE__</p>
      </div>
      <div class="flow-strip">AST Scan (OXC + tree-sitter) &rarr; SQLite Snapshot Cache (snapshot.db) &rarr; Sub-second CLI (loct) &amp; MCP (loctree-mcp)</div>
      <div class="cards-grid">__SECTION_2_CARDS__</div>
      <div class="actions">
        <button type="button" class="btn" data-goto="0">&larr; Back</button>
        <div class="btn-row">
          <button type="button" class="btn btn-primary" data-goto="2">Next: Configure Preferences &rarr;</button>
        </div>
      </div>
    </section>

    <section class="panel" data-step-panel="2" hidden>
      <div class="section-head">
        <h2>__SECTION_3_TITLE__</h2>
        <p class="section-sub">__SECTION_3_SUBTITLE__</p>
      </div>
      <div id="config-error" class="status-banner error" hidden></div>
      <div class="config-layout">
        <div>
          <div class="field">
            <div class="field-label"><span>Config scope</span><span class="field-key">target config.toml</span></div>
            <p class="field-help">User config applies globally across checkouts; project overrides user defaults.</p>
            <div class="pill-group">
              <button type="button" class="pill" data-scope="user" aria-pressed="true">User (~/.loctree/config.toml)</button>
              <button type="button" class="pill" data-scope="project" aria-pressed="false">Project (.loctree/config.toml)</button>
            </div>
            <p class="footer-note" id="resolved-path-label">Target: __USER_PATH__</p>
          </div>

          <div class="field">
            <div class="field-label"><span>Automatic cache retention (user configuration)</span><span class="field-key">cache.auto_clean</span></div>
            <p class="field-help">Prunes idle unleased snapshot buckets safely in the background.</p>
            <div class="pill-group">
              <button type="button" class="pill" data-auto-clean="true" aria-pressed="true">Enabled (true)</button>
              <button type="button" class="pill" data-auto-clean="false" aria-pressed="false">Disabled (false)</button>
            </div>
          </div>

          <div class="field">
            <div class="field-label"><span>Maximum cache budget</span><span class="field-key">cache.max_size</span></div>
            <p class="field-help">Upper disk budget for snapshot generations (e.g. 1GB, 2GB, 5GB).</p>
            <div class="pill-group">
              <button type="button" class="pill" data-max-size="1GB" aria-pressed="false">1GB</button>
              <button type="button" class="pill" data-max-size="2GB" aria-pressed="false">2GB</button>
              <button type="button" class="pill" data-max-size="5GB" aria-pressed="false">5GB</button>
              <button type="button" class="pill" data-max-size="8GB" aria-pressed="true">8GB</button>
              <input type="text" class="text-input" id="input-max-size" value="8GB" aria-label="Custom cache max_size">
            </div>
          </div>

          <div class="field">
            <div class="field-label"><span>Snapshot retention age</span><span class="field-key">cache.older_than</span></div>
            <p class="field-help">Idle buckets older than this age become eligible for cleanup.</p>
            <div class="pill-group">
              <button type="button" class="pill" data-older-than="7d" aria-pressed="true">7d</button>
              <button type="button" class="pill" data-older-than="14d" aria-pressed="false">14d</button>
              <button type="button" class="pill" data-older-than="30d" aria-pressed="false">30d</button>
              <input type="text" class="text-input" id="input-older-than" value="7d" aria-label="Custom cache older_than">
            </div>
          </div>

          <div class="field">
            <div class="field-label"><span>JS/TS cold-scan parser</span><span class="field-key">analyzer.parser</span></div>
            <p class="field-help">OXC is the default fast JS/TS parser; ts selects the tree-sitter extractor lane.</p>
            <div class="pill-group">
              <button type="button" class="pill" data-parser="oxc" aria-pressed="true">oxc (default)</button>
              <button type="button" class="pill" data-parser="ts" aria-pressed="false">ts (tree-sitter)</button>
            </div>
          </div>

          <div class="field">
            <div class="field-label"><span>Library mode</span><span class="field-key">library_mode</span></div>
            <p class="field-help">Exclude example, demo, and fixture directories from dead-export/duplicate findings.</p>
            <div class="pill-group">
              <button type="button" class="pill" data-library-mode="false" aria-pressed="true">Disabled (false)</button>
              <button type="button" class="pill" data-library-mode="true" aria-pressed="false">Enabled (true)</button>
            </div>
          </div>
        </div>

        <aside class="preview-box">
          <div class="preview-title">Live config.toml preview</div>
          <pre id="toml-preview">__DEFAULT_PREVIEW__</pre>
          <p class="footer-note">Written atomically via temp file + 0600 permissions on Finish.</p>
        </aside>
      </div>

      <div class="actions">
        <button type="button" class="btn" data-goto="1">&larr; Back</button>
        <div class="btn-row">
          <button type="button" class="btn" id="btn-close-2">Cancel &amp; Close</button>
          <button type="button" class="btn btn-primary" id="btn-finish">Finish &amp; Save config.toml</button>
        </div>
      </div>
    </section>

    <section class="panel" data-step-panel="3" hidden>
      <div class="section-head">
        <h2>__SECTION_4_TITLE__</h2>
        <p class="section-sub">__SECTION_4_SUBTITLE__</p>
      </div>
      <div id="save-banner" class="status-banner">
        Not saved yet — return to Section 3 and press <strong>Finish &amp; Save config.toml</strong> to write your config.
      </div>
      <div class="cmd-list">__QUICKSTART_ROWS__</div>
      <div class="preview-box" style="margin-bottom: 18px;">
        <div style="display:flex;justify-content:space-between;align-items:center;">
          <span class="preview-title">MCP server setup snippet (loctree-mcp)</span>
          <button type="button" class="btn-copy" id="btn-copy-mcp">Copy JSON</button>
        </div>
        <pre id="mcp-snippet">__MCP_SNIPPET__</pre>
      </div>
      <div class="cmd-list">__RERUN_ROWS__</div>
      <div class="actions">
        <button type="button" class="btn" data-goto="2">&larr; Back to Preferences</button>
        <div class="btn-row">
          <button type="button" class="btn" id="btn-close-3">Close</button>
          <button type="button" class="btn btn-primary" data-goto="4">Next: Install Skill + MCP &rarr;</button>
        </div>
      </div>
    </section>

    <section class="panel" data-step-panel="4" hidden>
      <div class="section-head">
        <h2>__SECTION_5_TITLE__</h2>
        <p class="section-sub">__SECTION_5_SUBTITLE__</p>
      </div>
      <div id="integrations-banner" class="status-banner" hidden></div>
      <div id="integrations-error" class="status-banner error" hidden></div>
      <div class="cards-grid">
        <div class="field">
          <div class="field-label"><span>Canonical loctree skill</span><span class="field-key">SKILL.md + references</span></div>
          <p class="field-help">Installs or updates the canonical skill in detected agent directories (~/.claude, ~/.agents, ~/.codex, ~/.gemini/config) with automatic backup if non-canonical files exist.</p>
          <div class="pill-group" style="margin-bottom: 12px;">
            <button type="button" class="pill" data-install-skill="true" aria-pressed="true">Install / Update (enabled)</button>
            <button type="button" class="pill" data-install-skill="false" aria-pressed="false">Skip</button>
          </div>
          <div id="skill-targets-list" class="cmd-list"></div>
        </div>

        <div class="field">
          <div class="field-label"><span>MCP server registration</span><span class="field-key">loctree-mcp</span></div>
          <p class="field-help">Safely checks and adds <code>loctree-mcp</code> to detected client configs without overwriting existing servers or touching secrets.</p>
          <div class="pill-group" style="margin-bottom: 12px;">
            <button type="button" class="pill" data-install-mcp="true" aria-pressed="true">Check &amp; Register (enabled)</button>
            <button type="button" class="pill" data-install-mcp="false" aria-pressed="false">Skip</button>
            <button type="button" class="pill" id="btn-project-mcp" aria-pressed="false">Include project .mcp.json</button>
          </div>
          <div id="mcp-targets-list" class="cmd-list"></div>
        </div>
      </div>

      <div id="integrations-results-box" class="preview-box" hidden style="margin-bottom: 18px;">
        <div class="preview-title">Section 5 applied report</div>
        <div id="integrations-results-list" class="cmd-list"></div>
      </div>

      <div class="actions">
        <button type="button" class="btn" data-goto="3">&larr; Back to Quick Start</button>
        <div class="btn-row">
          <button type="button" class="btn" id="btn-close-4">Done &amp; Close</button>
          <button type="button" class="btn btn-primary" id="btn-apply-integrations">Apply Selected Integrations</button>
        </div>
      </div>
    </section>
  </main>

  <script>
    (function () {
      const CSRF_TOKEN = document.querySelector('meta[name="loctree-csrf"]').getAttribute("content");
      const INITIAL = __INITIAL_STATE_JSON__;

      const state = {
        step: 0,
        scope: INITIAL.scope || "user",
        auto_clean: INITIAL.auto_clean !== undefined ? Boolean(INITIAL.auto_clean) : true,
        max_size: INITIAL.max_size || "8GB",
        older_than: INITIAL.older_than || "7d",
        parser: INITIAL.parser || "oxc",
        library_mode: Boolean(INITIAL.library_mode),
        install_skill: true,
        install_mcp: true,
        include_project_mcp: (INITIAL.scope || "user") === "project",
        integrations: INITIAL.integrations || { skill_targets: [], mcp_targets: [] },
        saved: false,
        serverClosed: false
      };

      function applyShade(shade) {
        document.documentElement.setAttribute("data-shade", shade);
        try {
          window.localStorage.setItem("loctree-onboard-shade", shade);
        } catch (_err) {}
        document.querySelectorAll("[data-shade-btn]").forEach(function (btn) {
          btn.setAttribute("aria-pressed", btn.getAttribute("data-shade-btn") === shade ? "true" : "false");
        });
      }

      try {
        const savedShade = window.localStorage.getItem("loctree-onboard-shade");
        if (savedShade) {
          applyShade(savedShade);
        }
      } catch (_err) {}

      document.querySelectorAll("[data-shade-btn]").forEach(function (btn) {
        btn.addEventListener("click", function () {
          applyShade(btn.getAttribute("data-shade-btn"));
        });
      });

      function showStep(idx) {
        state.step = idx;
        document.querySelectorAll("[data-step-tab]").forEach(function (tab) {
          tab.setAttribute("aria-selected", Number(tab.getAttribute("data-step-tab")) === idx ? "true" : "false");
        });
        document.querySelectorAll("[data-step-panel]").forEach(function (panel) {
          const match = Number(panel.getAttribute("data-step-panel")) === idx;
          panel.hidden = !match;
        });
      }

      document.querySelectorAll("[data-step-tab]").forEach(function (tab) {
        tab.addEventListener("click", function () {
          showStep(Number(tab.getAttribute("data-step-tab")));
        });
      });

      document.querySelectorAll("[data-goto]").forEach(function (btn) {
        btn.addEventListener("click", function () {
          showStep(Number(btn.getAttribute("data-goto")));
        });
      });

      function quoteTomlString(value) {
        return '"' + String(value).replace(/\\/g, "\\\\").replace(/"/g, '\\"') + '"';
      }

      function renderPreview() {
        const lines = [
          "# Loctree configuration",
          "onboarding_completed = true",
          "library_mode = " + (state.library_mode ? "true" : "false"),
          "",
          ...(state.scope === "user" ? [
            "[cache]",
            "auto_clean = " + (state.auto_clean ? "true" : "false"),
            "max_size = " + quoteTomlString(state.max_size),
            "older_than = " + quoteTomlString(state.older_than),
            ""
          ] : []),
          "[analyzer]",
          "parser = " + quoteTomlString(state.parser)
        ];
        document.getElementById("toml-preview").textContent = lines.join("\n");
        const target = state.scope === "project" ? INITIAL.project_path : INITIAL.user_path;
        document.getElementById("resolved-path-label").textContent = "Target: " + target;

        document.querySelectorAll("[data-scope]").forEach(function (btn) {
          btn.setAttribute("aria-pressed", btn.getAttribute("data-scope") === state.scope ? "true" : "false");
        });
        document.querySelectorAll("[data-auto-clean]").forEach(function (btn) {
          btn.setAttribute("aria-pressed", (btn.getAttribute("data-auto-clean") === "true") === state.auto_clean ? "true" : "false");
        });
        document.querySelectorAll("[data-max-size]").forEach(function (btn) {
          btn.setAttribute("aria-pressed", btn.getAttribute("data-max-size") === state.max_size ? "true" : "false");
        });
        document.querySelectorAll("[data-older-than]").forEach(function (btn) {
          btn.setAttribute("aria-pressed", btn.getAttribute("data-older-than") === state.older_than ? "true" : "false");
        });
        document.querySelectorAll("[data-parser]").forEach(function (btn) {
          btn.setAttribute("aria-pressed", btn.getAttribute("data-parser") === state.parser ? "true" : "false");
        });
        document.querySelectorAll("[data-library-mode]").forEach(function (btn) {
          btn.setAttribute("aria-pressed", (btn.getAttribute("data-library-mode") === "true") === state.library_mode ? "true" : "false");
        });
      }

      document.querySelectorAll("[data-scope]").forEach(function (btn) {
        if (!INITIAL.has_user_scope && btn.getAttribute("data-scope") === "user") {
          btn.disabled = true;
        }
        btn.addEventListener("click", function () {
          state.scope = btn.getAttribute("data-scope");
          renderPreview();
        });
      });

      document.querySelectorAll("[data-auto-clean]").forEach(function (btn) {
        btn.addEventListener("click", function () {
          state.auto_clean = btn.getAttribute("data-auto-clean") === "true";
          renderPreview();
        });
      });

      const maxSizeInput = document.getElementById("input-max-size");
      maxSizeInput.value = state.max_size;
      document.querySelectorAll("[data-max-size]").forEach(function (btn) {
        btn.addEventListener("click", function () {
          state.max_size = btn.getAttribute("data-max-size");
          maxSizeInput.value = state.max_size;
          renderPreview();
        });
      });
      maxSizeInput.addEventListener("input", function () {
        state.max_size = maxSizeInput.value.trim();
        renderPreview();
      });

      const olderThanInput = document.getElementById("input-older-than");
      olderThanInput.value = state.older_than;
      document.querySelectorAll("[data-older-than]").forEach(function (btn) {
        btn.addEventListener("click", function () {
          state.older_than = btn.getAttribute("data-older-than");
          olderThanInput.value = state.older_than;
          renderPreview();
        });
      });
      olderThanInput.addEventListener("input", function () {
        state.older_than = olderThanInput.value.trim();
        renderPreview();
      });

      document.querySelectorAll("[data-parser]").forEach(function (btn) {
        btn.addEventListener("click", function () {
          state.parser = btn.getAttribute("data-parser");
          renderPreview();
        });
      });

      document.querySelectorAll("[data-library-mode]").forEach(function (btn) {
        btn.addEventListener("click", function () {
          state.library_mode = btn.getAttribute("data-library-mode") === "true";
          renderPreview();
        });
      });

      async function saveConfig() {
        const errBox = document.getElementById("config-error");
        errBox.hidden = true;
        try {
          const resp = await fetch("/api/config", {
            method: "POST",
            headers: {
              "Content-Type": "application/json",
              "X-Loctree-Csrf": CSRF_TOKEN
            },
            body: JSON.stringify({
              scope: state.scope,
              auto_clean: state.auto_clean,
              max_size: state.max_size,
              older_than: state.older_than,
              parser: state.parser,
              library_mode: state.library_mode,
              keep_open: true
            })
          });
          const data = await resp.json();
          if (!resp.ok) {
            errBox.textContent = data.error || "Failed to save configuration.";
            errBox.hidden = false;
            return;
          }
          state.saved = true;
          const banner = document.getElementById("save-banner");
          banner.textContent = "Saved " + data.path + " (mode 0600, onboarding_completed = true). Proceed to Section 5 to optionally install the canonical skill + loctree-mcp, or close when ready.";
          showStep(3);
        } catch (err) {
          errBox.textContent = "Request failed: " + String(err);
          errBox.hidden = false;
        }
      }

      function renderIntegrations() {
        document.querySelectorAll("[data-install-skill]").forEach(function (btn) {
          btn.setAttribute("aria-pressed", (btn.getAttribute("data-install-skill") === "true") === state.install_skill ? "true" : "false");
        });
        document.querySelectorAll("[data-install-mcp]").forEach(function (btn) {
          btn.setAttribute("aria-pressed", (btn.getAttribute("data-install-mcp") === "true") === state.install_mcp ? "true" : "false");
        });
        document.getElementById("btn-project-mcp").setAttribute("aria-pressed", state.include_project_mcp ? "true" : "false");

        const skillList = document.getElementById("skill-targets-list");
        skillList.innerHTML = "";
        (state.integrations.skill_targets || []).forEach(function (item) {
          const row = document.createElement("div");
          row.className = "cmd-row";
          const meta = document.createElement("div");
          meta.className = "cmd-meta";
          const code = document.createElement("code");
          code.className = "cmd-code";
          code.textContent = item.agent + " -> " + item.path;
          const desc = document.createElement("span");
          desc.className = "cmd-desc";
          desc.textContent = "status: " + item.state;
          meta.appendChild(code);
          meta.appendChild(desc);
          row.appendChild(meta);
          skillList.appendChild(row);
        });

        const mcpList = document.getElementById("mcp-targets-list");
        mcpList.innerHTML = "";
        (state.integrations.mcp_targets || []).forEach(function (item) {
          const row = document.createElement("div");
          row.className = "cmd-row";
          const meta = document.createElement("div");
          meta.className = "cmd-meta";
          const code = document.createElement("code");
          code.className = "cmd-code";
          code.textContent = item.client + " -> " + item.path;
          const desc = document.createElement("span");
          desc.className = "cmd-desc";
          desc.textContent = "status: " + item.state + (item.existing_key ? " (" + item.existing_key + ")" : "");
          meta.appendChild(code);
          meta.appendChild(desc);
          row.appendChild(meta);
          mcpList.appendChild(row);
        });
      }

      document.querySelectorAll("[data-install-skill]").forEach(function (btn) {
        btn.addEventListener("click", function () {
          state.install_skill = btn.getAttribute("data-install-skill") === "true";
          renderIntegrations();
        });
      });

      document.querySelectorAll("[data-install-mcp]").forEach(function (btn) {
        btn.addEventListener("click", function () {
          state.install_mcp = btn.getAttribute("data-install-mcp") === "true";
          renderIntegrations();
        });
      });

      document.getElementById("btn-project-mcp").addEventListener("click", async function () {
        state.include_project_mcp = !state.include_project_mcp;
        try {
          const resp = await fetch("/api/integrations");
          if (resp.ok) {
            state.integrations = await resp.json();
          }
        } catch (_err) {}
        renderIntegrations();
      });

      async function applyIntegrationsNow() {
        const banner = document.getElementById("integrations-banner");
        const errBox = document.getElementById("integrations-error");
        const resultsBox = document.getElementById("integrations-results-box");
        const resultsList = document.getElementById("integrations-results-list");
        banner.hidden = true;
        errBox.hidden = true;
        try {
          const resp = await fetch("/api/integrations", {
            method: "POST",
            headers: {
              "Content-Type": "application/json",
              "X-Loctree-Csrf": CSRF_TOKEN
            },
            body: JSON.stringify({
              install_skill: state.install_skill,
              install_mcp: state.install_mcp,
              include_project_mcp: state.include_project_mcp,
              close: false
            })
          });
          const data = await resp.json();
          if (!resp.ok) {
            errBox.textContent = data.error || "Failed to apply integrations.";
            errBox.hidden = false;
            return;
          }
          if (data.inspect) {
            state.integrations = data.inspect;
          }
          renderIntegrations();
          resultsList.innerHTML = "";
          const report = data.report || {};
          (report.skill_outcomes || []).forEach(function (o) {
            const row = document.createElement("div");
            row.className = "cmd-row";
            row.textContent = "[skill:" + o.agent + "] " + o.status + " — " + o.detail + (o.backup_path ? " (backup: " + o.backup_path + ")" : "");
            resultsList.appendChild(row);
          });
          (report.mcp_outcomes || []).forEach(function (o) {
            const row = document.createElement("div");
            row.className = "cmd-row";
            row.textContent = "[mcp:" + o.client + "] " + o.status + " — " + o.detail;
            resultsList.appendChild(row);
          });
          resultsBox.hidden = false;
          banner.textContent = "Section 5 integrations applied idempotently.";
          banner.hidden = false;
        } catch (err) {
          errBox.textContent = "Request failed: " + String(err);
          errBox.hidden = false;
        }
      }

      document.getElementById("btn-apply-integrations").addEventListener("click", applyIntegrationsNow);

      async function closeServer() {
        if (state.serverClosed) {
          window.close();
          return;
        }
        try {
          await fetch("/api/close", {
            method: "POST",
            headers: {
              "Content-Type": "application/json",
              "X-Loctree-Csrf": CSRF_TOKEN
            },
            body: JSON.stringify({})
          });
          state.serverClosed = true;
        } catch (_err) {}
        document.body.setAttribute("data-closed", "true");
      }

      document.getElementById("btn-finish").addEventListener("click", saveConfig);
      ["btn-close-0", "btn-close-2", "btn-close-3", "btn-close-4"].forEach(function (id) {
        document.getElementById(id).addEventListener("click", closeServer);
      });

      function copyText(text, btn) {
        if (navigator.clipboard && navigator.clipboard.writeText) {
          navigator.clipboard.writeText(text).then(function () {
            const prev = btn.textContent;
            btn.textContent = "Copied";
            setTimeout(function () { btn.textContent = prev; }, 1400);
          }).catch(function () {});
        }
      }

      document.querySelectorAll("[data-copy]").forEach(function (btn) {
        btn.addEventListener("click", function () {
          copyText(btn.getAttribute("data-copy"), btn);
        });
      });

      document.getElementById("btn-copy-mcp").addEventListener("click", function (ev) {
        copyText(document.getElementById("mcp-snippet").textContent, ev.currentTarget);
      });

      renderPreview();
      renderIntegrations();
    })();
  </script>
</body>
</html>
"##;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rendered_html_has_mineral_editorial_tokens_five_sections_and_csrf() {
        let cfg = HttpServerConfig {
            port: 0,
            open_browser: false,
            initial: OnboardingInitialState {
                scope: ConfigScope::User,
                user_path: "~/.loctree/config.toml".to_string(),
                project_path: "/tmp/demo/.loctree/config.toml".to_string(),
                prefs: OnboardingPreferences::default(),
            },
            user_target: Some(PathBuf::from("~/.loctree/config.toml")),
            project_target: PathBuf::from("/tmp/demo/.loctree/config.toml"),
            project_root: PathBuf::from("/tmp/demo"),
        };
        let html = render_onboarding_html(&cfg, "test-csrf-123");
        assert!(html.contains("data-shade=\"travertine\""));
        assert!(html.contains("limestone"));
        assert!(html.contains("soft-graphite"));
        assert!(html.contains("warm-charcoal"));
        assert!(html.contains("test-csrf-123"));
        assert!(html.contains(&escape_html(SECTION_1_TITLE)));
        assert!(html.contains(&escape_html(SECTION_2_TITLE)));
        assert!(html.contains(&escape_html(SECTION_3_TITLE)));
        assert!(html.contains(&escape_html(SECTION_4_TITLE)));
        assert!(html.contains(&escape_html(SECTION_5_TITLE)));
        assert!(!html.contains("https://"));
    }
}
