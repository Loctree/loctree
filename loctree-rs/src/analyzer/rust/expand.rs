//! Optional compiler evidence. All Cargo processes run with a read-only checkout.
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::snapshot::sha256_hex;
use crate::types::{CommandRef, FileAnalysis};
use sha2::{Digest, Sha256};

pub const EXPAND_MACROS_ENV: &str = "LOCT_EXPAND_MACROS";

/// Expanded output larger than this is treated as a failure rather than
/// read into memory.
const MAX_EXPANDED_BYTES: u64 = 512 * 1024 * 1024;

/// Proc-macro families the harvest understands. Expanding any other crate
/// costs a full workspace fingerprint per crate (O(crate x workspace))
/// without a single fact the merge could use.
const EXPANSION_WORTHY_DEPENDENCIES: [&str; 4] = ["tauri", "uniffi", "bon", "axum"];

// Only the standalone CLI opts in. Library callers and daemon threads
// must never acquire permission from their inherited environment.
thread_local! {
    static CLI_MACRO_EXPANSION: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(crate) fn with_cli_macro_expansion<T>(enabled: bool, run: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            CLI_MACRO_EXPANSION.set(self.0);
        }
    }
    let _restore = Restore(CLI_MACRO_EXPANSION.replace(enabled));
    run()
}

pub fn expansion_requested() -> bool {
    CLI_MACRO_EXPANSION.get()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExpansionStatus {
    NotRequested,
    Expanded,
    Unavailable,
    Failed,
    TimedOut,
}

#[derive(Clone, Debug)]
pub struct ExpansionOutcome {
    pub status: ExpansionStatus,
    pub reason: Option<String>,
    pub crates_expanded: usize,
    pub cache_hits: usize,
}

fn outcome(status: ExpansionStatus, reason: impl ToString) -> ExpansionOutcome {
    ExpansionOutcome {
        status,
        reason: Some(reason.to_string()),
        crates_expanded: 0,
        cache_hits: 0,
    }
}

impl From<io::Error> for ExpansionOutcome {
    fn from(error: io::Error) -> Self {
        let status = if error.kind() == io::ErrorKind::TimedOut {
            ExpansionStatus::TimedOut
        } else {
            ExpansionStatus::Failed
        };
        outcome(status, error)
    }
}

// The macro expansion cache lives inside
// the canonical per-checkout bucket (`snapshot_db::checkout_dir`), next to
// `snapshot.db`, never in the legacy `projects/<id>/` layout. `loct cache
// clean --project` removes the checkout bucket as a whole, so the macro cache
// is governed by the same lifecycle as the store it belongs to. A GC lease
// held for the expander's lifetime (against a clean racing an expansion) is
// deliberately not taken here yet: `handle_clean_project` already serializes
// on the Snapshot::save/load exclusive lock, and the expander repopulates an
// evicted cache on the next run.
fn proc_macro_cache_dir(root: &Path) -> PathBuf {
    crate::snapshot_db::checkout_dir(root).join("proc_macro_cache")
}

fn workspace(manifest: &Path) -> io::Result<PathBuf> {
    let dir = manifest
        .parent()
        .ok_or_else(|| io::Error::other("manifest has no parent directory"))?;
    Ok(dir
        .ancestors()
        .find(|ancestor| {
            fs::read_to_string(ancestor.join("Cargo.toml"))
                .ok()
                .and_then(|s| s.parse::<toml::Table>().ok())
                .is_some_and(|table| table.contains_key("workspace"))
        })
        .unwrap_or(dir)
        .to_owned())
}

fn inputs(root: &Path) -> impl Iterator<Item = Result<walkdir::DirEntry, walkdir::Error>> {
    walkdir::WalkDir::new(root)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|e| {
            !matches!(
                e.file_name().to_str(),
                Some("target" | ".git" | ".loctree" | "node_modules")
            )
        })
}

fn check_deadline(deadline: Instant) -> io::Result<()> {
    if Instant::now() >= deadline {
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "per-crate deadline exceeded",
        ))
    } else {
        Ok(())
    }
}

// Follow Cargo's local dependency closure separately from workspace members.
// A changed build dependency can alter expansion even when the scanned crate
// has no changed .rs files. Registry and git dependencies are pinned by lock.
fn local_inputs(
    root: &Path,
    manifest: &Path,
    deadline: Instant,
) -> io::Result<std::collections::BTreeSet<PathBuf>> {
    let parse = |path: &Path| -> io::Result<toml::Value> {
        crate::config::parse_toml(&fs::read_to_string(path)?)
            .map_err(|err| io::Error::other(format!("{}: {err}", path.display())))
    };
    let workspace_manifest = root.join("Cargo.toml");
    let workspace = parse(&workspace_manifest)?;
    let inherited = workspace
        .get("workspace")
        .and_then(|w| w.get("dependencies"));
    let mut manifests = std::collections::BTreeSet::new();
    let mut pending = vec![manifest.to_owned()];
    let mut paths = std::collections::BTreeSet::from([workspace_manifest]);
    while let Some(manifest) = pending.pop() {
        check_deadline(deadline)?;
        let manifest = manifest.canonicalize()?;
        if !manifest.starts_with(root) {
            return Err(io::Error::other(
                "dependency manifest exceeds fingerprinted workspace",
            ));
        }
        if !manifests.insert(manifest.clone()) {
            continue;
        }
        let dir = manifest
            .parent()
            .ok_or_else(|| io::Error::other("dependency manifest has no parent"))?;
        let package = parse(&manifest)?;
        for table in crate::analyzer::cargo_manifest::dependency_tables(&package) {
            for (name, spec) in table {
                let (base, spec) =
                    if spec.get("workspace").and_then(toml::Value::as_bool) == Some(true) {
                        let spec = inherited
                            .and_then(|table| table.get(name))
                            .ok_or_else(|| io::Error::other("missing inherited dependency"))?;
                        (root, spec)
                    } else {
                        (dir, spec)
                    };
                if let Some(path) = spec.get("path").and_then(toml::Value::as_str) {
                    pending.push(base.join(path).join("Cargo.toml"));
                }
            }
        }
        if let Some(build) = package
            .get("package")
            .and_then(|p| p.get("build"))
            .and_then(toml::Value::as_str)
        {
            paths.insert(dir.join(build));
        }
        paths.insert(manifest);
    }
    Ok(paths)
}

fn cache_key(
    root: &Path,
    manifest: &Path,
    compiler: &str,
    engine: &str,
    deadline: Instant,
) -> io::Result<String> {
    let mut hash = Sha256::new();
    let mut field = |bytes: &[u8]| {
        hash.update((bytes.len() as u64).to_le_bytes());
        hash.update(bytes);
    };
    field(b"loct-expansion-v1:default-features");
    field(engine.as_bytes());
    field(compiler.as_bytes());
    for name in [
        "CARGO_BUILD_TARGET",
        "RUSTFLAGS",
        "CARGO_ENCODED_RUSTFLAGS",
        "RUSTUP_TOOLCHAIN",
        "RUSTC_WRAPPER",
    ] {
        field(name.as_bytes());
        field(
            std::env::var_os(name)
                .as_deref()
                .unwrap_or_default()
                .as_encoded_bytes(),
        );
    }
    field(
        manifest
            .strip_prefix(root)
            .unwrap_or(manifest)
            .as_os_str()
            .as_encoded_bytes(),
    );
    let mut paths = local_inputs(root, manifest, deadline)?;
    for entry in inputs(root) {
        check_deadline(deadline)?;
        let entry = entry?;
        let path = entry.path();
        if entry.file_type().is_symlink() && path.is_dir() {
            return Err(io::Error::other(
                "cannot fingerprint symlinked source directory",
            ));
        }
        if path.is_file()
            && (path.extension().is_some_and(|ext| ext == "rs")
                || matches!(
                    entry.file_name().to_str(),
                    Some("Cargo.lock" | "Cargo.toml" | "config.toml" | "rust-toolchain.toml")
                ))
        {
            paths.insert(path.to_owned());
        }
    }
    for path in paths {
        check_deadline(deadline)?;
        let canon = path.canonicalize()?;
        if !canon.starts_with(root) {
            return Err(io::Error::other("source input escapes workspace"));
        }
        field(
            path.strip_prefix(root)
                .map_err(io::Error::other)?
                .as_os_str()
                .as_encoded_bytes(),
        );
        // Hash a source input already confirmed inside the workspace root above.
        // nosemgrep: rust.actix.path-traversal.tainted-path.tainted-path
        field(&Sha256::digest(fs::read(canon)?));
    }
    Ok(sha256_hex(hash.finalize()))
}

// Resolve each existing ancestor before creating anything. A relative cache
// override or a symlink must never redirect staging into the source tree.
fn external_cache(path: &Path, root: &Path) -> io::Result<PathBuf> {
    if !path.is_absolute() || path.components().any(|c| c == Component::ParentDir) {
        return Err(io::Error::other(
            "expansion needs an absolute external cache",
        ));
    }
    let ancestor = path
        .ancestors()
        .find(|p| p.exists())
        .ok_or_else(|| io::Error::other("cache has no ancestor"))?;
    let cache = ancestor
        .canonicalize()?
        .join(path.strip_prefix(ancestor).map_err(io::Error::other)?);
    if cache.starts_with(root) || root.starts_with(&cache) {
        return Err(io::Error::other("expansion cache overlaps checkout"));
    }
    fs::create_dir_all(&cache)?;
    Ok(cache)
}

// Cargo takes writable locks in CARGO_HOME even for an offline invocation.
// Keep those locks in staging and reuse the operator's installed registry
// and git sources through read-only sandbox mounts.
#[cfg(unix)]
fn staged_cargo_home(cache: &Path) -> io::Result<tempfile::TempDir> {
    let home = tempfile::tempdir_in(cache)?;
    let installed = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|dir| dir.join(".cargo")));
    if let Some(installed) = installed {
        for entry in ["registry", "git", "config", "config.toml"] {
            if let Ok(source) = installed.join(entry).canonicalize() {
                std::os::unix::fs::symlink(source, home.path().join(entry))?;
            }
        }
    }
    Ok(home)
}

#[cfg(unix)]
fn run(
    program: &str,
    args: &[&std::ffi::OsStr],
    cwd: &Path,
    cache: &Path,
    deadline: Instant,
) -> Result<String, ExpansionOutcome> {
    use std::os::unix::process::CommandExt;
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut cmd = Command::new("/usr/bin/sandbox-exec");
        cmd.arg("-D").arg(format!("CACHE={}", cache.display())).args(["-p",
            "(version 1)(allow default)(deny network*)(deny file-write*)(allow file-write* (subpath (param \"CACHE\")) (literal \"/dev/null\"))"]);
        cmd
    };
    #[cfg(not(target_os = "macos"))]
    let mut cmd = {
        let mut cmd = Command::new("bwrap");
        cmd.args([
            "--die-with-parent",
            "--unshare-pid",
            "--unshare-net",
            "--ro-bind",
            "/",
            "/",
            "--bind",
        ])
        .arg(cache)
        .arg(cache)
        .args(["--dev", "/dev", "--proc", "/proc", "--"]);
        cmd
    };
    if Instant::now() >= deadline {
        return Err(outcome(
            ExpansionStatus::TimedOut,
            "per-crate deadline exceeded",
        ));
    }
    let _cargo_home = if program == "cargo" {
        let home = staged_cargo_home(cache)?;
        cmd.env("CARGO_HOME", home.path());
        Some(home)
    } else {
        None
    };
    let output = tempfile::tempfile_in(cache)?;
    let stderr_file = tempfile::tempfile_in(cache)?;
    let mut child = cmd
        .arg(program)
        .args(args)
        .current_dir(cwd)
        .env("TMPDIR", cache)
        .env("RUSTUP_AUTO_INSTALL", "0")
        .env_remove("RUSTC_BOOTSTRAP")
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(output.try_clone()?)
        .stderr(stderr_file.try_clone()?)
        .spawn()
        .map_err(|e| outcome(ExpansionStatus::Unavailable, e))?;
    loop {
        if let Some(status) = child.try_wait()? {
            if !status.success() {
                let tail = stderr_tail(stderr_file, 4);
                let reason = if tail.is_empty() {
                    format!("{program} exited with {status}")
                } else {
                    format!("{program} exited with {status}: {tail}")
                };
                return Err(outcome(ExpansionStatus::Failed, reason));
            }
            break;
        }
        if Instant::now() >= deadline {
            // The child leads its own process group (`process_group(0)`
            // above): kill the whole group so cargo, rustc and every build
            // script or proc-macro host they started go down together.
            if let Ok(pid) = i32::try_from(child.id()) {
                let _ = nix::sys::signal::kill(
                    nix::unistd::Pid::from_raw(-pid),
                    nix::sys::signal::Signal::SIGKILL,
                );
            }
            let _ = child.kill();
            let _ = child.wait();
            return Err(outcome(
                ExpansionStatus::TimedOut,
                "per-crate deadline exceeded",
            ));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    use std::io::Seek;
    let mut output = output;
    let bytes = output.metadata()?.len();
    if bytes > MAX_EXPANDED_BYTES {
        return Err(outcome(
            ExpansionStatus::Failed,
            format!("{program} produced {bytes} bytes; limit is {MAX_EXPANDED_BYTES}"),
        ));
    }
    output.rewind()?;
    let mut text = String::new();
    output.read_to_string(&mut text)?;
    Ok(text)
}

/// Last non-empty lines of a child's captured stderr, for an outcome reason.
#[cfg(unix)]
fn stderr_tail(mut stderr: fs::File, lines: usize) -> String {
    use std::io::Seek;
    if stderr.rewind().is_err() {
        return String::new();
    }
    let mut bytes = Vec::new();
    let _ = (&stderr).take(MAX_EXPANDED_BYTES).read_to_end(&mut bytes);
    let text = String::from_utf8_lossy(&bytes);
    let tail: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    let start = tail.len().saturating_sub(lines);
    tail[start..].join(" | ")
}

#[cfg(not(unix))]
fn run(
    _: &str,
    _: &[&std::ffi::OsStr],
    _: &Path,
    _: &Path,
    _: Instant,
) -> Result<String, ExpansionOutcome> {
    Err(outcome(
        ExpansionStatus::Unavailable,
        "read-only compilation sandbox unavailable",
    ))
}

/// Target selector for the crate: its lib, else its first bin, else cargo's
/// default. Without one, a crate with several bins makes cargo refuse the
/// expansion outright.
fn target_selector(manifest: &Path) -> Vec<String> {
    let Ok(parsed) = crate::analyzer::cargo_manifest::parse_crate_manifest(manifest) else {
        return Vec::new();
    };
    if parsed
        .targets
        .iter()
        .any(|target| target.kind == crate::types::TargetKind::Lib)
    {
        return vec!["--lib".to_string()];
    }
    parsed
        .targets
        .iter()
        .find(|target| target.kind == crate::types::TargetKind::Bin)
        .map(|target| vec!["--bin".to_string(), target.name.clone()])
        .unwrap_or_default()
}

/// Does this crate's manifest pull in a proc-macro family the harvest
/// understands? Any dependency table counts, under its `package` rename
/// when present.
fn crate_is_expansion_worthy(manifest: &Path) -> bool {
    let Ok(raw) = fs::read_to_string(manifest) else {
        return false;
    };
    let Ok(value) = crate::config::parse_toml::<toml::Value>(&raw) else {
        return false;
    };
    crate::analyzer::cargo_manifest::dependency_tables(&value).any(|table| {
        table.iter().any(|(key, entry)| {
            let package = entry
                .as_table()
                .and_then(|spec| spec.get("package"))
                .and_then(toml::Value::as_str)
                .unwrap_or(key);
            EXPANSION_WORTHY_DEPENDENCIES.contains(&package)
        })
    })
}

fn expand(
    manifest: &Path,
    cache_dir: &Path,
    timeout: Duration,
) -> Result<(String, bool), ExpansionOutcome> {
    if !expansion_requested() {
        return Err(outcome(
            ExpansionStatus::NotRequested,
            "standalone CLI with LOCT_EXPAND_MACROS=1 required",
        ));
    }
    let deadline = Instant::now()
        .checked_add(timeout)
        .ok_or_else(|| outcome(ExpansionStatus::Failed, "timeout outside supported range"))?;
    let manifest = manifest.canonicalize()?;
    let root = workspace(&manifest)?;
    let cache = external_cache(cache_dir, &root)?;
    let local = manifest
        .parent()
        .ok_or_else(|| outcome(ExpansionStatus::Failed, "manifest has no parent"))?;
    let tool = std::env::var_os("PATH").is_some_and(|path| {
        std::env::split_paths(&path).any(|dir| dir.join("cargo-expand").is_file())
    });
    let engine = if tool { "expand" } else { "nightly-rustc" };
    let version_args: Vec<&std::ffi::OsStr> = if tool {
        vec!["-V".as_ref()]
    } else {
        vec!["+nightly".as_ref(), "-V".as_ref()]
    };
    let version = run("rustc", &version_args, local, &cache, deadline).map_err(|mut failure| {
        if failure.status == ExpansionStatus::Failed {
            failure.status = ExpansionStatus::Unavailable;
        }
        failure
    })?;
    let key = cache_key(&root, &manifest, &version, engine, deadline)?;
    let source_path = cache.join(format!("{key}.expanded.rs"));
    let receipt_path = cache.join(format!("{key}.json"));
    if let Ok(receipt) = fs::read(&receipt_path)
        && let Ok(json) = serde_json::from_slice::<serde_json::Value>(&receipt)
        && let Ok(source) = fs::read_to_string(&source_path)
        && json["bytes"].as_u64() == Some(source.len() as u64)
        && json["sha256"].as_str() == Some(sha256_hex(Sha256::digest(source.as_bytes())).as_str())
    {
        return Ok((source, true));
    }
    // Cargo needs to create Cargo.lock when none exists. Compile an isolated
    // copy in that case, preserving relative workspace member and build paths.
    let original_manifest = manifest
        .strip_prefix(&root)
        .map_err(io::Error::other)?
        .to_owned();
    let shadow;
    let (manifest, local) = if root.join("Cargo.lock").exists() {
        (manifest.clone(), local.to_owned())
    } else {
        shadow = tempfile::tempdir_in(&cache)?;
        for entry in inputs(&root) {
            check_deadline(deadline)?;
            let entry = entry.map_err(io::Error::other)?;
            let rel = entry.path().strip_prefix(&root).map_err(io::Error::other)?;
            let dest = shadow.path().join(rel);
            if entry.file_type().is_symlink() {
                return Err(outcome(
                    ExpansionStatus::Unavailable,
                    "cannot stage symlink in lockless workspace",
                ));
            } else if entry.file_type().is_dir() {
                fs::create_dir_all(dest)?;
            } else if entry.file_type().is_file() {
                fs::copy(entry.path(), dest)?;
            }
        }
        let staged = shadow
            .path()
            .join(manifest.strip_prefix(&root).map_err(io::Error::other)?);
        let local = staged
            .parent()
            .ok_or_else(|| io::Error::other("staged manifest has no parent"))?
            .to_owned();
        (staged, local)
    };
    let target = cache.join("target");
    let mut args: Vec<&std::ffi::OsStr> = if tool {
        vec!["expand".as_ref()]
    } else {
        ["+nightly", "rustc", "--profile", "check"]
            .into_iter()
            .map(AsRef::as_ref)
            .collect()
    };
    args.extend([
        "--offline".as_ref(),
        "--target-dir".as_ref(),
        target.as_os_str(),
        "--manifest-path".as_ref(),
        manifest.as_os_str(),
    ]);
    if root.join("Cargo.lock").exists() {
        args.push("--locked".as_ref());
    }
    let selector = target_selector(&manifest);
    for part in &selector {
        args.push(part.as_ref());
    }
    if !tool {
        args.extend(["--", "-Zunpretty=expanded"].map(std::ffi::OsStr::new));
    }
    let source = run("cargo", &args, &local, &cache, deadline)?;
    if source.trim().is_empty() {
        return Err(outcome(ExpansionStatus::Failed, "empty compiler output"));
    }
    if key
        != cache_key(
            &root,
            &root.join(original_manifest),
            &version,
            engine,
            deadline,
        )?
    {
        return Err(outcome(
            ExpansionStatus::Failed,
            "source changed during compilation",
        ));
    }
    let receipt = serde_json::json!({"bytes": source.len(), "sha256": sha256_hex(Sha256::digest(source.as_bytes()))});
    let receipt_text = receipt.to_string();
    for (path, data) in [
        (source_path, source.as_bytes()),
        (receipt_path, receipt_text.as_bytes()),
    ] {
        let mut temp = tempfile::NamedTempFile::new_in(&cache)?;
        temp.write_all(data)?;
        temp.persist(path).map_err(|e| e.error)?;
    }
    Ok((source, false))
}

fn expand_with_receipt(
    manifest: &Path,
    cache_dir: &Path,
    timeout: Duration,
) -> (Option<String>, ExpansionOutcome) {
    let (source, receipt) = match expand(manifest, cache_dir, timeout) {
        Ok((source, hit)) => (
            Some(source),
            ExpansionOutcome {
                status: ExpansionStatus::Expanded,
                reason: None,
                crates_expanded: usize::from(!hit),
                cache_hits: usize::from(hit),
            },
        ),
        Err(failure) => (None, failure),
    };
    eprintln!("loct: macro expansion {} {receipt:?}", manifest.display());
    (source, receipt)
}

pub fn expand_crate(
    manifest: &Path,
    cache_dir: &Path,
    timeout: Duration,
) -> Result<String, ExpansionOutcome> {
    let (source, receipt) = expand_with_receipt(manifest, cache_dir, timeout);
    source.ok_or(receipt)
}

// Join only unambiguous original symbol sites. Compiler line numbers describe
// synthesized source and must never leak into a file's source coordinates.
pub fn enrich_analyses(root: &Path, files: &mut [FileAnalysis]) -> Vec<ExpansionOutcome> {
    if !expansion_requested() {
        return Vec::new();
    }
    let Ok(root) = root.canonicalize() else {
        return vec![outcome(
            ExpansionStatus::Unavailable,
            "workspace root unavailable",
        )];
    };
    let cache = match external_cache(&proc_macro_cache_dir(&root), &root) {
        Ok(cache) => cache,
        Err(error) => {
            eprintln!("loct: macro expansion unavailable: {error}");
            return vec![outcome(ExpansionStatus::Unavailable, error)];
        }
    };
    let mut crates = BTreeMap::<PathBuf, Vec<usize>>::new();
    for (index, file) in files
        .iter()
        .enumerate()
        .filter(|(_, f)| f.path.ends_with(".rs"))
    {
        let Ok(path) = root.join(&file.path).canonicalize() else {
            continue;
        };
        if !path.starts_with(&root) {
            continue;
        }
        if let Some(manifest) =
            crate::analyzer::cargo_manifest::find_nearest_crate_manifest(&path, &root)
            && manifest.starts_with(&root)
        {
            crates.entry(manifest).or_default().push(index);
        }
    }
    // Without this filter every crate in the scan pays a full workspace
    // fingerprint (O(crate x workspace)) for an expansion the harvest
    // cannot use.
    crates.retain(|manifest, _| crate_is_expansion_worthy(manifest));
    let mut receipts = Vec::new();
    for (manifest, indices) in crates {
        let workspace_in_root = workspace(&manifest)
            .map(|workspace| workspace.starts_with(&root))
            .unwrap_or(false);
        if !workspace_in_root {
            let failure = outcome(
                ExpansionStatus::Unavailable,
                "Cargo workspace exceeds scan root",
            );
            eprintln!("loct: macro expansion {} {failure:?}", manifest.display());
            receipts.push(failure);
            continue;
        }
        let (source, receipt) = expand_with_receipt(&manifest, &cache, Duration::from_secs(120));
        receipts.push(receipt);
        if let Some(text) = source {
            harvest(files, &indices, &text);
        }
    }
    receipts
}

fn harvest(files: &mut [FileAnalysis], indices: &[usize], source: &str) {
    let mut sites = BTreeMap::<String, Vec<(usize, usize)>>::new();
    for &i in indices {
        let f = &files[i];
        for (name, line) in f
            .exports
            .iter()
            .map(|s| (&s.name, s.line))
            .chain(f.local_symbols.iter().map(|s| (&s.name, s.line)))
            .chain(f.command_handlers.iter().map(|s| (&s.name, Some(s.line))))
        {
            if let Some(line) = line {
                let v = sites.entry(name.clone()).or_default();
                if !v.contains(&(i, line)) {
                    v.push((i, line));
                }
            }
        }
    }
    let site = |name: &str| match sites.get(name)?.as_slice() {
        [s] => Some(*s),
        _ => None,
    };
    let code = crate::semantic::rust::strip_comments(&super::strip_string_spans(source));
    let Ok(wrappers) = regex::Regex::new(r"macro_rules!\s+__cmd__(\w+)") else {
        return;
    };
    for captures in wrappers.captures_iter(&code) {
        let name = &captures[1];
        if let Some((i, line)) = site(name)
            && !files[i].command_handlers.iter().any(|c| c.name == name)
        {
            files[i].command_handlers.push(CommandRef {
                name: name.into(),
                line,
                exposed_name: Some(name.into()),
                generic_type: None,
                payload: None,
                plugin_name: None,
                unconfirmed_import: false,
            });
        }
    }
    let Ok(ffi) = regex::Regex::new(r"\bfn\s+(uniffi_\w+_fn_func_(\w+))\s*\(") else {
        return;
    };
    for caps in ffi.captures_iter(&code) {
        if let Some((i, _)) = site(&caps[2])
            && !files[i].exports.iter().any(|e| e.name == caps[1])
        {
            files[i].exports.push(crate::types::ExportSymbol::new(
                caps[1].to_owned(),
                "extern",
                "generated",
                None,
            ));
        }
    }
    let mut parser = tree_sitter::Parser::new();
    if parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())
        .is_ok()
        && let Some(tree) = parser.parse(source, None)
    {
        let mut pending = vec![tree.root_node()];
        while let Some(node) = pending.pop() {
            if node.kind() == "match_expression"
                && node
                    .child_by_field_name("value")
                    .is_some_and(|v| &source[v.byte_range()] == "__tauri_cmd__")
                && let Some(body) = node.child_by_field_name("body")
            {
                let mut cursor = body.walk();
                for arm in body.named_children(&mut cursor) {
                    let Some(pattern) = arm.child_by_field_name("pattern") else {
                        continue;
                    };
                    let Ok(exposed) = serde_json::from_str::<String>(&source[pattern.byte_range()])
                    else {
                        continue;
                    };
                    for &i in indices {
                        let registered = files[i]
                            .command_handlers
                            .iter()
                            .filter(|c| c.exposed_name.as_deref().unwrap_or(&c.name) == exposed)
                            .map(|c| c.name.clone())
                            .collect::<Vec<_>>();
                        for name in registered {
                            if !files[i].tauri_registered_handlers.contains(&name) {
                                files[i].tauri_registered_handlers.push(name);
                            }
                        }
                    }
                }
            }
            let mut cursor = node.walk();
            pending.extend(node.named_children(&mut cursor));
        }
    }
    for method in super::collect_impl_methods(&code) {
        if let Some((i, _)) = site(&method.qualifier)
            && !files[i].impl_methods.iter().any(|m| {
                m.name == method.name
                    && m.qualifier == method.qualifier
                    && m.trait_qualifier == method.trait_qualifier
            })
        {
            files[i].impl_methods.push(crate::types::ImplMethod {
                line: None,
                is_definition: false,
                ..method
            });
        }
    }
    for mut route in crate::semantic::rust::rust_routes::detect_axum_routes(source) {
        if let Some((i, line)) = route.name.as_deref().and_then(site)
            && !files[i]
                .routes
                .iter()
                .any(|r| r.name == route.name && r.path == route.path && r.method == route.method)
        {
            route.line = line;
            files[i].routes.push(route);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cached_content_depends_on_source_and_manifest_identity() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        let root = dir.as_path();
        let manifest = root.join("Cargo.toml");
        fs::write(&manifest, "[package]\nname='one'").unwrap();
        fs::write(root.join("build.rs"), "fn main() {}").unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let first = cache_key(root, &manifest, "rustc-a", "expand", deadline).unwrap();
        fs::write(root.join("build.rs"), "fn main(){ }").unwrap();
        assert_ne!(
            first,
            cache_key(root, &manifest, "rustc-a", "expand", deadline).unwrap()
        );
    }

    #[test]
    fn compiler_evidence_keeps_original_command_coordinates() {
        let mut f = FileAnalysis::new("src/lib.rs".into());
        f.exports.push(crate::types::ExportSymbol::new(
            "read".into(),
            "function",
            "named",
            Some(29),
        ));
        let mut files = [f];
        let source = r#"macro_rules! __cmd__read { () => {} }
            fn uniffi_demo_fn_func_read() {}
            fn dispatch() { match __tauri_cmd__ { "read" => (), _ => () } }"#;
        harvest(&mut files, &[0], source);
        harvest(&mut files, &[0], source);
        assert_eq!(files[0].command_handlers.len(), 1);
        assert_eq!(files[0].command_handlers[0].line, 29);
        assert_eq!(files[0].tauri_registered_handlers, ["read"]);
        assert!(
            files[0]
                .exports
                .iter()
                .any(|e| e.name == "uniffi_demo_fn_func_read" && e.line.is_none())
        );
    }

    #[test]
    fn cli_macro_expansion_is_scoped_to_the_calling_thread() {
        assert!(!expansion_requested());
        with_cli_macro_expansion(true, || {
            assert!(expansion_requested());
            assert!(!std::thread::spawn(expansion_requested).join().unwrap());
            assert!(!with_cli_macro_expansion(false, expansion_requested));
            assert!(expansion_requested());
        });
        assert!(!expansion_requested());
    }

    #[test]
    fn macro_cache_lands_in_the_checkout_bucket_not_the_legacy_project_dir() {
        let (_cache, _guard) = crate::snapshot::test_env::isolated_cache();
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let dir = proc_macro_cache_dir(&root);
        assert_eq!(
            dir,
            crate::snapshot_db::checkout_dir(&root).join("proc_macro_cache"),
            "macro cache must live inside the canonical per-checkout bucket"
        );
        assert!(
            !dir.starts_with(crate::snapshot::project_cache_dir(&root)),
            "macro cache must not land in the legacy projects/<id>/ layout: {}",
            dir.display()
        );
    }

    #[test]
    fn source_cache_is_rejected_before_creation() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let inside = root.join("new/cache");
        assert!(external_cache(&inside, &root).is_err());
        assert!(!inside.exists());
    }
}
