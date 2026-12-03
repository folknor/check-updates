#![allow(clippy::unwrap_used)]

use check_updates_core::fetch::{Registry, Release, package_info};
use check_updates_core::manifest::write_requirements;
use check_updates_core::types::UpdateMode;
use check_updates_core::version::RequirementSyntax;
use check_updates_core::{DependencyResolver, Installed, Version};
use pcu::detector::ProjectDetector;
use pcu::parsers::{CondaParser, DependencyParser, PyProjectParser, RequirementsParser};
use std::fs;

#[test]
fn python_manifest_text_to_text() {
    type Case = (&'static str, &'static str, usize, UpdateMode);
    let parsers: &[(&str, &dyn DependencyParser, &[Case])] = &[
        (
            "requirements.txt",
            &RequirementsParser,
            &[
                (
                    "foo  ( >= 1.0.0 ) ; python_version < '3.9'\r\nfoo[extra]==1.0.0",
                    "foo  ( >=1.0.1 ) ; python_version < '3.9'\r\nfoo[extra]==1.0.1",
                    2,
                    UpdateMode::Patch,
                ),
                (
                    "foo[extra] \\\r\n  >= 1.0.0  # keep\r\n",
                    "foo[extra] \\\r\n  >=1.0.1  # keep\r\n",
                    1,
                    UpdateMode::Patch,
                ),
                (
                    "foo==1.0.0 \\\n  --hash=sha256:ab\n",
                    "foo==1.0.0 \\\n  --hash=sha256:ab\n",
                    0,
                    UpdateMode::Latest,
                ),
                (
                    "foo>=1.0.0, \\\n <2.0.0\n",
                    "foo>=1.0.0, \\\n <2.0.0\n",
                    0,
                    UpdateMode::Latest,
                ),
            ],
        ),
        (
            "pyproject.toml",
            &PyProjectParser,
            &[
                (
                    "[project]\ndependencies = [\"foo>=1.0.0; python_version < '3.9'\", \"foo>=1.0.0; python_version >= '3.9'\"]\n",
                    "[project]\ndependencies = [\"foo>=1.0.1; python_version < '3.9'\", \"foo>=1.0.1; python_version >= '3.9'\"]\n",
                    2,
                    UpdateMode::Patch,
                ),
                (
                    "[tool.uv]\nconstraint-dependencies = ['foo==1.0.0']\n[dependency-groups]\n# foo = ['foo==1.0.0']\nfoo = ['foo==1.0.0', 'foo==1.0.0']\n",
                    "[tool.uv]\nconstraint-dependencies = ['foo==1.0.0']\n[dependency-groups]\n# foo = ['foo==1.0.0']\nfoo = ['foo==1.0.1', 'foo==1.0.1']\n",
                    2,
                    UpdateMode::Patch,
                ),
                (
                    "[build-system]\nrequires = [\"foo>=1.0.0, <2.0.0\"]\n[tool.poetry.dependencies] # runtime\nfoo = { version = '1.0.0', extras = ['x'] }\n",
                    "[build-system]\nrequires = [\"foo>=1.0.1,<2.0.0\"]\n[tool.poetry.dependencies] # runtime\nfoo = { version = '1.0.1', extras = ['x'] }\n",
                    2,
                    UpdateMode::Patch,
                ),
                (
                    "[project]\ndependencies = [\"foo (>=1.0.0); python_version < \\\"3.9\\\"\"]\n",
                    "[project]\ndependencies = [\"foo (>=1.0.1); python_version < \\\"3.9\\\"\"]\n",
                    1,
                    UpdateMode::Patch,
                ),
                (
                    "[project]\ndependencies = [\"foo>=1.\\u0030.0\"]\n",
                    "[project]\ndependencies = [\"foo>=1.\\u0030.0\"]\n",
                    0,
                    UpdateMode::Latest,
                ),
                (
                    "[tool.poetry.group.'test.extra'.dependencies]\nfoo = '0.*'\n",
                    "[tool.poetry.group.'test.extra'.dependencies]\nfoo = '1.*'\n",
                    1,
                    UpdateMode::Latest,
                ),
            ],
        ),
        (
            "environment.yml",
            &CondaParser,
            &[
                (
                    "name: example\nchannels: [default]\ndependencies:\n  - 'defaults::foo=1.0.0' # keep\n  - pip:\n      - \"foo[extra] (>=1.0.0)\"\n",
                    "name: example\nchannels: [default]\ndependencies:\n  - 'defaults::foo=1.0.1' # keep\n  - pip:\n      - \"foo[extra] (>=1.0.1)\"\n",
                    2,
                    UpdateMode::Patch,
                ),
                (
                    "dependencies:\n  - foo=1.0\n",
                    "dependencies:\n  - foo=1.1\n",
                    1,
                    UpdateMode::Minor,
                ),
                (
                    "dependencies: [foo=1.0.0]\n",
                    "dependencies: [foo=1.0.0]\n",
                    0,
                    UpdateMode::Patch,
                ),
            ],
        ),
    ];

    for (file, parser, cases) in parsers {
        for &(input, expected, count, mode) in *cases {
            let project = tempfile::tempdir_in(".").unwrap();
            let path = project.path().join(file);
            fs::write(&path, input).unwrap();
            let files = ProjectDetector::new(project.path().file_name().unwrap().into())
                .detect()
                .unwrap();
            assert_eq!(files.len(), 1);
            let parse = || parser.parse(&files[0].path).unwrap();
            let latest = if mode == UpdateMode::Minor {
                Version::new(1, 1, 0)
            } else {
                Version::new(1, 0, 1)
            };
            let versions = [latest.clone()];
            let info = package_info(
                Registry::PyPi,
                "foo",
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
                            RequirementSyntax::Python,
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
            let written = apply();
            assert_eq!(
                written
                    .values()
                    .map(std::collections::BTreeSet::len)
                    .sum::<usize>(),
                count,
                "{input}"
            );
            assert_eq!(fs::read_to_string(&path).unwrap(), expected);
            if count > 0 {
                let dependencies = parse();
                assert_eq!(dependencies.len(), count);
                assert!(
                    dependencies
                        .iter()
                        .all(|dep| dep.version_spec.satisfies(&latest))
                );
            } else {
                assert!(
                    parse()
                        .iter()
                        .all(|dep| dep.declaration_blocker().is_some())
                );
            }
            assert!(apply().is_empty());
            assert_eq!(fs::read_to_string(&path).unwrap(), expected);
        }
    }
}

#[test]
fn requirements_includes_share_one_write_and_keep_distinct_lines() {
    let project = tempfile::tempdir_in(".").unwrap();
    let root = project.path().join("requirements.txt");
    let dev = project.path().join("requirements-dev.txt");
    fs::write(&root, "foo>=1.0.0\nfoo>=1.0.0\n").unwrap();
    fs::write(&dev, "-r ./requirements.txt\n").unwrap();
    let parser = RequirementsParser;
    let included = parser.parse(&dev).unwrap();
    let direct = parser.parse(&root.canonicalize().unwrap()).unwrap();
    assert_ne!(included[0].declaration_id(), included[1].declaration_id());
    for (include, declaration) in included.iter().zip(&direct) {
        assert_eq!(include.declaration_id(), declaration.declaration_id());
    }
    let latest = Version::new(1, 0, 1);
    let spec = direct[0]
        .version_spec
        .rewrite(&latest, UpdateMode::Patch, RequirementSyntax::Python)
        .unwrap();
    let written = write_requirements(
        included
            .iter()
            .chain(&direct)
            .map(|dep| (dep.location.as_ref().unwrap(), &spec)),
    )
    .unwrap();
    assert_eq!(written[&root.canonicalize().unwrap()].len(), 2);
    assert_eq!(
        fs::read_to_string(&root).unwrap(),
        "foo>=1.0.1\nfoo>=1.0.1\n"
    );
    assert_eq!(fs::read_to_string(&dev).unwrap(), "-r ./requirements.txt\n");
}
