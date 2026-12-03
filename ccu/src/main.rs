use anyhow::Result;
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
    GlobalCheck, GlobalPackageDiscovery, Origin, check_git_updates_with_failures,
    check_path_updates, generate_upgrade_commands,
};
use ccu::output::GlobalTableRenderer;
use ccu::parsers::cargo_toml::ManifestRedirection;
use ccu::parsers::{
    CargoLock, CargoTomlParser, Declaration, DeclaredSource, DependencyParser, Expected,
    LockRequest,
};
use ccu::registry::{CargoConfig, RegistryCheck, RegistryId, SparseClient};
use ccu::updater::FileUpdater;
use check_updates_core::global::{UpgradeCommand, Verdict};
use check_updates_core::installed::UnknownReason;
use check_updates_core::{
    Dependency, DependencyCheck, DependencyResolver, Installed, TableRenderer, progress_bar,
};
use check_updates_core::{types::UpdateMode, version::RequirementSyntax};

const SCHEMA_VERSION: u32 = 1;
const TOOL_NAME: &str = "ccu";

/// One JSON object per failed fetch. `kind` is the stable tag from
/// `FetchErrorKind::as_str`, so a consumer can tell `not_found` from
/// `rate_limited` without parsing `message`.
fn errors_to_json(failures: &[FetchError]) -> Vec<serde_json::Value> {
    failures
        .iter()
        .map(|f| {
            let mut entry = serde_json::json!({
                "package": f.package,
                "kind": f.kind.as_str(),
                "message": f.detail,
            });
            if let Some(registry) = &f.registry {
                entry["registry"] = serde_json::json!(registry);
            }
            entry
        })
        .collect()
}

/// `kind` for a declaration that was read but deliberately not checked,
/// shared with pcu and ncu.
const UNCHECKED_KIND: &str = "registry_unsupported";

/// A declaration that was deliberately not checked, and why.
struct NotChecked {
    dependency: Dependency,
    reason: String,
}

fn not_checked_to_json(not_checked: &[NotChecked]) -> Vec<serde_json::Value> {
    not_checked
        .iter()
        .map(|n| {
            serde_json::json!({
                "package": n.dependency.name,
                "registry": n.dependency.registry,
                "kind": UNCHECKED_KIND,
                "message": n.reason,
                "file": n.dependency.source_file,
                "section": n.dependency.section,
            })
        })
        .collect()
}

/// List every declaration that was not checked, once per crate and reason.
fn print_not_checked(not_checked: &[NotChecked]) {
    let mut seen = HashSet::new();
    let lines: Vec<String> = not_checked
        .iter()
        .filter(|n| {
            seen.insert((
                n.dependency.registry.clone(),
                n.dependency.name.clone(),
                n.reason.clone(),
            ))
        })
        .map(|n| match &n.dependency.registry {
            Some(registry) => format!("{} ({registry}): {}", n.dependency.name, n.reason),
            None => format!("{}: {}", n.dependency.name, n.reason),
        })
        .collect();
    if lines.is_empty() {
        return;
    }
    println!("{}", format!("Not checked ({}):", lines.len()).dimmed());
    for line in lines {
        println!("  {}", line.dimmed());
    }
    println!();
}

/// The identity rows and counts are keyed by: a private crate and a crates.io
/// crate of one name are different packages.
fn crate_identity(dep: &Dependency) -> String {
    format!(
        "{}|{}",
        dep.registry.as_deref().unwrap_or_default(),
        dep.name
    )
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

/// Identity of a *declaration*, used to keep the JSON `checks` array from
/// repeating one.
///
/// `CargoTomlParser` resolves every member's `.workspace = true` entry against
/// `[workspace.dependencies]` and attributes the result to the root manifest,
/// so a crate shared by N members produces N checks that name the same file and
/// the same line. The human table never showed those - it dedupes on
/// `(name, target)` - so `--json` and the table disagreed about the same run.
///
/// The key is what the updater addresses: name, file and line. Two declarations
/// on different lines stay distinct even when they resolve to the same version,
/// because they are genuinely two things a consumer may want to act on; that is
/// why this is narrower than the display key. When the line is unknown the
/// section and the declared spec stand in for it, so nothing is collapsed on the
/// strength of a missing field.
fn declaration_identity(check: &DependencyCheck) -> String {
    dependency_identity(&check.dependency)
}

fn dependency_identity(dep: &Dependency) -> String {
    match dep.line_number {
        Some(line) => format!("{}|{}|{line}", dep.name, dep.source_file.display()),
        None => format!(
            "{}|{}|{}|{}",
            dep.name,
            dep.source_file.display(),
            dep.section.as_deref().unwrap_or_default(),
            dep.version_spec
        ),
    }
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
    workspace_root: &Path,
    declarations: &[Declaration],
    registries: &HashMap<String, std::result::Result<RegistryId, String>>,
    redirection: &Redirection,
) -> Vec<Installed> {
    let lock_path = workspace_root.join("Cargo.lock");
    let lock = if lock_path.exists() {
        match CargoLock::parse(&lock_path) {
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
        .map(|d| {
            let consumer = d.consumer.as_deref()?;
            let expected = match &d.source {
                DeclaredSource::CratesIo => Expected::CratesIo,
                DeclaredSource::Registry(name) => match registries.get(name) {
                    Some(Ok(id)) => Expected::Registry(id),
                    Some(Err(reason)) => {
                        return Some(Installed::Unknown(UnknownReason::OtherSource(
                            reason.clone(),
                        )));
                    }
                    None => {
                        return Some(Installed::Unknown(UnknownReason::OtherSource(format!(
                            "registry {name} was not resolved"
                        ))));
                    }
                },
                DeclaredSource::Unsupported(reason) => {
                    return Some(Installed::Unknown(UnknownReason::OtherSource(
                        reason.clone(),
                    )));
                }
            };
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
    let mut by_identity: HashMap<String, Vec<&Installed>> = HashMap::new();
    for (d, installed) in declarations.iter().zip(&per_entry) {
        if let Some(installed) = installed {
            by_identity
                .entry(dependency_identity(&d.dep))
                .or_default()
                .push(installed);
        }
    }
    declarations
        .iter()
        .map(|d| {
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
    let mut seen: HashSet<String> = HashSet::new();
    checks
        .iter()
        .filter(|c| seen.insert(declaration_identity(c)))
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
/// and `apply_updates` still sees the original checks.
fn retarget_forced(check: &DependencyCheck) -> DependencyCheck {
    // Only rows with an available update can be retargeted.
    if !check.has_update() {
        return check.clone();
    }

    let mut forced = check.clone();
    forced.severity =
        DependencyResolver::calculate_severity(check.current_version(), Some(&check.latest));
    forced.target = Some(check.latest.clone());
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
    not_checked: &[NotChecked],
) -> Result<()> {
    let mut all_errors = errors_to_json(errors);
    all_errors.extend(not_checked_to_json(not_checked));
    let report = serde_json::json!({
        "schema_version": SCHEMA_VERSION,
        "tool": TOOL_NAME,
        "mode": "project",
        "checks": checks,
        "errors": all_errors,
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
        Some(serde_json::json!({
            "package": check.package.name,
            "kind": "git_check_failed",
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

    let registry_names: Vec<String> = packages
        .iter()
        .filter(|p| matches!(p.origin, Origin::Registry) && p.installed_version.is_some())
        .map(|p| p.name.clone())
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
                Origin::Registry => Verdict::registry(
                    package.installed_version.as_ref(),
                    package_infos.get(&package.name),
                    false,
                ),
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
    let (detected_files, workspace_root) = detector.detect_with_workspace_root()?;

    if detected_files.is_empty() {
        if args.json {
            emit_json_project(&[], &[], &[])?;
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
    // `.workspace = true` dependency silently drops out.
    let root_cargo_toml = workspace_root.join("Cargo.toml");
    cargo_toml_parser.load_workspace_deps(&root_cargo_toml)?;

    let mut declarations: Vec<Declaration> = Vec::new();

    for detected in &detected_files {
        if cargo_toml_parser.can_parse(&detected.path) {
            declarations.extend(cargo_toml_parser.parse_declarations(&detected.path)?);
        }
    }
    let all_dependencies: Vec<Dependency> = declarations.iter().map(|d| d.dep.clone()).collect();

    if all_dependencies.is_empty() {
        if args.json {
            emit_json_project(&[], &[], &[])?;
        } else {
            println!("No dependencies found in Cargo.toml");
        }
        return Ok(());
    }

    // Get installed versions from Cargo.lock. A workspace keeps a single lockfile at its
    // root, so look there rather than beside the member manifest.
    // Resolve every alternative registry the declarations name, once each, as
    // Cargo would when invoked from the workspace root.
    let cargo_config = CargoConfig::load(&workspace_root);
    let redirection = Redirection {
        manifest: cargo_toml_parser.workspace_redirection(),
        config_may_patch: cargo_config.may_declare_patch(),
    };
    let mut registries: HashMap<String, std::result::Result<RegistryId, String>> = HashMap::new();
    for declaration in &declarations {
        if let DeclaredSource::Registry(name) = &declaration.source {
            registries
                .entry(name.clone())
                .or_insert_with(|| cargo_config.resolve_registry(name));
        }
    }

    let installed = installed_versions(&workspace_root, &declarations, &registries, &redirection);

    // 3. Query crates.io for latest versions - only for crates.io declarations.
    // Sorted, because `HashSet` iteration order is not stable between runs and it drives
    // the order of the `errors` array in `--json` output.
    let mut package_names: Vec<String> = declarations
        .iter()
        .filter(|d| d.source == DeclaredSource::CratesIo)
        .map(|d| d.dep.name.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    package_names.sort();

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
    let mut registry_answers: HashMap<(String, String), RegistryCheck> = HashMap::new();
    let mut by_index: HashMap<String, (String, &RegistryId, HashSet<String>)> = HashMap::new();
    for declaration in &declarations {
        if let DeclaredSource::Registry(name) = &declaration.source
            && let Some(Ok(id)) = registries.get(name)
        {
            by_index
                .entry(id.canonical().to_string())
                .or_insert_with(|| (name.clone(), id, HashSet::new()))
                .2
                .insert(declaration.dep.name.clone());
        }
    }
    let mut indexes: Vec<&String> = by_index.keys().collect();
    indexes.sort();
    for canonical in indexes {
        let (registry_name, id, crates) = &by_index[canonical];
        let mut crates: Vec<String> = crates.iter().cloned().collect();
        crates.sort();
        for (name, check) in sparse.check_all(registry_name, id, &crates).await {
            if let RegistryCheck::Failed(error) = &check {
                fetch_failures.push(error.clone().in_registry(registry_name));
            }
            registry_answers.insert((canonical.clone(), name), check);
        }
    }

    // Print fetch failures if any (suppress in JSON mode; included in payload below)
    if !args.json {
        print_fetch_failures(&fetch_failures);
    }

    // 4. Resolve updates
    let resolver = DependencyResolver::new();
    let mut checks: Vec<DependencyCheck> = Vec::new();
    let mut not_checked: Vec<NotChecked> = Vec::new();

    let mut warned: HashSet<(String, String)> = HashSet::new();
    for ((declaration, dependency), installed) in
        declarations.iter().zip(&all_dependencies).zip(installed)
    {
        // Which registry answered for this declaration. There is no fallback
        // from an alternative registry to crates.io.
        let answer = match &declaration.source {
            DeclaredSource::CratesIo => match package_infos.get(&dependency.name) {
                Some(info) => RegistryCheck::Checked(Box::new(info.clone())),
                None => RegistryCheck::Failed(FetchError::new(
                    dependency.name.as_str(),
                    ccu::cratesio::FetchErrorKind::TaskFailed,
                    "no answer from crates.io",
                )),
            },
            DeclaredSource::Registry(name) => match &registries[name] {
                Err(reason) => RegistryCheck::NotChecked(reason.clone()),
                Ok(id) => registry_answers
                    .get(&(id.canonical().to_string(), dependency.name.clone()))
                    .cloned()
                    .unwrap_or_else(|| {
                        RegistryCheck::NotChecked(format!("registry {name} was not queried"))
                    }),
            },
            DeclaredSource::Unsupported(reason) => RegistryCheck::NotChecked(reason.clone()),
        };

        if let RegistryCheck::NotChecked(reason) = answer {
            not_checked.push(NotChecked {
                dependency: dependency.clone(),
                reason,
            });
            continue;
        }

        if let Some(reason) = installed.unknown_reason()
            && !args.json
            && warned.insert((crate_identity(dependency), reason.to_string()))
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
    // what `apply_updates` will write. The retargeting is a display copy; every
    // write below still goes through `checks`.
    let forced_display: Option<Vec<DependencyCheck>> = (args.update
        && update_mode == UpdateMode::Latest)
        .then(|| checks.iter().map(retarget_forced).collect());
    let display_checks: &[DependencyCheck] = forced_display.as_deref().unwrap_or(&checks);

    let mut seen: HashSet<String> = HashSet::new();
    let deduplicated: Vec<&DependencyCheck> = display_checks
        .iter()
        .filter(|c| {
            // A crate that could not be checked is listed outside update mode,
            // where the table is a report of what the run found. Under `-u` the
            // header says "Dependencies updated:", which such a row would
            // contradict; it surfaces in the fetch-failure list instead.
            if c.check_failed {
                return !args.update
                    && seen.insert(format!("unchecked:{}", crate_identity(&c.dependency)));
            }
            if !c.has_update() {
                return false;
            }
            // In update mode only list what the severity filter will actually write,
            // so -u/-um never claim to have applied a major bump they skipped.
            if args.update && !c.will_update(update_mode) {
                return false;
            }
            let key = format!(
                "{}:{}",
                crate_identity(&c.dependency),
                c.target
                    .as_ref()
                    .map(std::string::ToString::to_string)
                    .unwrap_or_default()
            );
            seen.insert(key)
        })
        .collect();

    // 6. Display results
    if args.json {
        if args.update {
            let updater = FileUpdater::new();
            let result = updater.apply_updates(&checks, update_mode)?;
            result.print_not_applied();
        }
        emit_json_project(
            &dedupe_declarations(display_checks),
            &fetch_failures,
            &not_checked,
        )?;
        return Ok(());
    }

    // Count policy skips and targets that have no writable replacement.
    let skipped: HashSet<String> = display_checks
        .iter()
        .filter(|c| c.is_actionable() && c.has_update() && !c.will_update(update_mode))
        .map(|c| crate_identity(&c.dependency))
        .collect();
    let skipped = skipped.len();
    let blocked: HashSet<String> = display_checks
        .iter()
        .filter(|c| !c.is_actionable())
        .map(|c| crate_identity(&c.dependency))
        .collect();
    let blocked = blocked.len();

    // 7. If --update, apply updates based on severity filter.
    //
    // The write happens *before* the table is rendered: printing
    // "Dependencies updated:" and then failing to write claims a success the
    // process is about to contradict with an error.
    let update_result = if args.update {
        let updater = FileUpdater::new();
        Some(updater.apply_updates(&checks, update_mode)?)
    } else {
        None
    };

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

    if let Some(result) = update_result {
        result.print_not_applied();

        println!();
        if !result.modified_files.is_empty() {
            println!("Updated {} file(s):", result.modified_files.len());
            for file in &result.modified_files {
                println!("  - {}", file.display());
            }
        }

        result.print_summary();

        if skipped > 0 && update_mode != UpdateMode::Latest {
            println!("{skipped} update(s) skipped under the selected policy.");
        }
        if blocked > 0 {
            println!(
                "{blocked} update(s) have no writable target under the selected policy. See --json for the reasons."
            );
        }
    } else if deduplicated.iter().any(|c| !c.check_failed) {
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
        FetchError, GlobalCheck, Origin, RequirementSyntax, UpdateMode, Verdict,
        dedupe_declarations, global_errors_to_json, retarget_forced,
    };
    use ccu::cratesio::FetchErrorKind;
    use ccu::global::GlobalPackage;
    use check_updates_core::{
        Dependency, DependencyCheck, Installed, UpdateSeverity, Version, VersionSpec,
    };
    use std::path::PathBuf;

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
            ]
        );
    }

    /// One workspace-inherited declaration as the parser emits it: every
    /// inheriting member resolves to the same root manifest and the same line.
    fn inherited_check(section: &str) -> DependencyCheck {
        DependencyCheck {
            dependency: Dependency {
                name: "serde".to_string(),
                version_spec: VersionSpec::Caret(Version::new(1, 0, 190)),
                source_file: PathBuf::from("/w/Cargo.toml"),
                line_number: Some(7),
                original_line: "serde = \"1.0.190\"".to_string(),
                manifest_key: None,
                section: Some(section.to_string()),
                registry: None,
            },
            installed: Installed::Locked(Version::new(1, 0, 190)),
            in_range: Some(Version::new(1, 0, 195)),
            latest: Version::new(2, 1, 0),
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
        let resolved = inherited_check("dependencies");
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
        let checks = vec![
            inherited_check("dependencies"),
            inherited_check("dev-dependencies"),
            inherited_check("dependencies"),
        ];
        assert_eq!(dedupe_declarations(&checks).len(), 1);
    }

    #[test]
    fn distinct_lines_stay_distinct_even_at_the_same_target() {
        let mut other = inherited_check("dependencies");
        other.dependency.line_number = Some(42);
        let checks = vec![inherited_check("dependencies"), other];
        assert_eq!(dedupe_declarations(&checks).len(), 2);
    }

    #[test]
    fn forced_json_reports_an_unwritable_latest_target() -> Result<(), serde_json::Error> {
        let mut check = inherited_check("dependencies");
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
        let forced = retarget_forced(&inherited_check("dependencies"));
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
