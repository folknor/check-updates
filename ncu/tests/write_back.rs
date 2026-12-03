#![allow(clippy::unwrap_used)]

use check_updates_core::fetch::{Registry, Release, package_info};
use check_updates_core::manifest::write_requirements_report;
use check_updates_core::types::UpdateMode;
use check_updates_core::version::RequirementSyntax;
use check_updates_core::{DependencyResolver, Installed, Version};
use ncu::detector::ProjectDetector;
use ncu::parsers::package_json::PackageJsonParser;
use std::fs;

#[test]
fn npm_manifest_text_to_text() {
    let cases = [
        (
            "{\r\n  \"dependencies\": {\"test\": \"  npm:@scope/test@^1.0.0  \"}\r\n}\r\n",
            "{\r\n  \"dependencies\": {\"test\": \"  npm:@scope/test@^1.0.1  \"}\r\n}\r\n",
        ),
        (
            r#"{"dependencies":{"test":"^9.0.0"},"dependencies":{"test":"^8.0.0","te\u0073t":"^1.0.0"}}"#,
            r#"{"dependencies":{"test":"^9.0.0"},"dependencies":{"test":"^8.0.0","te\u0073t":"^1.0.1"}}"#,
        ),
        (
            r#"{"dependencies":{"test":"\u0020npm:test\u0040^1.0.\u0030"}}"#,
            r#"{"dependencies":{"test":"\u0020npm:test\u0040^1.0.1"}}"#,
        ),
        (
            r#"{"metadata":{"dependencies":{"test":"^1.0.0"}},"dependencies":{"test":"^1.0.0"},"peerDependencies":{"test":"^2.0.0 || ^3.0.0"}}"#,
            r#"{"metadata":{"dependencies":{"test":"^1.0.0"}},"dependencies":{"test":"^1.0.1"},"peerDependencies":{"test":"^2.0.0 || ^3.0.0"}}"#,
        ),
    ];

    for (input, expected) in cases {
        let project = tempfile::tempdir_in(".").unwrap();
        let path = project.path().join("package.json");
        fs::write(&path, input).unwrap();
        let workspace = ProjectDetector::new(project.path().file_name().unwrap().into())
            .workspace()
            .unwrap();
        assert_eq!(workspace.manifests.len(), 1);
        let parse = || {
            PackageJsonParser::new()
                .parse_all(&workspace.manifests[0].file.path)
                .unwrap()
                .0
        };
        let latest = Version::new(1, 0, 1);
        let versions = [latest.clone()];
        let info = package_info(
            Registry::Npm,
            "test",
            versions.iter().map(|version| Release {
                version: &version.original,
                published_at: None,
                withdrawal: None,
            }),
            false,
        )
        .unwrap();
        let apply = || {
            let checks: Vec<_> = parse()
                .iter()
                .map(|dep| {
                    DependencyResolver::new().resolve(
                        dep,
                        &info,
                        &Installed::without_lock(Ok(())),
                        RequirementSyntax::Npm,
                    )
                })
                .collect();
            write_requirements_report(checks.iter().filter_map(|check| {
                check
                    .dependency
                    .location
                    .as_ref()
                    .zip(check.writable_spec(UpdateMode::Patch))
            }))
        };
        let report = apply();
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["outcomes"].as_array().unwrap().len(), 1);
        assert_eq!(json["outcomes"][0]["status"], "written");
        assert_eq!(
            report.modified_files()[&path.canonicalize().unwrap()].len(),
            1
        );
        report.into_result().unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), expected);
        assert!(
            parse()
                .iter()
                .filter(|dep| dep.section.as_deref() == Some("dependencies"))
                .all(|dep| dep.version_spec.satisfies(&latest))
        );
        let report = apply();
        assert!(report.modified_files().is_empty());
        report.into_result().unwrap();
    }
}
