//! Two `loct scan` runs of one tree, each with a fresh cache, must write
//! byte-identical `snapshot.json` once wall-clock fields are removed.
//!
//! Wall-clock fields named from `SnapshotMetadata` in `loctree-rs/src/snapshot.rs`:
//! `generated_at` (ISO 8601, set in `Snapshot::new`) and `scan_duration_ms`
//! (set in `finalize_metadata`). `FileAnalysis::mtime` is the file's own
//! timestamp and stays in the comparison.
//!
//! 𝚅𝚒𝚋𝚎𝚌𝚛𝚊𝚏𝚝𝚎𝚍. with AI Agents by Vetcoders (c)2024-2026 LibraxisAI

use assert_cmd::Command;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

const RUNS: usize = 5;
const RUST_FILES: usize = 16;
const TS_FILES: usize = 12;
const SHELL_FILES: usize = 8;

/// Keys whose values are wall-clock readings, not graph facts.
const WALL_CLOCK_KEYS: &[&str] = &["generated_at", "scan_duration_ms"];

#[test]
fn fresh_scans_write_byte_identical_snapshots() {
    let fixture = TempDir::new().expect("fixture dir");
    let project = fixture.path().canonicalize().expect("absolute fixture");
    write_fixture(&project);

    let mut previous: Option<String> = None;
    for run in 0..RUNS {
        let (cache_a_dir, cache_a) = fresh_cache();
        let (cache_b_dir, cache_b) = fresh_cache();
        let raw_a = scan_snapshot(&project, &cache_a);
        let raw_b = scan_snapshot(&project, &cache_b);
        // Keep the cache dirs alive until both snapshots are read.
        drop(cache_a_dir);
        drop(cache_b_dir);

        if run == 0 {
            assert_fixture_shape(&raw_a);
        }

        let left = drop_wall_clock(&raw_a);
        let right = drop_wall_clock(&raw_b);
        assert_same_snapshot(&left, &right, run);

        if let Some(earlier) = previous.as_ref() {
            assert_same_snapshot(earlier, &left, run);
        }
        previous = Some(left);
    }
}

fn write_fixture(root: &Path) {
    let src = root.join("src");
    let web = root.join("web");
    let scripts = root.join("scripts");
    fs::create_dir_all(&src).unwrap();
    fs::create_dir_all(&web).unwrap();
    fs::create_dir_all(&scripts).unwrap();

    let mut lib = String::new();
    for i in 0..RUST_FILES {
        lib.push_str(&format!("mod m{i:02};\n"));
        let next = i + 1;
        let body = if next < RUST_FILES {
            format!(
                "pub fn f{i:02}() -> i32 {{ {i} }}\n\
                 use crate::m{next:02}::f{next:02};\n\
                 pub fn call{i:02}() -> i32 {{ f{next:02}() }}\n"
            )
        } else {
            format!("pub fn f{i:02}() -> i32 {{ {i} }}\n")
        };
        fs::write(src.join(format!("m{i:02}.rs")), body).unwrap();
    }
    fs::write(src.join("lib.rs"), lib).unwrap();

    for i in 0..TS_FILES {
        let next = i + 1;
        let body = if next < TS_FILES {
            format!(
                "import {{ v{next:02} }} from \"./a{next:02}\";\n\
                 export function v{i:02}(): number {{ return v{next:02}() + {i}; }}\n"
            )
        } else {
            format!("export function v{i:02}(): number {{ return {i}; }}\n")
        };
        fs::write(web.join(format!("a{i:02}.ts")), body).unwrap();
    }

    for i in 0..SHELL_FILES {
        let next = i + 1;
        let mut body = format!("#!/bin/sh\nhelper_{i:02}() {{ :; }}\n");
        if next < SHELL_FILES {
            body.push_str(&format!("source ./s{next:02}.sh\n"));
            body.push_str(&format!(". ./s{next:02}.sh\n"));
        }
        fs::write(scripts.join(format!("s{i:02}.sh")), body).unwrap();
    }
}

fn fresh_cache() -> (TempDir, PathBuf) {
    let dir = TempDir::new().expect("cache dir");
    let path = dir.path().canonicalize().expect("absolute cache");
    let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("repo root")
        .to_path_buf();
    assert!(
        path.is_absolute(),
        "LOCT_CACHE_DIR must be absolute, got {}",
        path.display()
    );
    assert!(
        !path.starts_with(&repo),
        "LOCT_CACHE_DIR must sit outside the repo: {} is under {}",
        path.display(),
        repo.display()
    );
    (dir, path)
}

fn scan_snapshot(project: &Path, cache: &Path) -> String {
    let output = loct(project, cache).output().expect("spawn loct scan");
    assert!(
        output.status.success(),
        "loct scan failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let path = find_snapshot(cache);
    fs::read_to_string(&path).unwrap_or_else(|err| {
        panic!("read {}: {err}", path.display());
    })
}

fn loct(project: &Path, cache: &Path) -> Command {
    let mut cmd = Command::cargo_bin("loct").expect("loct binary");
    cmd.current_dir(project)
        .env("LOCT_CACHE_DIR", cache)
        .env("LOCT_OPEN_BROWSER", "0")
        .env("LOCT_ALLOW_NON_GIT_ROOT", "1")
        .env_remove("RUST_HASH_SEED")
        .args(["scan", "--full-scan"]);
    cmd
}

fn find_snapshot(cache: &Path) -> PathBuf {
    let mut found = Vec::new();
    walk_snapshot(cache, &mut found);
    let objects: Vec<_> = found
        .iter()
        .filter(|path| path.starts_with(cache.join("objects")))
        .collect();
    assert_eq!(
        objects.len(),
        1,
        "expected one immutable snapshot payload under {}, found {found:?}",
        cache.display()
    );
    let payload = objects[0];
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let identity = fs::metadata(payload).expect("payload");
        for path in &found {
            let alias = fs::metadata(path).expect("snapshot alias");
            assert_eq!(
                (alias.dev(), alias.ino()),
                (identity.dev(), identity.ino()),
                "alias must not copy the payload"
            );
        }
    }
    payload.clone()
}

fn walk_snapshot(dir: &Path, found: &mut Vec<PathBuf>) {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            walk_snapshot(&path, found);
        } else if path.file_name().is_some_and(|name| name == "snapshot.json") {
            found.push(path);
        }
    }
}

fn assert_fixture_shape(raw: &str) {
    let value: Value = serde_json::from_str(raw).expect("snapshot json");
    let languages = value
        .pointer("/metadata/languages")
        .and_then(Value::as_array)
        .expect("metadata.languages array");
    let names: Vec<&str> = languages.iter().filter_map(Value::as_str).collect();
    // Wire labels from Language serde, not the enum names: rs / ts / shell.
    for required in ["rs", "ts", "shell"] {
        assert!(
            names.contains(&required),
            "metadata.languages missing {required}; saw {names:?}"
        );
    }
    let edges = value
        .pointer("/edges")
        .and_then(Value::as_array)
        .expect("edges array");
    assert!(
        edges.len() >= 20,
        "fixture produced only {} edges; need many edges so HashMap order can show",
        edges.len()
    );
    let reachability = value
        .pointer("/semantic_facts/reachability")
        .expect("semantic_facts.reachability");
    let reached = reachability
        .pointer("/reached_symbols")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let reasons = reachability
        .pointer("/reasons")
        .and_then(Value::as_object)
        .map(serde_json::Map::len)
        .unwrap_or(0);
    assert!(
        reached + reasons >= 2,
        "semantic_facts.reachability is too small to expose order: {reachability}"
    );
}

fn assert_same_snapshot(left: &str, right: &str, run: usize) {
    if left == right {
        return;
    }
    let offset = left
        .chars()
        .zip(right.chars())
        .position(|(a, b)| a != b)
        .unwrap_or_else(|| left.chars().count().min(right.chars().count()));
    panic!(
        "snapshot.json diverged after dropping {} (run {run}) at char {offset}\n\
         languages same: {}\n\
         edges same: {}\n\
         reachability same: {}\n\
         --- left ---\n{}\n\
         --- right ---\n{}",
        WALL_CLOCK_KEYS.join(", "),
        slice_same(left, right, "languages"),
        slice_same(left, right, "edges"),
        slice_same(left, right, "reachability"),
        window(left, offset),
        window(right, offset),
    );
}

fn slice_same(left: &str, right: &str, key: &str) -> bool {
    raw_value(left, key) == raw_value(right, key)
}

fn raw_value<'a>(raw: &'a str, key: &str) -> Option<&'a str> {
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            let key_end = skip_string(bytes, i);
            let mut j = key_end + 1;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < bytes.len()
                && bytes[j] == b':'
                && previous_is_key_position(bytes, i)
                && &raw[i + 1..key_end] == key
            {
                let value_start = skip_ws(bytes, j + 1);
                let value_end = skip_value(bytes, value_start);
                return Some(&raw[value_start..value_end]);
            }
            i = key_end + 1;
            continue;
        }
        i += 1;
    }
    None
}

fn window(text: &str, offset: usize) -> String {
    let mut start = offset.saturating_sub(80);
    let mut end = (offset + 80).min(text.chars().count());
    let chars: Vec<char> = text.chars().collect();
    while start > 0 && !chars[start].is_whitespace() {
        start -= 1;
    }
    while end < chars.len() && !chars[end - 1].is_whitespace() {
        end += 1;
    }
    chars[start..end].iter().collect()
}

/// Replace wall-clock scalars in place. Every other byte, including array
/// and object order, is preserved.
fn drop_wall_clock(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            let key_end = skip_string(bytes, i);
            let mut j = key_end + 1;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < bytes.len()
                && bytes[j] == b':'
                && previous_is_key_position(bytes, i)
                && WALL_CLOCK_KEYS.contains(&&raw[i + 1..key_end])
            {
                out.push_str(&raw[i..=j]);
                let value_end = skip_value(bytes, j + 1);
                out.push_str(canonical_wall_clock(&raw[i + 1..key_end]));
                i = value_end;
                continue;
            }
            out.push_str(&raw[i..=key_end]);
            i = key_end + 1;
            continue;
        }
        let ch = raw[i..].chars().next().expect("utf-8 boundary");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn canonical_wall_clock(key: &str) -> &'static str {
    match key {
        "generated_at" => "\"\"",
        "scan_duration_ms" => "0",
        _ => "null",
    }
}

fn previous_is_key_position(bytes: &[u8], quote_at: usize) -> bool {
    let mut i = quote_at;
    while i > 0 {
        i -= 1;
        if bytes[i].is_ascii_whitespace() {
            continue;
        }
        return bytes[i] == b'{' || bytes[i] == b',';
    }
    false
}

fn skip_ws(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

fn skip_string(bytes: &[u8], start: usize) -> usize {
    let mut i = start + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'"' => return i,
            _ => i += 1,
        }
    }
    bytes.len().saturating_sub(1)
}

fn skip_value(bytes: &[u8], start: usize) -> usize {
    let i = skip_ws(bytes, start);
    if i >= bytes.len() {
        return i;
    }
    match bytes[i] {
        b'"' => skip_string(bytes, i) + 1,
        b'{' | b'[' => skip_container(bytes, i),
        b't' => i + 4,
        b'f' => i + 5,
        b'n' => i + 4,
        _ => {
            let mut end = i;
            while end < bytes.len()
                && matches!(bytes[end], b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E')
            {
                end += 1;
            }
            end
        }
    }
}

fn skip_container(bytes: &[u8], start: usize) -> usize {
    let open = bytes[start];
    let close = if open == b'{' { b'}' } else { b']' };
    let mut depth = 0;
    let mut i = start;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => i = skip_string(bytes, i) + 1,
            c if c == open => {
                depth += 1;
                i += 1;
            }
            c if c == close => {
                depth -= 1;
                i += 1;
                if depth == 0 {
                    return i;
                }
            }
            _ => i += 1,
        }
    }
    i
}
