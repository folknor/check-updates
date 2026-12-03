use std::{fs, process::Command};

use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn json_report(command: &mut Command) -> Value {
    let output = command.arg("--json").output().expect("run ccu");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).expect("JSON report");
    assert_eq!(report["schema_version"], 1);
    assert_eq!(report["tool"], "ccu");
    report
}

#[tokio::test]
async fn reports_sparse_registry_release_and_missing_crate() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/index/config.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "dl": format!("{}/download", server.uri())
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/index/de/mo/demo"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(r#"{"name":"demo","vers":"1.0.1","yanked":false}"#),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/index/mi/ss/missing"))
        .respond_with(ResponseTemplate::new(404))
        .expect(1)
        .mount(&server)
        .await;

    let project = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).expect("create project");
    let root = project.path();
    fs::create_dir(root.join(".cargo")).expect("create configuration directory");
    fs::write(
        root.join(".cargo/config.toml"),
        format!(
            "[registries.local-test]\nindex = \"sparse+{}/index/\"\n",
            server.uri()
        ),
    )
    .expect("configure sparse registry");
    fs::write(
        root.join("Cargo.toml"),
        r#"[package]
name = "offline-project"
version = "0.1.0"

[dependencies]
demo = { version = "1.0.0", registry = "local-test" }
missing = { version = "1.0.0", registry = "local-test" }
"#,
    )
    .expect("write manifest");

    let output = tokio::task::spawn_blocking({
        let root = root.to_path_buf();
        move || {
            json_report(
                Command::new(env!("CARGO_BIN_EXE_ccu"))
                    .arg(&root)
                    .env("CARGO_HOME", root.join("cargo-home"))
                    .env_remove("CARGO_REGISTRIES_LOCAL_TEST_INDEX")
                    .env("NO_PROXY", "127.0.0.1,localhost")
                    .env_remove("no_proxy"),
            )
        }
    })
    .await
    .expect("join ccu subprocess");

    assert_eq!(output["mode"], "project");
    let checks = output["checks"].as_array().expect("checks array");
    assert_eq!(checks.len(), 2);
    let demo = checks
        .iter()
        .find(|check| check["dependency"]["name"] == "demo")
        .expect("demo check");
    assert_eq!(demo["latest"], "1.0.1");
    let missing = checks
        .iter()
        .find(|check| check["dependency"]["name"] == "missing")
        .expect("missing check");
    assert!(missing["latest"].is_null());
    assert_eq!(missing["check_failed"], true);

    let errors = output["errors"].as_array().expect("errors array");
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0]["package"], "missing");
    assert_eq!(errors[0]["registry"], "local-test");
    assert_eq!(errors[0]["kind"], "not_found");
}

#[test]
fn reports_empty_global_installation() {
    let home = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).expect("create fixture home");
    fs::create_dir(home.path().join(".cargo")).expect("create .cargo");
    fs::write(home.path().join(".cargo/.crates.toml"), "[v1]\n").expect("write installed crates");
    let report = json_report(
        Command::new(env!("CARGO_BIN_EXE_ccu"))
            .env("HOME", home.path())
            .env("CARGO_HOME", home.path().join(".cargo"))
            .env_remove("CARGO_INSTALL_ROOT")
            .arg("--global"),
    );

    assert_eq!(report["mode"], "global");
    assert_eq!(report["checks"], json!([]));
    assert_eq!(report["errors"], json!([]));
}
