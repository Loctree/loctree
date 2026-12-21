//! Git operations for temporal awareness
//!
//! This module provides native git operations using libgit2 (git2 crate).
//! It enables loctree to analyze repository history and compare snapshots
//! across different commits.

use git2::{DiffOptions, Oid, Repository};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use time::{OffsetDateTime, format_description};

const GIT_TIMESTAMP_FORMAT: &str = "[year]-[month]-[day]T[hour]:[minute]:[second]Z";

fn format_git_timestamp(timestamp: i64) -> String {
    let datetime =
        OffsetDateTime::from_unix_timestamp(timestamp).unwrap_or(OffsetDateTime::UNIX_EPOCH);
    let format = format_description::parse_borrowed::<2>(GIT_TIMESTAMP_FORMAT)
        .expect("static git timestamp format should parse");

    datetime.format(&format).unwrap_or_default()
}

/// Find the git repository root by searching upward from the given path.
///
/// Uses libgit2's `Repository::discover()` which properly handles:
/// - Nested directories (searches upward to find .git)
/// - Git worktrees (where .git is a file, not a directory)
/// - Submodules
///
/// Returns `None` if no git repository is found.
///
/// # Example
/// ```ignore
/// // From /home/user/project/src/deep/nested/file.rs
/// // finds /home/user/project (where .git lives)
/// let root = find_git_root(Path::new("/home/user/project/src/deep/nested"));
/// assert_eq!(root, Some(PathBuf::from("/home/user/project")));
/// ```
pub fn find_git_root(path: &Path) -> Option<PathBuf> {
    Repository::discover(path)
        .ok()
        .and_then(|repo| repo.workdir().map(|p| p.to_path_buf()))
}

/// Error type for git operations
#[derive(Debug)]
pub enum GitError {
    /// Not a git repository
    NotARepository(String),
    /// Failed to resolve reference (branch, tag, commit)
    RefNotFound(String),
    /// Git operation failed
    OperationFailed(String),
    /// IO error
    IoError(std::io::Error),
}

impl std::fmt::Display for GitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GitError::NotARepository(path) => {
                write!(f, "not a git repository: {}", path)
            }
            GitError::RefNotFound(reference) => {
                write!(f, "reference not found: {}", reference)
            }
            GitError::OperationFailed(msg) => {
                write!(f, "git operation failed: {}", msg)
            }
            GitError::IoError(e) => {
                write!(f, "IO error: {}", e)
            }
        }
    }
}

impl std::error::Error for GitError {}

impl From<git2::Error> for GitError {
    fn from(e: git2::Error) -> Self {
        GitError::OperationFailed(e.message().to_string())
    }
}

impl From<std::io::Error> for GitError {
    fn from(e: std::io::Error) -> Self {
        GitError::IoError(e)
    }
}

/// Information about a commit
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CommitInfo {
    /// Full commit hash
    pub hash: String,
    /// Short commit hash (7 chars)
    pub short_hash: String,
    /// Author name
    pub author: String,
    /// Author email
    pub author_email: String,
    /// Commit timestamp (ISO 8601)
    pub date: String,
    /// Unix timestamp
    pub timestamp: i64,
    /// Commit message (first line)
    pub message: String,
    /// Full commit message
    pub message_full: String,
}

/// Wrapper around a git repository
pub struct GitRepo {
    repo: Repository,
    path: PathBuf,
}

/// A zero-context diff hunk. Line numbers are one-based; a zero-length side
/// denotes an insertion/deletion boundary rather than a source line.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChangedHunk {
    pub path: PathBuf,
    pub old_start: u32,
    pub old_lines: u32,
    pub new_start: u32,
    pub new_lines: u32,
}

impl GitRepo {
    /// Discover a git repository from the given path
    /// Searches upward from the path to find .git directory
    pub fn discover(path: &Path) -> Result<Self, GitError> {
        let repo = Repository::discover(path)
            .map_err(|_| GitError::NotARepository(path.display().to_string()))?;

        let workdir = repo
            .workdir()
            .ok_or_else(|| GitError::NotARepository("bare repository".to_string()))?;

        Ok(Self {
            path: workdir.to_path_buf(),
            repo,
        })
    }

    /// Get the repository root path
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Get the current HEAD commit hash
    pub fn head_commit(&self) -> Result<String, GitError> {
        let head = self.repo.head()?;
        let commit = head.peel_to_commit()?;
        Ok(commit.id().to_string())
    }

    /// Resolve a reference (branch, tag, commit hash, HEAD~n) to a commit hash
    pub fn resolve_ref(&self, reference: &str) -> Result<String, GitError> {
        // Try to parse as OID first (commit hash)
        if let Ok(oid) = Oid::from_str(reference)
            && self.repo.find_commit(oid).is_ok()
        {
            return Ok(oid.to_string());
        }

        // Try to resolve as a reference
        let obj = self
            .repo
            .revparse_single(reference)
            .map_err(|_| GitError::RefNotFound(reference.to_string()))?;

        let commit = obj.peel_to_commit().map_err(|_| {
            GitError::RefNotFound(format!("{} does not point to a commit", reference))
        })?;

        Ok(commit.id().to_string())
    }

    /// Ordered, frozen parent hashes; the first parent defines a commit's net change.
    pub fn parent_ids(&self, reference: &str) -> Result<Vec<String>, GitError> {
        let sha = self.resolve_ref(reference)?;
        let commit = self.repo.find_commit(Oid::from_str(&sha)?)?;
        Ok(commit.parent_ids().map(|oid| oid.to_string()).collect())
    }

    /// Get commit information for a given reference
    pub fn get_commit_info(&self, reference: &str) -> Result<CommitInfo, GitError> {
        let oid_str = self.resolve_ref(reference)?;
        let oid = Oid::from_str(&oid_str)?;
        let commit = self.repo.find_commit(oid)?;

        let author = commit.author();
        let time = commit.time();

        // Format timestamp
        let timestamp = time.seconds();
        let date = format_git_timestamp(timestamp);

        let message_full = commit.message().unwrap_or("").to_string();
        let message = message_full.lines().next().unwrap_or("").to_string();

        Ok(CommitInfo {
            hash: oid_str.clone(),
            short_hash: oid_str.chars().take(7).collect(),
            author: author.name().unwrap_or("Unknown").to_string(),
            author_email: author.email().unwrap_or("").to_string(),
            date,
            timestamp,
            message,
            message_full,
        })
    }

    /// Get commit log for a file or the entire repository
    pub fn log(&self, file_path: Option<&Path>, limit: usize) -> Result<Vec<CommitInfo>, GitError> {
        self.log_at("HEAD", file_path, limit)
    }

    /// Read a bounded timeline rooted at a selected immutable commit.
    pub fn log_at(
        &self,
        at: &str,
        file_path: Option<&Path>,
        limit: usize,
    ) -> Result<Vec<CommitInfo>, GitError> {
        let sha = self.resolve_ref(at)?;
        let mut revwalk = self.repo.revwalk()?;
        revwalk.push(Oid::from_str(&sha)?)?;
        revwalk.set_sorting(git2::Sort::TIME)?;

        let mut commits = Vec::new();

        for oid_result in revwalk {
            if commits.len() >= limit {
                break;
            }

            let oid = oid_result?;
            let commit = self.repo.find_commit(oid)?;

            // If file_path is specified, check if the commit touches that file
            if let Some(path) = file_path
                && !self.commit_touches_file(&commit, path)?
            {
                continue;
            }

            let author = commit.author();
            let time = commit.time();
            let timestamp = time.seconds();
            let date = format_git_timestamp(timestamp);

            let message_full = commit.message().unwrap_or("").to_string();
            let message = message_full.lines().next().unwrap_or("").to_string();

            commits.push(CommitInfo {
                hash: oid.to_string(),
                short_hash: oid.to_string().chars().take(7).collect(),
                author: author.name().unwrap_or("Unknown").to_string(),
                author_email: author.email().unwrap_or("").to_string(),
                date,
                timestamp,
                message,
                message_full,
            });
        }

        Ok(commits)
    }

    /// Check if a commit modifies a specific file
    fn commit_touches_file(
        &self,
        commit: &git2::Commit,
        file_path: &Path,
    ) -> Result<bool, GitError> {
        let tree = commit.tree()?;

        // Get parent tree (if exists)
        let parent_tree = if commit.parent_count() > 0 {
            Some(commit.parent(0)?.tree()?)
        } else {
            None
        };

        let mut opts = DiffOptions::new();
        opts.pathspec(file_path).disable_pathspec_match(true);

        let diff =
            self.repo
                .diff_tree_to_tree(parent_tree.as_ref(), Some(&tree), Some(&mut opts))?;

        Ok(diff.deltas().count() > 0)
    }

    /// Get the list of files changed between two commits
    pub fn changed_files(&self, from: &str, to: &str) -> Result<Vec<ChangedFile>, GitError> {
        let from_oid = Oid::from_str(&self.resolve_ref(from)?)?;
        let to_oid = Oid::from_str(&self.resolve_ref(to)?)?;

        let from_commit = self.repo.find_commit(from_oid)?;
        let to_commit = self.repo.find_commit(to_oid)?;

        let from_tree = from_commit.tree()?;
        let to_tree = to_commit.tree()?;

        let diff = self
            .repo
            .diff_tree_to_tree(Some(&from_tree), Some(&to_tree), None)?;

        let mut files = Vec::new();

        for delta in diff.deltas() {
            let status = match delta.status() {
                git2::Delta::Added => ChangeStatus::Added,
                git2::Delta::Deleted => ChangeStatus::Deleted,
                git2::Delta::Modified => ChangeStatus::Modified,
                git2::Delta::Renamed => ChangeStatus::Renamed,
                git2::Delta::Copied => ChangeStatus::Copied,
                _ => ChangeStatus::Modified,
            };

            let old_path = delta.old_file().path().map(|p| p.to_path_buf());
            let new_path = delta.new_file().path().map(|p| p.to_path_buf());

            files.push(ChangedFile {
                old_path,
                new_path,
                status,
            });
        }

        Ok(files)
    }

    /// Compare a frozen commit to index plus working files, including untracked files.
    pub fn changed_files_in_worktree(&self, from: &str) -> Result<Vec<ChangedFile>, GitError> {
        let oid = Oid::from_str(&self.resolve_ref(from)?)?;
        let tree = self.repo.find_commit(oid)?.tree()?;
        let mut options = git2::DiffOptions::new();
        options.include_untracked(true).recurse_untracked_dirs(true);
        let diff = self
            .repo
            .diff_tree_to_workdir_with_index(Some(&tree), Some(&mut options))?;
        Ok(diff
            .deltas()
            .map(|delta| ChangedFile {
                old_path: delta.old_file().path().map(Path::to_path_buf),
                new_path: delta.new_file().path().map(Path::to_path_buf),
                status: match delta.status() {
                    git2::Delta::Added | git2::Delta::Untracked => ChangeStatus::Added,
                    git2::Delta::Deleted => ChangeStatus::Deleted,
                    git2::Delta::Renamed => ChangeStatus::Renamed,
                    git2::Delta::Copied => ChangeStatus::Copied,
                    _ => ChangeStatus::Modified,
                },
            })
            .collect())
    }

    /// Extract changed line ranges between commits, or against index + worktree.
    /// Keep rename detection off: separate deletion/addition paths preserve the
    /// base/target identity without adding a second path to the public hunk DTO.
    pub fn changed_hunks(
        &self,
        from: &str,
        to: Option<&str>,
    ) -> Result<Vec<ChangedHunk>, GitError> {
        let from_commit = self
            .repo
            .find_commit(Oid::from_str(&self.resolve_ref(from)?)?)?;
        let from_tree = from_commit.tree()?;
        let mut options = DiffOptions::new();
        options
            .context_lines(0)
            .interhunk_lines(0)
            .include_untracked(true)
            .recurse_untracked_dirs(true)
            .show_untracked_content(true);
        let diff = match to {
            Some(target) => {
                let commit = self
                    .repo
                    .find_commit(Oid::from_str(&self.resolve_ref(target)?)?)?;
                self.repo.diff_tree_to_tree(
                    Some(&from_tree),
                    Some(&commit.tree()?),
                    Some(&mut options),
                )?
            }
            None => self
                .repo
                .diff_tree_to_workdir_with_index(Some(&from_tree), Some(&mut options))?,
        };
        let mut hunks = Vec::new();
        diff.foreach(
            &mut |_, _| true,
            None,
            Some(&mut |delta, hunk| {
                if let Some(path) = delta.new_file().path().or_else(|| delta.old_file().path()) {
                    hunks.push(ChangedHunk {
                        path: path.to_path_buf(),
                        old_start: hunk.old_start(),
                        old_lines: hunk.old_lines(),
                        new_start: hunk.new_start(),
                        new_lines: hunk.new_lines(),
                    });
                }
                true
            }),
            None,
        )?;
        Ok(hunks)
    }

    /// Get file content at a specific commit
    pub fn file_content_at(&self, reference: &str, file_path: &Path) -> Result<String, GitError> {
        let oid_str = self.resolve_ref(reference)?;
        let oid = Oid::from_str(&oid_str)?;
        let commit = self.repo.find_commit(oid)?;
        let tree = commit.tree()?;

        let entry = tree.get_path(file_path).map_err(|_| {
            GitError::OperationFailed(format!(
                "file '{}' not found at commit {}",
                file_path.display(),
                &oid_str[..7]
            ))
        })?;

        let blob = self.repo.find_blob(entry.id())?;
        let content = std::str::from_utf8(blob.content())
            .map_err(|_| GitError::OperationFailed("file is not valid UTF-8".to_string()))?;

        Ok(content.to_string())
    }

    /// List all files in the repository at a specific commit
    pub fn list_files_at(&self, reference: &str) -> Result<Vec<PathBuf>, GitError> {
        let oid_str = self.resolve_ref(reference)?;
        let oid = Oid::from_str(&oid_str)?;
        let commit = self.repo.find_commit(oid)?;
        let tree = commit.tree()?;

        let mut files = Vec::new();
        tree.walk(git2::TreeWalkMode::PreOrder, |dir, entry| {
            if entry.kind() == Some(git2::ObjectType::Blob) {
                let path = if dir.is_empty() {
                    PathBuf::from(entry.name().unwrap_or(""))
                } else {
                    PathBuf::from(dir).join(entry.name().unwrap_or(""))
                };
                files.push(path);
            }
            git2::TreeWalkResult::Ok
        })?;

        Ok(files)
    }

    /// Export the committed tree at `reference` into `cache_dir` without
    /// creating a git worktree.
    ///
    /// Layout: `<cache_dir>/<oid>/` where `oid` is the resolved commit hash.
    /// The directory is a plain blob checkout (git-archive / plumbing
    /// equivalent). It is **not** registered with `git worktree`.
    ///
    /// Concurrent writers share an exclusive lock on `cache_dir/.lock`.
    /// A complete prior export of the same oid is reused.
    pub fn export_tree(&self, reference: &str, cache_dir: &Path) -> Result<PathBuf, GitError> {
        let oid_str = self.resolve_ref(reference)?;
        std::fs::create_dir_all(cache_dir)?;

        let lock_path = cache_dir.join(".lock");
        let lock_file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)?;
        // Bounded: a stuck exporter yields a typed timeout naming the lock
        // and its owner PID instead of an indefinite wait.
        crate::snapshot::lock_file_bounded(
            &lock_file,
            &lock_path,
            false,
            crate::snapshot::LockRole::Writer,
        )
        .map_err(|err| {
            GitError::OperationFailed(format!("failed to lock export-tree cache: {err}"))
        })?;
        crate::snapshot::record_lock_owner(&lock_file);

        // `confined-v1-` namespaces exports produced by this validation
        // generation. Pre-migration trees (bare `<oid>` directories and their
        // `<oid>.complete` markers) were never revalidated after symlink
        // installation, so they are deliberately not reused (ported from
        // codex `aa85a6db`).
        let dest = cache_dir.join(format!("confined-v1-{oid_str}"));
        let marker = cache_dir.join(format!("confined-v1-{oid_str}.complete"));
        if dest.is_dir() && marker.is_file() {
            return Ok(dest);
        }

        let staging = cache_dir.join(format!(".staging-{oid_str}"));
        if staging.exists() {
            std::fs::remove_dir_all(&staging)?;
        }
        std::fs::create_dir_all(&staging)?;

        self.write_tree_blobs(&oid_str, &staging)?;

        if dest.exists() {
            std::fs::remove_dir_all(&dest)?;
        }
        std::fs::rename(&staging, &dest)?;
        std::fs::write(&marker, oid_str.as_bytes())?;
        drop(lock_file);
        Ok(dest)
    }

    /// Write every blob from the commit tree to `dest` (git-archive plumbing).
    ///
    /// Tree entries are untrusted input (any fetched commit can carry them):
    /// - every path component must be a plain name (no `..`, `.`, roots or
    ///   prefixes; `.git` is refused), otherwise the export fails closed;
    /// - no entry is written below an existing symlink, so a symlinked
    ///   directory can never redirect a later blob outside `dest`;
    /// - an existing file or symlink at the target is replaced, never
    ///   followed (`create_new` after removal);
    /// - symlinks with absolute targets or relative targets escaping `dest`
    ///   are skipped and reported once on stderr;
    /// - after installation every surviving link is revalidated against the
    ///   final tree; a link whose target resolves through another symlink
    ///   (chain escape) is removed and reported, the export itself survives.
    fn write_tree_blobs(&self, oid_str: &str, dest: &Path) -> Result<(), GitError> {
        let oid = Oid::from_str(oid_str)?;
        let commit = self.repo.find_commit(oid)?;
        let tree = commit.tree()?;

        let mut blobs: Vec<(PathBuf, Oid, i32)> = Vec::new();
        tree.walk(git2::TreeWalkMode::PreOrder, |dir, entry| {
            if entry.kind() == Some(git2::ObjectType::Blob) {
                let name = entry.name().unwrap_or("");
                if !name.is_empty() {
                    let rel = if dir.is_empty() {
                        PathBuf::from(name)
                    } else {
                        PathBuf::from(dir).join(name)
                    };
                    blobs.push((rel, entry.id(), entry.filemode()));
                }
            }
            git2::TreeWalkResult::Ok
        })?;

        const GIT_FILEMODE_LINK: i32 = 0o120000;
        const GIT_FILEMODE_BLOB_EXECUTABLE: i32 = 0o100755;

        let mut skipped_links: Vec<String> = Vec::new();
        #[cfg(unix)]
        let mut installed_links: Vec<(PathBuf, PathBuf, String)> = Vec::new();
        for (rel, blob_oid, mode) in blobs {
            validate_tree_entry_path(&rel)?;
            let path = dest.join(&rel);
            if let Some(parent) = rel.parent() {
                ensure_dirs_without_symlinks(dest, parent)?;
            }
            remove_existing_entry(&path)?;
            let blob = self.repo.find_blob(blob_oid)?;
            if mode == GIT_FILEMODE_LINK {
                let target = String::from_utf8_lossy(blob.content()).into_owned();
                if !symlink_target_stays_inside(&rel, &target) {
                    skipped_links.push(rel.display().to_string());
                    continue;
                }
                #[cfg(unix)]
                {
                    std::os::unix::fs::symlink(&target, &path)?;
                    installed_links.push((path, rel, target));
                }
                #[cfg(not(unix))]
                {
                    write_new_file(&path, blob.content())?;
                }
            } else {
                write_new_file(&path, blob.content())?;
                #[cfg(unix)]
                if mode == GIT_FILEMODE_BLOB_EXECUTABLE {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
                }
            }
        }

        // Revalidate every installed link against the final tree: a second
        // link can change the meaning of a target that looked confined while
        // the stage was still empty (e.g. `p/q/x -> ../..` then
        // `p/q/y -> x/..` — both pass the lexical check, yet `y` resolves
        // through `x` to outside the export). Ported from codex `aa85a6db`;
        // the escaping link is removed and reported, the export survives.
        #[cfg(unix)]
        for (path, rel, target) in installed_links {
            let parent = path.parent().unwrap_or(dest);
            if !export_link_resolves_inside(dest, parent, Path::new(&target)) {
                std::fs::remove_file(&path)?;
                skipped_links.push(rel.display().to_string());
            }
        }

        if !skipped_links.is_empty() {
            let shown: Vec<&str> = skipped_links.iter().take(5).map(String::as_str).collect();
            eprintln!(
                "[loct][warn] export-tree {oid_str}: skipped {} symlink(s) pointing outside the export ({}{})",
                skipped_links.len(),
                shown.join(", "),
                if skipped_links.len() > shown.len() {
                    ", ..."
                } else {
                    ""
                }
            );
        }

        Ok(())
    }

    /// Create a temporary worktree for a specific branch/commit.
    ///
    /// Legacy: read-only review (`loct diff --auto-scan-base`) uses
    /// [`GitRepo::export_tree`] instead of registering a git worktree.
    pub fn create_worktree(&self, reference: &str, worktree_path: &Path) -> Result<(), GitError> {
        use std::process::Command;

        // Resolve the reference to ensure it exists
        self.resolve_ref(reference)?;

        // Use git worktree add command (libgit2 doesn't support worktrees well)
        let output = Command::new("git")
            .arg("worktree")
            .arg("add")
            .arg(worktree_path)
            .arg(reference)
            .current_dir(&self.path)
            .output()?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(GitError::OperationFailed(format!(
                "Failed to create worktree: {}",
                stderr
            )));
        }

        Ok(())
    }

    /// Remove a worktree
    pub fn remove_worktree(&self, worktree_path: &Path) -> Result<(), GitError> {
        use std::process::Command;

        let output = Command::new("git")
            .arg("worktree")
            .arg("remove")
            .arg(worktree_path)
            .arg("--force")
            .current_dir(&self.path)
            .output()?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(GitError::OperationFailed(format!(
                "Failed to remove worktree: {}",
                stderr
            )));
        }

        Ok(())
    }
}

/// Status of a changed file
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChangeStatus {
    Added,
    Deleted,
    Modified,
    Renamed,
    Copied,
}

/// Information about a changed file
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChangedFile {
    pub old_path: Option<PathBuf>,
    pub new_path: Option<PathBuf>,
    pub status: ChangeStatus,
}

impl ChangedFile {
    /// Get the effective path (new_path for added/modified, old_path for deleted)
    pub fn path(&self) -> Option<&Path> {
        self.new_path.as_deref().or(self.old_path.as_deref())
    }
}

/// A single line of blame information
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BlameEntry {
    /// Line number (1-indexed)
    pub line: usize,
    /// Commit hash that introduced this line
    pub commit_hash: String,
    /// Short commit hash
    pub short_hash: String,
    /// Author name
    pub author: String,
    /// Commit timestamp (ISO 8601)
    pub date: String,
    /// The line content
    pub content: String,
}

/// Symbol blame information (Rust MVP: fn, struct, enum, impl, trait)
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SymbolBlame {
    /// Symbol name
    pub name: String,
    /// Symbol type: "fn", "struct", "enum", "impl", "trait", "mod", "const", "static"
    pub kind: String,
    /// Start line (1-indexed)
    pub start_line: usize,
    /// End line (1-indexed, inclusive)
    pub end_line: usize,
    /// Commit that introduced this symbol (based on first line)
    pub introduced_by: CommitInfo,
    /// Last modification commit (based on any line in symbol)
    pub last_modified_by: Option<CommitInfo>,
}

/// Result of symbol blame analysis for a file
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FileSymbolBlame {
    /// File path
    pub path: String,
    /// Language (e.g., "rust")
    pub language: String,
    /// Symbols with blame information
    pub symbols: Vec<SymbolBlame>,
}

impl GitRepo {
    /// Get blame information for a file
    pub fn blame_file(&self, file_path: &Path) -> Result<Vec<BlameEntry>, GitError> {
        let blame = self.repo.blame_file(file_path, None)?;
        let file_content =
            std::fs::read_to_string(self.path.join(file_path)).map_err(GitError::IoError)?;
        let lines: Vec<&str> = file_content.lines().collect();

        let mut entries = Vec::new();

        // Iterate over hunks and expand each to individual line entries
        for hunk in blame.iter() {
            let oid = hunk.final_commit_id();
            let sig = hunk.final_signature();

            // Format timestamp
            let timestamp = sig.when().seconds();
            let date = format_git_timestamp(timestamp);

            let author = sig.name().unwrap_or("Unknown").to_string();
            let commit_hash = oid.to_string();
            let short_hash: String = commit_hash.chars().take(7).collect();

            // Each hunk covers lines from final_start_line to final_start_line + lines_in_hunk - 1
            let start_line = hunk.final_start_line(); // 1-based
            let num_lines = hunk.lines_in_hunk();

            for offset in 0..num_lines {
                let line_num = start_line + offset;
                let line_idx = line_num.saturating_sub(1); // Convert to 0-based index
                if line_idx >= lines.len() {
                    break;
                }

                entries.push(BlameEntry {
                    line: line_num,
                    commit_hash: commit_hash.clone(),
                    short_hash: short_hash.clone(),
                    author: author.clone(),
                    date: date.clone(),
                    content: lines.get(line_idx).unwrap_or(&"").to_string(),
                });
            }
        }

        // Sort by line number to ensure consistent ordering
        entries.sort_by_key(|e| e.line);
        Ok(entries)
    }

    /// Get symbol-level blame for a Rust file (MVP)
    /// Extracts fn, struct, enum, impl, trait, mod, const, static and maps them to commits
    pub fn symbol_blame_rust(&self, file_path: &Path) -> Result<FileSymbolBlame, GitError> {
        use regex::Regex;

        let file_content =
            std::fs::read_to_string(self.path.join(file_path)).map_err(GitError::IoError)?;

        // Get blame for the file
        let blame_entries = self.blame_file(file_path)?;

        // Rust symbol patterns (MVP: simple regex, not full parser)
        // These patterns match the start of a symbol definition
        let symbol_patterns = [
            (r"^\s*(?:pub\s+)?(?:async\s+)?fn\s+(\w+)", "fn"),
            (r"^\s*(?:pub\s+)?struct\s+(\w+)", "struct"),
            (r"^\s*(?:pub\s+)?enum\s+(\w+)", "enum"),
            (
                r"^\s*impl(?:<[^>]+>)?\s+(?:(\w+)|(?:\w+\s+for\s+(\w+)))",
                "impl",
            ),
            (r"^\s*(?:pub\s+)?trait\s+(\w+)", "trait"),
            (r"^\s*(?:pub\s+)?mod\s+(\w+)", "mod"),
            (r"^\s*(?:pub\s+)?const\s+(\w+)", "const"),
            (r"^\s*(?:pub\s+)?static\s+(\w+)", "static"),
        ];

        let compiled_patterns: Vec<(Regex, &str)> = symbol_patterns
            .iter()
            .filter_map(|(pattern, kind)| Regex::new(pattern).ok().map(|re| (re, *kind)))
            .collect();

        let lines: Vec<&str> = file_content.lines().collect();
        let mut symbols = Vec::new();
        let mut brace_stack = 0;
        let mut current_symbol: Option<(String, String, usize)> = None; // (name, kind, start_line)

        for (line_idx, line) in lines.iter().enumerate() {
            let line_num = line_idx + 1;

            // Check for new symbol definition (only when not inside another symbol)
            if brace_stack == 0 {
                for (re, kind) in &compiled_patterns {
                    if let Some(captures) = re.captures(line) {
                        // Get the first non-None capture group (symbol name)
                        let name = captures
                            .iter()
                            .skip(1)
                            .find_map(|m| m.map(|m| m.as_str().to_string()))
                            .unwrap_or_else(|| format!("anonymous_{}", line_num));

                        current_symbol = Some((name, kind.to_string(), line_num));
                        break;
                    }
                }
            }

            // Track brace nesting
            for ch in line.chars() {
                match ch {
                    '{' => brace_stack += 1,
                    '}' => {
                        if brace_stack > 0 {
                            brace_stack -= 1;
                        }
                        // Symbol ends when braces are balanced
                        if brace_stack == 0
                            && let Some((name, kind, start_line)) = current_symbol.take()
                        {
                            // Find blame for this symbol
                            let introduced_blame =
                                blame_entries.iter().find(|e| e.line == start_line);

                            // Find last modification (latest timestamp in symbol range)
                            let symbol_blames: Vec<_> = blame_entries
                                .iter()
                                .filter(|e| e.line >= start_line && e.line <= line_num)
                                .collect();

                            // Get commit info for introduced_by
                            let introduced_by = if let Some(blame) = introduced_blame {
                                self.get_commit_info(&blame.commit_hash)
                                    .unwrap_or_else(|_| CommitInfo {
                                        hash: blame.commit_hash.clone(),
                                        short_hash: blame.short_hash.clone(),
                                        author: blame.author.clone(),
                                        author_email: String::new(),
                                        date: blame.date.clone(),
                                        timestamp: 0,
                                        message: String::new(),
                                        message_full: String::new(),
                                    })
                            } else {
                                CommitInfo {
                                    hash: "unknown".to_string(),
                                    short_hash: "unknown".to_string(),
                                    author: "Unknown".to_string(),
                                    author_email: String::new(),
                                    date: String::new(),
                                    timestamp: 0,
                                    message: String::new(),
                                    message_full: String::new(),
                                }
                            };

                            // Find last modified (most recent commit in symbol)
                            // ISO 8601 dates can be compared lexicographically
                            let last_modified_by = symbol_blames
                                .iter()
                                .max_by(|a, b| a.date.cmp(&b.date))
                                .and_then(|b| {
                                    if b.commit_hash != introduced_by.hash {
                                        self.get_commit_info(&b.commit_hash).ok()
                                    } else {
                                        None
                                    }
                                });

                            symbols.push(SymbolBlame {
                                name,
                                kind,
                                start_line,
                                end_line: line_num,
                                introduced_by,
                                last_modified_by,
                            });
                        }
                    }
                    _ => {}
                }
            }
        }

        // Handle symbol without closing brace (e.g., mod declaration without body)
        if let Some((name, kind, start_line)) = current_symbol
            && let Some(blame) = blame_entries.iter().find(|e| e.line == start_line)
        {
            let introduced_by = self
                .get_commit_info(&blame.commit_hash)
                .unwrap_or_else(|_| CommitInfo {
                    hash: blame.commit_hash.clone(),
                    short_hash: blame.short_hash.clone(),
                    author: blame.author.clone(),
                    author_email: String::new(),
                    date: blame.date.clone(),
                    timestamp: 0,
                    message: String::new(),
                    message_full: String::new(),
                });

            symbols.push(SymbolBlame {
                name,
                kind,
                start_line,
                end_line: lines.len(),
                introduced_by,
                last_modified_by: None,
            });
        }

        Ok(FileSymbolBlame {
            path: file_path.to_string_lossy().to_string(),
            language: "rust".to_string(),
            symbols,
        })
    }
}

/// Fail closed on tree entry paths that are not a sequence of plain names.
fn validate_tree_entry_path(rel: &Path) -> Result<(), GitError> {
    use std::path::Component;
    let mut saw_component = false;
    for component in rel.components() {
        match component {
            Component::Normal(name) if name != ".git" => saw_component = true,
            _ => {
                return Err(GitError::OperationFailed(format!(
                    "refusing to export unsafe tree entry path: {}",
                    rel.display()
                )));
            }
        }
    }
    if !saw_component {
        return Err(GitError::OperationFailed(
            "refusing to export an empty tree entry path".to_string(),
        ));
    }
    Ok(())
}

/// Create `dest/rel_dir` one component at a time, refusing any existing
/// component that is a symlink or not a directory.
fn ensure_dirs_without_symlinks(dest: &Path, rel_dir: &Path) -> Result<(), GitError> {
    let mut current = dest.to_path_buf();
    for component in rel_dir.components() {
        current.push(component);
        match std::fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(GitError::OperationFailed(format!(
                    "refusing to export below symlinked directory: {}",
                    current.display()
                )));
            }
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => {
                return Err(GitError::OperationFailed(format!(
                    "tree entry collides with a file at {}",
                    current.display()
                )));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir(&current)?;
            }
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}

/// Replace, never follow, whatever already sits at `path` (a duplicate or
/// case-folded entry on a case-insensitive filesystem).
fn remove_existing_entry(path: &Path) -> Result<(), GitError> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => Err(GitError::OperationFailed(format!(
            "tree entry collides with a directory at {}",
            path.display()
        ))),
        Ok(_) => Ok(std::fs::remove_file(path)?),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

fn write_new_file(path: &Path, bytes: &[u8]) -> Result<(), GitError> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    file.write_all(bytes)?;
    Ok(())
}

/// Lexically resolve a symlink target from its entry location and require
/// it to stay inside the export root. Absolute targets never qualify.
fn symlink_target_stays_inside(rel: &Path, target: &str) -> bool {
    use std::path::Component;
    if target.is_empty() || target.contains('\0') {
        return false;
    }
    let target_path = Path::new(target);
    if target_path.is_absolute() || target.starts_with('/') || target.starts_with('\\') {
        return false;
    }
    let mut depth: Vec<std::ffi::OsString> = rel
        .parent()
        .map(|parent| {
            parent
                .components()
                .map(|c| c.as_os_str().to_os_string())
                .collect()
        })
        .unwrap_or_default();
    for component in target_path.components() {
        match component {
            Component::Normal(name) => depth.push(name.to_os_string()),
            Component::CurDir => {}
            Component::ParentDir => {
                if depth.pop().is_none() {
                    return false;
                }
            }
            Component::RootDir | Component::Prefix(_) => return false,
        }
    }
    true
}

/// Post-installation check of one installed symlink against the final export
/// tree. The lexical check above runs against an empty stage, so it cannot
/// see that a target path travels *through another symlink* whose own target
/// shifts the resolution outside the export (`p/q/x -> ../..` then
/// `p/q/y -> x/..`). Walking the real tree closes that chain escape (ported
/// from codex `aa85a6db`, `validate_export_link`): any symlink met along the
/// target path, and any `..` that would climb past `root`, disqualifies the
/// link.
#[cfg(unix)]
fn export_link_resolves_inside(root: &Path, parent: &Path, target: &Path) -> bool {
    use std::path::Component;
    let mut cursor = parent.to_path_buf();
    for component in target.components() {
        match component {
            Component::Normal(name) => {
                cursor.push(name);
                match std::fs::symlink_metadata(&cursor) {
                    // Chained link: resolution leaves the lexical plane.
                    Ok(meta) if meta.is_symlink() => return false,
                    Ok(_) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => return false,
                }
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if cursor == root || !cursor.pop() {
                    return false;
                }
            }
            Component::RootDir | Component::Prefix(_) => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use tempfile::TempDir;

    #[test]
    fn formats_git_timestamp_as_utc_iso_second() {
        assert_eq!(format_git_timestamp(0), "1970-01-01T00:00:00Z");
    }

    fn create_test_repo() -> (TempDir, GitRepo) {
        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path();

        // Initialize git repo
        Command::new("git")
            .args(["init"])
            .current_dir(path)
            .output()
            .unwrap();

        // Configure git user
        Command::new("git")
            .args(["config", "user.email", "test@test.com"])
            .current_dir(path)
            .output()
            .unwrap();
        Command::new("git")
            .args(["config", "user.name", "Test User"])
            .current_dir(path)
            .output()
            .unwrap();

        // Create initial file and commit
        std::fs::write(path.join("main.ts"), "export function main() {}").unwrap();
        Command::new("git")
            .args(["add", "."])
            .current_dir(path)
            .output()
            .unwrap();
        Command::new("git")
            .args(["commit", "-m", "Initial commit"])
            .current_dir(path)
            .output()
            .unwrap();

        let repo = GitRepo::discover(path).unwrap();
        (temp_dir, repo)
    }

    #[test]
    #[serial]
    fn test_discover_git_repo() {
        let (temp_dir, repo) = create_test_repo();
        // Canonicalize paths to handle macOS /private/var vs /var symlink
        let expected = temp_dir.path().canonicalize().unwrap();
        let actual = repo.path().canonicalize().unwrap();
        assert_eq!(actual, expected);
    }

    #[test]
    fn test_discover_non_git_dir_fails() {
        let temp_dir = TempDir::new().unwrap();
        let result = GitRepo::discover(temp_dir.path());
        assert!(matches!(result, Err(GitError::NotARepository(_))));
    }

    // === find_git_root tests ===

    #[test]
    #[serial]
    fn test_find_git_root_from_repo_root() {
        let (temp_dir, _repo) = create_test_repo();
        let root = super::find_git_root(temp_dir.path());
        assert!(root.is_some());
        // Canonicalize to handle macOS /private/var symlink
        let expected = temp_dir.path().canonicalize().unwrap();
        let actual = root.unwrap().canonicalize().unwrap();
        assert_eq!(actual, expected);
    }

    #[test]
    #[serial]
    fn test_find_git_root_from_nested_dir() {
        let (temp_dir, _repo) = create_test_repo();
        let path = temp_dir.path();

        // Create deeply nested directory structure
        let nested = path.join("src").join("deep").join("nested").join("dir");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("file.rs"), "// test").unwrap();

        // find_git_root should find the repo root from nested dir
        let root = super::find_git_root(&nested);
        assert!(root.is_some(), "Should find git root from nested directory");

        let expected = temp_dir.path().canonicalize().unwrap();
        let actual = root.unwrap().canonicalize().unwrap();
        assert_eq!(
            actual, expected,
            "Should return the repo root, not the nested dir"
        );
    }

    #[test]
    fn test_find_git_root_non_git_dir() {
        let temp_dir = TempDir::new().unwrap();
        let root = super::find_git_root(temp_dir.path());
        assert!(root.is_none(), "Should return None for non-git directory");
    }

    #[test]
    #[serial]
    fn test_find_git_root_nested_repo_chooses_closest() {
        // Create outer repo
        let outer_dir = TempDir::new().unwrap();
        let outer_path = outer_dir.path();

        Command::new("git")
            .args(["init"])
            .current_dir(outer_path)
            .output()
            .unwrap();
        Command::new("git")
            .args(["config", "user.email", "test@test.com"])
            .current_dir(outer_path)
            .output()
            .unwrap();
        Command::new("git")
            .args(["config", "user.name", "Test"])
            .current_dir(outer_path)
            .output()
            .unwrap();
        std::fs::write(outer_path.join("outer.txt"), "outer").unwrap();
        Command::new("git")
            .args(["add", "."])
            .current_dir(outer_path)
            .output()
            .unwrap();
        Command::new("git")
            .args(["commit", "-m", "outer"])
            .current_dir(outer_path)
            .output()
            .unwrap();

        // Create inner repo (nested git repo)
        let inner_path = outer_path.join("packages").join("inner");
        std::fs::create_dir_all(&inner_path).unwrap();

        Command::new("git")
            .args(["init"])
            .current_dir(&inner_path)
            .output()
            .unwrap();
        Command::new("git")
            .args(["config", "user.email", "test@test.com"])
            .current_dir(&inner_path)
            .output()
            .unwrap();
        Command::new("git")
            .args(["config", "user.name", "Test"])
            .current_dir(&inner_path)
            .output()
            .unwrap();
        std::fs::write(inner_path.join("inner.txt"), "inner").unwrap();
        Command::new("git")
            .args(["add", "."])
            .current_dir(&inner_path)
            .output()
            .unwrap();
        Command::new("git")
            .args(["commit", "-m", "inner"])
            .current_dir(&inner_path)
            .output()
            .unwrap();

        // Create deep nested dir inside inner repo
        let deep = inner_path.join("src").join("deep");
        std::fs::create_dir_all(&deep).unwrap();

        // find_git_root from deep should find INNER repo (closest), not outer
        let root = super::find_git_root(&deep);
        assert!(root.is_some(), "Should find git root from nested repo");

        let inner_canon = inner_path.canonicalize().unwrap();
        let found_canon = root.unwrap().canonicalize().unwrap();
        assert_eq!(
            found_canon, inner_canon,
            "Should find closest (inner) repo, not outer"
        );
    }

    #[test]
    #[serial]
    fn test_find_git_root_worktree() {
        // Create main repo
        let main_dir = TempDir::new().unwrap();
        let main_path = main_dir.path();

        Command::new("git")
            .args(["init"])
            .current_dir(main_path)
            .output()
            .unwrap();
        Command::new("git")
            .args(["config", "user.email", "test@test.com"])
            .current_dir(main_path)
            .output()
            .unwrap();
        Command::new("git")
            .args(["config", "user.name", "Test"])
            .current_dir(main_path)
            .output()
            .unwrap();
        std::fs::write(main_path.join("main.txt"), "main").unwrap();
        Command::new("git")
            .args(["add", "."])
            .current_dir(main_path)
            .output()
            .unwrap();
        Command::new("git")
            .args(["commit", "-m", "initial"])
            .current_dir(main_path)
            .output()
            .unwrap();

        // Create a branch for the worktree
        Command::new("git")
            .args(["branch", "feature"])
            .current_dir(main_path)
            .output()
            .unwrap();

        // Create worktree in a sibling directory
        let worktree_dir = TempDir::new().unwrap();
        let worktree_path = worktree_dir.path().join("feature-worktree");

        let output = Command::new("git")
            .args([
                "worktree",
                "add",
                worktree_path.to_str().unwrap(),
                "feature",
            ])
            .current_dir(main_path)
            .output()
            .unwrap();

        if !output.status.success() {
            // Skip test if git worktree not supported (old git version)
            eprintln!("Skipping worktree test: git worktree not available");
            return;
        }

        // Verify .git is a file (not directory) in worktree
        let git_path = worktree_path.join(".git");
        assert!(git_path.exists(), "Worktree should have .git");
        assert!(
            git_path.is_file(),
            "Worktree .git should be a file, not directory"
        );

        // find_git_root should work from worktree
        let root = super::find_git_root(&worktree_path);
        assert!(root.is_some(), "Should find git root from worktree");

        let worktree_canon = worktree_path.canonicalize().unwrap();
        let found_canon = root.unwrap().canonicalize().unwrap();
        assert_eq!(
            found_canon, worktree_canon,
            "Should return worktree path as root"
        );

        // Cleanup worktree
        let _ = Command::new("git")
            .args([
                "worktree",
                "remove",
                "--force",
                worktree_path.to_str().unwrap(),
            ])
            .current_dir(main_path)
            .output();
    }

    #[test]
    #[serial]
    fn test_head_commit() {
        let (_temp_dir, repo) = create_test_repo();
        let head = repo.head_commit().unwrap();
        assert_eq!(head.len(), 40); // SHA-1 hash length
    }

    #[test]
    #[serial]
    fn test_resolve_head() {
        let (_temp_dir, repo) = create_test_repo();
        let head = repo.resolve_ref("HEAD").unwrap();
        assert_eq!(head.len(), 40);
    }

    #[test]
    #[serial]
    fn test_get_commit_info() {
        let (_temp_dir, repo) = create_test_repo();
        let info = repo.get_commit_info("HEAD").unwrap();
        assert_eq!(info.author, "Test User");
        assert_eq!(info.message, "Initial commit");
        assert_eq!(info.short_hash.len(), 7);
    }

    #[test]
    #[serial]
    fn test_log() {
        let (_temp_dir, repo) = create_test_repo();
        let commits = repo.log(None, 10).unwrap();
        assert_eq!(commits.len(), 1);
        assert_eq!(commits[0].message, "Initial commit");
    }

    #[test]
    #[serial]
    fn test_file_content_at() {
        let (_temp_dir, repo) = create_test_repo();
        let content = repo.file_content_at("HEAD", Path::new("main.ts")).unwrap();
        assert_eq!(content, "export function main() {}");
    }

    #[test]
    #[serial]
    fn test_list_files_at() {
        let (_temp_dir, repo) = create_test_repo();
        let files = repo.list_files_at("HEAD").unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0], PathBuf::from("main.ts"));
    }

    #[test]
    #[serial]
    fn test_changed_files() {
        let (temp_dir, repo) = create_test_repo();
        let path = temp_dir.path();

        // Make another commit with a new file
        std::fs::write(path.join("utils.ts"), "export function add() {}").unwrap();
        Command::new("git")
            .args(["add", "."])
            .current_dir(path)
            .output()
            .unwrap();
        Command::new("git")
            .args(["commit", "-m", "Add utils"])
            .current_dir(path)
            .output()
            .unwrap();

        let changes = repo.changed_files("HEAD~1", "HEAD").unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].status, ChangeStatus::Added);
        assert_eq!(changes[0].new_path, Some(PathBuf::from("utils.ts")));
    }

    #[test]
    fn test_git_error_display_not_a_repository() {
        let err = GitError::NotARepository("/some/path".to_string());
        assert_eq!(format!("{}", err), "not a git repository: /some/path");
    }

    #[test]
    fn test_git_error_display_ref_not_found() {
        let err = GitError::RefNotFound("main".to_string());
        assert_eq!(format!("{}", err), "reference not found: main");
    }

    #[test]
    fn test_git_error_display_operation_failed() {
        let err = GitError::OperationFailed("something went wrong".to_string());
        assert_eq!(
            format!("{}", err),
            "git operation failed: something went wrong"
        );
    }

    #[test]
    fn test_git_error_display_io_error() {
        let io_err = std::io::Error::new(std::io::ErrorKind::NotFound, "file not found");
        let err = GitError::IoError(io_err);
        assert!(format!("{}", err).contains("IO error"));
    }

    #[test]
    fn test_git_error_from_io_error() {
        let io_err = std::io::Error::new(std::io::ErrorKind::NotFound, "file not found");
        let git_err: GitError = io_err.into();
        assert!(matches!(git_err, GitError::IoError(_)));
    }

    #[test]
    fn test_changed_file_path_new_path() {
        let file = ChangedFile {
            old_path: Some(PathBuf::from("old.ts")),
            new_path: Some(PathBuf::from("new.ts")),
            status: ChangeStatus::Renamed,
        };
        assert_eq!(file.path(), Some(Path::new("new.ts")));
    }

    #[test]
    fn test_changed_file_path_old_path_only() {
        let file = ChangedFile {
            old_path: Some(PathBuf::from("deleted.ts")),
            new_path: None,
            status: ChangeStatus::Deleted,
        };
        assert_eq!(file.path(), Some(Path::new("deleted.ts")));
    }

    #[test]
    fn test_changed_file_path_none() {
        let file = ChangedFile {
            old_path: None,
            new_path: None,
            status: ChangeStatus::Modified,
        };
        assert!(file.path().is_none());
    }

    #[test]
    #[serial]
    fn test_resolve_ref_nonexistent() {
        let (_temp_dir, repo) = create_test_repo();
        let result = repo.resolve_ref("nonexistent-branch");
        assert!(matches!(result, Err(GitError::RefNotFound(_))));
    }

    #[test]
    #[serial]
    fn test_resolve_ref_with_commit_hash() {
        let (_temp_dir, repo) = create_test_repo();
        let head = repo.head_commit().unwrap();
        let resolved = repo.resolve_ref(&head).unwrap();
        assert_eq!(resolved, head);
    }

    #[test]
    #[serial]
    fn test_log_with_file_filter() {
        let (temp_dir, repo) = create_test_repo();
        let path = temp_dir.path();

        // Create another file and commit
        std::fs::write(path.join("utils.ts"), "export const x = 1;").unwrap();
        Command::new("git")
            .args(["add", "."])
            .current_dir(path)
            .output()
            .unwrap();
        Command::new("git")
            .args(["commit", "-m", "Add utils"])
            .current_dir(path)
            .output()
            .unwrap();

        // Log for main.ts should only show initial commit
        let commits = repo.log(Some(Path::new("main.ts")), 10).unwrap();
        assert_eq!(commits.len(), 1);
        assert_eq!(commits[0].message, "Initial commit");

        // Log for utils.ts should only show second commit
        let commits = repo.log(Some(Path::new("utils.ts")), 10).unwrap();
        assert_eq!(commits.len(), 1);
        assert_eq!(commits[0].message, "Add utils");
    }

    #[test]
    #[serial]
    fn test_log_limit() {
        let (temp_dir, repo) = create_test_repo();
        let path = temp_dir.path();

        // Create multiple commits
        for i in 1..5 {
            std::fs::write(path.join("main.ts"), format!("version {}", i)).unwrap();
            Command::new("git")
                .args(["add", "."])
                .current_dir(path)
                .output()
                .unwrap();
            Command::new("git")
                .args(["commit", "-m", &format!("Commit {}", i)])
                .current_dir(path)
                .output()
                .unwrap();
        }

        // Limit should work
        let commits = repo.log(None, 2).unwrap();
        assert_eq!(commits.len(), 2);
    }

    #[test]
    #[serial]
    fn test_file_content_at_nonexistent() {
        let (_temp_dir, repo) = create_test_repo();
        let result = repo.file_content_at("HEAD", Path::new("nonexistent.ts"));
        assert!(result.is_err());
    }

    #[test]
    #[serial]
    fn test_changed_files_modified() {
        let (temp_dir, repo) = create_test_repo();
        let path = temp_dir.path();

        // Modify existing file
        std::fs::write(path.join("main.ts"), "export function main() { return 1; }").unwrap();
        Command::new("git")
            .args(["add", "."])
            .current_dir(path)
            .output()
            .unwrap();
        Command::new("git")
            .args(["commit", "-m", "Modify main"])
            .current_dir(path)
            .output()
            .unwrap();

        let changes = repo.changed_files("HEAD~1", "HEAD").unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].status, ChangeStatus::Modified);
    }

    #[test]
    #[serial]
    fn test_changed_files_deleted() {
        let (temp_dir, repo) = create_test_repo();
        let path = temp_dir.path();

        // Delete file
        std::fs::remove_file(path.join("main.ts")).unwrap();
        Command::new("git")
            .args(["add", "."])
            .current_dir(path)
            .output()
            .unwrap();
        Command::new("git")
            .args(["commit", "-m", "Delete main"])
            .current_dir(path)
            .output()
            .unwrap();

        let changes = repo.changed_files("HEAD~1", "HEAD").unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].status, ChangeStatus::Deleted);
    }

    #[test]
    #[serial]
    fn test_commit_info_fields() {
        let (_temp_dir, repo) = create_test_repo();
        let info = repo.get_commit_info("HEAD").unwrap();

        // Verify all fields are populated
        assert!(!info.hash.is_empty());
        assert_eq!(info.short_hash.len(), 7);
        assert_eq!(info.author, "Test User");
        assert_eq!(info.author_email, "test@test.com");
        assert!(!info.date.is_empty());
        assert!(info.timestamp > 0);
        assert!(!info.message.is_empty());
        assert!(!info.message_full.is_empty());
    }

    #[test]
    #[serial]
    fn test_list_files_at_multiple() {
        let (temp_dir, repo) = create_test_repo();
        let path = temp_dir.path();

        // Create additional files and commit
        std::fs::create_dir(path.join("src")).unwrap();
        std::fs::write(path.join("src/utils.ts"), "export const x = 1;").unwrap();
        std::fs::write(path.join("config.json"), "{}").unwrap();
        Command::new("git")
            .args(["add", "."])
            .current_dir(path)
            .output()
            .unwrap();
        Command::new("git")
            .args(["commit", "-m", "Add files"])
            .current_dir(path)
            .output()
            .unwrap();

        let files = repo.list_files_at("HEAD").unwrap();
        assert_eq!(files.len(), 3);
    }

    #[test]
    fn test_change_status_equality() {
        assert_eq!(ChangeStatus::Added, ChangeStatus::Added);
        assert_ne!(ChangeStatus::Added, ChangeStatus::Deleted);
        assert_eq!(ChangeStatus::Modified, ChangeStatus::Modified);
        assert_eq!(ChangeStatus::Renamed, ChangeStatus::Renamed);
        assert_eq!(ChangeStatus::Copied, ChangeStatus::Copied);
    }

    fn git_worktree_list(repo_path: &Path) -> String {
        let output = Command::new("git")
            .args(["worktree", "list", "--porcelain"])
            .current_dir(repo_path)
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout).to_string()
    }

    fn git_blob_oid(repo_path: &Path, spec: &str) -> String {
        let output = Command::new("git")
            .args(["rev-parse", spec])
            .current_dir(repo_path)
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    fn git_hash_object(file: &Path) -> String {
        let output = Command::new("git")
            .args(["hash-object"])
            .arg(file)
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    /// W5-02: `--since <ref>` baseline is an exported tree, not a git worktree.
    /// File hashes of the export must match the blobs at that ref.
    #[test]
    #[serial]
    fn w5_02_diff_since_ref_uses_export_tree() {
        let (temp_dir, repo) = create_test_repo();
        let path = temp_dir.path();
        let first_oid = repo.resolve_ref("HEAD").unwrap();

        std::fs::create_dir_all(path.join("nested")).unwrap();
        std::fs::write(path.join("nested/leaf.ts"), "export const leaf = 1;\n").unwrap();
        Command::new("git")
            .args(["add", "."])
            .current_dir(path)
            .output()
            .unwrap();
        Command::new("git")
            .args(["commit", "-m", "Add nested leaf"])
            .current_dir(path)
            .output()
            .unwrap();

        std::fs::write(
            path.join("main.ts"),
            "export function main() { return 2; }\n",
        )
        .unwrap();
        Command::new("git")
            .args(["add", "."])
            .current_dir(path)
            .output()
            .unwrap();
        Command::new("git")
            .args(["commit", "-m", "Change main"])
            .current_dir(path)
            .output()
            .unwrap();

        let before = git_worktree_list(path);
        let cache = temp_dir.path().join("export-cache");
        let exported = repo
            .export_tree(&first_oid, &cache)
            .expect("export_tree should materialize the ref without a worktree");

        let after = git_worktree_list(path);
        assert_eq!(
            before, after,
            "export_tree must not register a git worktree; before={before:?} after={after:?}"
        );
        assert!(
            !after.contains(&exported.display().to_string()),
            "exported path must not appear in git worktree list: {after}"
        );
        assert!(
            !exported.join(".git").exists(),
            "export must be a plain tree, not a git checkout"
        );

        let expected_main = git_blob_oid(path, &format!("{first_oid}:main.ts"));
        let actual_main = git_hash_object(&exported.join("main.ts"));
        assert_eq!(
            actual_main, expected_main,
            "exported main.ts blob hash must match the tree at {first_oid}"
        );
        assert_eq!(
            std::fs::read_to_string(exported.join("main.ts")).unwrap(),
            "export function main() {}",
            "export must reflect the ref tree, not later commits"
        );
        assert!(
            !exported.join("nested/leaf.ts").exists(),
            "files added after the ref must not appear in the export"
        );

        let reused = repo.export_tree(&first_oid, &cache).unwrap();
        assert_eq!(
            reused, exported,
            "complete export of the same oid is reused"
        );
    }

    #[test]
    fn tree_entry_paths_must_be_plain_names() {
        assert!(validate_tree_entry_path(Path::new("src/main.rs")).is_ok());
        assert!(validate_tree_entry_path(Path::new("../escape")).is_err());
        assert!(validate_tree_entry_path(Path::new("a/../../b")).is_err());
        assert!(validate_tree_entry_path(Path::new("/etc/passwd")).is_err());
        assert!(validate_tree_entry_path(Path::new(".git/config")).is_err());
        assert!(validate_tree_entry_path(Path::new("")).is_err());
    }

    #[test]
    fn symlink_targets_must_stay_inside_the_export() {
        assert!(symlink_target_stays_inside(
            Path::new("a/link"),
            "../main.ts"
        ));
        assert!(symlink_target_stays_inside(
            Path::new("link"),
            "./src/lib.rs"
        ));
        assert!(!symlink_target_stays_inside(
            Path::new("link"),
            "../outside"
        ));
        assert!(!symlink_target_stays_inside(
            Path::new("a/b/link"),
            "../../../x"
        ));
        assert!(!symlink_target_stays_inside(
            Path::new("link"),
            "/etc/passwd"
        ));
        assert!(!symlink_target_stays_inside(Path::new("link"), ""));
    }

    #[cfg(unix)]
    #[test]
    fn export_never_writes_below_a_symlinked_directory() {
        let dest = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        std::os::unix::fs::symlink(outside.path(), dest.path().join("linked")).unwrap();
        let err = ensure_dirs_without_symlinks(dest.path(), Path::new("linked/sub"))
            .expect_err("symlinked ancestor must be refused");
        assert!(err.to_string().contains("symlinked directory"), "{err}");
        assert!(!outside.path().join("sub").exists());

        // A pre-existing symlink at the target is replaced, never followed.
        let target = outside.path().join("victim");
        std::fs::write(&target, "original").unwrap();
        let entry = dest.path().join("entry");
        std::os::unix::fs::symlink(&target, &entry).unwrap();
        remove_existing_entry(&entry).unwrap();
        write_new_file(&entry, b"exported").unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "original");
        assert_eq!(std::fs::read_to_string(&entry).unwrap(), "exported");
    }

    /// The chain escape the purely lexical check cannot see: `p/q/x -> ../..`
    /// stays inside lexically (resolves to the export root), and `p/q/y ->
    /// x/..` stays inside lexically (`p/q`), yet resolving `y` through the
    /// real link `x` lands on the *parent of the export root*. Post-install
    /// revalidation must disqualify `y` (and any link that merely passes
    /// through another link) while keeping confined links alive.
    #[cfg(unix)]
    #[test]
    fn export_link_revalidation_closes_symlink_chain_escape() {
        let dest = TempDir::new().unwrap();
        let root = dest.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("p/q")).unwrap();
        std::fs::write(root.join("p/file.txt"), "inside").unwrap();
        std::os::unix::fs::symlink("../..", root.join("p/q/x")).unwrap();
        std::os::unix::fs::symlink("x/..", root.join("p/q/y")).unwrap();
        std::os::unix::fs::symlink("../file.txt", root.join("p/q/ok")).unwrap();

        // Both escaping targets pass the lexical pre-check...
        assert!(symlink_target_stays_inside(Path::new("p/q/x"), "../.."));
        assert!(symlink_target_stays_inside(Path::new("p/q/y"), "x/.."));

        // ...but only the confined link survives revalidation.
        let parent = root.join("p/q");
        assert!(!export_link_resolves_inside(
            &root,
            &parent,
            Path::new("x/..")
        ));
        assert!(export_link_resolves_inside(
            &root,
            &parent,
            Path::new("../file.txt")
        ));
        // A `..` that would climb past the export root is refused even
        // without a chain.
        assert!(!export_link_resolves_inside(
            &root,
            &root,
            Path::new("../outside")
        ));
    }

    #[cfg(unix)]
    #[test]
    fn export_tree_skips_escaping_symlinks_and_keeps_contained_ones() {
        let (temp_dir, repo) = create_test_repo();
        let path = temp_dir.path();
        std::os::unix::fs::symlink("main.ts", path.join("inside")).unwrap();
        std::os::unix::fs::symlink("../../outside", path.join("escape")).unwrap();
        std::os::unix::fs::symlink("/etc/hosts", path.join("absolute")).unwrap();
        Command::new("git")
            .args(["add", "."])
            .current_dir(path)
            .output()
            .unwrap();
        Command::new("git")
            .args(["commit", "-m", "links"])
            .current_dir(path)
            .output()
            .unwrap();
        let head = repo.resolve_ref("HEAD").unwrap();
        let cache = TempDir::new().unwrap();
        let exported = repo.export_tree(&head, cache.path()).expect("export");
        assert!(
            std::fs::symlink_metadata(exported.join("inside"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(std::fs::symlink_metadata(exported.join("escape")).is_err());
        assert!(std::fs::symlink_metadata(exported.join("absolute")).is_err());
        assert!(exported.join("main.ts").is_file());
    }

    #[test]
    #[serial]
    fn test_create_and_remove_worktree() {
        let (temp_dir, repo) = create_test_repo();
        let path = temp_dir.path();

        // Create initial commit (we're on a default branch)
        let current_branch = Command::new("git")
            .args(["rev-parse", "--abbrev-ref", "HEAD"])
            .current_dir(path)
            .output()
            .unwrap();
        let current_branch = String::from_utf8_lossy(&current_branch.stdout)
            .trim()
            .to_string();

        // Create a new branch from current
        Command::new("git")
            .args(["branch", "test-branch"])
            .current_dir(path)
            .output()
            .unwrap();

        // Add a commit on the new branch
        Command::new("git")
            .args(["checkout", "test-branch"])
            .current_dir(path)
            .output()
            .unwrap();

        std::fs::write(path.join("branch.ts"), "export const test = 1;").unwrap();
        Command::new("git")
            .args(["add", "."])
            .current_dir(path)
            .output()
            .unwrap();
        Command::new("git")
            .args(["commit", "-m", "Add branch file"])
            .current_dir(path)
            .output()
            .unwrap();

        // Go back to original branch
        Command::new("git")
            .args(["checkout", &current_branch])
            .current_dir(path)
            .output()
            .unwrap();

        // Create worktree
        let worktree_path = temp_dir.path().join("test-worktree");
        let result = repo.create_worktree("test-branch", &worktree_path);
        assert!(result.is_ok(), "Failed to create worktree: {:?}", result);

        // Verify worktree exists and has the branch file
        assert!(worktree_path.exists());
        assert!(worktree_path.join("branch.ts").exists());

        // Remove worktree
        let result = repo.remove_worktree(&worktree_path);
        assert!(result.is_ok(), "Failed to remove worktree: {:?}", result);
    }

    #[test]
    #[serial]
    fn test_create_worktree_nonexistent_branch() {
        let (temp_dir, repo) = create_test_repo();
        let worktree_path = temp_dir.path().join("test-worktree");

        // Try to create worktree for non-existent branch
        let result = repo.create_worktree("nonexistent-branch", &worktree_path);
        assert!(result.is_err());
    }

    fn create_rust_test_repo() -> (TempDir, GitRepo) {
        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path();

        // Initialize git repo
        Command::new("git")
            .args(["init"])
            .current_dir(path)
            .output()
            .unwrap();

        // Configure git user
        Command::new("git")
            .args(["config", "user.email", "test@test.com"])
            .current_dir(path)
            .output()
            .unwrap();
        Command::new("git")
            .args(["config", "user.name", "Test User"])
            .current_dir(path)
            .output()
            .unwrap();

        // Create initial Rust file and commit
        let rust_content = r#"
pub fn hello() {
    println!("Hello");
}

struct Point {
    x: i32,
    y: i32,
}

impl Point {
    fn new(x: i32, y: i32) -> Self {
        Self { x, y }
    }
}
"#;
        std::fs::write(path.join("lib.rs"), rust_content).unwrap();
        Command::new("git")
            .args(["add", "."])
            .current_dir(path)
            .output()
            .unwrap();
        Command::new("git")
            .args(["commit", "-m", "Initial Rust commit"])
            .current_dir(path)
            .output()
            .unwrap();

        let repo = GitRepo::discover(path).unwrap();
        (temp_dir, repo)
    }

    #[test]
    #[serial]
    fn test_blame_file() {
        let (_temp_dir, repo) = create_test_repo();
        let entries = repo.blame_file(Path::new("main.ts")).unwrap();

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].line, 1);
        assert_eq!(entries[0].author, "Test User");
        assert_eq!(entries[0].content, "export function main() {}");
    }

    #[test]
    #[serial]
    fn test_symbol_blame_rust() {
        let (_temp_dir, repo) = create_rust_test_repo();
        let result = repo.symbol_blame_rust(Path::new("lib.rs")).unwrap();

        assert_eq!(result.language, "rust");
        assert_eq!(result.path, "lib.rs");

        // Should find: fn hello, struct Point, impl Point, fn new
        assert!(result.symbols.len() >= 3);

        // Find the hello function
        let hello_fn = result
            .symbols
            .iter()
            .find(|s| s.name == "hello" && s.kind == "fn");
        assert!(hello_fn.is_some());
        let hello_fn = hello_fn.unwrap();
        assert_eq!(hello_fn.introduced_by.author, "Test User");

        // Find the Point struct
        let point_struct = result
            .symbols
            .iter()
            .find(|s| s.name == "Point" && s.kind == "struct");
        assert!(point_struct.is_some());
    }

    #[test]
    #[serial]
    fn test_blame_entry_fields() {
        let (_temp_dir, repo) = create_test_repo();
        let entries = repo.blame_file(Path::new("main.ts")).unwrap();

        let entry = &entries[0];
        assert!(!entry.commit_hash.is_empty());
        assert_eq!(entry.short_hash.len(), 7);
        assert!(!entry.date.is_empty());
    }

    #[test]
    fn test_symbol_blame_serde() {
        let symbol = SymbolBlame {
            name: "test_fn".to_string(),
            kind: "fn".to_string(),
            start_line: 1,
            end_line: 5,
            introduced_by: CommitInfo {
                hash: "abc123".to_string(),
                short_hash: "abc123".to_string(),
                author: "Test".to_string(),
                author_email: "test@test.com".to_string(),
                date: "2025-01-01T00:00:00Z".to_string(),
                timestamp: 0,
                message: "Test".to_string(),
                message_full: "Test".to_string(),
            },
            last_modified_by: None,
        };

        let json = serde_json::to_string(&symbol).unwrap();
        let parsed: SymbolBlame = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.name, "test_fn");
        assert_eq!(parsed.kind, "fn");
    }
}
