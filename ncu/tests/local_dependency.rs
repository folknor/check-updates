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

#[test]
fn skips_non_public_registry_config_and_lock_sources() {
    let project = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).expect("create project");
    let root = project.path();
    fs::write(
        root.join("package.json"),
        r#"{"name":"offline-project","dependencies":{"alias":"npm:@private/package@^1","locked":"^1"}}"#,
    )
    .expect("write package.json");
    fs::write(
        root.join(".npmrc"),
        "@private:registry=https://private.example/\n",
    )
    .expect("write .npmrc");
    fs::write(
        root.join("package-lock.json"),
        r#"{"lockfileVersion":3,"packages":{"":{"dependencies":{"alias":"npm:@private/package@^1","locked":"^1"}},"node_modules/locked":{"version":"1.0.0","resolved":"https://private.example/locked/-/locked-1.0.0.tgz"}}}"#,
    )
    .expect("write package-lock.json");

    let output = Command::new(env!("CARGO_BIN_EXE_ncu"))
        .args(["--json", "--update"])
        .arg(root)
        .output()
        .expect("run ncu");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).expect("JSON report");
    assert_eq!(report["checks"], serde_json::json!([]));
    let errors = report["errors"].as_array().expect("errors array");
    assert_eq!(errors.len(), 2);
    assert!(
        errors
            .iter()
            .any(|error| error["package"] == "alias" && error["reason"] == "alternate-registry")
    );
    assert!(
        errors
            .iter()
            .any(|error| error["package"] == "locked" && error["reason"] == "ambiguous-registry")
    );
}

#[test]
fn skips_project_registries_from_yarn_bun_and_pnpm() {
    for (manager, config_path, config) in [
        (
            "yarn",
            ".yarnrc.yml",
            "npmScopes:\n  private:\n    npmRegistryServer: https://private.example/\n",
        ),
        (
            "bun",
            "bunfig.toml",
            "[install.scopes]\nprivate = { url = 'https://private.example/' }\n",
        ),
        (
            "pnpm",
            "pnpm-workspace.yaml",
            "registries:\n  '@private': https://private.example/\n",
        ),
    ] {
        let project = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).expect("create project");
        let root = project.path();
        fs::write(
            root.join("package.json"),
            format!(r#"{{"name":"offline-project","packageManager":"{manager}@1.0.0","dependencies":{{"@private/package":"^1"}}}}"#),
        )
        .expect("write package.json");
        fs::write(root.join(config_path), config).expect("write registry selectors");
        let output = Command::new(env!("CARGO_BIN_EXE_ncu"))
            .args(["--json", "--update"])
            .arg(root)
            .output()
            .expect("run ncu");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let report: serde_json::Value =
            serde_json::from_slice(&output.stdout).expect("JSON report");
        assert_eq!(report["checks"], serde_json::json!([]), "{manager}");
        let errors = report["errors"].as_array().expect("errors array");
        assert_eq!(errors.len(), 1, "{manager}");
        assert_eq!(errors[0]["package"], "@private/package");
        assert_eq!(errors[0]["reason"], "alternate-registry");
    }
}
