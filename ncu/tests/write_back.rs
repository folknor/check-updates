#![allow(clippy::unwrap_used)]

use check_updates_core::manifest::write_requirements;
use check_updates_core::types::UpdateMode;
use check_updates_core::version::RequirementSyntax;
use check_updates_core::{DependencyResolver, Installed, PackageInfo, Version};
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
        let info = PackageInfo {
            name: "test".into(),
            versions: vec![latest.clone()],
            latest: latest.clone(),
            latest_stable: Some(latest.clone()),
            published_at: Default::default(),
        };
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
            write_requirements(checks.iter().filter_map(|check| {
                check
                    .dependency
                    .location
                    .as_ref()
                    .zip(check.writable_spec(UpdateMode::Patch))
            }))
            .unwrap()
        };
        assert_eq!(apply()[&path.canonicalize().unwrap()].len(), 1);
        assert_eq!(fs::read_to_string(&path).unwrap(), expected);
        assert!(
            parse()
                .iter()
                .filter(|dep| dep.section.as_deref() == Some("dependencies"))
                .all(|dep| dep.version_spec.satisfies(&latest))
        );
        assert!(apply().is_empty());
    }
}
