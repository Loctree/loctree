//! `[cache]` belongs to the user settings. A project that still has the
//! section learns about it once, in words that say what to do.

use crate::support::*;
use std::fs;
use std::path::{Path, PathBuf};

const NOTICE: &str = "Ignoring [cache]";

fn project(lab: &Lab) -> PathBuf {
    let root = lab.repo("project");
    fs::create_dir(root.join(".loctree")).unwrap();
    fs::write(
        root.join(".loctree/config.toml"),
        "[cache]\nauto_clean = false\nmax_size = \"50GB\"\n",
    )
    .unwrap();
    root
}

fn notices(ran: &Ran) -> usize {
    assert!(ran.ok(), "{}", ran.text());
    assert!(!ran.out.contains(NOTICE), "mixed into the answer");
    ran.err.matches(NOTICE).count()
}

#[test]
fn a_command_mentions_an_ignored_cache_section_at_most_once() {
    let lab = Lab::new();
    let root = project(&lab);
    let counts: Vec<_> = [
        &["scan"][..],
        &["find", "deadOne"],
        &["slice", "src/a.ts"],
        &["context", "--no-aicx"],
    ]
    .into_iter()
    .map(|args| (args[0], notices(&lab.run(&root, args))))
    .collect();
    assert_eq!(counts[0].1.min(1), 1, "the scan has to say it: {counts:?}");
    assert!(counts.iter().all(|(_, count)| *count <= 1), "{counts:?}");
}

#[test]
fn the_ignored_cache_section_is_not_mentioned_at_every_command() {
    let lab = Lab::new();
    let root = project(&lab);
    assert!(notices(&lab.run(&root, &["scan"])) > 0);
    let again = lab.run(&root, &["find", "deadOne"]);
    assert_eq!(notices(&again), 0, "{}", again.err);
}

#[test]
fn the_notice_about_a_cache_section_names_the_file_to_use_instead() {
    let lab = Lab::new();
    let root = project(&lab);
    let ran = lab.run(&root, &["scan"]);
    let user = lab.path("home").join(".loctree/config.toml");
    let named =
        ran.err.contains(&*user.to_string_lossy()) || ran.err.contains("~/.loctree/config.toml");
    assert!(named, "{}", ran.err);
    assert!(ran.err.contains("Automatic cache cleaning is enabled"));
    assert!(ran.err.contains("8GB") && ran.err.contains("7d"));
}

#[test]
fn a_changed_cache_section_rearms_only_its_projects_notice() {
    let lab = Lab::new();
    let root = project(&lab);
    let other = lab.repo("other");
    let relative = ".loctree/config.toml";
    let path = root.join(relative);
    fs::create_dir(other.join(".loctree")).unwrap();
    fs::copy(&path, other.join(relative)).unwrap();
    let run = |project: &Path| notices(&lab.run(project, &["find", "deadOne"]));
    assert_eq!(run(&root), 1);
    assert_eq!(run(&other), 1);

    let table = fs::read_to_string(&path).unwrap();
    fs::write(&path, format!("library_mode = false\n{table}")).unwrap();
    assert_eq!(run(&root), 0);

    fs::write(&path, table.replace("50GB", "60GB")).unwrap();
    assert_eq!(run(&root), 1);
    assert_eq!(run(&root), 0);
    assert_eq!(run(&other), 0);

    fs::write(&path, &table).unwrap();
    assert_eq!(run(&root), 1);
    fs::remove_file(&path).unwrap();
    assert_eq!(run(&root), 0);
    fs::write(&path, &table).unwrap();
    assert_eq!(run(&root), 1);
}

#[test]
fn the_notice_describes_the_selected_users_settings() {
    let lab = Lab::new();
    let root = project(&lab);
    let config_dir = lab.path("settings");
    fs::create_dir(&config_dir).unwrap();
    let user_config = config_dir.join("config.toml");
    fs::write(&user_config, "[cache]\nauto_clean = false\n").unwrap();
    let ran = lab.run_with(&root, &["scan"], &[("LOCTREE_CONFIG_DIR", &config_dir)]);
    assert_eq!(notices(&ran), 1);
    assert!(ran.err.contains(&*user_config.to_string_lossy()));
    assert!(ran.err.contains("Automatic cache cleaning is disabled"));
}

/// The section in the user settings applies, also where a project has one.
#[test]
fn a_cache_section_in_the_user_settings_gives_no_notice() {
    let lab = Lab::new();
    let root = lab.repo("project");
    let user = lab.path("home").join(".loctree");
    fs::create_dir(&user).unwrap();
    let text = "[cache]\nauto_clean = false\n";
    fs::write(user.join("config.toml"), text).unwrap();
    assert_eq!(notices(&lab.run(&root, &["scan"])), 0);
    let written = fs::read_to_string(Path::new(&user).join("config.toml")).unwrap();
    assert_eq!(written, text);
}
