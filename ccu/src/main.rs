use anyhow::{Context, Result};
use clap::Parser;
use colored::Colorize;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use ccu::cli::Args;
use ccu::cratesio::{CratesIoClient, FetchError};
use ccu::detector::ProjectDetector;
use ccu::global::{
    GlobalCheck, GlobalPackageDiscovery, Origin, PATH_INSTALLED_COMMIT_UNKNOWN,
    check_git_updates_with_failures, check_path_updates, generate_upgrade_commands,
};
use ccu::output::GlobalTableRenderer;
use ccu::parsers::cargo_toml::ManifestRedirection;
use ccu::parsers::{CargoLock, CargoTomlParser, Declaration, LockRequest};
use ccu::registry::{
    CargoConfig, CargoSource, RegistryCheck, RegistryId, RegistryUnavailable, SparseClient,
};
use check_updates_core::global::{UpgradeCommand, Verdict};
use check_updates_core::installed::UnknownReason;
use check_updates_core::manifest::{
    DeclarationId, WriteOutcome, WriteReport, WriteStatus, write_requirements_report,
};
use check_updates_core::output::print_unchecked_lines;
use check_updates_core::types::{PackageId, Source, UpdateMode};
use check_updates_core::unchecked::{Unchecked, UncheckedClass};
use check_updates_core::version::RequirementSyntax;
use check_updates_core::{
    Dependency, DependencyCheck, DependencyResolver, Installed, TableRenderer, progress_bar,
};

const SCHEMA_VERSION: u32 = 1;
const TOOL_NAME: &str = "ccu";

/// One JSON object per failed fetch. `kind` is the stable tag from
/// `FetchErrorKind::as_str`, so a consumer can tell `not_found` from
/// `rate_limited` without parsing `message`.
fn errors_to_json(failures: &[FetchError]) -> Vec<serde_json::Value> {
    failures
        .iter()
        .map(|failure| serde_json::json!(failure.json_error()))
        .collect()
}

fn unchecked_registry(declaration: &Declaration, reason: &RegistryUnavailable) -> Unchecked {
    let dep = &declaration.dep;
    let class = match reason {
        RegistryUnavailable::Direct => UncheckedClass::UnsupportedSource,
        RegistryUnavailable::InvalidRegistryKey | RegistryUnavailable::InvalidCrateName(_) => {
            UncheckedClass::InvalidDeclaration
        }
        RegistryUnavailable::GitIndex(_)
        | RegistryUnavailable::Authentication
        | RegistryUnavailable::UnstableIndex => UncheckedClass::AlternateRegistry,
        RegistryUnavailable::Unconfigured(_)
        | RegistryUnavailable::InvalidUrl(_)
        | RegistryUnavailable::UnreadableConfig(_)
        | RegistryUnavailable::InvalidConfig(_)
        | RegistryUnavailable::ConfigInclude(_)
        | RegistryUnavailable::InvalidSetting(_)
        | RegistryUnavailable::MissingAnswer(_) => UncheckedClass::AmbiguousRegistry,
    };
    let mut unchecked = Unchecked::new(
        &dep.source_file,
        dep.section.as_deref().unwrap_or_default(),
        dep.manifest_key.as_deref().unwrap_or(&dep.name),
        if dep.source == Source::Direct {
            &dep.original_line
        } else {
            &declaration.requirement
        },
        class,
        reason.to_string(),
    );
    unchecked.package = Some(dep.name.clone());
    unchecked.registry = dep.source.registry_label().map(str::to_string);
    unchecked
}

fn print_not_checked(not_checked: &[Unchecked]) {
    let mut seen = HashSet::new();
    let lines: Vec<_> = not_checked
        .iter()
        .filter_map(|entry| {
            let package = entry.package.as_deref().unwrap_or(&entry.key);
            if entry.package.is_some() && !seen.insert((package, &entry.registry, &entry.reason)) {
                return None;
            }
            Some(match &entry.registry {
                _ if entry.package.is_none() => format!(
                    "{package} ({} [{}]): {}",
                    entry.file.display(),
                    entry.section,
                    entry.reason,
                ),
                Some(registry) => format!("{package} ({registry}): {}", entry.reason),
                None => format!("{package}: {}", entry.reason),
            })
        })
        .collect();
    print_unchecked_lines(&lines);
}

/// Print registry failures under a header that matches what actually happened.
///
/// Only a 404 means "not on crates.io". A rate limit, a timeout or an outage
/// says nothing about whether the crate exists, and printing those under a
/// "not found" header told the user their dependencies do not exist when
/// the network was down.
fn print_fetch_failures(failures: &[FetchError]) {
    let (missing, unchecked): (Vec<&FetchError>, Vec<&FetchError>) =
        failures.iter().partition(|f| f.kind.is_missing());
    // A 404 from a private registry is not "not on crates.io".
    let (missing_crates_io, missing_elsewhere): (Vec<&FetchError>, Vec<&FetchError>) =
        missing.into_iter().partition(|f| f.registry.is_none());

    if !missing_crates_io.is_empty() {
        println!("{}", "Crates not found on crates.io:".dimmed());
        for failure in missing_crates_io {
            println!("  {}", failure.detail.dimmed());
        }
        println!();
    }
    if !missing_elsewhere.is_empty() {
        println!("{}", "Crates not found in their registry:".dimmed());
        for failure in missing_elsewhere {
            println!("  {}", failure.detail.dimmed());
        }
        println!();
    }
    if !unchecked.is_empty() {
        println!("{}", "Crates that could not be checked:".dimmed());
        for failure in unchecked {
            println!("  {}", failure.detail.dimmed());
        }
        println!();
    }
}

#[derive(PartialEq, Eq, Hash)]
enum CargoDeclaration<'a> {
    Located(&'a DeclarationId),
    // Retain the logical key for lock evidence even if this file could not
    // supply a span.
    Unlocated(&'a Path, Option<&'a str>, &'a str),
}

fn dependency_identity(dep: &Dependency) -> CargoDeclaration<'_> {
    dep.declaration_id().map_or_else(
        || {
            CargoDeclaration::Unlocated(
                &dep.source_file,
                dep.section.as_deref(),
                dep.manifest_key.as_deref().unwrap_or(&dep.name),
            )
        },
        CargoDeclaration::Located,
    )
}

struct Redirection {
    manifest: ManifestRedirection,
    config_may_patch: bool,
}

impl Redirection {
    fn check_unlocked(&self) -> std::result::Result<(), UnknownReason> {
        let key = match self.manifest {
            ManifestRedirection::Patch => "patch",
            ManifestRedirection::Replace => "replace",
            ManifestRedirection::None if self.config_may_patch => "patch",
            ManifestRedirection::None => return Ok(()),
        };
        Err(UnknownReason::Redirected(format!(
            "no Cargo.lock, and the workspace manifest or Cargo config may declare [{key}], so the declared requirement is not proof of what builds"
        )))
    }

    fn may_patch(&self) -> bool {
        // A patch can change which registry owns an edge. Replacements are
        // recorded on individual lock packages and checked by CargoLock.
        matches!(self.manifest, ManifestRedirection::Patch) || self.config_may_patch
    }
}

/// The installed state of every declaration, in order.
///
/// Each consumer is resolved from its own Cargo.lock edges, then the entries
/// that share a write declaration (a `[workspace.dependencies]` line inherited
/// by several members) are aggregated: they are `Locked` only if every actual
/// consumer proved the same version. A declaration nothing consumes is unknown.
/// Without a Cargo.lock the declared floor is the baseline, unless the root
/// manifest or Cargo config may redirect resolution.
fn installed_versions(
    lock_path: Option<&Path>,
    declarations: &[(&Declaration, &CargoSource, RegistryCheck)],
    redirection: &Redirection,
) -> Vec<Installed> {
    let lock = if let Some(path) = lock_path {
        match CargoLock::parse(path) {
            Ok(lock) => Some(lock),
            Err(e) => {
                let reason = format!("{e:#}");
                return declarations
                    .iter()
                    .map(|_| Installed::Unknown(UnknownReason::UnreadableLock(reason.clone())))
                    .collect();
            }
        }
    } else {
        None
    };

    let Some(lock) = lock else {
        return vec![Installed::without_lock(redirection.check_unlocked()); declarations.len()];
    };
    let patched = redirection.may_patch();

    // Per consumer entry.
    let per_entry: Vec<Option<Installed>> = declarations
        .iter()
        .map(|(d, expected, _)| {
            let consumer = d.consumer.as_deref()?;
            Some(Installed::from(lock.installed(&LockRequest {
                consumer,
                crate_name: &d.dep.name,
                requirement: &d.requirement,
                expected,
                patched,
            })))
        })
        .collect();

    // Aggregate by write declaration.
    let mut by_identity: HashMap<CargoDeclaration<'_>, Vec<&Installed>> = HashMap::new();
    for ((d, _, _), installed) in declarations.iter().zip(&per_entry) {
        if let Some(installed) = installed {
            by_identity
                .entry(dependency_identity(&d.dep))
                .or_default()
                .push(installed);
        }
    }
    declarations
        .iter()
        .map(|(d, _, _)| {
            let Some(results) = by_identity.get(&dependency_identity(&d.dep)) else {
                return Installed::Unknown(UnknownReason::ConsumerMissing(
                    "no package in the workspace consumes this declaration".to_string(),
                ));
            };
            let first = results[0];
            if results.iter().all(|r| *r == first) {
                return first.clone();
            }
            let reasons: Vec<String> = results
                .iter()
                .map(|r| match r {
                    Installed::Locked(v) => format!("locked at {v}"),
                    other => other.unknown_reason().unwrap_or("declared").to_string(),
                })
                .collect::<HashSet<_>>()
                .into_iter()
                .collect();
            Installed::Unknown(UnknownReason::MembersDisagree(format!(
                "workspace members disagree about this declaration: {}",
                reasons.join("; ")
            )))
        })
        .collect()
}

/// One entry per distinct declaration, order preserved.
fn dedupe_declarations(checks: &[DependencyCheck]) -> Vec<&DependencyCheck> {
    let mut seen = HashSet::new();
    checks
        .iter()
        .filter(|c| seen.insert(dependency_identity(&c.dependency)))
        .collect()
}

/// Under `--update --force` the writer uses `force_spec`, which `resolve`
/// computes from `latest` - not from `target`, which is capped by the declared
/// constraint. The table printed `target` regardless, so `-uf` reported
/// `2.28.0 -> 2.30.0 (2.32.3 available)` and then wrote 2.32.3, and derived the
/// severity column from the smaller jump as well.
///
/// `-f` is documented as "force update all to absolute latest", so the write is
/// right and the row was wrong. This retargets the row onto `latest` and
/// recomputes the severity from the same pair, for display only: `force_spec`
/// is untouched, so the forced policy selects the same replacement
/// and write selection still uses the original checks.
fn retarget_forced(check: &DependencyCheck) -> DependencyCheck {
    // Only rows with an available update can be retargeted.
    if !check.has_update() {
        return check.clone();
    }

    let mut forced = check.clone();
    forced.severity = DependencyResolver::calculate_severity_with_syntax(
        check.current_version(),
        check.reported_latest(),
        RequirementSyntax::Cargo,
    );
    forced.target = check.latest.clone();
    forced.target_spec = check.force_spec.clone();
    forced.target_released_at = check.latest_released_at.clone();
    forced
}

/// The `checks` array carries every dependency the run was asked about,
/// including the ones crates.io never answered for: those are ordinary checks
/// with `check_failed: true` and `latest: null`. There is no separate
/// `unchecked` array any more - it existed only because a `DependencyCheck`
/// could not represent a failed lookup, and it can now.
fn emit_json_project(
    checks: &[&DependencyCheck],
    errors: &[FetchError],
    not_checked: &[Unchecked],
    writes: &[WriteOutcome],
) -> Result<()> {
    let mut all_errors = errors_to_json(errors);
    all_errors.extend(
        not_checked
            .iter()
            .map(|entry| serde_json::json!(entry.json_error())),
    );
    let report = serde_json::json!({
        "schema_version": SCHEMA_VERSION,
        "tool": TOOL_NAME,
        "mode": "project",
        "checks": checks,
        "errors": all_errors,
        "writes": writes,
    });
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

fn global_errors_to_json(checks: &[GlobalCheck], errors: &[FetchError]) -> Vec<serde_json::Value> {
    let mut errors = errors_to_json(errors);
    errors.extend(checks.iter().filter_map(|check| {
        let (Origin::Path { .. }, Verdict::Unknown { reason, .. }) =
            (&check.package.origin, &check.verdict)
        else {
            return None;
        };
        let kind = if *reason == PATH_INSTALLED_COMMIT_UNKNOWN {
            "installed_commit_unknown"
        } else {
            "git_check_failed"
        };
        Some(serde_json::json!({
            "package": check.package.name,
            "kind": kind,
            "message": reason,
        }))
    }));
    errors
}

fn emit_json_global(checks: &[GlobalCheck], errors: &[FetchError]) -> Result<()> {
    let report = serde_json::json!({
        "schema_version": SCHEMA_VERSION,
        "tool": TOOL_NAME,
        "mode": "global",
        "checks": checks,
        "errors": global_errors_to_json(checks, errors),
    });
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let update_mode = UpdateMode::from_flags(args.minor, args.force);

    if args.global {
        run_global_mode(&args).await
    } else {
        run_project_mode(&args, update_mode).await
    }
}

async fn run_global_mode(args: &Args) -> Result<()> {
    if args.update && !args.json {
        println!(
            "Note: --update flag is ignored in global mode. Commands will be shown instead.\n"
        );
    }

    // 1. Discover installed crates from ~/.cargo/.crates.toml
    let discovery = GlobalPackageDiscovery::new();
    let packages = discovery.discover()?;

    if packages.is_empty() {
        if args.json {
            emit_json_global(&[], &[])?;
        } else {
            println!("No globally installed cargo crates found.");
        }
        return Ok(());
    }

    let registry_names: Vec<_> = packages
        .iter()
        .filter(|p| matches!(p.origin, Origin::Registry) && p.installed_version.is_some())
        .map(|p| p.name.clone())
        .collect();
    let registry_names: Vec<_> = registry_names
        .into_iter()
        .map(|name| PackageId {
            source: Source::CratesIo,
            name,
        })
        .collect();
    let git_count = packages
        .iter()
        .filter(|p| matches!(p.origin, Origin::Git { .. }))
        .count();

    // 2. Check path repos (local git fetch), query crates.io, and check git repos concurrently
    let cratesio_client = CratesIoClient::new(args.pre_release);

    let progress_bar = progress_bar((registry_names.len() + git_count) as u64);

    // The bar spans both producers (registry lookups plus git remote checks), so
    // each reports its own completed count into a shared pair of counters and the
    // position is their sum. Both callbacks receive an absolute count, not a delta.
    let registry_done = Arc::new(AtomicUsize::new(0));
    let git_done = Arc::new(AtomicUsize::new(0));

    let progress_bar_clone = Arc::new(Mutex::new(progress_bar.clone()));
    let pb_for_registry = Arc::clone(&progress_bar_clone);
    let pb_for_git = Arc::clone(&progress_bar_clone);
    let registry_done_reg = Arc::clone(&registry_done);
    let git_done_reg = Arc::clone(&git_done);
    let registry_done_git = Arc::clone(&registry_done);
    let git_done_git = Arc::clone(&git_done);

    let (path_statuses, cratesio_result, (git_statuses, git_failures)) = tokio::join!(
        check_path_updates(&packages),
        cratesio_client.get_packages(&registry_names, move |current, _total| {
            registry_done_reg.store(current, Ordering::Relaxed);
            let total = current + git_done_reg.load(Ordering::Relaxed);
            let pb = pb_for_registry.lock().expect("lock poisoned");
            pb.set_position(total as u64);
        }),
        check_git_updates_with_failures(&packages, move |current| {
            git_done_git.store(current, Ordering::Relaxed);
            let total = current + registry_done_git.load(Ordering::Relaxed);
            let pb = pb_for_git.lock().expect("lock poisoned");
            pb.set_position(total as u64);
        })
    );

    progress_bar.finish_and_clear();

    let cratesio_result = cratesio_result?;
    let package_infos = cratesio_result.packages;
    let mut fetch_failures = cratesio_result.failures;
    fetch_failures.extend(git_failures);

    let checks: Vec<GlobalCheck> = packages
        .into_iter()
        .map(|package| {
            let verdict = match &package.origin {
                Origin::Registry => Verdict::registry_with_syntax(
                    package.installed_version.as_ref(),
                    package_infos.get(&package.name),
                    false,
                    RequirementSyntax::Cargo,
                ),
                Origin::OtherRegistry => Verdict::NotChecked {
                    reason: "installed from an alternate Cargo registry",
                },
                Origin::Git { .. } => git_statuses
                    .get(&package.name)
                    .cloned()
                    .unwrap_or_else(|| Verdict::unknown("git check did not complete")),
                Origin::Path { .. } => path_statuses
                    .get(&package.name)
                    .cloned()
                    .unwrap_or_else(|| Verdict::unknown("path check did not complete")),
            };
            GlobalCheck { package, verdict }
        })
        .collect();

    // 4. Render results
    if args.json {
        emit_json_global(&checks, &fetch_failures)?;
        return Ok(());
    }

    let renderer = GlobalTableRenderer::new(true);
    renderer.render(&checks);

    // 5. Generate upgrade commands
    let commands = generate_upgrade_commands(&checks);
    if !commands.is_empty() {
        println!("\nTo upgrade, run:\n");
        for cmd in &commands {
            match cmd {
                UpgradeCommand::Command(c) => println!("  $ {c}"),
                UpgradeCommand::Comment(c) => println!("  # {}", c.dimmed()),
            }
        }
    }

    // 6. Registry failures last, so they are not lost above the table
    if !fetch_failures.is_empty() {
        println!();
        print_fetch_failures(&fetch_failures);
    }

    Ok(())
}

async fn run_project_mode(args: &Args, update_mode: UpdateMode) -> Result<()> {
    let project_path = args.project_path();

    // Validate project path exists
    if !project_path.exists() {
        anyhow::bail!("Project path does not exist: {project_path:?}");
    }

    if !project_path.is_dir() {
        anyhow::bail!("Project path is not a directory: {project_path:?}");
    }

    // 1. Detect Cargo.toml
    let detector = ProjectDetector::new(project_path.clone());
    let (manifests, workspace, root_manifest) = detector.detect_with_manifests()?;

    if manifests.is_empty() {
        if args.json {
            emit_json_project(&[], &[], &[], &[])?;
        } else {
            println!("No Cargo.toml found in {project_path:?}");
        }
        return Ok(());
    }

    // 2. Parse Cargo.toml
    let mut cargo_toml_parser = CargoTomlParser::new();

    // Load workspace dependency versions from root so member crates'
    // `.workspace = true` references can be resolved. Cargo resolves those from the
    // workspace root, not from the directory we were pointed at, so running against a
    // member crate must still read the root manifest - otherwise every
    // `.workspace = true` dependency silently drops out. The detector read the
    // root manifest once; parsing reuses that snapshot.
    cargo_toml_parser
        .load_workspace_snapshot(root_manifest.context("Missing workspace manifest snapshot")?);

    let mut declarations = Vec::new();
    let mut not_checked = Vec::new();

    for manifest in &manifests {
        let (parsed, unchecked) = cargo_toml_parser.parse_snapshot(manifest);
        declarations.extend(parsed);
        not_checked.extend(unchecked);
    }
    if declarations.is_empty() {
        if args.json {
            emit_json_project(&[], &[], &not_checked, &[])?;
        } else if not_checked.is_empty() {
            println!("No dependencies found in Cargo.toml");
        } else {
            print_not_checked(&not_checked);
        }
        return Ok(());
    }

    // Resolve every alternative registry the declarations name, once each, as
    // Cargo would when invoked from the workspace root.
    let cargo_config = CargoConfig::load(&workspace.root);
    let redirection = Redirection {
        manifest: cargo_toml_parser.workspace_redirection(),
        config_may_patch: cargo_config.may_declare_patch(),
    };
    let mut sources = HashMap::new();
    for declaration in &declarations {
        sources
            .entry(&declaration.dep.source)
            .or_insert_with(|| cargo_config.resolve_source(&declaration.dep.source));
    }

    // 3. Query crates.io for latest versions - only for crates.io declarations.
    // Sorted, because `HashSet` iteration order is not stable between runs and it drives
    // the order of the `errors` array in `--json` output.
    let mut package_names: Vec<_> = declarations
        .iter()
        .filter(|d| sources[&d.dep.source] == Ok(CargoSource::CratesIo))
        .map(|d| d.dep.name.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    package_names.sort();
    let package_names: Vec<_> = package_names
        .into_iter()
        .map(|name| PackageId {
            source: Source::CratesIo,
            name,
        })
        .collect();

    let cratesio_client = CratesIoClient::new(args.pre_release);

    let progress_bar = progress_bar(package_names.len() as u64);

    let progress_bar_clone = Arc::new(Mutex::new(progress_bar.clone()));

    let cratesio_result = cratesio_client
        .get_packages(&package_names, move |current, _total| {
            let pb = progress_bar_clone.lock().expect("lock poisoned");
            pb.set_position(current as u64);
        })
        .await?;

    let package_infos = cratesio_result.packages;
    let mut fetch_failures = cratesio_result.failures;
    progress_bar.finish_and_clear();

    // 3b. Query each resolved alternative registry for its own crates. Answers
    // are keyed by (registry, crate), never by crate name alone.
    // Grouped by canonical index identity, so two aliases for one index share
    // one config fetch and one answer per crate.
    let sparse = SparseClient::new(args.pre_release);
    let mut registry_answers = HashMap::new();
    let mut by_index: HashMap<&RegistryId, HashSet<String>> = HashMap::new();
    for declaration in &declarations {
        if let Ok(CargoSource::Sparse(id)) = &sources[&declaration.dep.source] {
            by_index
                .entry(id)
                .or_default()
                .insert(declaration.dep.name.clone());
        }
    }
    let mut indexes: Vec<_> = by_index.into_iter().collect();
    indexes.sort_by(|(a, _), (b, _)| a.canonical().cmp(b.canonical()));
    for (id, crates) in indexes {
        let mut crates: Vec<_> = crates.into_iter().collect();
        crates.sort();
        registry_answers.insert(id, sparse.check_all(id, &crates).await);
    }

    let public_failures: HashMap<_, _> = fetch_failures
        .iter()
        .map(|error| (error.package.clone(), error.clone()))
        .collect();
    let mut checked = Vec::new();
    let mut failed_aliases = HashSet::new();
    for declaration in &declarations {
        let dependency = &declaration.dep;
        let source = match &sources[&dependency.source] {
            Ok(source) => source,
            Err(reason) => {
                not_checked.push(unchecked_registry(declaration, reason));
                continue;
            }
        };
        let answer = match source {
            CargoSource::CratesIo => match package_infos.get(&dependency.name) {
                Some(info) => RegistryCheck::Checked(Box::new(info.clone())),
                None => RegistryCheck::Failed(
                    public_failures
                        .get(&dependency.name)
                        .cloned()
                        .unwrap_or_else(|| {
                            FetchError::new(
                                dependency.name.as_str(),
                                ccu::cratesio::FetchErrorKind::TaskFailed,
                                "no answer from crates.io",
                            )
                        }),
                ),
            },
            CargoSource::Sparse(id) => registry_answers[id]
                .get(&dependency.name)
                .cloned()
                .unwrap_or_else(|| {
                    RegistryCheck::NotChecked(RegistryUnavailable::MissingAnswer(
                        dependency
                            .source
                            .registry_label()
                            .unwrap_or("index")
                            .to_string(),
                    ))
                }),
            _ => RegistryCheck::NotChecked(RegistryUnavailable::Direct),
        };

        if let RegistryCheck::NotChecked(reason) = answer {
            not_checked.push(unchecked_registry(declaration, &reason));
            continue;
        }

        if let RegistryCheck::Failed(error) = &answer
            && let Some(alias) = dependency.source.registry_label()
            && failed_aliases.insert((source, alias, dependency.name.as_str()))
        {
            let mut attributed = error.clone().in_registry(alias);
            attributed.detail = format!("registry {alias}: {}", attributed.detail);
            fetch_failures.push(attributed);
        }
        checked.push((declaration, source, answer));
    }

    if !args.json {
        print_fetch_failures(&fetch_failures);
    }
    let installed = installed_versions(workspace.lockfile.as_deref(), &checked, &redirection);
    let resolver = DependencyResolver::new();
    let mut checks = Vec::new();
    let mut warned = HashSet::new();
    for ((declaration, _, answer), installed) in checked.into_iter().zip(installed) {
        let dependency = &declaration.dep;
        if let Some(reason) = installed.unknown_reason()
            && !args.json
            && warned.insert((dependency.package_id(), reason.to_string()))
        {
            eprintln!(
                "warning: installed version unknown for {}: {reason}",
                dependency.name
            );
        }
        // A crate its registry never answered for keeps a check of its own
        // rather than being dropped: the run was asked about it, and silence
        // about it reads as "up to date" in both the table and the JSON.
        let check = match answer {
            RegistryCheck::Checked(package_info) => resolver.resolve(
                dependency,
                &package_info,
                &installed,
                RequirementSyntax::Cargo,
            ),
            _ => DependencyCheck::unchecked(dependency, installed),
        };
        checks.push(check);
    }
    if !args.json {
        print_not_checked(&not_checked);
    }

    // 5. Deduplicate for display (same crate with same target).
    //
    // Under `-uf` the rows are retargeted onto `latest` first, because that is
    // what the update will write. The retargeting is a display copy; every
    // write below still goes through `checks`.
    let forced_display: Option<Vec<DependencyCheck>> = (args.update
        && update_mode == UpdateMode::Latest)
        .then(|| checks.iter().map(retarget_forced).collect());
    let display_checks: &[DependencyCheck] = forced_display.as_deref().unwrap_or(&checks);

    // 6. If --update, apply updates based on severity filter.
    //
    // The write happens *before* anything is rendered, so the table lists
    // only declarations whose bytes actually changed. A failure is reported
    // with every outcome and turned into an error only after printing.
    let write_report = args.update.then(|| {
        write_requirements_report(checks.iter().filter_map(|check| {
            check
                .dependency
                .location
                .as_ref()
                .zip(check.writable_spec(update_mode))
        }))
    });
    let written: HashSet<&DeclarationId> = write_report
        .iter()
        .flat_map(|report| &report.outcomes)
        .filter(|outcome| matches!(outcome.status, WriteStatus::Written))
        .map(|outcome| &outcome.declaration)
        .collect();

    let resolved_package = |dependency: &Dependency| PackageId {
        source: sources[&dependency.source]
            .as_ref()
            .expect("checked source"),
        name: dependency.name.clone(),
    };
    let mut seen = HashSet::new();
    let deduplicated: Vec<&DependencyCheck> = display_checks
        .iter()
        .filter(|c| {
            // A crate that could not be checked is listed outside update mode,
            // where the table is a report of what the run found. Under `-u` the
            // header says "Dependencies updated:", which such a row would
            // contradict; it surfaces in the fetch-failure list instead.
            if c.check_failed {
                return !args.update
                    && seen.insert((
                        resolved_package(&c.dependency),
                        c.dependency.source.registry_label(),
                        None,
                        None,
                        true,
                    ));
            }
            if !c.needs_attention() {
                return false;
            }
            // In update mode only list declarations whose bytes were written,
            // so -u/-um never claim to have applied a major bump they skipped,
            // a byte-identical rewrite, or a write that failed.
            if args.update
                && !c
                    .dependency
                    .declaration_id()
                    .is_some_and(|id| written.contains(id))
            {
                return false;
            }
            seen.insert((
                resolved_package(&c.dependency),
                None,
                c.target.as_ref().map(ToString::to_string),
                c.installed_withdrawal,
                false,
            ))
        })
        .collect();

    // 7. Display results
    if args.json {
        emit_json_project(
            &dedupe_declarations(display_checks),
            &fetch_failures,
            &not_checked,
            write_report
                .as_ref()
                .map_or(&[][..], |report| report.outcomes.as_slice()),
        )?;
        return write_report.map_or(Ok(()), WriteReport::into_result);
    }

    // Count policy skips and targets that have no writable replacement.
    let skipped: HashSet<_> = display_checks
        .iter()
        .filter(|c| c.is_actionable() && c.has_update() && !c.will_update(update_mode))
        .map(|c| resolved_package(&c.dependency))
        .collect();
    let skipped = skipped.len();
    let blocked: HashSet<_> = display_checks
        .iter()
        .filter(|c| !c.is_actionable())
        .map(|c| resolved_package(&c.dependency))
        .collect();
    let blocked = blocked.len();

    let renderer = TableRenderer::new(true);
    if args.update && deduplicated.is_empty() {
        println!("No dependencies updated.");
    } else {
        let header = if args.update {
            "Dependencies updated:"
        } else {
            "Outdated dependencies:"
        };
        renderer.render_deduped(&deduplicated, header);
    }
    if args.update {
        renderer.render_withdrawals_without_updates(&checks, update_mode);
    }

    if let Some(report) = write_report {
        // Files written before a failure are listed too: they changed on disk.
        let modified = report.modified_files();
        println!();
        if !modified.is_empty() {
            println!("Updated {} file(s):", modified.len());
            for file in modified.keys() {
                println!("  - {}", file.display());
            }
            println!();
            println!("Run `cargo update` to update Cargo.lock");
        }

        if skipped > 0 && update_mode != UpdateMode::Latest {
            println!("{skipped} update(s) skipped under the selected policy.");
        }
        if blocked > 0 {
            println!(
                "{blocked} update(s) have no writable target under the selected policy. See --json for the reasons."
            );
        }
        report.into_result()?;
    } else if deduplicated.iter().any(|c| c.has_update()) {
        // Rows that could not be checked are not updates, so a table holding
        // only those must not invite the user to run `-u` on them.
        println!();
        println!(
            "Run {} to upgrade patch, {} to upgrade patch+minors, and {} to force upgrade all.",
            "-u".cyan(),
            "-um".cyan(),
            "-uf".cyan()
        );
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        FetchError, GlobalCheck, Origin, PATH_INSTALLED_COMMIT_UNKNOWN, RequirementSyntax,
        UpdateMode, Verdict, dedupe_declarations, errors_to_json, global_errors_to_json,
        retarget_forced,
    };
    use ccu::cratesio::FetchErrorKind;
    use ccu::global::GlobalPackage;
    use check_updates_core::{DependencyCheck, Installed, UpdateSeverity, Version, VersionSpec};
    use std::path::PathBuf;

    #[test]
    fn fetch_error_json_retains_all_unreadable_versions() {
        let mut failure = FetchError::new("demo", FetchErrorKind::Parse, "latest is unproven")
            .in_registry("custom");
        failure.unreadable_versions = ["invalid-a", "invalid-b", "invalid-c", "invalid-d"]
            .map(str::to_owned)
            .to_vec();
        assert_eq!(
            errors_to_json(&[failure]),
            vec![serde_json::json!({
                "package": "demo",
                "kind": "parse",
                "message": "latest is unproven",
                "registry": "custom",
                "unreadable_versions": ["invalid-a", "invalid-b", "invalid-c", "invalid-d"],
            })]
        );
    }

    #[test]
    fn global_json_errors_include_fetch_failures_and_unknown_path_checks() {
        let path_check = |name: &str, verdict| GlobalCheck {
            package: GlobalPackage {
                name: name.to_owned(),
                installed_version: None,
                origin: Origin::Path {
                    local_path: PathBuf::from(name),
                },
                binaries: Vec::new(),
            },
            verdict,
        };
        let checks = [
            path_check("local", Verdict::unknown("git fetch failed")),
            path_check("caught-up", Verdict::unknown(PATH_INSTALLED_COMMIT_UNKNOWN)),
            path_check(
                "skipped",
                Verdict::NotChecked {
                    reason: "no upstream",
                },
            ),
        ];
        let failures = [FetchError::new(
            "remote",
            FetchErrorKind::Timeout,
            "timed out",
        )];

        assert_eq!(
            global_errors_to_json(&checks, &failures),
            vec![
                serde_json::json!({
                    "package": "remote",
                    "kind": "timeout",
                    "message": "timed out",
                }),
                serde_json::json!({
                    "package": "local",
                    "kind": "git_check_failed",
                    "message": "git fetch failed",
                }),
                serde_json::json!({
                    "package": "caught-up",
                    "kind": "installed_commit_unknown",
                    "message": PATH_INSTALLED_COMMIT_UNKNOWN,
                }),
            ]
        );
    }

    fn manifest_check(section: &str) -> DependencyCheck {
        let dir = tempfile::tempdir_in(".").expect("manifest directory");
        let path = dir.path().join("Cargo.toml");
        std::fs::write(&path, format!("[{section}]\nserde = '1.0.190'\n")).expect("test manifest");
        let dependency = super::CargoTomlParser::new()
            .parse_declarations(&path)
            .expect("valid manifest")
            .pop()
            .expect("one declaration")
            .dep;
        DependencyCheck {
            dependency,
            installed: Installed::Locked(Version::new(1, 0, 190)),
            in_range: Some(Version::new(1, 0, 195)),
            latest: Some(Version::new(2, 1, 0)),
            target: Some(Version::new(1, 0, 195)),
            target_spec: VersionSpec::Caret(Version::new(1, 0, 195)).rewrite(
                &Version::new(1, 0, 195),
                UpdateMode::Patch,
                RequirementSyntax::Cargo,
            ),
            severity: Some(UpdateSeverity::Patch),
            force_spec: VersionSpec::Caret(Version::new(2, 1, 0)).rewrite(
                &Version::new(2, 1, 0),
                UpdateMode::Latest,
                RequirementSyntax::Cargo,
            ),
            installed_withdrawal: None,
            installed_released_at: None,
            target_released_at: Some("2023-10-01".to_string()),
            latest_released_at: Some("2025-01-01".to_string()),
            check_failed: false,
        }
    }

    /// The report shape that replaced the separate `unchecked` array: the
    /// dependency stays in `checks`, says the check failed, and reports no
    /// latest version - so "up to date" and "could not check" cannot be
    /// confused for each other.
    #[test]
    fn a_failed_lookup_stays_in_the_checks_array() {
        let resolved = manifest_check("dependencies");
        let installed = Version::new(1, 0, 190);
        let failed =
            DependencyCheck::unchecked(&resolved.dependency, Installed::Locked(installed.clone()));

        let json = serde_json::to_value(&failed).expect("check serializes");
        assert_eq!(json["check_failed"], true);
        assert!(json["latest"].is_null(), "no registry answer to report");
        assert_eq!(json["installed"], "1.0.190");
        assert!(json["target"].is_null());
        assert_eq!(json["dependency"]["name"], "serde");

        let resolved_json = serde_json::to_value(&resolved).expect("check serializes");
        assert_eq!(resolved_json["check_failed"], false);
        assert_eq!(resolved_json["latest"], "2.1.0");
    }

    #[test]
    fn json_checks_carry_one_entry_per_declaration() {
        let check = manifest_check("dependencies");
        let checks = vec![check.clone(), check];
        assert_eq!(dedupe_declarations(&checks).len(), 1);
    }

    #[test]
    fn distinct_files_stay_distinct_even_at_the_same_target() {
        let checks = vec![
            manifest_check("dependencies"),
            manifest_check("dependencies"),
        ];
        assert_eq!(dedupe_declarations(&checks).len(), 2);
    }

    #[test]
    fn forced_json_reports_an_unwritable_latest_target() -> Result<(), serde_json::Error> {
        let mut check = manifest_check("dependencies");
        check.force_spec = None;
        assert!(check.will_update(UpdateMode::Patch));

        let report = serde_json::to_value(retarget_forced(&check))?;
        assert_eq!(report["target"], "2.1.0");
        assert_eq!(report["target_spec"], serde_json::Value::Null);
        assert_eq!(report["blocked_reason"], "no-writable-target");
        Ok(())
    }

    #[test]
    fn forced_rows_display_the_version_force_will_write() {
        let forced = retarget_forced(&manifest_check("dependencies"));
        assert_eq!(forced.target, Some(Version::new(2, 1, 0)));
        assert_eq!(forced.severity, Some(UpdateSeverity::Major));
        assert_eq!(forced.target_released_at.as_deref(), Some("2025-01-01"));
        // Nothing that decides what gets written may move.
        assert_eq!(
            forced.force_spec.as_ref().map(ToString::to_string),
            Some(VersionSpec::Caret(Version::new(2, 1, 0)).to_string())
        );
        assert!(!forced.has_newer_available());
    }
}
