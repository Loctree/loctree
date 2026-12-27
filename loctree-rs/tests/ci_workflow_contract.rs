//! Static contract for how pull-request workflows share, cancel and skip runs.
//!
//! GitHub evaluates concurrency groups and `if` guards on its side, so this
//! file cannot run them. It reads the workflow files, requires the exact
//! expressions the contract is built on, and evaluates those expressions for
//! the event shapes that matter. If an expression is reworded, the test fails
//! and the new wording must be reviewed against the same event table.
//!
//! Without a `.github/workflows` directory above the crate (a packaged crate)
//! the checks do not apply and the tests return early.

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

use serde_yaml::Value;

/// Workflows whose pull-request runs are cancelled by newer pushes and skipped
/// for drafts and forks.
const PR_GATED: &[&str] = &["ci.yml", "loctree-ci.yml", "vscode-extension.yml"];

const GROUP: &str = "${{ github.workflow }}-${{ github.event_name }}-${{ github.event.pull_request.number || github.run_id }}";
const CANCEL: &str = "${{ github.event_name == 'pull_request' }}";
const JOB_GUARD: &str = "github.event_name != 'pull_request' || (!github.event.pull_request.draft && github.event.pull_request.head.repo.full_name == github.repository)";
const PR_TYPES: &[&str] = &[
    "opened",
    "synchronize",
    "reopened",
    "ready_for_review",
    "converted_to_draft",
];

fn workflows_dir() -> Option<PathBuf> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()?
        .join(".github/workflows");
    dir.is_dir().then_some(dir)
}

/// A workflow the public export may not carry is skipped, never invented.
fn load_if_present(name: &str) -> Option<Value> {
    let path = workflows_dir()?.join(name);
    if !path.is_file() {
        eprintln!("{name} is not present in this tree; skipping");
        return None;
    }
    let raw = fs::read_to_string(&path).unwrap_or_else(|error| panic!("{name}: {error}"));
    Some(serde_yaml::from_str(&raw).unwrap_or_else(|error| panic!("{name}: {error}")))
}

fn load(name: &str) -> Value {
    load_if_present(name).unwrap_or_else(|| panic!("{name} must exist"))
}

/// The gated workflows that exist in this tree, at least one of them.
fn gated_workflows() -> Vec<(&'static str, Value)> {
    let found: Vec<_> = PR_GATED
        .iter()
        .filter_map(|name| load_if_present(name).map(|workflow| (*name, workflow)))
        .collect();
    assert!(!found.is_empty(), "none of {PR_GATED:?} is present");
    found
}

fn all_workflows() -> Vec<(String, Value)> {
    let mut names: Vec<String> = fs::read_dir(workflows_dir().unwrap())
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name.ends_with(".yml") || name.ends_with(".yaml"))
        .collect();
    names.sort();
    names
        .into_iter()
        .map(|name| (name.clone(), load(&name)))
        .collect()
}

/// The `on:` mapping. YAML 1.1 readers turn the bare key into a boolean.
fn triggers(workflow: &Value) -> &Value {
    workflow
        .get("on")
        .or_else(|| workflow.get(Value::Bool(true)))
        .expect("workflow has an `on` block")
}

fn strings(value: &Value) -> BTreeSet<String> {
    value
        .as_sequence()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// One workflow run as GitHub describes it to the concurrency expression.
struct Run<'a> {
    workflow: &'a str,
    event: &'a str,
    pull_request: Option<u64>,
    run_id: u64,
}

/// Evaluate the only group template the contract allows.
fn group(run: &Run) -> String {
    assert_eq!(GROUP.matches("${{").count(), 3);
    let tail = run.pull_request.unwrap_or(run.run_id);
    format!("{}-{}-{}", run.workflow, run.event, tail)
}

/// Evaluate the only cancel expression the contract allows.
fn cancels_in_progress(run: &Run) -> bool {
    run.event == "pull_request"
}

/// Evaluate the job guard for a pull request.
fn job_runs_on_pull_request(draft: bool, from_fork: bool) -> bool {
    !draft && !from_fork
}

#[test]
fn every_pr_gated_workflow_uses_the_one_concurrency_and_guard_contract() {
    if workflows_dir().is_none() {
        eprintln!("no .github/workflows above the crate; skipping");
        return;
    }
    for (name, workflow) in gated_workflows() {
        let concurrency = &workflow["concurrency"];
        assert_eq!(concurrency["group"].as_str(), Some(GROUP), "{name}: group");
        assert_eq!(
            concurrency["cancel-in-progress"].as_str(),
            Some(CANCEL),
            "{name}: cancel-in-progress"
        );

        let types = strings(&triggers(&workflow)["pull_request"]["types"]);
        let expected: BTreeSet<String> = PR_TYPES.iter().map(|t| t.to_string()).collect();
        assert_eq!(types, expected, "{name}: pull_request types");

        let jobs = workflow["jobs"].as_mapping().expect("jobs");
        let guarded: Vec<_> = jobs
            .iter()
            .filter(|(_, job)| {
                job["if"].as_str().is_some_and(|guard| {
                    guard.starts_with("github.event_name != 'pull_request' ||")
                })
            })
            .collect();
        assert!(!guarded.is_empty(), "{name}: no pull-request guarded job");
        for (job, body) in guarded {
            assert_eq!(
                body["if"].as_str(),
                Some(JOB_GUARD),
                "{name}/{}: guard must skip drafts and forks",
                job.as_str().unwrap_or("?")
            );
        }
    }
}

#[test]
fn the_group_template_isolates_pull_requests_workflows_and_independent_events() {
    let run = |workflow, event, pull_request, run_id| Run {
        workflow,
        event,
        pull_request,
        run_id,
    };
    // Same pull request, same workflow: one group, so the older run is cancelled.
    assert_eq!(
        group(&run("ci", "pull_request", Some(7), 100)),
        group(&run("ci", "pull_request", Some(7), 200))
    );
    assert!(cancels_in_progress(&run(
        "ci",
        "pull_request",
        Some(7),
        200
    )));
    // Another pull request or another workflow never shares the group.
    assert_ne!(
        group(&run("ci", "pull_request", Some(7), 100)),
        group(&run("ci", "pull_request", Some(8), 100))
    );
    assert_ne!(
        group(&run("ci", "pull_request", Some(7), 100)),
        group(&run("vscode", "pull_request", Some(7), 100))
    );
    // A push, a tag push and a manual release get one group per run: nothing
    // cancels them and nothing waits behind them.
    for event in ["push", "workflow_dispatch"] {
        assert_ne!(
            group(&run("ci", event, None, 1)),
            group(&run("ci", event, None, 2)),
            "{event}"
        );
        assert!(!cancels_in_progress(&run("ci", event, None, 1)), "{event}");
    }
    // A push whose run id equals a pull request number is still another group.
    assert_ne!(
        group(&run("ci", "pull_request", Some(7), 100)),
        group(&run("ci", "push", None, 7))
    );
    // The guard: ready pull requests from this repository run, the rest skip.
    assert!(job_runs_on_pull_request(false, false));
    assert!(!job_runs_on_pull_request(true, false), "draft");
    assert!(!job_runs_on_pull_request(false, true), "fork");
}

#[test]
fn independent_pushes_are_limited_to_the_long_lived_branches() {
    if workflows_dir().is_none() {
        return;
    }
    let long_lived: BTreeSet<String> = ["main", "develop"].iter().map(|b| b.to_string()).collect();
    for (name, workflow) in gated_workflows() {
        let branches = strings(&triggers(&workflow)["push"]["branches"]);
        assert_eq!(branches, long_lived, "{name}: push branches");
        // Working branches go through their pull request, and tags are not a
        // push trigger of these workflows.
        assert!(
            triggers(&workflow)["push"].get("tags").is_none(),
            "{name}: unexpected tag trigger"
        );
    }
}

#[test]
fn no_workflow_cancels_pushes_tags_or_manual_runs() {
    if workflows_dir().is_none() {
        return;
    }
    for (name, workflow) in all_workflows() {
        let Some(concurrency) = workflow.get("concurrency") else {
            continue;
        };
        let cancel = &concurrency["cancel-in-progress"];
        let allowed = cancel.as_bool() == Some(false) || cancel.as_str() == Some(CANCEL);
        assert!(
            allowed,
            "{name}: cancel-in-progress must be false or pull-request only, got {cancel:?}"
        );
    }
}

/// Release bundles start only by hand, from the full commit of the public
/// release tag, and the cancellation contract must not disturb those runs.
#[test]
fn release_workflows_start_only_by_hand_and_have_no_cancellation() {
    if workflows_dir().is_none() {
        return;
    }
    let Some(bundles) = load_if_present("release-bundles.yml") else {
        return;
    };
    let triggers = triggers(&bundles);
    assert_eq!(
        triggers["workflow_dispatch"]["inputs"]["source_commit"]["required"].as_bool(),
        Some(true),
        "release bundles need the full source commit"
    );
    assert!(
        triggers.get("push").is_none(),
        "release bundles start only by hand"
    );
    assert!(
        bundles.get("concurrency").is_none()
            || bundles["concurrency"]["cancel-in-progress"].as_bool() == Some(false)
    );
}

/// Every other pull-request workflow also skips drafts and cancels the older
/// run, so a stack of pushes to one pull request does not pile up.
#[test]
fn every_pull_request_workflow_skips_drafts_and_cancels_superseded_runs() {
    if workflows_dir().is_none() {
        return;
    }
    let mut offenders = Vec::new();
    for (name, workflow) in all_workflows() {
        let Some(pull_request) = triggers(&workflow).get("pull_request") else {
            continue;
        };
        // A workflow that ignores later pushes never has an older run to cancel.
        let types = strings(&pull_request["types"]);
        if !types.is_empty() && !types.contains("synchronize") {
            continue;
        }
        let cancels = workflow["concurrency"]["cancel-in-progress"].as_str() == Some(CANCEL);
        let skips_drafts = workflow["jobs"]
            .as_mapping()
            .into_iter()
            .flatten()
            .any(|(_, job)| {
                job["if"]
                    .as_str()
                    .is_some_and(|guard| guard.contains("pull_request.draft"))
            });
        if !(cancels && skips_drafts) {
            offenders.push(name);
        }
    }
    assert!(
        offenders.is_empty(),
        "pull-request workflows without the contract: {offenders:?}"
    );
}
