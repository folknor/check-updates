use anyhow::{Context, Result};
use check_updates_core::{
    Dependency, DependencyCheck, DependencyResolver, Installed, UpdateSeverity, progress_bar,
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
use ncu::parsers::{LockIndex, PackageJsonParser, Request, Resolution, Unchecked, UncheckedClass};
use ncu::updater::FileUpdater;

const SCHEMA_VERSION: u32 = 1;
const TOOL_NAME: &str = "ncu";

/// Wraps a GlobalCheck so JSON output includes the computed severity.
#[derive(Serialize)]
struct GlobalCheckJson<'a> {
    #[serde(flatten)]
    inner: &'a GlobalCheck,
    severity: Option<UpdateSeverity>,
}

/// One JSON object per failed registry lookup. `kind` is the stable tag from
/// `FetchErrorKind::as_str`, so a consumer can tell `not_found` from
/// `rate_limited` without parsing `message`. `name` is kept for existing
/// consumers; `package` is the field the other two tools use.
fn errors_to_json(errors: &[FetchError]) -> Vec<serde_json::Value> {
    errors
        .iter()
        .map(|f| {
            serde_json::json!({
                "name": f.package,
                "package": f.package,
                "kind": f.kind.as_str(),
                "message": f.detail,
            })
        })
        .collect()
}

/// `kind` for a declaration that was read but deliberately not checked,
/// shared with pcu's conda-channel entries.
const UNCHECKED_KIND: &str = "registry_unsupported";

/// JSON `errors` entries for declarations that were not checked. Same
/// envelope as a failed lookup, plus where the declaration lives, its raw
/// value and the reason class.
fn unchecked_to_json(unchecked: &[Unchecked]) -> Vec<serde_json::Value> {
    unchecked
        .iter()
        .map(|u| {
            serde_json::json!({
                "name": u.key,
                "package": u.key,
                "kind": UNCHECKED_KIND,
                "reason": u.class,
                "message": u.reason,
                "file": u.file,
                "section": u.section,
                "key": u.key,
                "raw": u.raw,
            })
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

/// Print registry failures under a header that matches what actually happened.
///
/// Only a 404 means "not on npm". A rate limit, a timeout or an outage says
/// nothing about whether the package exists, and printing those under a
/// "not found" header told the user their dependencies do not exist when the
/// network was down.
fn print_fetch_failures(failures: &[FetchError]) {
    let (missing, unchecked): (Vec<&FetchError>, Vec<&FetchError>) =
        failures.iter().partition(|f| f.kind.is_missing());

    if !missing.is_empty() {
        println!();
        println!("{}", "Packages not found on npm:".dimmed());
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
/// is untouched, so `will_update` and `update_blocker` answer exactly as before
/// and `apply_updates` still sees the original checks.
fn retarget_forced(check: &DependencyCheck) -> DependencyCheck {
    // Nothing to retarget onto: a failed lookup has no latest version, and
    // `latest` holds a placeholder that must never become a displayed target.
    if check.check_failed {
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

/// Where installed versions come from for this run.
enum LockSource {
    /// A parsed lock file, with the directory importer keys are relative to.
    Index(LockIndex, PathBuf),
    /// Nothing was ever locked: the declared floor is the baseline.
    None,
    /// Installed versions cannot be known for any dependency, for this reason.
    Unknown(String),
}

impl LockSource {
    fn installed(
        &self,
        dep: &Dependency,
        manifests: &HashMap<PathBuf, serde_json::Value>,
    ) -> Installed {
        let (index, lock_dir) = match self {
            LockSource::Index(index, dir) => (index, dir),
            LockSource::None => return Installed::Declared,
            LockSource::Unknown(reason) => return Installed::Unknown(reason.clone()),
        };

        let manifest_dir = dep
            .source_file
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let Some(importer) = importer_key(lock_dir, manifest_dir) else {
            return Installed::Unknown(
                "this package's directory could not be located in the lock file's workspace"
                    .to_string(),
            );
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
        let resolution = index.lookup(&request);
        match resolution {
            Resolution::Resolved(version) => Installed::Locked(version),
            other => Installed::Unknown(other.reason().unwrap_or_default()),
        }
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
    });
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

fn emit_json_global(checks: &[GlobalCheck], errors: &[FetchError]) -> Result<()> {
    let with_severity: Vec<GlobalCheckJson<'_>> = checks
        .iter()
        .map(|c| GlobalCheckJson {
            inner: c,
            severity: c.update_severity(),
        })
        .collect();
    let report = serde_json::json!({
        "schema_version": SCHEMA_VERSION,
        "tool": TOOL_NAME,
        "mode": "global",
        "checks": with_severity,
        "errors": errors_to_json(errors),
    });
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();

    if args.global {
        run_global_mode(&args).await
    } else {
        run_project_mode(&args).await
    }
}

async fn run_global_mode(args: &Args) -> Result<()> {
    if args.update && !args.json {
        println!(
            "Note: --update flag is ignored in global mode. Commands will be shown instead.\n"
        );
    }

    // 1. Discover global packages
    let discovery = GlobalPackageDiscovery::new();
    let packages = discovery.discover();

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
        .map(|p| p.name.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();

    let progress = progress_bar(package_names.len() as u64);

    let pb = progress.clone();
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

    // 3. Build check results
    let mut checks: Vec<GlobalCheck> = Vec::new();

    for package in packages {
        if let Some(info) = package_infos.get(&package.name) {
            // `-m` in global mode retargets the row to the newest release
            // sharing the installed major. `-f` is documented as "force update
            // all to absolute latest", so it takes precedence - previously
            // `-m` was tested first and `-g -mf` silently ignored `-f`.
            let target = if args.minor && !args.force {
                info.versions
                    .iter()
                    .filter(|v| v.major == package.installed_version.major)
                    .max()
                    .cloned()
                    .unwrap_or_else(|| package.installed_version.clone())
            } else {
                info.latest.clone()
            };
            let has_update = target > package.installed_version;

            checks.push(GlobalCheck {
                package,
                latest_version: Some(target),
                has_update,
                check_failed: false,
            });
        } else {
            // The registry never answered. Keep a row, as ccu does, so the
            // JSON `checks` array lists every installed package and a missing
            // entry can never be read as "up to date".
            checks.push(GlobalCheck {
                package,
                latest_version: None,
                has_update: false,
                check_failed: true,
            });
        }
    }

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

async fn run_project_mode(args: &Args) -> Result<()> {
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
            emit_json_project(&[], &[], &[], &[])?;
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
                        Err(e) => LockSource::Unknown(format!("{e:#}")),
                    };
                    sources.push(source);
                    loaded.insert(path.clone(), sources.len() - 1);
                    sources.len() - 1
                }
            }
            LockfileState::None => {
                sources.push(match &context.resolution_altered {
                    Some(reason) => LockSource::Unknown(format!(
                        "no lock file, and {reason}, so the declared range is not proof of what is installed"
                    )),
                    None => {
                        warnings.push(Warning::general(
                            "no-lockfile",
                            format!(
                                "no lock file governs {}; installed versions are the declared ranges' floors",
                                file.path.display()
                            ),
                        ));
                        LockSource::None
                    }
                });
                sources.len() - 1
            }
            LockfileState::Unknown(reason) => {
                sources.push(LockSource::Unknown(reason.clone()));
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

    for file in detected_files.iter().map(|c| &c.file) {
        if let Ok(content) = std::fs::read_to_string(&file.path)
            && let Ok(json) = serde_json::from_str(&content)
        {
            manifests.insert(file.path.clone(), json);
        }
        let (deps, skipped) = parser
            .parse_all(&file.path)
            .with_context(|| format!("Failed to parse {}", file.path.display()))?;
        all_deps.extend(deps);
        unchecked.extend(skipped);
    }

    if all_deps.is_empty() {
        if args.json {
            emit_json_project(&[], &[], &warnings, &unchecked)?;
        } else {
            print_warnings(&warnings);
            println!("No dependencies found");
            print_unchecked(&unchecked);
        }
        return Ok(());
    }

    // Deduplicate by declaration site, not by package name. The same package may be
    // declared in several workspace members, or in both `dependencies` and
    // `devDependencies` of one manifest, each with its own range. Collapsing those by
    // name reported only the first and silently hid the rest.
    //
    // The local key is part of the identity: two `npm:` aliases of one
    // package in one table are two declarations with their own lock edges.
    let mut seen = HashSet::new();
    all_deps.retain(|d| {
        seen.insert((
            d.source_file.clone(),
            d.section.clone(),
            d.name.clone(),
            d.manifest_key.clone(),
        ))
    });

    // Query npm registry. The registry answer is per package, so ask once per distinct
    // name even though several declarations may share it.
    let client = NpmClient::new(args.pre_release);
    let mut package_names: Vec<String> = all_deps.iter().map(|d| d.name.clone()).collect();
    package_names.sort();
    package_names.dedup();

    let progress = progress_bar(package_names.len() as u64);

    let pb = progress.clone();
    let results = client
        .get_packages(&package_names, move |done, _total| {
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

    for dep in &all_deps {
        let installed = match source_of.get(&dep.source_file) {
            Some(&i) => sources[i].installed(dep, &manifests),
            None => Installed::Unknown("no lock file was selected for this manifest".to_string()),
        };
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
            Some(info) => resolver.resolve(dep, info, &installed),
            None => DependencyCheck::unchecked(dep, installed),
        };
        checks.push(check);
    }

    if args.json {
        // Apply updates as a side effect if requested, then emit JSON (no human text).
        if args.update {
            let updater = FileUpdater::new();
            let _ = updater.apply_updates(&checks, args.minor, args.force)?;
        }
        emit_json_project(&checks, &errors, &warnings, &unchecked)?;
        return Ok(());
    }

    print_warnings(&warnings);

    // In update mode only list what the severity filter will actually write,
    // so -u/-um never claim to have applied a major bump they skipped.
    //
    // Dependencies are tracked per declaration site, so the same package declared in two
    // workspace members produces two checks; `render_deduped` collapses the ones that
    // would print identically.
    //
    // Under `-uf` the rows are retargeted onto `latest` first, because that is
    // what `apply_updates` will write. The retargeting is a display copy; the
    // write below still goes through `checks`.
    let forced_display: Option<Vec<DependencyCheck>> =
        (args.update && args.force).then(|| checks.iter().map(retarget_forced).collect());
    let display_checks: &[DependencyCheck] = forced_display.as_deref().unwrap_or(&checks);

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
            c.has_update() && (!args.update || c.will_update(args.minor, args.force))
        })
        .collect();

    // Updates that exist but fall outside the requested severity filter. A row
    // `-uf` could not write either is counted separately: telling the user to
    // "run -uf" for it would be false, and in update mode this count is the
    // only place such a row surfaces at all.
    let skipped: HashSet<&str> = checks
        .iter()
        .filter(|c| c.is_actionable() && c.has_update() && !c.will_update(args.minor, args.force))
        .map(|c| c.dependency.name.as_str())
        .collect();
    let skipped = skipped.len();
    let blocked: HashSet<&str> = checks
        .iter()
        .filter(|c| !c.is_actionable())
        .map(|c| c.dependency.name.as_str())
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

    // Apply updates if requested
    if args.update {
        let updater = FileUpdater::new();
        let result = updater.apply_updates(&checks, args.minor, args.force)?;
        let mut commands: Vec<&str> = workspace
            .manifests
            .iter()
            .filter(|c| result.modified_files.contains(&c.file.path))
            .filter_map(|c| match &c.lockfile {
                LockfileState::Found { kind, .. } => Some(kind.install_command()),
                _ => None,
            })
            .collect();
        commands.sort_unstable();
        commands.dedup();
        result.print_summary(&commands);

        if skipped > 0 && !args.force {
            println!(
                "{skipped} update(s) outside the selected severity were skipped. Run -uf to force upgrade all."
            );
        }
        if blocked > 0 {
            println!(
                "{blocked} update(s) cannot be written by -u even with --force; run without -u to see them and why."
            );
        }
    } else if to_render.iter().any(|c| !c.check_failed) {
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

    Ok(())
}
