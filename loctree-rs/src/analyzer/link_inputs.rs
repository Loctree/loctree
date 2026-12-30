//! Observations made by the resolvers, including failed lookups. A cached
//! answer remains usable only while the same probes return the same results.

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Probe {
    Exists,
    File,
    Directory,
    Symlink,
    Canonical,
    PythonServices,
    PythonNamespace,
    PythonSuffix,
    DominantLanguage,
    CargoMembers(String),
    ViteConfigs,
    SvelteConfigs,
    RustFiles,
    AboveTsconfig,
    AboveCargo,
    Text,
    Stamp,
    CaseFile,
    CaseDirectory,
    /// The extensions found beside this name.
    Extensions,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkInputs {
    // Relative to the scan root when possible. This also keeps probes for
    // missing higher-priority candidates, including files outside the index.
    observations: Vec<(PathBuf, Probe, Option<String>)>,
}

type Observations = HashMap<(PathBuf, Probe), Option<String>>;

thread_local! {
    static CAPTURE: RefCell<Option<(bool, Observations)>> = const { RefCell::new(None) };
    static ROOT: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
    // Lives as long as one scan of a root. What it says is recorded, and the
    // records are checked against the disk before the scan is published.
    static LISTINGS: RefCell<HashMap<PathBuf, Listing>> = RefCell::new(HashMap::new());
}

/// Names in a directory, folded so that a file system which ignores case
/// cannot hide a match.
enum Listing {
    Missing,
    Names {
        canonical: PathBuf,
        folded: Vec<String>,
    },
    Unknown,
}

impl Listing {
    fn read(dir: &Path) -> Self {
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Self::Missing,
            Err(_) => return Self::Unknown,
        };
        let Ok(canonical) = dir.canonicalize() else {
            return Self::Unknown;
        };
        let mut folded = Vec::new();
        for entry in entries {
            // Other alphabets have folding rules of their own.
            let Some(name) = entry
                .ok()
                .and_then(|entry| entry.file_name().into_string().ok())
                .filter(|name| name.is_ascii())
            else {
                return Self::Unknown;
            };
            folded.push(name.to_ascii_lowercase());
        }
        folded.sort_unstable();
        Self::Names { canonical, folded }
    }

    fn extensions(&self, root: &Path, prefix: &str) -> Option<String> {
        match self {
            Self::Missing => Some(String::new()),
            Self::Unknown => None,
            Self::Names { canonical, folded } => canonical.starts_with(root).then(|| {
                let first = folded.partition_point(|name| name.as_str() < prefix);
                let mut found: Vec<_> = folded[first..]
                    .iter()
                    .map_while(|name| name.strip_prefix(prefix))
                    .filter(|extension| !extension.contains('.'))
                    .collect();
                found.dedup();
                found.join(".")
            }),
        }
    }
}

/// Extensions with which `path` may exist, in lower case and separated by
/// dots. `None` when the directory gives no certain answer.
fn extensions_of(
    path: &Path,
    root: &Path,
    listings: &mut HashMap<PathBuf, Listing>,
) -> Option<String> {
    let dir = path.parent()?;
    let name = path.file_name()?.to_str()?;
    // `a/.` and `a/` also have the file name `a`, but not that spelling.
    if !name.is_ascii()
        || !path
            .as_os_str()
            .as_encoded_bytes()
            .ends_with(name.as_bytes())
    {
        return None;
    }
    let prefix = format!("{}.", name.to_ascii_lowercase());
    listings
        .entry(dir.to_owned())
        .or_insert_with(|| Listing::read(dir))
        .extensions(root, &prefix)
}

/// One observation in place of a lookup for every known extension. An
/// extension that is not listed is certainly missing.
pub(super) fn possible_extensions(path: &Path, root: &Path) -> Option<String> {
    CAPTURE.with(|slot| slot.borrow().is_some().then_some(()))?;
    let found = LISTINGS.with(|listings| extensions_of(path, root, &mut listings.borrow_mut()))?;
    record(path, Probe::Extensions, || Some(found.clone()));
    Some(found)
}

pub(super) fn project_root() -> Option<PathBuf> {
    ROOT.with(|root| root.borrow().clone())
}

pub(super) struct ProjectCapture {
    previous_root: Option<PathBuf>,
    capture: Option<Capture>,
}

impl ProjectCapture {
    pub(super) fn begin(root: &Path) -> Self {
        forget_listings();
        Self {
            previous_root: ROOT.with(|slot| slot.replace(Some(root.to_owned()))),
            capture: Some(Capture::begin(false)),
        }
    }

    pub(super) fn finish(mut self) -> LinkInputs {
        self.capture
            .take()
            .expect("active project capture")
            .finish()
    }
}

impl Drop for ProjectCapture {
    fn drop(&mut self) {
        ROOT.with(|slot| slot.replace(self.previous_root.take()));
        forget_listings();
    }
}

pub(super) fn capturing_file() -> bool {
    CAPTURE.with(|slot| slot.borrow().as_ref().is_some_and(|(file, _)| *file))
}

pub(super) fn capture<T>(f: impl FnOnce() -> T) -> (T, LinkInputs) {
    if CAPTURE.with(|slot| slot.borrow().is_none()) {
        return (f(), LinkInputs::default());
    }
    let (result, inputs) = capture_isolated(f);
    inputs.add_to_capture();
    (result, inputs)
}

pub(super) fn capture_isolated<T>(f: impl FnOnce() -> T) -> (T, LinkInputs) {
    let capture = Capture::begin(true);
    let result = f();
    (result, capture.finish())
}

fn forget_listings() {
    LISTINGS.with(|listings| listings.borrow_mut().clear());
}

fn forget_listings_outside_a_scan() {
    if project_root().is_none() {
        forget_listings();
    }
}

struct Capture {
    previous: Option<Option<(bool, Observations)>>,
}

impl Capture {
    fn begin(file: bool) -> Self {
        forget_listings_outside_a_scan();
        Self {
            previous: Some(CAPTURE.with(|slot| slot.replace(Some((file, HashMap::new()))))),
        }
    }

    fn finish(mut self) -> LinkInputs {
        let captured = self.restore().map(|(_, rows)| rows).unwrap_or_default();
        LinkInputs {
            observations: captured
                .into_iter()
                .map(|((path, probe), value)| (path, probe, value))
                .collect(),
        }
    }

    fn restore(&mut self) -> Option<(bool, Observations)> {
        forget_listings_outside_a_scan();
        self.previous
            .take()
            .and_then(|previous| CAPTURE.with(|slot| slot.replace(previous)))
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.restore();
    }
}

impl LinkInputs {
    pub(super) fn replay_for_file(&self) {
        if capturing_file() {
            self.add_to_capture();
        }
    }

    fn add_to_capture(&self) {
        CAPTURE.with(|slot| {
            if let Some((_, active)) = slot.borrow_mut().as_mut() {
                for (path, probe, value) in &self.observations {
                    active
                        .entry((path.clone(), probe.clone()))
                        .or_insert_with(|| value.clone());
                }
            }
        });
    }

    /// `spelling` is the root as the caller wrote it, for example `/var/app`
    /// where `root` is `/private/var/app`. Both name the same project.
    pub(super) fn relative_to(mut self, root: &Path, spelling: &Path) -> Self {
        self.observations.retain_mut(|(path, probe, value)| {
            let is_case = matches!(probe, Probe::CaseDirectory | Probe::CaseFile);
            let lookup = if is_case {
                path.parent()
            } else if matches!(probe, Probe::Text) || probe.is_directory_fact() {
                Some(path.as_path())
            } else {
                None
            };
            if lookup
                .and_then(|path| path.canonicalize().ok())
                .is_some_and(|target| !target.starts_with(root))
            {
                // The root exists by definition, so the spelling of its own
                // name and of the directories above it is not an input.
                if is_case
                    && path
                        .canonicalize()
                        .is_ok_and(|target| root.starts_with(target))
                {
                    return false;
                }
                // Out-of-root lookups can only request a metadata check on
                // reuse. Watch the target, not everything next to it.
                *probe = Probe::Stamp;
                *value = file_stamp(path);
            }
            if let Ok(relative) = path
                .strip_prefix(root)
                .or_else(|_| path.strip_prefix(spelling))
            {
                *path = relative.to_path_buf();
            }
            if *probe == Probe::Canonical
                && let Some(target) = value
                && let Ok(relative) = Path::new(target.as_str()).strip_prefix(root)
            {
                *target = relative.to_string_lossy().into_owned();
            }
            true
        });
        self.observations.sort_unstable();
        self.observations.dedup();
        self
    }

    pub(crate) fn is_portable(&self) -> bool {
        self.observations.iter().all(|(path, probe, value)| {
            path.is_relative()
                && *probe != Probe::Stamp
                && (!matches!(
                    probe,
                    Probe::Canonical | Probe::AboveTsconfig | Probe::AboveCargo
                ) || value
                    .as_deref()
                    .is_none_or(|target| Path::new(target).is_relative()))
        })
    }

    pub(super) fn context_key(&self) -> String {
        digest(&serde_json::to_vec(self).expect("resolver observations serialize"))
    }
}

/// Each distinct path/operation is probed only once per validation. Runtime
/// resolver caches use a different lifetime and never serve the validator.
#[derive(Default)]
pub(crate) struct LinkInputCheck {
    values: HashMap<(PathBuf, Probe), Option<String>>,
    directories: HashMap<PathBuf, std::collections::HashSet<std::ffi::OsString>>,
    listings: HashMap<PathBuf, Listing>,
}

impl LinkInputCheck {
    pub(crate) fn verified_text(&mut self, path: PathBuf, digest: &str) {
        if !digest.is_empty() {
            self.values
                .insert((path, Probe::Text), Some(digest.to_owned()));
        }
    }

    pub(crate) fn matches(&mut self, root: &Path, inputs: &LinkInputs) -> bool {
        inputs.observations.iter().all(|(path, probe, expected)| {
            let path = root.join(path);
            let value = self
                .values
                .entry((path.clone(), probe.clone()))
                .or_insert_with(|| {
                    match probe {
                        Probe::Exists => boolean(path.exists()),
                        Probe::File => boolean(path.is_file()),
                        Probe::Directory => boolean(path.is_dir()),
                        Probe::Symlink => boolean(path.is_symlink()),
                        Probe::Canonical => path
                            .canonicalize()
                            .ok()
                            .map(|value| value.to_string_lossy().into_owned()),
                        Probe::AboveTsconfig | Probe::AboveCargo => {
                            // Walk from the validated scan root, never from a cached path.
                            if path != root {
                                return None;
                            }
                            nearest_above(root, probe)
                                .map(|found| found.to_string_lossy().into_owned())
                        }
                        Probe::Stamp => file_stamp(&path),
                        Probe::Extensions => extensions_of(&path, root, &mut self.listings),
                        Probe::CaseFile | Probe::CaseDirectory => {
                            let found = if *probe == Probe::CaseFile {
                                path.is_file()
                            } else {
                                path.is_dir()
                            };
                            if !found {
                                return None;
                            }
                            let parent = path.parent()?;
                            let names =
                                self.directories
                                    .entry(parent.to_owned())
                                    .or_insert_with(|| {
                                        if !parent
                                            .canonicalize()
                                            .is_ok_and(|dir| dir.starts_with(root))
                                        {
                                            return Default::default();
                                        }
                                        entries(parent)
                                            .into_iter()
                                            .flatten()
                                            .map(|entry| entry.file_name())
                                            .collect()
                                    });
                            boolean(names.contains(path.file_name()?))
                        }
                        Probe::Text => {
                            // Cache rows are data. Never make them authority to read
                            // private or out-of-project files.
                            let canonical = path.canonicalize().ok()?;
                            if !canonical.starts_with(root) || !canonical.is_file() {
                                return None;
                            }
                            crate::fs_utils::check_source_name(&path, &canonical).ok()?;
                            fs::read_to_string(canonical)
                                .ok()
                                .map(|body| digest(body.as_bytes()))
                        }
                        probe => match path.canonicalize() {
                            Ok(dir) if dir.starts_with(root) => directory_value(&path, root, probe),
                            Ok(_) => None,
                            Err(_) if !path.exists() => missing_directory_value(probe),
                            Err(_) => None,
                        },
                    }
                });
            if *probe == Probe::Canonical {
                value.as_deref().map(Path::new)
                    == expected
                        .as_deref()
                        .map(|target| root.join(target))
                        .as_deref()
            } else {
                value.as_ref() == expected.as_ref()
            }
        })
    }
}

fn record(path: &Path, probe: Probe, value: impl FnOnce() -> Option<String>) {
    CAPTURE.with(|slot| {
        if let Some((_, active)) = slot.borrow_mut().as_mut() {
            active.entry((path.to_owned(), probe)).or_insert_with(value);
        }
    });
}

fn boolean(value: bool) -> Option<String> {
    value.then(String::new)
}

pub(super) fn exists(path: impl AsRef<Path>) -> bool {
    let path = path.as_ref();
    let value = path.exists();
    record(path, Probe::Exists, || boolean(value));
    value
}

pub(super) fn is_file(path: impl AsRef<Path>) -> bool {
    let path = path.as_ref();
    let value = path.is_file();
    record(path, Probe::File, || boolean(value));
    value
}

pub(super) fn is_dir(path: impl AsRef<Path>) -> bool {
    let path = path.as_ref();
    let value = path.is_dir();
    record(path, Probe::Directory, || boolean(value));
    value
}

pub(super) fn is_symlink(path: impl AsRef<Path>) -> bool {
    let path = path.as_ref();
    let value = path.is_symlink();
    record(path, Probe::Symlink, || boolean(value));
    value
}

pub(super) fn canonicalize(path: impl AsRef<Path>) -> io::Result<PathBuf> {
    let path = path.as_ref();
    let value = path.canonicalize();
    record(path, Probe::Canonical, || {
        value
            .as_ref()
            .ok()
            .map(|target| target.to_string_lossy().into_owned())
    });
    value
}

impl Probe {
    fn is_directory_fact(&self) -> bool {
        matches!(
            self,
            Self::PythonServices
                | Self::PythonNamespace
                | Self::PythonSuffix
                | Self::DominantLanguage
                | Self::CargoMembers(_)
                | Self::ViteConfigs
                | Self::SvelteConfigs
                | Self::RustFiles
        )
    }
}

pub(super) fn entries(path: &Path) -> io::Result<Vec<fs::DirEntry>> {
    let mut entries: Vec<_> = fs::read_dir(path)?.filter_map(Result::ok).collect();
    entries.sort_by_cached_key(fs::DirEntry::file_name);
    Ok(entries)
}

fn paths_value<'a>(dir: &Path, paths: impl IntoIterator<Item = &'a Path>) -> Option<String> {
    let mut hash = Sha256::new();
    for path in paths {
        let name = path.strip_prefix(dir).unwrap_or(path).as_os_str();
        hash.update(name.as_encoded_bytes());
        hash.update([0]);
    }
    Some(crate::snapshot::sha256_hex(hash.finalize()))
}

fn missing_directory_value(probe: &Probe) -> Option<String> {
    match probe {
        Probe::PythonNamespace | Probe::PythonSuffix | Probe::DominantLanguage => None,
        _ => paths_value(Path::new(""), std::iter::empty()),
    }
}

fn directory_value(path: &Path, root: &Path, probe: &Probe) -> Option<String> {
    use super::{cargo_manifest, resolvers, root_scan};

    match probe {
        Probe::PythonServices => paths_value(
            path,
            root_scan::python_service_roots(path)
                .iter()
                .map(PathBuf::as_path),
        ),
        Probe::PythonNamespace => {
            let (local, external) = resolvers::python_namespace_layout(path, root);
            namespace_value(path, local, &external)
        }
        Probe::PythonSuffix => boolean(resolvers::directory_has_python_suffix(path)),
        Probe::DominantLanguage => resolvers::directory_dominant_language(path),
        Probe::CargoMembers(suffix) => paths_value(
            path,
            cargo_manifest::matching_member_dirs(path, suffix)
                .iter()
                .map(PathBuf::as_path),
        ),
        Probe::ViteConfigs | Probe::SvelteConfigs => paths_value(
            path,
            resolvers::child_config_paths(path, *probe == Probe::ViteConfigs)
                .iter()
                .map(PathBuf::as_path),
        ),
        Probe::RustFiles => paths_value(
            path,
            resolvers::rust_source_names(path).iter().map(Path::new),
        ),
        _ => unreachable!("directory fact"),
    }
}

pub(super) fn observe_python_services(dir: &Path, roots: &[PathBuf]) {
    record(dir, Probe::PythonServices, || {
        paths_value(dir, roots.iter().map(PathBuf::as_path))
    });
}

fn namespace_value(dir: &Path, local: bool, external: &[PathBuf]) -> Option<String> {
    if local {
        boolean(true)
    } else if external.is_empty() {
        None
    } else {
        paths_value(dir, external.iter().map(PathBuf::as_path))
    }
}

pub(super) fn observe_python_namespace(dir: &Path, local: bool, external: &[PathBuf]) {
    record(dir, Probe::PythonNamespace, || {
        namespace_value(dir, local, external)
    });
}

pub(super) fn observe_python_suffix(dir: &Path, result: bool) {
    record(dir, Probe::PythonSuffix, || boolean(result));
}

pub(super) fn observe_dominant_language(dir: &Path, result: Option<&str>) {
    record(dir, Probe::DominantLanguage, || result.map(str::to_owned));
}

pub(super) fn observe_cargo_members(dir: &Path, suffix: &str, paths: &[PathBuf]) {
    record(dir, Probe::CargoMembers(suffix.to_owned()), || {
        paths_value(dir, paths.iter().map(PathBuf::as_path))
    });
}

pub(super) fn observe_child_configs(dir: &Path, vite: bool, paths: &[PathBuf]) {
    let probe = if vite {
        Probe::ViteConfigs
    } else {
        Probe::SvelteConfigs
    };
    record(dir, probe, || {
        paths_value(dir, paths.iter().map(PathBuf::as_path))
    });
}

pub(super) fn observe_rust_files(dir: &Path, names: &[String]) {
    record(dir, Probe::RustFiles, || {
        paths_value(dir, names.iter().map(Path::new))
    });
}

fn nearest_above(root: &Path, probe: &Probe) -> Option<PathBuf> {
    root.ancestors().skip(1).find_map(|dir| match probe {
        Probe::AboveCargo => {
            let path = dir.join("Cargo.toml");
            (path.is_file() && super::resolvers::case_exact_file(dir, "Cargo.toml")).then_some(path)
        }
        Probe::AboveTsconfig => {
            let path = dir.join("tsconfig.json");
            path.exists().then_some(path)
        }
        _ => unreachable!("ancestor lookup"),
    })
}

pub(super) fn config_above(root: &Path, cargo: bool) -> Option<PathBuf> {
    let probe = if cargo {
        Probe::AboveCargo
    } else {
        Probe::AboveTsconfig
    };
    let found = nearest_above(root, &probe);
    record(root, probe, || {
        found
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned())
    });
    found
}

pub(super) fn observe_text(path: &Path, result: &io::Result<String>) {
    record(path, Probe::Text, || {
        result.as_ref().ok().map(|text| digest(text.as_bytes()))
    });
}

pub(super) fn observe_case_exact(path: &Path, directory: bool, result: bool) {
    let probe = if directory {
        Probe::CaseDirectory
    } else {
        Probe::CaseFile
    };
    record(path, probe, || boolean(result));
}

pub(super) fn observe_directory(path: &Path) {
    record(path, Probe::Stamp, || file_stamp(path));
}

fn file_stamp(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    let time = meta
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(format!(
            "{:?}:{}:{}:{}:{}:{}",
            time,
            meta.len(),
            meta.dev(),
            meta.ino(),
            meta.ctime(),
            meta.ctime_nsec()
        ))
    }
    #[cfg(not(unix))]
    Some(format!("{:?}:{}", time, meta.len()))
}

fn digest(bytes: &[u8]) -> String {
    crate::snapshot::sha256_hex(Sha256::digest(bytes))
}

pub(super) fn read_source_file(path: impl AsRef<Path>) -> io::Result<String> {
    let path = path.as_ref();
    canonicalize(path).ok();
    let result = crate::fs_utils::read_source_file(path);
    observe_text(path, &result);
    result
}

pub(super) fn read_to_string_within(root: &Path, path: &Path) -> io::Result<String> {
    canonicalize(path).ok();
    let result = crate::fs_utils::read_to_string_within(root, path);
    if result.is_ok() {
        observe_text(path, &result);
    } else {
        observe_directory(path);
    }
    result
}

/// Source observations and the inputs to each stage that binds them.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ScanReuse {
    pub(crate) parse: LinkInputs,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) context_key: Option<String>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub(crate) root_index: usize,
    pub(crate) rust_imports: Vec<crate::types::ImportResolutionKind>,
    #[serde(default, skip_serializing_if = "super::rust::QualifiedCalls::is_empty")]
    pub(crate) qualified_calls: super::rust::QualifiedCalls,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) import_overrides: Vec<(usize, crate::types::ImportResolutionKind, Option<String>)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) command_calls: Option<Vec<crate::types::CommandRef>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) event_emits: Option<Vec<crate::types::EventRef>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) event_listens: Option<Vec<crate::types::EventRef>>,
}

fn is_zero(value: &usize) -> bool {
    *value == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn another_spelling_of_the_root_stays_portable() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap().join("real");
        fs::create_dir(&root).unwrap();
        let spelling = root.with_file_name("alias");
        std::os::unix::fs::symlink(&root, &spelling).unwrap();

        let (_, inputs) = capture_isolated(|| {
            canonicalize(&spelling).unwrap();
            exists(spelling.join("tsconfig.json"));
        });
        let inputs = inputs.relative_to(&root, &spelling);
        assert!(inputs.is_portable(), "{inputs:?}");
        assert!(LinkInputCheck::default().matches(&root, &inputs));
        fs::write(root.join("tsconfig.json"), "{}").unwrap();
        assert!(!LinkInputCheck::default().matches(&root, &inputs));
    }
}
