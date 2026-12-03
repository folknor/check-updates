use std::{fs, process::Command};

#[test]
fn reports_local_dependency_without_registry_lookup() {
    let project = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR"))
        .expect("create temporary project directory");
    fs::write(
        project.path().join("package.json"),
        r#"{"name":"offline-project","dependencies":{"local":"file:./local"}}"#,
    )
    .expect("write package.json fixture");

    let output = Command::new(env!("CARGO_BIN_EXE_ncu"))
        .arg(project.path())
        .arg("--json")
        .output()
        .expect("run ncu");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).expect("JSON report");
    assert_eq!(report["mode"], "project");
    assert_eq!(report["checks"], serde_json::json!([]));
    let errors = report["errors"].as_array().expect("errors array");
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0]["package"], "local");
    assert_eq!(errors[0]["kind"], "registry_unsupported");
    assert_eq!(errors[0]["reason"], "local-source");
    assert_eq!(errors[0]["raw"], "file:./local");
}
