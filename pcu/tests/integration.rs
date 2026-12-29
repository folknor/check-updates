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
fn reports_unchecked_requirements_without_any_registry_candidates() {
    let project = common::TempProject::new();
    project.create_file(
        "requirements.txt",
        "-e ./local\ninvalid requirement\n-r missing.txt\n",
    );
    let report = project_json(Command::cargo_bin("pcu").unwrap().arg(project.path()));

    assert_eq!(report["checks"], serde_json::json!([]));
    let errors = report["errors"].as_array().unwrap();
    assert_eq!(errors.len(), 3);
    for (entry, reason) in errors.iter().zip([
        "unsupported-source",
        "invalid-declaration",
        "unreadable-include",
    ]) {
        assert_eq!(entry["kind"], "registry_unsupported");
        assert_eq!(entry["reason"], reason);
    }
    assert_eq!(errors[0]["raw"], "-e ./local");
    assert_eq!(errors[2]["key"], "line 3");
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

#[test]
fn unlocked_uv_index_is_classified_before_fetch_or_write() {
    let project = common::TempProject::new();
    project.create_file(
        "pyproject.toml",
        "[project]\nname = 'sample'\ndependencies = ['example==1.0']\n",
    );
    project.create_file("uv.toml", "index-url = 'https://private.example/simple'\n");
    let report = project_json(
        Command::cargo_bin("pcu")
            .unwrap()
            .arg(project.path())
            .arg("--update"),
    );
    assert_eq!(report["checks"], serde_json::json!([]));
    assert_eq!(report["writes"], serde_json::json!([]));
    assert_eq!(report["errors"][0]["package"], "example");
    assert_eq!(report["errors"][0]["reason"], "ambiguous-registry");
}

#[cfg(unix)]
#[test]
fn missing_uv_tool_directory_keeps_tools_unchecked_and_reports_the_failure() {
    use std::os::unix::fs::PermissionsExt;
    let project = common::TempProject::new();
    project.create_file(
        "uv",
        r#"#!/bin/sh
case "$1 $2" in
  "tool list") echo 'sample v1.0.0' ;;
  "tool dir") echo 'missing receipts' >&2; exit 1 ;;
  *) echo '[]' ;;
esac
"#,
    );
    fs::set_permissions(project.file_path("uv"), fs::Permissions::from_mode(0o755)).unwrap();
    let output = Command::cargo_bin("pcu")
        .unwrap()
        .env("PATH", project.path())
        .env("HOME", project.path())
        .args(["-g", "--json"])
        .assert()
        .success();
    let report: serde_json::Value = serde_json::from_slice(&output.get_output().stdout).unwrap();
    assert_eq!(report["checks"][0]["package"]["name"], "sample");
    assert_eq!(report["checks"][0]["verdict"]["status"], "not_checked");
    assert!(report["errors"].as_array().unwrap().iter().any(|error| {
        error["message"].as_str().is_some_and(|message| {
            message.contains("uv tool dir") && message.contains("missing receipts")
        })
    }));
}

#[test]
fn skips_alternate_sources_before_fetch_or_write() {
    let project = common::TempProject::new();
    let requirements = "-r included.txt\n--extra-index-url https://private.example/simple\n";
    let included = "included==1.0.0\n";
    let manifest = r#"[project]
name = "sample"
version = "1.0.0"
dependencies = ["uv-pkg==1.0.0", "member==1.0.0", "private-locked==1.0.0"]

[tool.uv.sources]
uv_pkg = { index = "private" }

[[tool.uv.index]]
name = "private"
url = "https://private.example/simple"
explicit = true

"#;
    project.create_file("requirements.txt", requirements);
    project.create_file("included.txt", included);
    project.create_file("pyproject.toml", manifest);
    project.create_file(
        "uv.lock",
        r#"version = 1

[[package]]
name = "member"
version = "1.0.0"
source = { editable = "packages/member" }

[[package]]
name = "private-locked"
version = "1.0.0"
source = { registry = "https://private.example/simple" }
"#,
    );

    let report = project_json(
        Command::cargo_bin("pcu")
            .unwrap()
            .arg(project.path())
            .arg("--update"),
    );
    assert_eq!(report["checks"], serde_json::json!([]));
    let errors = report["errors"].as_array().unwrap();
    assert_eq!(errors.len(), 4);
    for name in ["included", "uv-pkg", "member", "private-locked"] {
        assert!(
            errors.iter().any(|error| {
                error["package"] == name && error["kind"] == "registry_unsupported"
            }),
            "{name}"
        );
    }
    assert_eq!(
        std::fs::read_to_string(project.file_path("included.txt")).unwrap(),
        included
    );
    assert_eq!(
        std::fs::read_to_string(project.file_path("pyproject.toml")).unwrap(),
        manifest
    );
}

#[test]
fn skips_poetry_index_and_git_sources() {
    let project = common::TempProject::new();
    let manifest = r#"[project]
name = "sample"
version = "1.0.0"
dependencies = ["poetry-pkg==1.0.0"]

[tool.poetry.dependencies]
poetry-pkg = { source = "private" }
git-pkg = { version = "1.0.0", git = "https://git.example/git-pkg" }
"#;
    project.create_file("pyproject.toml", manifest);
    let report = project_json(
        Command::cargo_bin("pcu")
            .unwrap()
            .arg(project.path())
            .arg("--update"),
    );
    assert_eq!(report["checks"], serde_json::json!([]));
    let errors = report["errors"].as_array().unwrap();
    assert_eq!(errors.len(), 3);
    assert!(
        errors
            .iter()
            .all(|error| error["kind"] == "registry_unsupported")
    );
    assert_eq!(
        std::fs::read_to_string(project.file_path("pyproject.toml")).unwrap(),
        manifest
    );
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
    let info = client
        .get_package(&check_updates_core::types::PackageId {
            source: dependency.source.clone(),
            name: &dependency.name,
        })
        .unwrap();
    project.create_file("uv.lock", common::sample_uv_lock());
    let versions = LockfileParser::new()
        .find_and_parse(project.path())
        .unwrap()
        .expect("project lockfile");
    let installed = Installed::from(versions.lookup(&dependency.name));
    assert_eq!(installed.version().unwrap().original, "1.24.0");
    let check =
        DependencyResolver::new().resolve(dependency, &info, &installed, RequirementSyntax::Python);

    assert_eq!(check.latest().unwrap().original, "1.24.1");
    let row = check.row(check_updates_core::View::Apply(UpdateMode::Patch));
    assert_eq!(row.target().unwrap().original, "1.24.1");
    assert_eq!(fs::read_to_string(&requirements).unwrap(), original);

    let result = write_requirements(row.edit()).unwrap();
    assert!(result.contains_key(&requirements.canonicalize().unwrap()));
    assert_eq!(
        fs::read_to_string(&requirements).unwrap(),
        "# keep this comment\nnumpy==1.24.1\n"
    );
}
