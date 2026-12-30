//! Temporary checkouts and the `loct` runs shared by the acceptance groups.

use assert_cmd::cargo::cargo_bin;
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, SystemTime};
use tempfile::TempDir;

/// Upper bound for a hung child. It never decides whether a test passes.
pub const DEADLINE: Duration = Duration::from_secs(60);

pub const SOURCE: &str =
    "export function usedOne() { return 1; }\nexport function deadOne() { return 2; }\n";
/// Same length as `SOURCE`, with another second export.
pub const OTHER_SOURCE: &str =
    "export function usedOne() { return 1; }\nexport function elseOne() { return 2; }\n";
pub const OTHER_NAME: &str = "elseOne";
pub const EXPORTS: [&str; 2] = ["usedOne", "deadOne"];

const EXPORTS_QUERY: &str = r#"[.files[] | select(.path | endswith("a.ts")) | .exports[].name]"#;

pub struct Lab {
    dir: TempDir,
}

pub struct Ran {
    pub code: Option<i32>,
    pub out: String,
    pub err: String,
}

impl From<Output> for Ran {
    fn from(output: Output) -> Self {
        Self {
            code: output.status.code(),
            out: String::from_utf8_lossy(&output.stdout).into_owned(),
            err: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }
}

impl Ran {
    pub fn ok(&self) -> bool {
        self.code == Some(0)
    }

    pub fn text(&self) -> String {
        format!("{}{}", self.out, self.err)
    }

    pub fn json(&self) -> Value {
        assert!(self.ok(), "exit {:?}: {}", self.code, self.text());
        serde_json::from_str(&self.out).unwrap_or_else(|error| panic!("{error}: {}", self.text()))
    }

    pub fn names(&self) -> Vec<String> {
        serde_json::from_value(self.json()).expect("a list of names")
    }
}

impl Lab {
    pub fn new() -> Self {
        let dir = TempDir::new().expect("lab");
        for name in ["home", "aicx"] {
            fs::create_dir(dir.path().join(name)).unwrap();
        }
        Self { dir }
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.path().canonicalize().unwrap().join(name)
    }

    /// `loct` with the default cache below the temporary home directory.
    pub fn loct(&self, cwd: &Path) -> Command {
        let program = std::env::var_os("LOCT_ACCEPTANCE_BIN")
            .map(PathBuf::from)
            .unwrap_or_else(|| cargo_bin("loct"));
        let mut command = Command::new(program);
        for (key, _) in std::env::vars_os() {
            let key = key.to_string_lossy().into_owned();
            if key.starts_with("LOCT_") || key.starts_with("GIT_") {
                command.env_remove(key);
            }
        }
        command
            .current_dir(cwd)
            .env_remove("XDG_CACHE_HOME")
            .env("HOME", self.path("home"))
            .env("AICX_HOME", self.path("aicx"))
            .env("LOCT_AICX_BINARY", "/usr/bin/false")
            .env("AICX_MCP_BINARY", "/usr/bin/false")
            .env("LOCT_ALLOW_NON_GIT_ROOT", "1")
            .env("LOCT_NO_GITIGNORE", "1")
            .env("LOCT_OPEN_BROWSER", "0")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .stdin(Stdio::null());
        command
    }

    pub fn run(&self, cwd: &Path, args: &[&str]) -> Ran {
        self.loct(cwd).args(args).output().unwrap().into()
    }

    pub fn run_with(&self, cwd: &Path, args: &[&str], env: &[(&str, &Path)]) -> Ran {
        let mut command = self.loct(cwd);
        command.args(args).envs(env.iter().copied());
        command.output().unwrap().into()
    }

    /// Names that `loct` reports as exports of `a.ts`.
    pub fn exports(&self, cwd: &Path) -> Vec<String> {
        self.run(cwd, &[EXPORTS_QUERY]).names()
    }

    pub fn exports_with(&self, cwd: &Path, env: &[(&str, &Path)]) -> Vec<String> {
        self.run_with(cwd, &[EXPORTS_QUERY], env).names()
    }

    /// A committed checkout with `src/a.ts` and one consumer of it.
    pub fn repo(&self, name: &str) -> PathBuf {
        let root = self.path(name);
        write_sources(&root);
        git(&root, &["init", "-q", "-b", "main"]);
        commit(&root, "one");
        root
    }

    /// Fill `<root>/.loctree` with complete Loctree documents that describe
    /// `OTHER_SOURCE`, under every file name Loctree has used.
    pub fn add_other_documents(&self, root: &Path) {
        let source = root.join("src/a.ts");
        let modified = fs::metadata(&source).unwrap().modified().unwrap();
        rewrite(&source, OTHER_SOURCE, modified);
        let caches = [("other-db", "0"), ("other-json", "1")].map(|(name, json)| {
            let cache = self.path(name);
            let env = [
                ("LOCT_CACHE_DIR", cache.as_path()),
                ("LOCT_SNAPSHOT_JSON", Path::new(json)),
            ];
            let env = if json == "1" { &env[..] } else { &env[..1] };
            for args in [&["scan"][..], &["auto"], &["report"]] {
                let ran = self.run_with(root, args, env);
                assert!(ran.ok(), "{args:?}: {}", ran.text());
            }
            assert_eq!(self.exports_with(root, env), ["usedOne", OTHER_NAME]);
            cache
        });
        rewrite(&source, SOURCE, modified);

        let local = root.join(".loctree");
        for cache in caches {
            for (relative, _) in tree(&cache) {
                if relative.starts_with("locks") {
                    continue;
                }
                let from = cache.join(&relative);
                let name = Path::new(&relative).file_name().unwrap();
                copy(&from, &local.join(&relative));
                copy(&from, &local.join(name));
            }
        }

        // The older form: a snapshot of the current source with another name
        // in it, so that no recorded hash or time differs.
        let cache = self.path("other-name");
        let env = [
            ("LOCT_CACHE_DIR", cache.as_path()),
            ("LOCT_SNAPSHOT_JSON", Path::new("1")),
        ];
        assert_eq!(self.exports_with(root, &env), EXPORTS);
        let name = tree(&cache)
            .into_keys()
            .find(|name| name.starts_with("projects") && name.ends_with("/snapshot.json"))
            .expect("a published snapshot");
        let text = fs::read_to_string(cache.join(&name)).unwrap();
        let text = text.replace(EXPORTS[1], OTHER_NAME);
        assert!(text.contains(OTHER_NAME));
        let id = Path::new(&name).parent().unwrap().file_name().unwrap();
        for place in ["", "latest", "main@1234567", "legacy@1234567"] {
            fs::create_dir_all(local.join(place)).unwrap();
            fs::write(local.join(place).join("snapshot.json"), &text).unwrap();
        }
        fs::create_dir_all(local.join(id)).unwrap();
        fs::write(local.join(id).join("snapshot.json"), &text).unwrap();
    }
}

fn copy(from: &Path, to: &Path) {
    fs::create_dir_all(to.parent().unwrap()).unwrap();
    fs::copy(from, to).unwrap();
}

fn rewrite(path: &Path, text: &str, modified: SystemTime) {
    fs::write(path, text).unwrap();
    let file = File::options().write(true).open(path).unwrap();
    file.set_modified(modified).unwrap();
}

pub fn write_sources(root: &Path) {
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/a.ts"), SOURCE).unwrap();
    fs::write(
        root.join("src/b.ts"),
        "import { usedOne } from \"./a\";\nconsole.log(usedOne());\n",
    )
    .unwrap();
}

pub fn append(path: &Path, text: &str) {
    let old = fs::read_to_string(path).unwrap();
    fs::write(path, old + text).unwrap();
}

/// Every file below `root` except Git's own data, with its bytes.
pub fn tree(root: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(root: &Path, at: &Path, found: &mut BTreeMap<String, Vec<u8>>) {
        let Ok(entries) = fs::read_dir(at) else {
            return;
        };
        for entry in entries.map(|entry| entry.unwrap()) {
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                if entry.file_name() != ".git" {
                    walk(root, &path, found);
                }
            } else {
                let name = path.strip_prefix(root).unwrap().to_string_lossy();
                found.insert(name.into_owned(), fs::read(&path).unwrap_or_default());
            }
        }
    }
    let mut found = BTreeMap::new();
    walk(root, root, &mut found);
    found
}

/// Names of files that were added, changed or removed.
pub fn changed(before: &BTreeMap<String, Vec<u8>>, root: &Path) -> Vec<String> {
    let after = tree(root);
    let mut names: Vec<String> = after
        .iter()
        .filter(|(name, bytes)| before.get(*name) != Some(bytes))
        .map(|(name, _)| name.clone())
        .collect();
    names.extend(
        before
            .keys()
            .filter(|name| !after.contains_key(*name))
            .cloned(),
    );
    names
}

pub fn git_output(cwd: &Path, args: &[&str]) -> Output {
    let mut command = Command::new("git");
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            command.env_remove(key);
        }
    }
    command
        .current_dir(cwd)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
        .args(["-c", "protocol.file.allow=always"])
        .args(args)
        .output()
        .unwrap()
}

pub fn git(cwd: &Path, args: &[&str]) -> String {
    let output = git_output(cwd, args);
    assert!(output.status.success(), "git {args:?}: {output:?}");
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

pub fn commit(root: &Path, message: &str) {
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "-m", message]);
}
