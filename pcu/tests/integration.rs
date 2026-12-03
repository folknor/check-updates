#![allow(clippy::unwrap_used)]

mod common;

use assert_cmd::Command;
use check_updates_core::Installed;
use check_updates_core::manifest::write_requirements;
use check_updates_core::{types::UpdateMode, version::RequirementSyntax};
use pcu::DependencyResolver;
use pcu::parsers::{DependencyParser, LockfileParser, RequirementsParser};
use pcu::pypi::PyPiClient;
use predicates::prelude::*;
use std::fs;

/// Test that --help flag works
#[test]
fn test_help_flag() {
    let mut cmd = Command::cargo_bin("pcu").unwrap();
    cmd.arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Check for outdated Python dependencies",
        ))
        .stdout(predicate::str::contains("--update"))
        .stdout(predicate::str::contains("--minor"))
        .stdout(predicate::str::contains("--force"))
        .stdout(predicate::str::contains("--pre-release"));
}

/// Test that -h short flag works
#[test]
fn test_help_short_flag() {
    let mut cmd = Command::cargo_bin("pcu").unwrap();
    cmd.arg("-h")
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Check for outdated Python dependencies",
        ));
}

/// Test that --version flag works
#[test]
fn test_version_flag() {
    let mut cmd = Command::cargo_bin("pcu").unwrap();
    cmd.arg("--version")
        .assert()
        .success()
        .stdout(predicate::str::contains("pcu"));
}

/// Test that -V short version flag works
#[test]
fn test_version_short_flag() {
    let mut cmd = Command::cargo_bin("pcu").unwrap();
    cmd.arg("-V")
        .assert()
        .success()
        .stdout(predicate::str::contains("pcu"));
}

#[test]
fn test_empty_project() {
    let project = common::TempProject::new();

    Command::cargo_bin("pcu")
        .unwrap()
        .arg(project.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("No dependency files found"));
}

#[test]
fn test_nonexistent_directory() {
    let project = common::TempProject::new();

    Command::cargo_bin("pcu")
        .unwrap()
        .arg(project.file_path("missing"))
        .assert()
        .failure()
        .stderr(predicate::str::contains("Project path does not exist"));
}

#[test]
fn test_default_to_current_directory() {
    let project = common::TempProject::new();
    project.create_file("requirements.txt", "# no dependencies\n");

    Command::cargo_bin("pcu")
        .unwrap()
        .current_dir(project.path())
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "No dependencies found in any files",
        ));
}

fn project_json(command: &mut Command) -> serde_json::Value {
    let output = command.arg("--json").assert().success();
    let value: serde_json::Value = serde_json::from_slice(&output.get_output().stdout).unwrap();
    assert_eq!(value["schema_version"], 1);
    assert_eq!(value["tool"], "pcu");
    assert_eq!(value["mode"], "project");
    value
}

#[test]
fn test_json_empty_project_envelope() {
    let project = common::TempProject::new();
    let value = project_json(Command::cargo_bin("pcu").unwrap().arg(project.path()));

    assert_eq!(value["checks"], serde_json::json!([]));
    assert_eq!(value["errors"], serde_json::json!([]));
}

#[test]
fn test_json_conda_channel_dependency() {
    let project = common::TempProject::new();
    project.create_file(
        "environment.yml",
        "name: test\ndependencies:\n  - numpy=1.24.0\n",
    );
    let value = project_json(Command::cargo_bin("pcu").unwrap().arg(project.path()));

    assert_eq!(value["checks"], serde_json::json!([]));
    let errors = value["errors"].as_array().unwrap();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0]["package"], "numpy");
    assert_eq!(errors[0]["kind"], "registry_unsupported");
}

#[tokio::test]
async fn resolves_stubbed_release_and_writes_requirements() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let project = common::TempProject::new();
    let original = "# keep this comment\nnumpy==1.24.0\n";
    project.create_file("requirements.txt", original);
    let requirements = project.file_path("requirements.txt");
    let dependencies = RequirementsParser::new().parse(&requirements).unwrap();
    assert_eq!(dependencies.len(), 1);
    let dependency = &dependencies[0];

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/pypi/numpy/json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "info": { "name": "numpy" },
            "releases": { "1.24.0": [{}], "1.24.1": [{}] }
        })))
        .expect(1)
        .mount(&server)
        .await;

    let client = PyPiClient::new(false).with_index_url(&format!("{}/pypi", server.uri()));
    let info = client.get_package(&dependency.name).await.unwrap();
    project.create_file("uv.lock", common::sample_uv_lock());
    let versions = LockfileParser::new()
        .find_and_parse(project.path())
        .unwrap()
        .expect("project lockfile");
    let installed = Installed::from(versions.lookup(&dependency.name));
    assert_eq!(installed.version().unwrap().original, "1.24.0");
    let check =
        DependencyResolver::new().resolve(dependency, &info, &installed, RequirementSyntax::Python);

    assert_eq!(check.latest.original, "1.24.1");
    assert_eq!(check.target.as_ref().unwrap().original, "1.24.1");
    assert_eq!(fs::read_to_string(&requirements).unwrap(), original);

    let planned = check
        .dependency
        .location
        .as_ref()
        .zip(check.writable_spec(UpdateMode::Patch));
    let result = write_requirements(planned).unwrap();
    assert!(result.contains_key(&requirements.canonicalize().unwrap()));
    assert_eq!(
        fs::read_to_string(&requirements).unwrap(),
        "# keep this comment\nnumpy==1.24.1\n"
    );
}
