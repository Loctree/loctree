//! Run the private-fixture CLI security suite through Cargo's actual binary.
#[test]
fn prune_confinement_cli() {
    let suite = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/prune_confinement.py");
    let output = std::process::Command::new("python3")
        .arg(suite)
        .arg(env!("CARGO_BIN_EXE_loct"))
        .output()
        .expect("run actual-CLI prune controls with python3");
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
