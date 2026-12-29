use super::membership::npm_membership;
use super::*;
use std::fs;
use tempfile::TempDir;

fn write_package_json(dir: &Path, body: &str) -> Result<()> {
    fs::create_dir_all(dir)?;
    fs::write(dir.join("package.json"), body)?;
    Ok(())
}

#[test]
fn recursive_workspace_glob_skips_node_modules() -> Result<()> {
    let tmp = TempDir::new()?;
    let root = tmp.path();

    write_package_json(root, r#"{"name":"root","workspaces":["packages/**"]}"#)?;
    write_package_json(&root.join("packages/a"), r#"{"name":"a"}"#)?;
    write_package_json(&root.join("packages/b"), r#"{"name":"b"}"#)?;
    // Installed third-party copies that "packages/**" also matches.
    write_package_json(
        &root.join("packages/a/node_modules/lodash"),
        r#"{"name":"lodash"}"#,
    )?;
    write_package_json(
        &root.join("packages/a/node_modules/@scope/pkg"),
        r#"{"name":"@scope/pkg"}"#,
    )?;
    write_package_json(
        &root.join("packages/b/node_modules/left-pad"),
        r#"{"name":"left-pad"}"#,
    )?;

    let detected = ProjectDetector::new(root.to_path_buf())
        .workspace()?
        .manifests;
    let paths: Vec<_> = detected.iter().map(|d| d.file.path.clone()).collect();

    assert_eq!(paths.len(), 3, "detected: {paths:?}");
    assert!(
        paths
            .iter()
            .all(|p| !p.components().any(|c| c.as_os_str() == "node_modules")),
        "detected: {paths:?}"
    );
    Ok(())
}

#[test]
fn recursive_workspace_glob_skips_hidden_directories() -> Result<()> {
    let tmp = TempDir::new()?;
    let root = tmp.path();

    write_package_json(root, r#"{"name":"root","workspaces":["packages/**"]}"#)?;
    write_package_json(&root.join("packages/a"), r#"{"name":"a"}"#)?;
    write_package_json(&root.join("packages/.cache/stale"), r#"{"name":"stale"}"#)?;

    let detected = ProjectDetector::new(root.to_path_buf())
        .workspace()?
        .manifests;
    assert_eq!(detected.len(), 2, "detected: {detected:?}");
    Ok(())
}

#[test]
fn overlapping_patterns_yield_each_manifest_once() -> Result<()> {
    let tmp = TempDir::new()?;
    let root = tmp.path();

    write_package_json(
        root,
        r#"{"name":"root","workspaces":["packages/*","packages/**","."]}"#,
    )?;
    write_package_json(&root.join("packages/a"), r#"{"name":"a"}"#)?;
    write_package_json(&root.join("packages/b"), r#"{"name":"b"}"#)?;

    let detected = ProjectDetector::new(root.to_path_buf())
        .workspace()?
        .manifests;
    let mut normalized: Vec<_> = detected.iter().map(|d| normalize(&d.file.path)).collect();
    let total = normalized.len();
    normalized.sort();
    normalized.dedup();

    assert_eq!(total, 3, "detected: {detected:?}");
    assert_eq!(normalized.len(), total, "duplicate manifests: {detected:?}");
    Ok(())
}

#[test]
fn npm_braces_and_negation_control_discovery_and_lock_ownership() -> Result<()> {
    let tmp = TempDir::new()?;
    let root = tmp.path();
    write_package_json(
        root,
        r#"{"name":"root","workspaces":["packages/{a,b,c}","!packages/{b,d}","!!extras/{keep,also}"]}"#,
    )?;
    let lockfile = root.join("package-lock.json");
    fs::write(&lockfile, "{}")?;
    for path in ["packages/a", "packages/b", "packages/c", "extras/keep"] {
        write_package_json(&root.join(path), "{}")?;
    }

    let workspace = ProjectDetector::new(root.to_path_buf()).workspace()?;
    let paths: Vec<_> = workspace
        .manifests
        .iter()
        .map(|manifest| manifest.file.path.clone())
        .collect();
    assert_eq!(
        paths,
        [
            root.join("package.json"),
            root.join("packages/a/package.json"),
            root.join("packages/c/package.json"),
            root.join("extras/keep/package.json"),
        ]
    );

    let included = ProjectDetector::new(root.join("packages/c")).workspace()?;
    assert!(matches!(
        &included.manifests[0].lockfile,
        LockfileState::Found { path, .. } if path == &lockfile
    ));
    let excluded = ProjectDetector::new(root.join("packages/b")).workspace()?;
    assert!(matches!(
        excluded.manifests[0].lockfile,
        LockfileState::Unlocked(_)
    ));
    Ok(())
}

#[test]
fn later_npm_positive_pattern_cancels_a_matching_exclusion() {
    let root = Path::new("root");
    let claim = |membership: &membership::Membership, member: &str| {
        membership.claim(root, &root.join(member))
    };

    let membership = npm_membership(["packages/**", "!packages/b/**", "packages/b/a"].into_iter());
    assert_eq!(claim(&membership, "packages/b/a"), Claim::Member);
    assert_eq!(claim(&membership, "packages/b/other"), Claim::Member);

    let membership = npm_membership(["packages/**", "!packages/b/**"].into_iter());
    assert_eq!(claim(&membership, "packages/b"), Claim::NotMember);
    assert_eq!(claim(&membership, "packages/b/a"), Claim::NotMember);
    assert_eq!(claim(&membership, "packages/a"), Claim::Member);
}

// A pattern ncu cannot evaluate settles nothing it might decide: a definite
// exclusion still excludes, but neither side may call a path it could
// name a member or a non-member.
#[test]
fn an_unsupported_pattern_is_uncertain_only_where_it_could_decide() {
    let root = Path::new("root");
    let claim = |membership: &membership::Membership, member: &str| {
        membership.claim(root, &root.join(member))
    };

    let membership = npm_membership(["packages/*", "tools/["].into_iter());
    assert_eq!(membership.problems().len(), 1);
    assert_eq!(claim(&membership, "packages/a"), Claim::Member);
    assert!(matches!(claim(&membership, "tools/x"), Claim::Unknown(_)));

    let membership = npm_membership(["packages/*", "!packages/[", "!packages/b"].into_iter());
    assert!(matches!(
        claim(&membership, "packages/a"),
        Claim::Unknown(_)
    ));
    assert_eq!(claim(&membership, "packages/b"), Claim::NotMember);
    assert_eq!(claim(&membership, "apps/a"), Claim::NotMember);

    // A later positive pattern that a valid arm matches cancels the whole
    // exclusion, its unsupported arm included; the syntax is still reported.
    let membership = npm_membership(["packages/*", "!packages/{a,[}", "packages/a"].into_iter());
    assert_eq!(claim(&membership, "packages/a"), Claim::Member);
    assert_eq!(claim(&membership, "packages/b"), Claim::Member);
    assert_eq!(membership.problems().len(), 1);

    let membership = npm_membership(["packages/*", "../outside"].into_iter());
    assert!(matches!(claim(&membership, "apps/a"), Claim::Unknown(_)));
}

// The root run and the member run must give the same answer about a member
// that an invalid pattern might name.
#[test]
fn an_invalid_pattern_is_uncertain_from_root_and_member() -> Result<()> {
    let tmp = TempDir::new()?;
    let root = tmp.path();
    write_package_json(
        root,
        r#"{"name":"root","workspaces":["packages/*","tools/["]}"#,
    )?;
    fs::write(root.join("package-lock.json"), "{}")?;
    write_package_json(&root.join("packages/a"), "{}")?;
    write_package_json(&root.join("tools/x"), "{}")?;
    fs::write(root.join("tools/x/package-lock.json"), "{}")?;

    let ws = ProjectDetector::new(root.to_path_buf()).workspace()?;
    let paths: Vec<_> = ws.manifests.iter().map(|m| m.file.path.clone()).collect();
    assert_eq!(
        paths,
        [
            root.join("package.json"),
            root.join("packages/a/package.json")
        ]
    );
    assert!(
        ws.diagnostics.iter().any(|d| d.contains("tools/[")),
        "diagnostics: {:?}",
        ws.diagnostics
    );

    let ws = ProjectDetector::new(root.join("tools/x")).workspace()?;
    assert!(
        matches!(lockfile(&ws), LockfileState::Unknown(reason) if reason.contains("tools/[")),
        "{:?}",
        lockfile(&ws)
    );

    // A member the valid pattern settles is still told about the bad one.
    let ws = ProjectDetector::new(root.join("packages/a")).workspace()?;
    assert!(matches!(lockfile(&ws), LockfileState::Found { .. }));
    assert!(ws.diagnostics.iter().any(|d| d.contains("tools/[")));
    Ok(())
}

#[test]
fn a_malformed_workspaces_field_makes_ownership_unknown() -> Result<()> {
    let tmp = TempDir::new()?;
    let root = tmp.path();
    write_package_json(&root.join("packages/a"), "{}")?;
    fs::write(root.join("package-lock.json"), "{}")?;
    fs::write(root.join("packages/a/package-lock.json"), "{}")?;

    for workspaces in [r#""packages/*""#, "{}", r#"["packages/*", 1]"#] {
        write_package_json(
            root,
            &format!(r#"{{"name":"root","workspaces":{workspaces}}}"#),
        )?;
        let ws = ProjectDetector::new(root.join("packages/a")).workspace()?;
        assert!(
            matches!(lockfile(&ws), LockfileState::Unknown(_)),
            "{workspaces}: {:?}",
            lockfile(&ws)
        );

        let ws = ProjectDetector::new(root.to_path_buf()).workspace()?;
        assert_eq!(ws.manifests.len(), 1);
        assert!(ws.diagnostics.iter().any(|d| d.contains("not a list")));
    }
    Ok(())
}

// A globstar below a symlink that leads back into the branch still judges
// the link itself: only recursion through it stops.
#[cfg(unix)]
#[test]
fn a_cycle_link_is_judged_before_recursion_stops() -> Result<()> {
    let tmp = TempDir::new()?;
    let root = tmp.path();
    write_package_json(root, r#"{"name":"root","workspaces":["packages/**/loop"]}"#)?;
    write_package_json(&root.join("packages/a"), "{}")?;
    std::os::unix::fs::symlink(root.join("packages/a"), root.join("packages/a/loop"))?;

    let ws = ProjectDetector::new(root.to_path_buf()).workspace()?;
    let paths: Vec<_> = ws.manifests.iter().map(|m| m.file.path.clone()).collect();
    assert_eq!(
        paths,
        [
            root.join("package.json"),
            root.join("packages/a/loop/package.json")
        ]
    );
    Ok(())
}

// Exclusions used to be matched against the path as typed, which failed for
// a relative project path and let every excluded member through.
#[test]
fn a_relative_project_path_honours_exclusions() -> Result<()> {
    let tmp = tempfile::Builder::new()
        .prefix("detector-relative-")
        .tempdir_in(".")?;
    let root = tmp.path();
    write_package_json(
        root,
        r#"{"name":"root","workspaces":["packages/*","!packages/b"]}"#,
    )?;
    write_package_json(&root.join("packages/a"), "{}")?;
    write_package_json(&root.join("packages/b"), "{}")?;
    write_package_json(&root.join("packages/node_modules"), "{}")?;

    let relative = PathBuf::from(".").join(root.file_name().expect("temp dir name"));
    let ws = ProjectDetector::new(relative.clone()).workspace()?;
    let paths: Vec<_> = ws.manifests.iter().map(|m| m.file.path.clone()).collect();
    assert_eq!(
        paths,
        [
            relative.join("package.json"),
            relative.join("packages/a/package.json")
        ]
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn a_symlink_cycle_under_a_globstar_ends_the_walk() -> Result<()> {
    let tmp = TempDir::new()?;
    let root = tmp.path();
    write_package_json(root, r#"{"name":"root","workspaces":["packages/**"]}"#)?;
    write_package_json(&root.join("packages/a"), "{}")?;
    std::os::unix::fs::symlink(root.join("packages"), root.join("packages/a/loop"))?;

    let ws = ProjectDetector::new(root.to_path_buf()).workspace()?;
    assert_eq!(ws.manifests.len(), 2, "{:?}", ws.manifests);
    assert!(ws.diagnostics.iter().any(|d| d.contains("leads back")));
    Ok(())
}

#[test]
fn yarn_object_workspaces_are_expanded() -> Result<()> {
    let tmp = TempDir::new()?;
    let root = tmp.path();

    write_package_json(
        root,
        r#"{"name":"root","workspaces":{"packages":["packages/*"],"nohoist":["**/react"]}}"#,
    )?;
    write_package_json(&root.join("packages/a"), r#"{"name":"a"}"#)?;

    let detected = ProjectDetector::new(root.to_path_buf())
        .workspace()?
        .manifests;
    assert_eq!(detected.len(), 2, "detected: {detected:?}");
    Ok(())
}

#[test]
fn project_inside_node_modules_still_detects_its_own_members() -> Result<()> {
    let tmp = TempDir::new()?;
    let root = tmp.path().join("node_modules/some-pkg");

    write_package_json(&root, r#"{"name":"some-pkg","workspaces":["packages/*"]}"#)?;
    write_package_json(&root.join("packages/a"), r#"{"name":"a"}"#)?;

    let detected = ProjectDetector::new(root.clone()).workspace()?.manifests;
    assert_eq!(detected.len(), 2, "detected: {detected:?}");
    Ok(())
}

// The project path is data, not pattern. A directory literally named `app[1]`
// must not have `[1]` read as a character class, or every member vanishes.
#[test]
fn metacharacters_in_the_project_path_are_literal() -> Result<()> {
    let tmp = TempDir::new()?;
    let root = tmp.path().join("app[1]");

    write_package_json(&root, r#"{"name":"root","workspaces":["packages/*"]}"#)?;
    write_package_json(&root.join("packages/a"), r#"{"name":"a"}"#)?;

    let detected = ProjectDetector::new(root.clone()).workspace()?.manifests;
    assert_eq!(detected.len(), 2, "detected: {detected:?}");
    Ok(())
}

// `*` and `?` in the project path are the same problem with a subtler symptom:
// they match, but they also match sibling directories the user never pointed at.
#[test]
fn a_star_in_the_project_path_does_not_match_siblings() -> Result<()> {
    let tmp = TempDir::new()?;
    let root = tmp.path().join("v*");

    write_package_json(&root, r#"{"name":"root","workspaces":["packages/*"]}"#)?;
    write_package_json(&root.join("packages/a"), r#"{"name":"a"}"#)?;
    // A sibling that an unescaped `v*` prefix would sweep in.
    write_package_json(
        &tmp.path().join("v2/packages/intruder"),
        r#"{"name":"intruder"}"#,
    )?;

    let detected = ProjectDetector::new(root.clone()).workspace()?.manifests;
    let paths: Vec<_> = detected.iter().map(|d| d.file.path.clone()).collect();
    assert_eq!(paths.len(), 2, "detected: {paths:?}");
    assert!(
        !paths.iter().any(|p| p.to_string_lossy().contains("v2")),
        "detected: {paths:?}"
    );
    Ok(())
}

/// The lock file governing the first manifest.
fn lockfile(ws: &Workspace) -> &LockfileState {
    &ws.manifests[0].lockfile
}

// Ownership is per manifest: from the outer root, a member claimed by a
// nested workspace with its own lock file is governed by that one, exactly
// as when ncu is run inside the member.
#[test]
fn root_run_respects_a_nested_workspace_lockfile() -> Result<()> {
    let tmp = TempDir::new()?;
    let root = tmp.path();
    write_package_json(root, r#"{"name":"root","workspaces":["packages/**"]}"#)?;
    fs::write(root.join("package-lock.json"), "{}")?;
    write_package_json(
        &root.join("packages/group"),
        r#"{"name":"g","workspaces":["core"]}"#,
    )?;
    fs::write(root.join("packages/group/package-lock.json"), "{}")?;
    write_package_json(&root.join("packages/group/core"), r#"{"name":"core"}"#)?;

    let from_root = ProjectDetector::new(root.to_path_buf()).workspace()?;
    let core = from_root
        .manifests
        .iter()
        .find(|m| m.file.path.ends_with("group/core/package.json"))
        .expect("core detected");
    let LockfileState::Found { dir, .. } = &core.lockfile else {
        panic!("expected a lock file: {:?}", core.lockfile);
    };
    assert!(dir.ends_with("packages/group"), "governed by {dir:?}");

    let from_member = ProjectDetector::new(root.join("packages/group/core")).workspace()?;
    let LockfileState::Found {
        dir: member_dir, ..
    } = lockfile(&from_member)
    else {
        panic!("expected a lock file: {:?}", lockfile(&from_member));
    };
    assert_eq!(member_dir, dir);
    Ok(())
}

// An ancestor whose workspace file cannot be read might claim the project;
// the answer is unknown, not "no lock file".
#[test]
fn an_unreadable_ancestor_config_makes_ownership_unknown() -> Result<()> {
    let tmp = TempDir::new()?;
    pnpm_workspace(tmp.path())?;
    fs::write(
        tmp.path().join("pnpm-workspace.yaml"),
        "packages: [unclosed\n",
    )?;
    fs::write(tmp.path().join("packages/core/pnpm-lock.yaml"), "x")?;

    let ws = ProjectDetector::new(tmp.path().join("packages/core")).workspace()?;
    assert!(matches!(lockfile(&ws), LockfileState::Unknown(_)));
    Ok(())
}

// A workspace root holding two managers' lock files may claim the member;
// the member's own stray lock file does not get to win by default.
#[test]
fn an_ambiguous_ancestor_makes_ownership_unknown() -> Result<()> {
    let tmp = TempDir::new()?;
    let root = tmp.path();
    write_package_json(root, r#"{"name":"root","workspaces":["packages/*"]}"#)?;
    fs::write(root.join("package-lock.json"), "{}")?;
    fs::write(root.join("yarn.lock"), "")?;
    write_package_json(&root.join("packages/core"), r#"{"name":"core"}"#)?;
    fs::write(root.join("packages/core/package-lock.json"), "{}")?;

    let ws = ProjectDetector::new(root.join("packages/core")).workspace()?;
    assert!(matches!(lockfile(&ws), LockfileState::Unknown(_)));

    // Same with a root manifest that cannot be parsed.
    fs::write(root.join("package.json"), "{ not json")?;
    let ws = ProjectDetector::new(root.join("packages/core")).workspace()?;
    assert!(matches!(lockfile(&ws), LockfileState::Unknown(_)));
    Ok(())
}

// pnpm runs a member's own hooks too, so they block the floor baseline.
#[test]
fn a_member_pnpmfile_blocks_the_floor_baseline() -> Result<()> {
    let tmp = TempDir::new()?;
    pnpm_workspace(tmp.path())?;
    fs::write(
        tmp.path().join("pnpm-workspace.yaml"),
        "packages:\n  - packages/*\nsharedWorkspaceLockfile: false\n",
    )?;
    fs::write(tmp.path().join("packages/core/.pnpmfile.cjs"), "")?;

    let ws = ProjectDetector::new(tmp.path().join("packages/core")).workspace()?;
    assert!(matches!(lockfile(&ws), LockfileState::Unlocked(Err(_))));
    Ok(())
}

#[test]
fn an_unreadable_pnpm_root_manifest_blocks_member_floors() -> Result<()> {
    let tmp = TempDir::new()?;
    let root = tmp.path();
    pnpm_workspace(root)?;
    fs::remove_file(root.join("pnpm-lock.yaml"))?;
    let detector = ProjectDetector::new(root.join("packages/core"));

    let ws = detector.workspace()?;
    assert!(matches!(lockfile(&ws), LockfileState::Unlocked(Ok(()))));

    for invalid in [b"{ not json".as_slice(), &[0xff]] {
        fs::write(root.join("package.json"), invalid)?;
        let ws = detector.workspace()?;
        assert!(matches!(
            lockfile(&ws),
            LockfileState::Unlocked(Err(reason))
                if reason.message().contains("package.json could not be read")
        ));
    }
    Ok(())
}

#[test]
fn an_unreadable_root_manifest_blocks_yarn_lock_lookup() -> Result<()> {
    let tmp = TempDir::new()?;
    write_package_json(tmp.path(), "{ not json")?;
    fs::write(tmp.path().join("yarn.lock"), "")?;

    let ws = ProjectDetector::new(tmp.path().to_path_buf()).workspace()?;
    assert!(matches!(
        lockfile(&ws),
        LockfileState::Unknown(reason) if reason.contains("package.json could not be read")
    ));
    Ok(())
}

#[test]
fn an_unreadable_npmrc_makes_pnpm_lock_selection_unknown() -> Result<()> {
    let tmp = TempDir::new()?;
    let root = tmp.path();
    pnpm_workspace(root)?;
    fs::write(root.join(".npmrc"), [0xff])?;

    let detector = ProjectDetector::new(root.join("packages/core"));
    let ws = detector.workspace()?;
    assert!(matches!(
        lockfile(&ws),
        LockfileState::Unknown(reason) if reason.contains(".npmrc could not be read")
    ));

    fs::remove_file(root.join("pnpm-lock.yaml"))?;
    let ws = detector.workspace()?;
    assert!(matches!(
        lockfile(&ws),
        LockfileState::Unknown(reason) if reason.contains(".npmrc could not be read")
    ));
    Ok(())
}

// With no lock file, an unreadable .yarnrc.yml means the declared floor
// cannot be trusted either.
#[test]
fn an_unreadable_yarnrc_blocks_the_floor_baseline() -> Result<()> {
    let tmp = TempDir::new()?;
    write_package_json(tmp.path(), r#"{"name":"root"}"#)?;
    fs::write(
        tmp.path().join(".yarnrc.yml"),
        "defaultProtocol: [unclosed\n",
    )?;

    let ws = ProjectDetector::new(tmp.path().to_path_buf()).workspace()?;
    assert!(matches!(lockfile(&ws), LockfileState::Unlocked(Err(_))));
    Ok(())
}

#[test]
fn unlocked_yarn_default_protocol_controls_floor_and_registry() -> Result<()> {
    use check_updates_core::types::Source;

    let tmp = TempDir::new()?;
    let root = tmp.path();
    let detector = ProjectDetector::new(root.to_path_buf());
    for (manifest, protocol, redirected) in [
        (r#"{"name":"root"}"#, "workspace:", true),
        (r#"{"packageManager":"yarn@4.0.0"}"#, "workspace:", true),
        (r#"{"packageManager":"yarn@4.0.0"}"#, "npm:", false),
        (r#"{"packageManager":"npm@11.0.0"}"#, "workspace:", false),
    ] {
        write_package_json(root, manifest)?;
        fs::write(
            root.join(".yarnrc.yml"),
            format!("defaultProtocol: '{protocol}'\n"),
        )?;
        let ws = detector.workspace()?;
        let source = ws.manifests[0].registries.source("example");
        if redirected {
            assert!(matches!(
                lockfile(&ws),
                LockfileState::Unlocked(Err(UnknownReason::Redirected(reason)))
                    if reason.contains("defaultProtocol") && reason.contains(protocol)
            ));
            assert!(matches!(source, Source::AmbiguousRegistry));
        } else {
            assert!(matches!(lockfile(&ws), LockfileState::Unlocked(Ok(()))));
            assert!(matches!(source, Source::Npm));
        }
    }
    Ok(())
}

#[test]
fn unlocked_yarn_classifies_registry_per_declaration() -> Result<()> {
    use crate::parsers::package_json::PackageJsonParser;
    use check_updates_core::types::Source;

    let tmp = TempDir::new()?;
    let root = tmp.path();
    write_package_json(
        root,
        r#"{
            "packageManager": "yarn@4.0.0",
            "dependencies": {"example": "^1", "alias": "npm:example@^1"},
            "devDependencies": {"example": "npm:example@^1"}
        }"#,
    )?;
    let detector = ProjectDetector::new(root.to_path_buf());
    let parser = PackageJsonParser::new();
    for (config, explicit_source) in [
        ("defaultProtocol: 'workspace:'\n", Source::Npm),
        (
            "defaultProtocol: 'workspace:'\nnpmRegistryServer: 'https://registry.example/'\n",
            Source::AlternateRegistry,
        ),
        ("defaultProtocol: [unclosed\n", Source::AmbiguousRegistry),
    ] {
        fs::write(root.join(".yarnrc.yml"), config)?;
        let ws = detector.workspace()?;
        let context = &ws.manifests[0];
        let (deps, unchecked) =
            parser.parse_with_registries(&context.file.path, &context.registries)?;
        assert!(unchecked.is_empty());
        assert_eq!(deps.len(), 3);
        for dep in deps {
            assert_eq!(dep.name, "example");
            if dep.manifest_key.is_some() || dep.section.as_deref() == Some("devDependencies") {
                assert_eq!(dep.source, explicit_source);
            } else {
                assert_eq!(dep.source, Source::AmbiguousRegistry);
            }
        }
    }
    Ok(())
}

#[test]
fn shrinkwrap_takes_precedence_over_package_lock() -> Result<()> {
    let tmp = TempDir::new()?;
    write_package_json(tmp.path(), r#"{"name":"root"}"#)?;
    fs::write(tmp.path().join("package-lock.json"), "{}")?;
    fs::write(tmp.path().join("npm-shrinkwrap.json"), "{}")?;

    let ws = ProjectDetector::new(tmp.path().to_path_buf()).workspace()?;
    let LockfileState::Found { path, .. } = lockfile(&ws) else {
        panic!("expected a lock file: {:?}", lockfile(&ws));
    };
    assert!(path.ends_with("npm-shrinkwrap.json"));
    Ok(())
}

// Run from the root, every member still gets its own lock file when pnpm
// keeps per-project ones.
#[test]
fn root_run_uses_per_member_lockfiles_when_not_shared() -> Result<()> {
    let tmp = TempDir::new()?;
    pnpm_workspace(tmp.path())?;
    fs::write(
        tmp.path().join("pnpm-workspace.yaml"),
        "packages:\n  - packages/*\nsharedWorkspaceLockfile: false\n",
    )?;
    fs::write(tmp.path().join("packages/core/pnpm-lock.yaml"), "x")?;

    let ws = ProjectDetector::new(tmp.path().to_path_buf()).workspace()?;
    let core = ws
        .manifests
        .iter()
        .find(|m| m.file.path.ends_with("packages/core/package.json"))
        .expect("core detected");
    let LockfileState::Found { dir, .. } = &core.lockfile else {
        panic!("expected core's own lock file: {:?}", core.lockfile);
    };
    assert!(dir.ends_with("packages/core"));
    Ok(())
}

// A lock-less nested workspace declaration must not intercept a member
// that the workspace above it installed.
#[test]
fn a_lockless_intermediate_workspace_does_not_hide_the_real_root() -> Result<()> {
    let tmp = TempDir::new()?;
    let root = tmp.path();
    write_package_json(root, r#"{"name":"root","workspaces":["group/*"]}"#)?;
    fs::write(root.join("package-lock.json"), "{}")?;
    write_package_json(&root.join("group"), r#"{"name":"g","workspaces":["*"]}"#)?;
    write_package_json(&root.join("group/core"), r#"{"name":"core"}"#)?;

    let ws = ProjectDetector::new(root.join("group/core")).workspace()?;
    let LockfileState::Found { dir, .. } = lockfile(&ws) else {
        panic!("expected the root lock file: {:?}", lockfile(&ws));
    };
    assert_eq!(dir, &std::path::absolute(root)?);
    Ok(())
}

#[test]
fn an_unparsable_pnpm_workspace_yaml_is_unknown() -> Result<()> {
    let tmp = TempDir::new()?;
    pnpm_workspace(tmp.path())?;
    fs::write(
        tmp.path().join("pnpm-workspace.yaml"),
        "packages: [unclosed\n",
    )?;

    let ws = ProjectDetector::new(tmp.path().to_path_buf()).workspace()?;
    assert!(matches!(lockfile(&ws), LockfileState::Unknown(_)));
    assert!(!ws.diagnostics.is_empty());
    Ok(())
}

/// A pnpm workspace root, laid out like the one this was found on.
fn pnpm_workspace(root: &Path) -> Result<()> {
    write_package_json(root, r#"{"name":"root"}"#)?;
    fs::write(
        root.join("pnpm-workspace.yaml"),
        "packages:\n  - packages/*\n  - '!packages/skip'\n",
    )?;
    fs::write(root.join("pnpm-lock.yaml"), "lockfileVersion: '9.0'\n")?;
    write_package_json(&root.join("packages/core"), r#"{"name":"core"}"#)?;
    write_package_json(&root.join("packages/skip"), r#"{"name":"skip"}"#)?;
    Ok(())
}

// pnpm declares members in pnpm-workspace.yaml, which used to be ignored, so
// a pnpm root checked only its own manifest.
#[test]
fn pnpm_workspace_yaml_declares_members_with_negations() -> Result<()> {
    let tmp = TempDir::new()?;
    pnpm_workspace(tmp.path())?;
    fs::write(
        tmp.path().join("pnpm-workspace.yaml"),
        "packages:\n  - 'packages/{core,skip}'\n  - '!packages/{skip,other}'\n  - packages/skip\n",
    )?;

    let detected = ProjectDetector::new(tmp.path().to_path_buf())
        .workspace()?
        .manifests;
    let paths: Vec<_> = detected.iter().map(|d| d.file.path.clone()).collect();
    assert_eq!(paths.len(), 2, "detected: {paths:?}");
    assert!(
        paths
            .iter()
            .any(|p| p.ends_with("packages/core/package.json"))
    );
    Ok(())
}

// Pointed at a member, the workspace root's lock file governs, and the
// member is checked alone.
#[test]
fn a_member_is_governed_by_its_workspace_lockfile() -> Result<()> {
    let tmp = TempDir::new()?;
    pnpm_workspace(tmp.path())?;
    // A stale standalone lock file inside the member must not win.
    fs::write(tmp.path().join("packages/core/pnpm-lock.yaml"), "stale")?;

    let ws = ProjectDetector::new(tmp.path().join("packages/core")).workspace()?;
    assert_eq!(ws.manifests.len(), 1);
    let LockfileState::Found { path, dir, .. } = &lockfile(&ws) else {
        panic!("expected a lock file: {:?}", lockfile(&ws));
    };
    assert_eq!(
        path,
        &std::path::absolute(tmp.path().join("pnpm-lock.yaml"))?
    );
    assert_eq!(
        importer_key(dir, &tmp.path().join("packages/core")).as_deref(),
        Some("packages/core")
    );
    Ok(())
}

// pnpm reads membership from pnpm-workspace.yaml only; a package.json
// `workspaces` field next to a pnpm lock file claims nothing.
#[test]
fn membership_follows_the_package_manager_of_the_lockfile() -> Result<()> {
    let tmp = TempDir::new()?;
    let root = tmp.path();
    write_package_json(root, r#"{"name":"root","workspaces":["packages/*"]}"#)?;
    fs::write(root.join("pnpm-workspace.yaml"), "packages:\n  - apps/*\n")?;
    fs::write(root.join("pnpm-lock.yaml"), "lockfileVersion: '9.0'\n")?;
    write_package_json(&root.join("packages/core"), r#"{"name":"core"}"#)?;

    let ws = ProjectDetector::new(root.join("packages/core")).workspace()?;
    assert!(
        matches!(lockfile(&ws), LockfileState::Unlocked(_)),
        "the pnpm root does not own packages/core: {:?}",
        lockfile(&ws)
    );

    // And the reverse: a stray pnpm-workspace.yaml in a yarn repo does not
    // override package.json membership.
    fs::remove_file(root.join("pnpm-lock.yaml"))?;
    fs::write(root.join("yarn.lock"), "")?;
    let ws = ProjectDetector::new(root.join("packages/core")).workspace()?;
    assert!(matches!(
        lockfile(&ws),
        LockfileState::Found {
            kind: LockfileType::Yarn,
            ..
        }
    ));
    Ok(())
}

#[test]
fn pnpm_lockfile_false_makes_the_lockfile_ineligible() -> Result<()> {
    let tmp = TempDir::new()?;
    pnpm_workspace(tmp.path())?;
    fs::write(
        tmp.path().join("pnpm-workspace.yaml"),
        "packages:\n  - packages/*\nlockfile: false\noverrides:\n  foo: 1.0.0\n",
    )?;

    let ws = ProjectDetector::new(tmp.path().to_path_buf()).workspace()?;
    assert!(
        !ws.diagnostics.is_empty(),
        "the ignored lock file is reported"
    );
    assert!(
        matches!(lockfile(&ws), LockfileState::Unlocked(Err(_))),
        "overrides make the floor untrustworthy"
    );
    Ok(())
}

#[test]
fn pnpm_10_derives_locking_before_merging_workspace_settings() -> Result<()> {
    let tmp = TempDir::new()?;
    let root = tmp.path();
    pnpm_workspace(root)?;
    write_package_json(root, r#"{"name":"root","packageManager":"pnpm@10.34.0"}"#)?;
    let detector = ProjectDetector::new(root.join("packages/core"));
    fs::write(
        root.join("pnpm-workspace.yaml"),
        "packages: ['packages/*']\nlockfile: false\nsharedWorkspaceLockfile: true\nlockfileDir: ''\n",
    )?;
    fs::write(
        root.join(".npmrc"),
        "lockfile=true\npackage-lock=false\nshared-workspace-lockfile=false\nlockfile-dir=other\n",
    )?;
    let ws = detector.workspace()?;
    assert!(matches!(
        lockfile(&ws),
        LockfileState::Found { dir, .. } if dir == root
    ));

    fs::write(
        root.join("pnpm-workspace.yaml"),
        "packages: ['packages/*']\nlockfile: true\n",
    )?;
    for flags in ["package-lock=false", "lockfile=false\npackage-lock=true"] {
        fs::write(root.join(".npmrc"), flags)?;
        let ws = detector.workspace()?;
        assert!(matches!(lockfile(&ws), LockfileState::Unlocked(Ok(()))));
    }
    Ok(())
}

#[test]
fn pnpm_shared_lockfile_false_uses_the_members_own() -> Result<()> {
    let tmp = TempDir::new()?;
    pnpm_workspace(tmp.path())?;
    fs::write(
        tmp.path().join("pnpm-workspace.yaml"),
        "packages:\n  - packages/*\nsharedWorkspaceLockfile: false\n",
    )?;
    fs::write(tmp.path().join("packages/core/pnpm-lock.yaml"), "x")?;

    let ws = ProjectDetector::new(tmp.path().join("packages/core")).workspace()?;
    let LockfileState::Found { dir, .. } = &lockfile(&ws) else {
        panic!("expected a lock file: {:?}", lockfile(&ws));
    };
    assert_eq!(dir, &std::path::absolute(tmp.path().join("packages/core"))?);
    Ok(())
}

#[test]
fn several_lockfiles_at_the_root_are_unknown() -> Result<()> {
    let tmp = TempDir::new()?;
    write_package_json(tmp.path(), r#"{"name":"root"}"#)?;
    fs::write(tmp.path().join("package-lock.json"), "{}")?;
    fs::write(tmp.path().join("yarn.lock"), "")?;

    let ws = ProjectDetector::new(tmp.path().to_path_buf()).workspace()?;
    assert!(matches!(lockfile(&ws), LockfileState::Unknown(_)));
    Ok(())
}

// Lock writers record a member under the path their glob produced, symlinks
// and all, so the key is the lexical spelling; only `..` is refused.
#[cfg(unix)]
#[test]
fn importer_key_is_the_lexical_spelling() -> Result<()> {
    let tmp = TempDir::new()?;
    let root = tmp.path().join("repo");
    fs::create_dir_all(root.join("packages/core"))?;
    fs::create_dir_all(tmp.path().join("elsewhere/core"))?;
    std::os::unix::fs::symlink(tmp.path().join("elsewhere"), root.join("link"))?;

    assert_eq!(
        importer_key(&root, &root.join("packages/core")).as_deref(),
        Some("packages/core")
    );
    assert_eq!(importer_key(&root, &root), Some(".".to_string()));
    assert_eq!(
        importer_key(&root, &root.join("link/core")).as_deref(),
        Some("link/core")
    );
    // `link/../core` reaches elsewhere/core on disk but reads as repo/core.
    assert_eq!(importer_key(&root, &root.join("link/../core")), None);
    Ok(())
}

// One manifest discovered under two spellings is two importer records; the
// lock does not say which one the declaration resolved through.
#[cfg(unix)]
#[test]
fn a_member_found_under_two_paths_has_an_unknown_lock() -> Result<()> {
    let tmp = TempDir::new()?;
    let root = tmp.path();
    write_package_json(
        root,
        r#"{"name":"root","workspaces":["packages/*","alias/*"]}"#,
    )?;
    fs::write(root.join("package-lock.json"), "{}")?;
    write_package_json(&root.join("packages/core"), r#"{"name":"core"}"#)?;
    fs::create_dir_all(root.join("alias"))?;
    std::os::unix::fs::symlink(root.join("packages/core"), root.join("alias/core"))?;

    let ws = ProjectDetector::new(root.to_path_buf()).workspace()?;
    assert_eq!(ws.manifests.len(), 2);
    let core = &ws.manifests[1];
    assert!(
        matches!(&core.lockfile, LockfileState::Unknown(reason) if reason.contains("several paths")),
        "{:?}",
        core.lockfile
    );
    // The root itself is unaffected.
    assert!(matches!(lockfile(&ws), LockfileState::Found { .. }));
    Ok(())
}

// The kept spelling may reach only a lock-less workspace while another
// spelling is governed by a nested workspace's lock: still unknown.
#[cfg(unix)]
#[test]
fn a_member_whose_other_spelling_is_locked_has_an_unknown_lock() -> Result<()> {
    let tmp = TempDir::new()?;
    let root = tmp.path();
    write_package_json(root, r#"{"name":"root","workspaces":["alias","nested/p"]}"#)?;
    write_package_json(&root.join("nested"), r#"{"name":"n","workspaces":["p"]}"#)?;
    fs::write(root.join("nested/package-lock.json"), "{}")?;
    write_package_json(&root.join("nested/p"), r#"{"name":"p"}"#)?;
    std::os::unix::fs::symlink(root.join("nested/p"), root.join("alias"))?;

    let ws = ProjectDetector::new(root.to_path_buf()).workspace()?;
    assert_eq!(ws.manifests.len(), 2);
    assert!(ws.manifests[1].file.path.ends_with("alias/package.json"));
    assert!(
        matches!(&ws.manifests[1].lockfile, LockfileState::Unknown(reason) if reason.contains("several paths")),
        "{:?}",
        ws.manifests[1].lockfile
    );
    Ok(())
}

// Spellings governed by different roots can select different registries;
// a package they disagree on has an ambiguous one.
#[cfg(unix)]
#[test]
fn spellings_that_select_different_registries_are_ambiguous() -> Result<()> {
    use check_updates_core::types::Source;

    let tmp = TempDir::new()?;
    let root = tmp.path();
    write_package_json(root, r#"{"name":"root","workspaces":["alias","nested/p"]}"#)?;
    write_package_json(&root.join("nested"), r#"{"name":"n","workspaces":["p"]}"#)?;
    fs::write(
        root.join("nested/.npmrc"),
        "@team:registry=https://registry.example/\n",
    )?;
    write_package_json(&root.join("nested/p"), r#"{"name":"p"}"#)?;
    std::os::unix::fs::symlink(root.join("nested/p"), root.join("alias"))?;

    let ws = ProjectDetector::new(root.to_path_buf()).workspace()?;
    let member = &ws.manifests[1];
    assert!(matches!(member.lockfile, LockfileState::Unlocked(Ok(()))));
    assert!(matches!(
        member.registries.source("@team/x"),
        Source::AmbiguousRegistry
    ));
    assert!(matches!(member.registries.source("left-pad"), Source::Npm));
    Ok(())
}

// A claiming ancestor's lock decision, not the presence of a lock file, ends
// the ownership search: `package-lock=false` makes the nearer workspace the
// install context even with a lock on disk further up, and an inline comment
// does not hide the setting.
#[test]
fn package_lock_false_at_a_nearer_workspace_stops_the_search() -> Result<()> {
    let tmp = TempDir::new()?;
    let root = tmp.path();
    write_package_json(root, r#"{"name":"root","workspaces":["group/*"]}"#)?;
    fs::write(root.join("package-lock.json"), "{}")?;
    write_package_json(&root.join("group"), r#"{"name":"g","workspaces":["*"]}"#)?;
    fs::write(
        root.join("group/.npmrc"),
        "package-lock=false # no lock here\n",
    )?;
    write_package_json(&root.join("group/core"), r#"{"name":"core"}"#)?;

    let ws = ProjectDetector::new(root.join("group/core")).workspace()?;
    assert!(
        matches!(lockfile(&ws), LockfileState::Unlocked(Ok(()))),
        "{:?}",
        lockfile(&ws)
    );

    // A value npm would not read as a boolean leaves the lock unknown.
    fs::write(root.join("group/.npmrc"), "package-lock=${LOCK}\n")?;
    let ws = ProjectDetector::new(root.join("group/core")).workspace()?;
    assert!(matches!(lockfile(&ws), LockfileState::Unknown(_)));
    Ok(())
}

// A pnpm root keeping per-project lock files governs its member even when the
// member's own lock file is missing; an outer lock does not take over.
#[test]
fn a_per_project_pnpm_root_governs_a_member_without_its_lock() -> Result<()> {
    let tmp = TempDir::new()?;
    let outer = tmp.path();
    write_package_json(outer, r#"{"name":"outer"}"#)?;
    fs::write(
        outer.join("pnpm-workspace.yaml"),
        "packages:\n  - 'inner/**'\n",
    )?;
    fs::write(outer.join("pnpm-lock.yaml"), "lockfileVersion: '9.0'\n")?;
    let inner = outer.join("inner");
    write_package_json(&inner, r#"{"name":"inner"}"#)?;
    fs::write(
        inner.join("pnpm-workspace.yaml"),
        "packages:\n  - packages/*\nsharedWorkspaceLockfile: false\n",
    )?;
    write_package_json(&inner.join("packages/core"), r#"{"name":"core"}"#)?;

    let ws = ProjectDetector::new(inner.join("packages/core")).workspace()?;
    assert!(
        matches!(lockfile(&ws), LockfileState::Unlocked(_)),
        "{:?}",
        lockfile(&ws)
    );
    Ok(())
}

/// A root with `workspaces`, a lock file, and members a, b, c and skip.
fn workspaces_root(root: &Path, workspaces: &str, lock: (&str, &str)) -> Result<()> {
    write_package_json(
        root,
        &format!(r#"{{"name":"root","workspaces":{workspaces}}}"#),
    )?;
    fs::write(root.join(lock.0), lock.1)?;
    for member in ["a", "b", "c", "skip"] {
        write_package_json(
            &root.join("packages").join(member),
            &format!(r#"{{"name":"{member}","version":"1.0.0"}}"#),
        )?;
    }
    Ok(())
}

fn member_names(ws: &Workspace) -> Vec<String> {
    let mut names: Vec<String> = ws.manifests[1..]
        .iter()
        .filter_map(|m| {
            m.file
                .path
                .parent()?
                .file_name()?
                .to_str()
                .map(str::to_string)
        })
        .collect();
    names.sort();
    names
}

const BERRY_LOCK: &str = "__metadata:\n  version: 8\n";
const CLASSIC_LOCK: &str = "# THIS IS AN AUTOGENERATED FILE.\n# yarn lockfile v1\n";

// Yarn Berry globs with fast-glob: braces expand, and `!` removes what it
// matches wherever it stands.
#[test]
fn yarn_berry_expands_braces_and_excludes() -> Result<()> {
    let tmp = TempDir::new()?;
    let root = tmp.path();
    workspaces_root(
        root,
        r#"["!packages/skip","packages/{a,b,skip}"]"#,
        ("yarn.lock", BERRY_LOCK),
    )?;
    let ws = ProjectDetector::new(root.to_path_buf()).workspace()?;
    assert_eq!(member_names(&ws), ["a", "b"]);

    let ws = ProjectDetector::new(root.join("packages/skip")).workspace()?;
    assert!(matches!(lockfile(&ws), LockfileState::Unlocked(_)));
    let ws = ProjectDetector::new(root.join("packages/a")).workspace()?;
    assert!(matches!(lockfile(&ws), LockfileState::Found { .. }));
    Ok(())
}

// bun excludes like Berry, except that a directory listed by its path stays.
#[test]
fn bun_keeps_a_listed_path_its_exclusions_match() -> Result<()> {
    let tmp = TempDir::new()?;
    let root = tmp.path();
    workspaces_root(
        root,
        r#"["packages/{a,b}","packages/skip","!packages/skip","!packages/b"]"#,
        ("bun.lock", "{}"),
    )?;
    let ws = ProjectDetector::new(root.to_path_buf()).workspace()?;
    assert_eq!(member_names(&ws), ["a", "skip"]);
    Ok(())
}

// Yarn Classic honours `!` when a member looks for its root but not when the
// root discovers members, so a member it could name is uncertain from both
// sides; braces still expand.
#[test]
fn yarn_classic_negation_is_uncertain() -> Result<()> {
    let tmp = TempDir::new()?;
    let root = tmp.path();
    workspaces_root(root, r#"["packages/{a,b}"]"#, ("yarn.lock", CLASSIC_LOCK))?;
    let ws = ProjectDetector::new(root.to_path_buf()).workspace()?;
    assert_eq!(member_names(&ws), ["a", "b"]);

    workspaces_root(
        root,
        r#"["packages/*","!packages/skip"]"#,
        ("yarn.lock", CLASSIC_LOCK),
    )?;
    let ws = ProjectDetector::new(root.join("packages/a")).workspace()?;
    assert!(matches!(lockfile(&ws), LockfileState::Unknown(_)));
    let ws = ProjectDetector::new(root.to_path_buf()).workspace()?;
    // Kept, with the same unknown answer a run inside it gets.
    assert_eq!(member_names(&ws), ["a", "b", "c", "skip"]);
    assert!(
        ws.manifests[1..]
            .iter()
            .all(|m| matches!(m.lockfile, LockfileState::Unknown(_)))
    );
    Ok(())
}

// With no lock file, `packageManager` picks the rules.
#[test]
fn package_manager_picks_the_rules_without_a_lock() -> Result<()> {
    let tmp = TempDir::new()?;
    let root = tmp.path();
    workspaces_root(root, r#"["packages/*","!packages/skip"]"#, ("x", ""))?;
    write_package_json(
        root,
        r#"{"name":"root","packageManager":"yarn@4.1.0","workspaces":["!packages/skip","packages/*"]}"#,
    )?;
    let ws = ProjectDetector::new(root.to_path_buf()).workspace()?;
    // npm's ordered cancellation would keep skip; Berry removes it.
    assert_eq!(member_names(&ws), ["a", "b", "c"]);
    Ok(())
}

// A lock file of another manager than `packageManager` names is no proof;
// where the two managers' rules agree the member is still found.
#[test]
fn a_lock_conflicting_with_package_manager_is_unknown() -> Result<()> {
    let tmp = TempDir::new()?;
    let root = tmp.path();
    workspaces_root(root, r#"["packages/*"]"#, ("package-lock.json", "{}"))?;
    write_package_json(
        root,
        r#"{"name":"root","packageManager":"bun@1.2.0","workspaces":["packages/*"]}"#,
    )?;
    let ws = ProjectDetector::new(root.join("packages/a")).workspace()?;
    assert!(
        matches!(lockfile(&ws), LockfileState::Unknown(reason) if reason.contains("packageManager")),
        "{:?}",
        lockfile(&ws)
    );
    let ws = ProjectDetector::new(root.to_path_buf()).workspace()?;
    assert_eq!(member_names(&ws), ["a", "b", "c", "skip"]);
    Ok(())
}

#[test]
fn uncertain_membership_reconciles_possible_registry_selectors() -> Result<()> {
    use check_updates_core::types::Source;

    let tmp = TempDir::new()?;
    let root = tmp.path();
    write_package_json(root, r#"{"workspaces":["tools/["]}"#)?;
    fs::write(root.join("package-lock.json"), "{}")?;
    fs::write(root.join(".npmrc"), "@team:registry=https://private.org/\n")?;
    write_package_json(&root.join("tools/x"), "{}")?;

    let ws = ProjectDetector::new(root.join("tools/x")).workspace()?;
    assert!(matches!(lockfile(&ws), LockfileState::Unknown(_)));
    let config = &ws.manifests[0].registries;
    assert_eq!(config.source("@team/x"), Source::AmbiguousRegistry);
    assert_eq!(config.source("public"), Source::Npm);
    Ok(())
}

#[test]
fn conflicting_managers_consult_only_the_candidate_registries() -> Result<()> {
    use check_updates_core::types::Source;

    let tmp = TempDir::new()?;
    let root = tmp.path();
    write_package_json(root, r#"{"packageManager":"bun@1.2.0"}"#)?;
    fs::write(root.join("package-lock.json"), "{}")?;
    fs::write(
        root.join("bunfig.toml"),
        "[install.scopes]\nteam = 'https://private.org/'\n",
    )?;
    fs::write(
        root.join(".yarnrc.yml"),
        "npmRegistryServer: https://private.org/\n",
    )?;
    let ws = ProjectDetector::new(root.to_path_buf()).workspace()?;
    assert!(matches!(lockfile(&ws), LockfileState::Unknown(_)));
    let config = &ws.manifests[0].registries;
    assert_eq!(config.source("@team/x"), Source::AmbiguousRegistry);
    assert_eq!(config.source("public"), Source::Npm);
    Ok(())
}

#[test]
fn nested_pnpm_workspace_governs_itself_and_its_members() -> Result<()> {
    let tmp = TempDir::new()?;
    let root = tmp.path();
    write_package_json(root, r#"{"name":"outer"}"#)?;
    fs::write(root.join("pnpm-workspace.yaml"), "packages: ['inner/**']\n")?;
    fs::write(root.join("pnpm-lock.yaml"), "lockfileVersion: '9.0'\n")?;
    let inner = root.join("inner");
    pnpm_workspace(&inner)?;
    let ws = ProjectDetector::new(inner.clone()).workspace()?;
    assert_eq!(member_names(&ws), ["core"]);
    assert!(ws.manifests.iter().all(|m| matches!(
        &m.lockfile,
        LockfileState::Found { dir, .. } if dir == &inner
    )));
    fs::remove_file(inner.join("pnpm-lock.yaml"))?;
    let ws = ProjectDetector::new(inner.join("packages/core")).workspace()?;
    assert!(matches!(lockfile(&ws), LockfileState::Unlocked(_)));
    Ok(())
}

#[test]
fn classic_does_not_search_past_a_rejecting_declaration() -> Result<()> {
    let tmp = TempDir::new()?;
    let root = tmp.path();
    write_package_json(root, r#"{"name":"root","workspaces":["group/*"]}"#)?;
    fs::write(root.join("yarn.lock"), CLASSIC_LOCK)?;
    write_package_json(&root.join("group"), r#"{"workspaces":["other"]}"#)?;
    write_package_json(
        &root.join("group/core"),
        r#"{"name":"core","version":"1.0.0"}"#,
    )?;
    let ws = ProjectDetector::new(root.join("group/core")).workspace()?;
    assert!(matches!(lockfile(&ws), LockfileState::Unlocked(_)));
    Ok(())
}

#[test]
fn berry_discovers_explicit_hidden_members_and_ignores_internal_trees() -> Result<()> {
    let tmp = TempDir::new()?;
    let root = tmp.path();
    write_package_json(
        root,
        r#"{"name":"root","workspaces":["packages/*","packages/.internal","packages/.yarn","packages/.git"]}"#,
    )?;
    fs::write(root.join("yarn.lock"), BERRY_LOCK)?;
    for name in [
        ".internal",
        ".hidden",
        ".git",
        ".yarn",
        "bower_components",
        "jspm_packages",
    ] {
        write_package_json(&root.join("packages").join(name), "{}")?;
    }
    let ws = ProjectDetector::new(root.to_path_buf()).workspace()?;
    assert_eq!(
        member_names(&ws),
        [".internal", "bower_components", "jspm_packages"]
    );
    let ws = ProjectDetector::new(root.join("packages/.internal")).workspace()?;
    assert!(matches!(lockfile(&ws), LockfileState::Found { .. }));
    Ok(())
}

#[test]
fn bun_can_export_a_classic_lock_alongside_its_own() -> Result<()> {
    let tmp = TempDir::new()?;
    let root = tmp.path();
    write_package_json(root, r#"{"name":"root"}"#)?;
    fs::write(root.join("bun.lock"), "{}")?;
    fs::write(root.join("yarn.lock"), CLASSIC_LOCK)?;
    let detector = ProjectDetector::new(root.to_path_buf());
    assert!(matches!(
        lockfile(&detector.workspace()?),
        LockfileState::Unknown(_)
    ));
    fs::write(
        root.join("bunfig.toml"),
        "[install.lockfile]\nprint = 'yarn'\n",
    )?;
    assert!(matches!(
        lockfile(&detector.workspace()?),
        LockfileState::Found {
            kind: LockfileType::Bun,
            ..
        }
    ));
    fs::write(root.join("yarn.lock"), BERRY_LOCK)?;
    assert!(matches!(
        lockfile(&detector.workspace()?),
        LockfileState::Unknown(_)
    ));
    Ok(())
}

#[test]
fn bun_and_classic_skip_members_without_required_metadata() -> Result<()> {
    for (lock, expected) in [
        (("bun.lock", "{}"), vec!["named", "valid"]),
        (("yarn.lock", CLASSIC_LOCK), vec!["valid"]),
    ] {
        let tmp = TempDir::new()?;
        let root = tmp.path();
        write_package_json(root, r#"{"name":"root","workspaces":["packages/*"]}"#)?;
        fs::write(root.join(lock.0), lock.1)?;
        write_package_json(&root.join("packages/missing"), "{}")?;
        write_package_json(&root.join("packages/named"), r#"{"name":"named"}"#)?;
        write_package_json(
            &root.join("packages/valid"),
            r#"{"name":"valid","version":"1.0.0"}"#,
        )?;
        let ws = ProjectDetector::new(root.to_path_buf()).workspace()?;
        assert_eq!(member_names(&ws), expected);
        assert!(!ws.diagnostics.is_empty());
        let ws = ProjectDetector::new(root.join("packages/missing")).workspace()?;
        assert!(matches!(lockfile(&ws), LockfileState::Unlocked(_)));
    }
    Ok(())
}
