//! Integration tests for `loct onboard` (CLI, config.toml writer, HTTP UI, non-TTY safety).

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use assert_cmd::cargo::cargo_bin_cmd;
use tempfile::TempDir;

fn loct_bin() -> std::path::PathBuf {
    assert_cmd::cargo::cargo_bin!("loct").to_path_buf()
}

fn send_http(
    addr: &str,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).expect("connect to local onboarding server");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set read timeout");

    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if !body.is_empty() {
        req.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    req.push_str("\r\n");
    req.push_str(body);

    stream.write_all(req.as_bytes()).expect("write request");
    stream.flush().expect("flush request");

    let mut raw = String::new();
    stream.read_to_string(&mut raw).expect("read response");
    let (head, resp_body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
    let status_line = head.lines().next().unwrap_or("");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    (status, resp_body.to_string())
}

struct ServerChild(Option<Child>);

impl ServerChild {
    fn wait_success(mut self) -> std::process::ExitStatus {
        let mut child = self.0.take().expect("child present");
        child.wait().expect("wait for server shutdown")
    }
}

impl Drop for ServerChild {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn spawn_http_onboard(
    config_dir: &Path,
    project_dir: &Path,
    home_dir: Option<&Path>,
) -> (ServerChild, String) {
    let mut cmd = Command::new(loct_bin());
    cmd.args(["onboard", "--web", "--no-open", "--port", "0"])
        .arg("--project")
        .arg(project_dir)
        .env("LOCTREE_CONFIG_DIR", config_dir)
        .env("LOCT_OPEN_BROWSER", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(home) = home_dir {
        cmd.env("HOME", home);
    }
    let mut raw_child = cmd.spawn().expect("spawn loct onboard --web");

    let stdout = raw_child.stdout.take().expect("take stdout");
    let guard = ServerChild(Some(raw_child));
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        assert!(
            Instant::now() <= deadline,
            "timed out waiting for Listening on URL"
        );
        line.clear();
        let n = reader.read_line(&mut line).expect("read stdout line");
        assert!(n > 0, "server exited before printing Listening URL");
        if let Some(url) = line.trim().strip_prefix("Listening on ") {
            let addr = url
                .trim_start_matches("http://")
                .trim_end_matches('/')
                .to_string();
            return (guard, addr);
        }
    }
}

fn extract_csrf_token(html: &str) -> String {
    let marker = "<meta name=\"loctree-csrf\" content=\"";
    let start = html.find(marker).expect("CSRF meta tag present in HTML") + marker.len();
    let end = html[start..].find('"').expect("closing quote on CSRF meta");
    html[start..start + end].to_string()
}

#[test]
fn onboard_non_interactive_writes_valid_0600_config_and_reset_clears_flag() {
    let config_dir = TempDir::new().expect("config dir");
    let cache_dir = TempDir::new().expect("cache dir");
    let project_dir = TempDir::new().expect("project dir");

    let out = cargo_bin_cmd!("loct")
        .current_dir(project_dir.path())
        .env("LOCTREE_CONFIG_DIR", config_dir.path())
        .env("LOCT_CACHE_DIR", cache_dir.path())
        .args(["onboard", "--non-interactive"])
        .output()
        .expect("run loct onboard --non-interactive");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("loct repo-view"));
    assert!(stdout.contains("loct slice <file>"));
    assert!(stdout.contains("loct findings"));
    assert!(stdout.contains("loct twins --subsystems"));
    assert!(stdout.contains("loct impact <file>"));
    assert!(stdout.contains("loctree-mcp"));

    let cfg_path = config_dir.path().join("config.toml");
    assert!(
        cfg_path.exists(),
        "expected config.toml at {}",
        cfg_path.display()
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&cfg_path)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    let raw = std::fs::read_to_string(&cfg_path).expect("read config.toml");
    let parsed: loctree::config::LoctreeConfig = toml::from_str(&raw).expect("valid TOML");
    assert!(parsed.onboarding_completed);
    assert!(parsed.cache.auto_clean);
    assert_eq!(parsed.analyzer.parser, "oxc");

    let reset_out = cargo_bin_cmd!("loct")
        .current_dir(project_dir.path())
        .env("LOCTREE_CONFIG_DIR", config_dir.path())
        .env("LOCT_CACHE_DIR", cache_dir.path())
        .args(["onboard", "--reset"])
        .output()
        .expect("run loct onboard --reset");
    assert!(reset_out.status.success());

    let raw_after_reset = std::fs::read_to_string(&cfg_path).expect("read config.toml after reset");
    let parsed_after_reset: loctree::config::LoctreeConfig =
        toml::from_str(&raw_after_reset).expect("valid TOML after reset");
    assert!(!parsed_after_reset.onboarding_completed);
}

#[test]
fn onboard_http_serves_mineral_editorial_enforces_csrf_writes_config_and_shuts_down() {
    let config_dir = TempDir::new().expect("config dir");
    let project_dir = TempDir::new().expect("project dir");

    let (child, addr) = spawn_http_onboard(config_dir.path(), project_dir.path(), None);
    assert!(
        addr.starts_with("127.0.0.1:"),
        "must bind loopback only: {addr}"
    );

    let (status, html) = send_http(&addr, "GET", "/", &[], "");
    assert_eq!(status, 200);
    assert!(html.contains("data-shade=\"travertine\""));
    assert!(html.contains("limestone"));
    assert!(html.contains("soft-graphite"));
    assert!(html.contains("warm-charcoal"));
    assert!(html.contains("What Loctree Is"));
    assert!(html.contains("How It Works"));
    assert!(html.contains("User Preferences"));
    assert!(html.contains("Quick Start"));
    assert!(html.contains("loct repo-view"));
    assert!(html.contains("loct twins --subsystems"));
    assert!(html.contains("loctree-mcp"));
    assert!(!html.contains("https://"));
    assert!(!html.contains("#080b11"));

    let csrf = extract_csrf_token(&html);
    assert!(!csrf.is_empty());

    let payload = serde_json::json!({
        "scope": "user",
        "auto_clean": false,
        "max_size": "2GB",
        "older_than": "30d",
        "parser": "ts",
        "library_mode": true,
    })
    .to_string();

    // Missing CSRF -> 403 Forbidden
    let (missing_status, _) = send_http(
        &addr,
        "POST",
        "/api/config",
        &[("Content-Type", "application/json")],
        &payload,
    );
    assert_eq!(missing_status, 403);
    assert!(!config_dir.path().join("config.toml").exists());

    // Wrong CSRF -> 403 Forbidden
    let (bad_status, _) = send_http(
        &addr,
        "POST",
        "/api/config",
        &[
            ("Content-Type", "application/json"),
            ("X-Loctree-Csrf", "wrong-token"),
        ],
        &payload,
    );
    assert_eq!(bad_status, 403);
    assert!(!config_dir.path().join("config.toml").exists());

    // Valid CSRF -> 200 OK + atomic config.toml + clean shutdown
    let (ok_status, ok_body) = send_http(
        &addr,
        "POST",
        "/api/config",
        &[
            ("Content-Type", "application/json"),
            ("X-Loctree-Csrf", &csrf),
        ],
        &payload,
    );
    assert_eq!(ok_status, 200, "body: {ok_body}");
    let resp_json: serde_json::Value = serde_json::from_str(&ok_body).expect("valid JSON response");
    assert_eq!(resp_json["ok"], true);
    assert_eq!(resp_json["onboarding_completed"], true);

    let cfg_path = config_dir.path().join("config.toml");
    assert!(cfg_path.exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&cfg_path)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    let raw = std::fs::read_to_string(&cfg_path).expect("read config");
    let cfg: loctree::config::LoctreeConfig = toml::from_str(&raw).expect("parse written config");
    assert!(cfg.onboarding_completed);
    assert!(!cfg.cache.auto_clean);
    assert_eq!(cfg.cache.max_size, "2GB");
    assert_eq!(cfg.cache.older_than, "30d");
    assert_eq!(cfg.analyzer.parser, "ts");
    assert!(cfg.library_mode);

    let exit_status = child.wait_success();
    assert!(exit_status.success(), "server exited with {exit_status}");
}

#[test]
fn onboard_http_close_endpoint_shuts_down_with_valid_csrf() {
    let config_dir = TempDir::new().expect("config dir");
    let project_dir = TempDir::new().expect("project dir");

    let (child, addr) = spawn_http_onboard(config_dir.path(), project_dir.path(), None);
    let (_, html) = send_http(&addr, "GET", "/", &[], "");
    let csrf = extract_csrf_token(&html);

    let (bad_close, _) = send_http(&addr, "POST", "/api/close", &[], "{}");
    assert_eq!(bad_close, 403);

    let (ok_close, _) = send_http(
        &addr,
        "POST",
        "/api/close",
        &[("X-Loctree-Csrf", &csrf)],
        "{}",
    );
    assert_eq!(ok_close, 200);
    assert!(!config_dir.path().join("config.toml").exists());

    let exit_status = child.wait_success();
    assert!(exit_status.success());
}

#[test]
fn non_tty_piped_commands_never_block_on_onboarding() {
    let config_dir = TempDir::new().expect("fresh un-onboarded config dir");
    let cache_dir = TempDir::new().expect("cache dir");
    let project_dir = TempDir::new().expect("project dir");
    std::fs::write(project_dir.path().join("main.ts"), "export const x = 1;\n").expect("write ts");

    // 1. Bare `loct` on piped stdin/stdout must not block on onboarding prompt.
    let bare_out = cargo_bin_cmd!("loct")
        .current_dir(project_dir.path())
        .env("LOCTREE_CONFIG_DIR", config_dir.path())
        .env("LOCT_CACHE_DIR", cache_dir.path())
        .env("LOCT_OPEN_BROWSER", "0")
        .env(loctree::snapshot::LOCT_ALLOW_NON_GIT_ROOT_ENV, "1")
        .timeout(Duration::from_secs(10))
        .output()
        .expect("run bare loct piped");
    assert!(
        bare_out.status.success(),
        "bare piped loct failed: {}",
        String::from_utf8_lossy(&bare_out.stderr)
    );
    assert!(!config_dir.path().join("config.toml").exists());

    // 2. Explicit `loct onboard` in non-TTY without --non-interactive fails fast instead of hanging.
    let tui_out = cargo_bin_cmd!("loct")
        .current_dir(project_dir.path())
        .env("LOCTREE_CONFIG_DIR", config_dir.path())
        .args(["onboard"])
        .timeout(Duration::from_secs(5))
        .output()
        .expect("run loct onboard piped");
    assert!(!tui_out.status.success());
    let stderr = String::from_utf8_lossy(&tui_out.stderr);
    assert!(stderr.contains("--non-interactive"));
}

#[test]
fn onboard_non_interactive_install_all_is_idempotent_with_temp_home() {
    let temp_home = TempDir::new().expect("temp home");
    let home = temp_home.path();
    let config_dir = home.join(".loctree");
    let cache_dir = TempDir::new().expect("cache dir");
    let project_dir = TempDir::new().expect("project dir");

    // Seed non-canonical Claude skill + existing MCP configs across agents.
    std::fs::create_dir_all(home.join(".claude/skills/loctree")).expect("claude skill dir");
    std::fs::write(
        home.join(".claude/skills/loctree/SKILL.md"),
        "# custom skill\n",
    )
    .expect("write custom skill");
    std::fs::write(
        home.join(".claude.json"),
        r#"{"oauthAccount":"keep","mcpServers":{"existing":{"command":"foo","env":{"TOKEN":"secret"}}}}"#,
    )
    .expect("write .claude.json");

    std::fs::create_dir_all(home.join(".agents")).expect("agents dir");
    std::fs::create_dir_all(home.join(".codex")).expect("codex dir");
    std::fs::write(
        home.join(".codex/config.toml"),
        "# keep comment\n[mcp_servers.other]\ncommand = \"other\"\n",
    )
    .expect("write codex config.toml");
    std::fs::create_dir_all(home.join(".gemini/config")).expect("gemini dir");

    let first = cargo_bin_cmd!("loct")
        .current_dir(project_dir.path())
        .env("HOME", home)
        .env("LOCTREE_CONFIG_DIR", &config_dir)
        .env("LOCT_CACHE_DIR", cache_dir.path())
        .args(["onboard", "--non-interactive", "--install-all", "--json"])
        .output()
        .expect("run loct onboard --non-interactive --install-all --json");
    assert!(
        first.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&first.stderr)
    );

    let first_json: serde_json::Value =
        serde_json::from_slice(&first.stdout).expect("valid JSON output");
    assert_eq!(first_json["ok"], true);
    assert_eq!(first_json["onboarding_completed"], true);

    // Backup preserved for non-canonical Claude skill.
    assert_eq!(
        std::fs::read_to_string(home.join(".claude/skills/loctree.bak/SKILL.md"))
            .expect("backup preserved"),
        "# custom skill\n"
    );
    assert!(home.join(".claude/skills/loctree/SKILL.md").exists());
    assert!(home.join(".agents/skills/loctree/SKILL.md").exists());
    assert!(home.join(".codex/skills/loctree/SKILL.md").exists());
    assert!(home.join(".gemini/config/skills/loctree/SKILL.md").exists());

    // MCP configs merged without clobbering existing entries or secrets.
    let claude_json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(home.join(".claude.json")).unwrap()).unwrap();
    assert_eq!(claude_json["oauthAccount"], "keep");
    assert_eq!(
        claude_json["mcpServers"]["existing"]["env"]["TOKEN"],
        "secret"
    );
    assert_eq!(
        claude_json["mcpServers"]["loctree-mcp"]["command"],
        "loctree-mcp"
    );
    let codex_toml = std::fs::read_to_string(home.join(".codex/config.toml")).unwrap();
    assert!(codex_toml.contains("# keep comment"));
    assert!(codex_toml.contains("[mcp_servers.other]"));
    assert!(codex_toml.contains("[mcp_servers.loctree-mcp]"));

    // Second run must be idempotent.
    let second = cargo_bin_cmd!("loct")
        .current_dir(project_dir.path())
        .env("HOME", home)
        .env("LOCTREE_CONFIG_DIR", &config_dir)
        .env("LOCT_CACHE_DIR", cache_dir.path())
        .args(["onboard", "--non-interactive", "--install-all", "--json"])
        .output()
        .expect("run second loct onboard --non-interactive --install-all --json");
    assert!(second.status.success());
    let second_json: serde_json::Value =
        serde_json::from_slice(&second.stdout).expect("valid second JSON");
    for item in second_json["integrations"]["skill_outcomes"]
        .as_array()
        .expect("skill_outcomes")
    {
        assert_eq!(item["status"], "already_up_to_date");
        assert!(item["backup_path"].is_null());
    }
    for item in second_json["integrations"]["mcp_outcomes"]
        .as_array()
        .expect("mcp_outcomes")
    {
        if item["status"] != "skipped_not_detected" {
            assert_eq!(item["status"], "already_configured");
        }
    }
}

#[test]
fn onboard_http_section_5_enforces_csrf_and_applies_integrations_with_temp_home() {
    let temp_home = TempDir::new().expect("temp home");
    let home = temp_home.path();
    let config_dir = home.join(".loctree");
    let project_dir = TempDir::new().expect("project dir");
    std::fs::create_dir_all(home.join(".claude")).expect("claude dir");

    let (child, addr) = spawn_http_onboard(&config_dir, project_dir.path(), Some(home));
    let (status, html) = send_http(&addr, "GET", "/", &[], "");
    assert_eq!(status, 200);
    assert!(html.contains("Install Skill + MCP"));
    let csrf = extract_csrf_token(&html);

    // Save config with keep_open=true so Section 5 can still call /api/integrations.
    let (cfg_status, _) = send_http(
        &addr,
        "POST",
        "/api/config",
        &[
            ("Content-Type", "application/json"),
            ("X-Loctree-Csrf", &csrf),
        ],
        r#"{"scope":"user","auto_clean":true,"max_size":"8GB","older_than":"7d","parser":"oxc","library_mode":false,"keep_open":true}"#,
    );
    assert_eq!(cfg_status, 200);

    // Missing CSRF -> 403
    let (bad_int_status, _) = send_http(
        &addr,
        "POST",
        "/api/integrations",
        &[("Content-Type", "application/json")],
        r#"{"install_skill":true,"install_mcp":true}"#,
    );
    assert_eq!(bad_int_status, 403);

    // Valid CSRF + close=true -> 200 + installs + shuts down cleanly
    let (ok_int_status, ok_int_body) = send_http(
        &addr,
        "POST",
        "/api/integrations",
        &[
            ("Content-Type", "application/json"),
            ("X-Loctree-Csrf", &csrf),
        ],
        r#"{"install_skill":true,"install_mcp":true,"include_project_mcp":false,"close":true}"#,
    );
    assert_eq!(ok_int_status, 200, "body: {ok_int_body}");
    assert!(home.join(".claude/skills/loctree/SKILL.md").exists());
    let claude_json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(home.join(".claude.json")).unwrap()).unwrap();
    assert_eq!(
        claude_json["mcpServers"]["loctree-mcp"]["command"],
        "loctree-mcp"
    );

    let exit_status = child.wait_success();
    assert!(exit_status.success());
}
