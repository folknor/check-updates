use anyhow::{Context, Result};
use check_updates_core::installed::UnknownReason;
use check_updates_core::manifest::{
    DeclarationId, WriteOutcome, WriteReport, WriteStatus, write_requirements_report,
};
use check_updates_core::types::{PackageId, Source, UpdateMode};
use check_updates_core::version::RequirementSyntax;
use check_updates_core::{
    Dependency, DependencyCheck, DependencyResolver, Installed, progress_bar,
};
use clap::Parser;
use colored::Colorize;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use ncu::cli::Args;
use ncu::detector::{LockfileState, ProjectDetector, importer_key};
use ncu::global::{GlobalCheck, GlobalPackageDiscovery, generate_upgrade_commands};
use ncu::npm::{FetchError, NpmClient};
use ncu::output::{GlobalTableRenderer, TableRenderer};
use ncu::parsers::{LockIndex, PackageJsonParser, Request, Unchecked, UncheckedClass};

const SCHEMA_VERSION: u32 = 1;
const TOOL_NAME: &str = "ncu";

/// One JSON object per failed registry lookup. `kind` is the stable tag from
/// `FetchErrorKind::as_str`, so a consumer can tell `not_found` from
/// `rate_limited` without parsing `message`. `name` is kept for existing
/// consumers; `package` is the field the other two tools use.
fn errors_to_json(errors: &[FetchError]) -> Vec<serde_json::Value> {
    errors
        .iter()
        .map(|failure| {
            let mut entry = serde_json::json!(failure.json_error());
            entry["name"] = serde_json::json!(failure.package);
            entry
        })
        .collect()
}

fn unchecked_to_json(unchecked: &[Unchecked]) -> Vec<serde_json::Value> {
    unchecked
        .iter()
        .map(|entry| {
            let mut error = serde_json::json!(entry.json_error());
            error["name"] = serde_json::json!(entry.key);
            error
        })
        .collect()
}

/// List every declaration that was not checked. Local packages are grouped
/// on one line, since a workspace can have many and each says the same thing;
/// everything else gets its own line with the reason.
fn print_unchecked(unchecked: &[Unchecked]) {
    if unchecked.is_empty() {
        return;
    }
    let (local, other): (Vec<&Unchecked>, Vec<&Unchecked>) = unchecked
        .iter()
        .partition(|u| u.class == UncheckedClass::LocalSource);

    println!();
    if !other.is_empty() {
        println!("{}", format!("Not checked ({}):", other.len()).dimmed());
        for u in other {
            let raw = u
                .raw
                .as_str()
                .map_or_else(|| u.raw.to_string(), str::to_string);
            println!("  {}", format!("{} ({raw}): {}", u.key, u.reason).dimmed());
        }
    }
    if !local.is_empty() {
        let mut names: Vec<&str> = local.iter().map(|u| u.key.as_str()).collect();
        names.sort_unstable();
        names.dedup();
        println!(
            "{}",
            format!(
                "{} local declaration(s) not checked against the registry: {}",
                local.len(),
                names.join(", ")
            )
            .dimmed()
        );
    }
}

/// Print registry failures with the details reported by the client.
/// The missing category includes unauthenticated 404s and unpublished packages.
fn print_fetch_failures(failures: &[FetchError]) {
    let (missing, unchecked): (Vec<&FetchError>, Vec<&FetchError>) =
        failures.iter().partition(|f| f.kind.is_missing());

    if !missing.is_empty() {
        println!();
        println!("{}", "npm lookup failures:".dimmed());
        for failure in missing {
            println!("  {}", failure.detail.dimmed());
        }
    }
    if !unchecked.is_empty() {
        println!();
        println!("{}", "Packages that could not be checked:".dimmed());
        for failure in unchecked {
            println!("  {}", failure.detail.dimmed());
        }
    }
}

/// Under `--update --force` the writer uses `force_spec`, which `resolve`
/// computes from `latest` - not from `target`, which is capped by the declared
/// range. The table printed `target` regardless, so `-uf` reported a smaller
/// bump than it went on to write, and derived the severity column from that
/// smaller bump too.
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
        RequirementSyntax::Npm,
    );
    forced.target = check.latest.clone();
    forced.target_spec = check.force_spec.clone();
    forced.target_released_at = check.latest_released_at.clone();
    forced
}

/// Where installed versions come from for this run.
enum LockSource {
    /// A parsed lock file, with the directory importer keys are relative to.
    Index(LockIndex, PathBuf),
    /// The manifest's default declared or unknown baseline.
    Baseline(Installed),
}

impl LockSource {
    fn installed(
        &self,
        dep: &Dependency,
        manifests: &HashMap<PathBuf, serde_json::Value>,
    ) -> Installed {
        let (index, lock_dir) = match self {
            LockSource::Index(index, dir) => (index, dir),
            LockSource::Baseline(Installed::Declared(_))
                if dep.section.as_deref() == Some("peerDependencies") =>
            {
                return Installed::Unknown(UnknownReason::UnsupportedResolution(
                    "the peer range constrains what the consumer provides".to_string(),
                ));
            }
            LockSource::Baseline(installed) => return installed.clone(),
        };

        let manifest_dir = dep
            .source_file
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let Some(importer) = importer_key(lock_dir, manifest_dir) else {
            return Installed::Unknown(UnknownReason::UnclearOwnership(
                "this package's directory could not be located in the lock file's workspace"
                    .to_string(),
            ));
        };

        // Lock files key edges by the name the manifest declares, which is
        // the alias for an `npm:` dependency, not the upstream name.
        let local_key = dep.manifest_key.as_deref().unwrap_or(&dep.name);
        let raw_spec = manifests
            .get(&dep.source_file)
            .zip(dep.section.as_deref())
            .and_then(|(json, section)| json.get(section)?.get(local_key)?.as_str())
            .unwrap_or("");

        let request = Request {
            importer: &importer,
            local_key,
            upstream: &dep.name,
            raw_spec,
            section: dep.section.as_deref().unwrap_or(""),
        };
        Installed::from(index.lookup(&request))
    }
}

/// One diagnostic about how the run was set up or what it could not resolve.
/// Printed to stderr grouped by message, and carried in the JSON report so a
/// consumer can tell an unknown installed version from a real one.
#[derive(Serialize)]
struct Warning {
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    package: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    file: Option<PathBuf>,
    message: String,
}

impl Warning {
    fn general(kind: &'static str, message: String) -> Self {
        Self {
            kind,
            package: None,
            file: None,
            message,
        }
    }

    fn for_dep(kind: &'static str, dep: &Dependency, message: String) -> Self {
        Self {
            kind,
            package: Some(dep.name.clone()),
            file: Some(dep.source_file.clone()),
            message,
        }
    }
}

/// Group warnings by message so a lock file with no importer for a member
/// prints once with the affected packages, not once per dependency.
fn print_warnings(warnings: &[Warning]) {
    let mut groups: Vec<(&str, Vec<&str>)> = Vec::new();
    for warning in warnings {
        let names = match groups.iter_mut().find(|(m, _)| *m == warning.message) {
            Some((_, names)) => names,
            None => {
                groups.push((&warning.message, Vec::new()));
                let last = groups.len() - 1;
                &mut groups[last].1
            }
        };
        if let Some(package) = &warning.package
            && !names.contains(&package.as_str())
        {
            names.push(package);
        }
    }
    for (message, names) in groups {
        if names.is_empty() {
            eprintln!("warning: {message}");
        } else {
            eprintln!(
                "warning: installed version unknown for {}: {message}",
                names.join(", ")
            );
        }
    }
}

fn emit_json_project(
    checks: &[DependencyCheck],
    errors: &[FetchError],
    warnings: &[Warning],
    unchecked: &[Unchecked],
    writes: &[WriteOutcome],
) -> Result<()> {
    let mut all_errors = errors_to_json(errors);
    all_errors.extend(unchecked_to_json(unchecked));
    let report = serde_json::json!({
        "schema_version": SCHEMA_VERSION,
        "tool": TOOL_NAME,
        "mode": "project",
        "checks": checks,
        "errors": all_errors,
        "warnings": warnings,
        "writes": writes,
    });
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

fn emit_json_global(checks: &[GlobalCheck], errors: &[FetchError]) -> Result<()> {
    let report = serde_json::json!({
        "schema_version": SCHEMA_VERSION,
        "tool": TOOL_NAME,
        "mode": "global",
        "checks": checks,
        "errors": errors_to_json(errors),
    });
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let update_mode = UpdateMode::from_flags(args.minor, args.force);

    if args.global {
        run_global_mode(&args, update_mode).await
    } else {
        run_project_mode(&args, update_mode).await
    }
}

async fn run_global_mode(args: &Args, update_mode: UpdateMode) -> Result<()> {
    if args.update && !args.json {
        println!(
            "Note: --update flag is ignored in global mode. Commands will be shown instead.\n"
        );
    }

    // 1. Discover global packages
    let discovery = GlobalPackageDiscovery::new();
    let packages = discovery.try_discover()?;

    if packages.is_empty() {
        if args.json {
            emit_json_global(&[], &[])?;
        } else {
            println!("No globally installed npm packages found.");
        }
        return Ok(());
    }

    // 2. Query npm registry for latest versions
    let client = NpmClient::new(args.pre_release);
    let package_names: Vec<String> = packages
        .iter()
        .filter(|package| package.should_query_registry())
        .map(|p| p.name.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();

    let progress = progress_bar(package_names.len() as u64);

    let pb = progress.clone();
    let package_names: Vec<_> = package_names
        .into_iter()
        .map(|name| PackageId {
            source: Source::Npm,
            name,
        })
        .collect();
    let results = client
        .get_packages(&package_names, move |done, _total| {
            pb.set_position(done as u64);
        })
        .await;
    progress.finish_and_clear();

    let mut package_infos: HashMap<String, _> = HashMap::new();
    let mut errors: Vec<FetchError> = Vec::new();

    for (name, result) in results {
        match result {
            Ok(info) => {
                package_infos.insert(name, info);
            }
            Err(e) => errors.push(e),
        }
    }

    let checks: Vec<GlobalCheck> = packages
        .into_iter()
        .map(|package| {
            let verdict = package.registry_verdict(
                package_infos.get(&package.name),
                update_mode == UpdateMode::Minor,
            );
            GlobalCheck { package, verdict }
        })
        .collect();

    // 4. Display results
    if args.json {
        emit_json_global(&checks, &errors)?;
        return Ok(());
    }

    let renderer = GlobalTableRenderer::new(true);
    renderer.render(&checks);

    // 5. Print upgrade commands
    let commands = generate_upgrade_commands(&checks);
    if !commands.is_empty() {
        println!();
        println!("To upgrade, run:\n");
        for cmd in &commands {
            println!("  $ {cmd}");
        }
    }

    // 6. Print errors
    print_fetch_failures(&errors);

    Ok(())
}

async fn run_project_mode(args: &Args, update_mode: UpdateMode) -> Result<()> {
    let project_path = args.project_path();

    if !project_path.exists() {
        anyhow::bail!("Project path does not exist: {project_path:?}");
    }

    if !project_path.is_dir() {
        anyhow::bail!("Project path is not a directory: {project_path:?}");
    }

    // Detect package.json files and the lock file that governs them
    let detector = ProjectDetector::new(project_path.clone());
    let workspace = detector.workspace()?;
    let detected_files = &workspace.manifests;

    if detected_files.is_empty() {
        if args.json {
            emit_json_project(&[], &[], &[], &[], &[])?;
        } else {
            println!("No package.json files found in {project_path:?}");
        }
        return Ok(());
    }

    // Load the governing lock file. A failure to read it is a warning and
    // makes every installed version unknown - never an empty map, which is
    // indistinguishable from "nothing installed".
    let mut warnings: Vec<Warning> = workspace
        .diagnostics
        .iter()
        .map(|message| Warning::general("setup", message.clone()))
        .collect();
    // One source per manifest, each lock file loaded once however many
    // manifests it governs.
    let mut sources: Vec<LockSource> = Vec::new();
    let mut source_of: HashMap<PathBuf, usize> = HashMap::new();
    let mut loaded: HashMap<PathBuf, usize> = HashMap::new();
    for context in &workspace.manifests {
        let file = &context.file;
        let index = match &context.lockfile {
            LockfileState::Found { path, kind, dir } => {
                if let Some(&i) = loaded.get(path) {
                    i
                } else {
                    let source = match LockIndex::load(path, *kind, &context.lock_context) {
                        Ok(index) => LockSource::Index(index, dir.clone()),
                        Err(e) => LockSource::Baseline(Installed::Unknown(
                            UnknownReason::UnreadableLock(format!("{e:#}")),
                        )),
                    };
                    sources.push(source);
                    loaded.insert(path.clone(), sources.len() - 1);
                    sources.len() - 1
                }
            }
            LockfileState::Unlocked(redirection_check) => {
                if redirection_check.is_ok() {
                    warnings.push(Warning::general(
                        "no-lockfile",
                        format!(
                            "no lock file governs {}; using declared range floors where applicable",
                            file.path.display()
                        ),
                    ));
                }
                sources.push(LockSource::Baseline(Installed::without_lock(
                    redirection_check.clone(),
                )));
                sources.len() - 1
            }
            LockfileState::Unknown(reason) => {
                sources.push(LockSource::Baseline(Installed::Unknown(
                    UnknownReason::UnclearOwnership(reason.clone()),
                )));
                sources.len() - 1
            }
        };
        source_of.insert(file.path.clone(), index);
    }

    // Parse all package.json files
    let parser = PackageJsonParser::new();
    let mut all_deps = Vec::new();
    let mut unchecked: Vec<Unchecked> = Vec::new();
    let mut manifests: HashMap<PathBuf, serde_json::Value> = HashMap::new();

    for context in detected_files {
        let file = &context.file;
        if let Ok(content) = std::fs::read_to_string(&file.path)
            && let Ok(json) = serde_json::from_str(&content)
        {
            manifests.insert(file.path.clone(), json);
        }
        let (deps, skipped) = parser
            .parse_with_registries(&file.path, &context.registries)
            .with_context(|| format!("Failed to parse {}", file.path.display()))?;
        all_deps.extend(deps);
        unchecked.extend(skipped);
    }

    let mut seen = HashSet::new();
    all_deps.retain(|dep| {
        dep.declaration_id()
            .is_none_or(|id| seen.insert(id.clone()))
    });

    let mut candidates = Vec::new();
    for dep in all_deps {
        let (class, reason) = match dep.source {
            Source::Npm => {
                let installed = match source_of.get(&dep.source_file) {
                    Some(&i) => sources[i].installed(&dep, &manifests),
                    None => Installed::Unknown(UnknownReason::UnclearOwnership(
                        "no lock file was selected for this manifest".to_string(),
                    )),
                };
                match installed {
                    Installed::Unknown(UnknownReason::UnverifiedRegistry(reason)) => {
                        (UncheckedClass::AmbiguousRegistry, reason)
                    }
                    _ => {
                        candidates.push((dep, installed));
                        continue;
                    }
                }
            }
            Source::AlternateRegistry => (
                UncheckedClass::AlternateRegistry,
                "the project selects a registry outside the known public npm endpoints".to_string(),
            ),
            _ => (
                UncheckedClass::AmbiguousRegistry,
                "the project's registry settings could not be established".to_string(),
            ),
        };
        let key = dep.manifest_key.as_ref().unwrap_or(&dep.name);
        let section = dep.section.as_deref().unwrap_or_default();
        let raw = manifests
            .get(&dep.source_file)
            .and_then(|manifest| manifest.get(section)?.get(key))
            .cloned()
            .unwrap_or_default();
        unchecked.push(Unchecked {
            file: dep.source_file,
            section: section.to_string(),
            key: key.clone(),
            raw,
            package: None,
            registry: None,
            class,
            reason,
        });
    }

    if candidates.is_empty() {
        if args.json {
            emit_json_project(&[], &[], &warnings, &unchecked, &[])?;
        } else {
            print_warnings(&warnings);
            if unchecked.is_empty() {
                println!("No dependencies found");
            }
            print_unchecked(&unchecked);
        }
        return Ok(());
    }

    // Each public registry answer is shared by declarations of the same name.
    let client = NpmClient::new(args.pre_release);
    let mut packages: Vec<_> = candidates
        .iter()
        .map(|(dep, _)| PackageId {
            source: dep.source.clone(),
            name: dep.name.clone(),
        })
        .collect();
    packages.sort_by(|a, b| a.name.cmp(&b.name));
    packages.dedup();

    let progress = progress_bar(packages.len() as u64);
    let pb = progress.clone();
    let results = client
        .get_packages(&packages, move |done, _total| {
            pb.set_position(done as u64);
        })
        .await;
    progress.finish_and_clear();

    // Build package info map
    let mut package_infos: HashMap<String, _> = HashMap::new();
    let mut errors: Vec<FetchError> = Vec::new();

    for (name, result) in results {
        match result {
            Ok(info) => {
                package_infos.insert(name, info);
            }
            Err(e) => errors.push(e),
        }
    }

    // Resolve dependencies
    let resolver = DependencyResolver::new();
    let mut checks = Vec::new();

    for (dep, installed) in &candidates {
        if let Some(reason) = installed.unknown_reason() {
            warnings.push(Warning::for_dep(
                "installed-unknown",
                dep,
                reason.to_string(),
            ));
        }
        // A package the registry never answered for keeps a check of its own
        // rather than being dropped: the run was asked about it, and silence
        // about it reads as "up to date" in both the table and the JSON.
        let check = match package_infos.get(&dep.name) {
            Some(info) => resolver.resolve(dep, info, installed, RequirementSyntax::Npm),
            None => DependencyCheck::unchecked(dep, installed.clone()),
        };
        checks.push(check);
    }

    // In update mode only list what the severity filter will actually write,
    // so -u/-um never claim to have applied a major bump they skipped.
    //
    // Dependencies are tracked per declaration site, so the same package declared in two
    // workspace members produces two checks; `render_deduped` collapses the ones that
    // would print identically.
    //
    // Under `-uf` the rows are retargeted onto `latest` first, because that is
    // what the update will write. The retargeting is a display copy; the
    // write below still goes through `checks`.
    let forced_display: Option<Vec<DependencyCheck>> = (args.update
        && update_mode == UpdateMode::Latest)
        .then(|| checks.iter().map(retarget_forced).collect());
    let display_checks: &[DependencyCheck] = forced_display.as_deref().unwrap_or(&checks);
    // Write before rendering so only declarations whose bytes changed are
    // listed. A failure is reported with every outcome, then returned.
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

    if args.json {
        emit_json_project(
            display_checks,
            &errors,
            &warnings,
            &unchecked,
            write_report
                .as_ref()
                .map_or(&[][..], |report| report.outcomes.as_slice()),
        )?;
        return write_report.map_or(Ok(()), WriteReport::into_result);
    }

    print_warnings(&warnings);

    let to_render: Vec<&DependencyCheck> = display_checks
        .iter()
        // A package that could not be checked is listed outside update mode,
        // where the table is a report of what the run found. Under `-u` the
        // header says "Dependencies updated:", which such a row would
        // contradict; it surfaces in the fetch-failure list instead.
        .filter(|c| {
            if c.check_failed {
                return !args.update;
            }
            if args.update {
                c.dependency
                    .declaration_id()
                    .is_some_and(|id| written.contains(id))
            } else {
                c.needs_attention()
            }
        })
        .collect();

    // Count policy skips and targets that have no writable replacement.
    let skipped: HashSet<_> = display_checks
        .iter()
        .filter(|c| c.is_actionable() && c.has_update() && !c.will_update(update_mode))
        .map(|c| c.dependency.package_id())
        .collect();
    let skipped = skipped.len();
    let blocked: HashSet<_> = display_checks
        .iter()
        .filter(|c| !c.is_actionable())
        .map(|c| c.dependency.package_id())
        .collect();
    let blocked = blocked.len();

    // Render output
    let renderer = TableRenderer::new(true);
    if args.update && to_render.is_empty() {
        println!("No dependencies updated.");
    } else {
        let header = if args.update {
            "Dependencies updated:"
        } else {
            "Outdated dependencies:"
        };
        renderer.render_deduped(&to_render, header);
    }
    if args.update {
        renderer.render_withdrawals_without_updates(&checks, update_mode);
    }

    // Apply updates if requested
    if let Some(report) = &write_report {
        // Install hints follow the files actually written, even on failure.
        let modified = report.modified_files();
        let mut commands: Vec<&str> = workspace
            .manifests
            .iter()
            .filter(|c| {
                c.file
                    .path
                    .canonicalize()
                    .is_ok_and(|path| modified.contains_key(&path))
            })
            .filter_map(|c| match &c.lockfile {
                LockfileState::Found { kind, .. } => Some(kind.install_command()),
                _ => None,
            })
            .collect();
        commands.sort_unstable();
        commands.dedup();
        if !modified.is_empty() {
            println!();
            if commands.is_empty() {
                println!("Run your package manager's install to install updated packages");
            } else {
                let quoted: Vec<String> = commands.iter().map(|c| format!("`{c}`")).collect();
                println!("Run {} to install updated packages", quoted.join(" and "));
            }
        }

        if skipped > 0 && update_mode != UpdateMode::Latest {
            println!("{skipped} update(s) skipped under the selected policy.");
        }
        if blocked > 0 {
            println!(
                "{blocked} update(s) have no writable target under the selected policy. See --json for the reasons."
            );
        }
    } else if to_render.iter().any(|c| c.has_update()) {
        // Rows that could not be checked are not updates, so a table holding
        // only those must not invite the user to run `-u` on them.
        println!();
        println!(
            "Run -u to upgrade patch, -um to upgrade patch+minors, and -uf to force upgrade all."
        );
    }

    // Show errors at the end
    print_fetch_failures(&errors);
    print_unchecked(&unchecked);

    write_report.map_or(Ok(()), WriteReport::into_result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use check_updates_core::VersionSpec;

    #[test]
    fn no_lock_baseline_does_not_use_a_peer_range_floor() {
        let source = LockSource::Baseline(Installed::without_lock(Ok(())));
        let manifests = HashMap::new();
        let mut dep = Dependency {
            name: "react".to_string(),
            version_spec: VersionSpec::parse("^18.0.0").expect("valid npm range"),
            source_file: PathBuf::from("package.json"),
            line_number: None,
            location: None,
            original_line: String::new(),
            manifest_key: None,
            section: Some("peerDependencies".to_string()),
            source: check_updates_core::types::Source::Npm,
        };

        assert!(matches!(
            source.installed(&dep, &manifests),
            Installed::Unknown(UnknownReason::UnsupportedResolution(_))
        ));

        dep.section = Some("devDependencies".to_string());
        assert!(matches!(
            source.installed(&dep, &manifests),
            Installed::Declared(_)
        ));
    }

    /// A peer range is the package's promise to its consumers, so no update
    /// policy may narrow it. This drives the no-lock path, the one that would
    /// otherwise offer the declared range as a floor, from parsed manifest to
    /// written text. The twin `devDependencies` row proves the same releases
    /// do produce a write.
    #[test]
    fn no_update_mode_writes_a_peer_range() {
        use check_updates_core::fetch::{Registry, Release, package_info};

        let input =
            r#"{"devDependencies":{"react":"^18.0.0"},"peerDependencies":{"react":"^18.0.0"}}"#;
        let releases = |versions: &[&str]| {
            package_info(
                Registry::Npm,
                "react",
                versions.iter().map(|version| Release {
                    version,
                    published_at: None,
                    withdrawal: None,
                }),
                false,
            )
            .expect("valid releases")
        };
        // Patch policy writes only when the best in-range release is a patch,
        // so it gets a release set where that holds.
        let patch_only = releases(&["18.0.0", "18.0.1"]);
        let full = releases(&["18.0.0", "18.0.1", "18.3.1", "19.0.0"]);
        let manifests = HashMap::new();

        for (mode, info) in [
            (UpdateMode::Patch, &patch_only),
            (UpdateMode::Minor, &full),
            (UpdateMode::Latest, &full),
        ] {
            let project = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).expect("create project");
            let path = project.path().join("package.json");
            std::fs::write(&path, input).expect("write package.json");
            let (deps, _) = PackageJsonParser::new()
                .parse_all(&path)
                .expect("parse package.json");
            let source = LockSource::Baseline(Installed::without_lock(Ok(())));
            let checks: Vec<_> = deps
                .iter()
                .map(|dep| {
                    DependencyResolver::new().resolve(
                        dep,
                        info,
                        &source.installed(dep, &manifests),
                        RequirementSyntax::Npm,
                    )
                })
                .collect();
            let peer = checks
                .iter()
                .find(|check| check.dependency.section.as_deref() == Some("peerDependencies"))
                .expect("peer row parsed");
            assert!(peer.writable_spec(mode).is_none(), "{mode:?}");
            let dev = checks
                .iter()
                .find(|check| check.dependency.section.as_deref() == Some("devDependencies"))
                .expect("dev row parsed");
            assert!(dev.writable_spec(mode).is_some(), "{mode:?}");

            write_requirements_report(checks.iter().filter_map(|check| {
                check
                    .dependency
                    .location
                    .as_ref()
                    .zip(check.writable_spec(mode))
            }))
            .into_result()
            .expect("write succeeds");
            let written = std::fs::read_to_string(&path).expect("read package.json");
            assert!(
                written.ends_with(r#""peerDependencies":{"react":"^18.0.0"}}"#),
                "{mode:?}: {written}"
            );
            assert_ne!(written, input, "{mode:?}");
        }
    }
}
