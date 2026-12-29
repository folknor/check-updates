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

#[test]
fn reports_invalid_declarations_in_an_otherwise_uncheckable_project() {
    let project = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).expect("create project");
    fs::write(
        project.path().join("Cargo.toml"),
        r#"[package]
name = "offline-project"
version = "0.1.0"

[dependencies]
missing = { features = ["std"] }
inherited = { workspace = true }
"#,
    )
    .expect("write manifest");

    let report = json_report(Command::new(env!("CARGO_BIN_EXE_ccu")).arg(project.path()));
    assert_eq!(report["checks"], json!([]));
    let errors = report["errors"].as_array().expect("errors array");
    assert_eq!(errors.len(), 2);
    for (key, reason) in [
        ("missing", "invalid-declaration"),
        ("inherited", "unresolved-workspace"),
    ] {
        let entry = errors
            .iter()
            .find(|entry| entry["key"] == key)
            .expect("dependency entry");
        assert_eq!(entry["kind"], "registry_unsupported");
        assert_eq!(entry["reason"], reason);
        assert_eq!(entry["section"], "dependencies");
    }
}

#[tokio::test]
async fn shares_sparse_requests_and_reports_failure_under_each_alias() {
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
            "[registries.local-test]\nindex = \"sparse+{0}/index/\"\n[registries.second-alias]\nindex = \"sparse+{0}/index/\"\n",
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
second = { package = "missing", version = "1.0.0", registry = "second-alias" }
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
                    .env_remove("CARGO_REGISTRIES_SECOND_ALIAS_INDEX")
                    .env("NO_PROXY", "127.0.0.1,localhost")
                    .env_remove("no_proxy"),
            )
        }
    })
    .await
    .expect("join ccu subprocess");

    assert_eq!(output["mode"], "project");
    let checks = output["checks"].as_array().expect("checks array");
    assert_eq!(checks.len(), 3);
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
    assert_eq!(errors.len(), 2);
    for alias in ["local-test", "second-alias"] {
        assert!(errors.iter().any(|error| {
            error["package"] == "missing"
                && error["registry"] == alias
                && error["kind"] == "not_found"
        }));
    }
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

    let output = Command::new(env!("CARGO_BIN_EXE_ccu"))
        .env("HOME", home.path())
        .env("CARGO_HOME", home.path().join(".cargo"))
        .env_remove("CARGO_INSTALL_ROOT")
        .args(["-gu", "--json"])
        .output()
        .expect("run global report with ignored update flag");
    assert!(output.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).expect("JSON report"),
        report
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("--update is ignored"));
}

#[test]
fn alternate_git_and_sparse_installs_are_not_checked() {
    let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).expect("create install root");
    fs::write(
        root.path().join(".crates.toml"),
        r#"[v1]
"one 1.0.0 (registry+https://private.example/index)" = ["one"]
"two 1.0.0 (sparse+https://private.example/index/)" = ["two"]
"#,
    )
    .expect("write installed crates");
    let report = json_report(
        Command::new(env!("CARGO_BIN_EXE_ccu"))
            .env("CARGO_INSTALL_ROOT", root.path())
            .arg("--global"),
    );
    let checks = report["checks"].as_array().expect("global checks");
    assert_eq!(checks.len(), 2);
    for check in checks {
        assert_eq!(check["package"]["source"], "other_registry");
        assert_eq!(
            check["verdict"]["reason"],
            "installed from an alternate Cargo registry"
        );
    }
    assert_eq!(report["errors"], json!([]));
}

#[tokio::test]
async fn member_update_checks_all_shared_consumers_and_default_path_uses_parent_config() {
    let server = MockServer::start().await;
    Mock::given(path("/config.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"dl": server.uri()})))
        .mount(&server)
        .await;
    Mock::given(path("/de/mo/demo"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(r#"{"name":"demo","vers":"1.0.2","yanked":false}"#),
        )
        .mount(&server)
        .await;
    let registry = format!("sparse+{}/", server.uri());
    tokio::task::spawn_blocking(move || {
        let project = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).expect("create project");
        let root = project.path().join("workspace");
        fs::create_dir(project.path().join(".cargo")).expect("create config dir");
        fs::write(
            project.path().join(".cargo/config.toml"),
            format!("[registries.local-test]\nindex = '{registry}'\n"),
        )
        .expect("write parent config");
        for member in ["z", "a", "old"] {
            let dir = root.join("crates").join(member);
            fs::create_dir_all(&dir).expect("create member");
            fs::write(
                dir.join("Cargo.toml"),
                format!("[package]\nname = '{member}'\nversion = '0.1.0'\n[dependencies]\ndemo.workspace = true\n"),
            )
            .expect("write member");
        }
        let manifest = "[workspace]\nmembers = ['crates/*']\nexclude = ['crates/old']\n[workspace.dependencies]\ndemo = { version = '1.0.0', registry = 'local-test' }\n";
        fs::write(root.join("Cargo.toml"), manifest).expect("write workspace");
        let run = |dir: &str, lock: &str| {
            fs::write(root.join("Cargo.lock"), lock).expect("write lock");
            let output = Command::new(env!("CARGO_BIN_EXE_ccu"))
                .current_dir(root.join(dir))
                .env("CARGO_HOME", root.join("cargo-home"))
                .env_remove("CARGO_REGISTRIES_LOCAL_TEST_INDEX")
                .env("NO_PROXY", "127.0.0.1,localhost")
                .env_remove("no_proxy")
                .args(["--json", "-u"])
                .output()
                .expect("run ccu");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success(), "{stderr}");
            let report: Value = serde_json::from_slice(&output.stdout).expect("JSON report");
            let checks = report["checks"].as_array().expect("checks array");
            assert_eq!(checks.len(), 1, "{report}");
            assert_eq!(checks[0]["latest"], "1.0.2");
            (checks[0].clone(), stderr.into_owned())
        };
        let (missing, warning) = run(".", "version = 3\n");
        assert_eq!(missing["installed_unknown_kind"], "consumer_missing");
        assert!(warning.contains("installed version unknown for demo (local-test)"));
        assert!(warning.contains("no entry for package a;"));
        let lock = |other: &str| format!(
            "[[package]]
name = 'z'
version = '0.1.0'
dependencies = ['demo 1.0.1']
[[package]]
name = 'a'
version = '0.1.0'
dependencies = ['demo {other}']
[[package]]
name = 'demo'
version = '1.0.0'
source = '{registry}'
[[package]]
name = 'demo'
version = '1.0.1'
source = '{registry}'
"
        );
        let incomplete = lock("1.0.1").replace("name = 'a'", "name = 'unrelated'");
        let (missing_sibling, _) = run("crates/z", &incomplete);
        assert_eq!(missing_sibling["installed_unknown_kind"], "consumer_missing");
        assert_eq!(fs::read_to_string(root.join("Cargo.toml")).expect("workspace"), manifest);
        fs::write(
            root.join("crates/z/Cargo.toml"),
            "[package]\nname = 'z'\nworkspace = '../..'\nversion = '0.1.0'\n[dependencies]\ndemo.workspace = true\n",
        )
        .expect("set explicit workspace pointer");
        let (mixed, _) = run("crates/z", &lock("1.0.0"));
        assert_eq!(mixed["installed_unknown_kind"], "members_disagree");
        assert_eq!(mixed["installed_unknown_reason"], "workspace members disagree about this declaration: locked at 1.0.0; locked at 1.0.1");
        assert_eq!(fs::read_to_string(root.join("Cargo.toml")).expect("workspace"), manifest);
        let (agreed, _) = run(".", &lock("1.0.1"));
        assert_eq!(agreed["installed"], "1.0.1");
        assert!(fs::read_to_string(root.join("Cargo.toml")).expect("workspace").contains("1.0.2"));
    })
    .await
    .expect("join ccu subprocess");
}

#[tokio::test]
async fn skipped_registry_cannot_produce_an_all_current_summary() {
    let server = MockServer::start().await;
    Mock::given(path("/config.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "dl": server.uri(), "auth-required": true
        })))
        .mount(&server)
        .await;
    let project = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).expect("project");
    let root = project.path();
    fs::create_dir(root.join(".cargo")).expect("config directory");
    fs::write(
        root.join(".cargo/config.toml"),
        format!(
            "[registries.local-test]\nindex = 'sparse+{}/'\n",
            server.uri()
        ),
    )
    .expect("config");
    fs::write(root.join("Cargo.toml"),
        "[package]\nname = 'demo'\nversion = '0.1.0'\n[dependencies]\nprivate = { version = '1', registry = 'local-test' }\n").expect("manifest");
    let output = tokio::task::spawn_blocking(move || {
        Command::new(env!("CARGO_BIN_EXE_ccu"))
            .current_dir(project.path())
            .env("CARGO_HOME", project.path().join("cargo-home"))
            .env_remove("CARGO_REGISTRIES_LOCAL_TEST_INDEX")
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env_remove("no_proxy")
            .output()
            .expect("run ccu")
    })
    .await
    .expect("join ccu");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{output:?}");
    assert!(stdout.contains("Not checked"), "{stdout}");
    assert!(!stdout.contains("up to date"), "{stdout}");
}
