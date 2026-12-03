#![allow(clippy::unwrap_used)]

use ccu::detector::ProjectDetector;
use ccu::parsers::CargoTomlParser;
use check_updates_core::fetch::{Registry, Release, package_info};
use check_updates_core::manifest::write_requirements;
use check_updates_core::types::UpdateMode;
use check_updates_core::version::RequirementSyntax;
use check_updates_core::{DependencyResolver, Installed, Version};
use std::fs;

#[test]
fn cargo_manifest_text_to_text() {
    let cases = [
        (
            "[dependencies]\r\nserde = '1.0.0' # keep\r\n",
            "[dependencies]\r\nserde = '1.0.1' # keep\r\n",
            UpdateMode::Patch,
            vec![Version::new(1, 0, 1)],
        ),
        (
            "[target.'cfg(target_os = \"a.b\")'.dependencies]\nlocal = { package = 'serde', version = '1.0.0', features = ['derive'] }\n",
            "[target.'cfg(target_os = \"a.b\")'.dependencies]\nlocal = { package = 'serde', version = '1.0.1', features = ['derive'] }\n",
            UpdateMode::Patch,
            vec![Version::new(1, 0, 1)],
        ),
        (
            "dependencies.serde.version = \"=1.0.0\"\n",
            "dependencies.serde.version = \"=1.0.1\"\n",
            UpdateMode::Patch,
            vec![Version::new(1, 0, 1)],
        ),
        (
            "[dependencies]\nserde = \">=1.0, <2.0\"\n",
            "[dependencies]\nserde = \">=2.1.0, <3.0.0\"\n",
            UpdateMode::Latest,
            vec![Version::new(1, 0, 1), Version::new(2, 1, 0)],
        ),
        (
            "[dependencies]\nserde = \"1.0.\\u0030\"\n",
            "[dependencies]\nserde = \"1.0.1\"\n",
            UpdateMode::Patch,
            vec![Version::new(1, 0, 1)],
        ),
    ];

    for (input, expected, mode, versions) in cases {
        let project = tempfile::tempdir_in(".").unwrap();
        let path = project.path().join("Cargo.toml");
        fs::write(&path, input).unwrap();
        let files = ProjectDetector::new(project.path().file_name().unwrap().into())
            .detect()
            .unwrap();
        assert_eq!(files.len(), 1);
        let manifest = &files[0].path;
        let parse = || CargoTomlParser::new().parse_declarations(manifest).unwrap();
        let latest = versions.last().unwrap();
        let info = package_info(
            Registry::CratesIo,
            "serde",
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
                .map(|declaration| {
                    DependencyResolver::new().resolve(
                        &declaration.dep,
                        &info,
                        &Installed::without_lock(Ok(())),
                        RequirementSyntax::Cargo,
                    )
                })
                .collect();
            write_requirements(checks.iter().filter_map(|check| {
                check
                    .dependency
                    .location
                    .as_ref()
                    .zip(check.writable_spec(mode))
            }))
            .unwrap()
        };

        assert_eq!(apply().len(), 1, "{input}");
        assert_eq!(fs::read_to_string(&path).unwrap(), expected);
        assert!(
            parse()
                .iter()
                .all(|declaration| declaration.dep.version_spec.satisfies(latest))
        );
        assert!(apply().is_empty());
    }
}

#[test]
fn inherited_declarations_share_one_workspace_write() {
    let project = tempfile::tempdir_in(".").unwrap();
    let root = project.path().join("Cargo.toml");
    fs::write(
        &root,
        "[workspace]\nmembers = ['a', 'b']\n[workspace.dependencies]\nserde = '1.0.0'\n",
    )
    .unwrap();
    for member in ["a", "b"] {
        fs::create_dir(project.path().join(member)).unwrap();
        fs::write(
            project.path().join(member).join("Cargo.toml"),
            format!("[package]\nname = '{member}'\n[dependencies]\nserde.workspace = true\n"),
        )
        .unwrap();
    }

    let (manifests, _) = ProjectDetector::new(project.path().file_name().unwrap().into())
        .detect_with_workspace_root()
        .unwrap();
    let relative_member = std::path::Path::new(project.path().file_name().unwrap()).join("a");
    let (member_manifests, workspace_root) = ProjectDetector::new(relative_member)
        .detect_with_workspace_root()
        .unwrap();
    assert_eq!(member_manifests.len(), 1);
    assert_eq!(
        workspace_root.canonicalize().unwrap(),
        project.path().canonicalize().unwrap()
    );
    let mut parser = CargoTomlParser::new();
    parser.load_workspace_deps(&root).unwrap();
    let declarations: Vec<_> = manifests
        .iter()
        .flat_map(|manifest| parser.parse_declarations(&manifest.path).unwrap())
        .collect();
    assert_eq!(declarations.len(), 3);
    assert!(
        declarations
            .iter()
            .all(|d| d.dep.declaration_id() == declarations[0].dep.declaration_id())
    );
    let target = Version::new(1, 0, 1);
    let spec = declarations[0]
        .dep
        .version_spec
        .rewrite(&target, UpdateMode::Patch, RequirementSyntax::Cargo)
        .unwrap();
    let written = write_requirements(
        declarations
            .iter()
            .map(|d| (d.dep.location.as_ref().unwrap(), &spec)),
    )
    .unwrap();
    assert_eq!(written[&root.canonicalize().unwrap()].len(), 1);
    assert_eq!(
        fs::read_to_string(root).unwrap(),
        "[workspace]\nmembers = ['a', 'b']\n[workspace.dependencies]\nserde = '1.0.1'\n"
    );
}
