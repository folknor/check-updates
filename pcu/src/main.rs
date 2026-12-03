use anyhow::Result;
use check_updates_core::installed::UnknownReason;
use check_updates_core::manifest::{
    DeclarationId, WriteOutcome, WriteReport, WriteStatus, write_requirements_report,
};
use check_updates_core::output::print_unchecked_lines;
use check_updates_core::types::{PackageId, Source, UpdateMode};
use check_updates_core::unchecked::{ParsedDeclarations, Unchecked, UncheckedClass};
use check_updates_core::version::RequirementSyntax;
use check_updates_core::{
    Dependency, DependencyCheck, DependencyResolver, Installed, progress_bar,
};
use clap::Parser;
use colored::Colorize;
use pcu::cli::Args;
use pcu::detector::{DetectedFile, ManifestBaseline, PackageManager, ProjectDetector};
use pcu::global::{GlobalCheck, GlobalPackageDiscovery, UpgradeCommand, generate_upgrade_commands};
use pcu::output::{GlobalTableRenderer, TableRenderer, UvPythonTableRenderer};
use pcu::parsers::requirements::IncludeKind;
use pcu::parsers::{
    CondaParser, DependencyParser, LockfileParser, PyProjectParser, RequirementsParser,
};
use pcu::pypi::{FetchError, PyPiClient};
use pcu::python::get_python_info;
use pcu::uv_python::{UvPythonCheck, UvPythonDiscovery, generate_uv_python_upgrade_commands};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const SCHEMA_VERSION: u32 = 1;
const TOOL_NAME: &str = "pcu";

fn unchecked_dependency(dep: &Dependency) -> Unchecked {
    let (class, reason) = match dep.source {
        Source::Conda => (
            UncheckedClass::CondaChannel,
            "conda-channel dependency (pcu queries PyPI only)",
        ),
        Source::Direct => (
            UncheckedClass::UnsupportedSource,
            "direct dependency, not checked against PyPI",
        ),
        Source::AlternateRegistry => (
            UncheckedClass::AlternateRegistry,
            "alternate index or source, not checked against PyPI",
        ),
        _ => (
            UncheckedClass::AmbiguousRegistry,
            "package index could not be established, not checked against PyPI",
        ),
    };
    let raw = if dep.source == Source::Conda {
        unchecked_conda_label(dep)
    } else {
        dep.original_line.clone()
    };
    let mut entry = Unchecked::new(
        &dep.source_file,
        dep.section.as_deref().unwrap_or_default(),
        dep.manifest_key.as_deref().unwrap_or(&dep.name),
        raw,
        class,
        reason,
    );
    entry.package = Some(dep.name.clone());
    entry
}

fn unchecked_conda_label(dep: &Dependency) -> String {
    // The parser records the YAML list item when it can locate it. Decode
    // the scalar to keep the MatchSpec spelling without YAML quotes or comments.
    // Without a source line, the parsed spec cannot recover the original syntax.
    serde_yaml::from_str::<[String; 1]>(&dep.original_line)
        .ok()
        .map_or_else(|| dep.name.clone(), |[spec]| spec)
}

fn print_unchecked(unchecked: &[Unchecked]) {
    let lines: Vec<_> = unchecked
        .iter()
        .map(|entry| {
            let label = match &entry.package {
                Some(_) if entry.class == UncheckedClass::CondaChannel => entry.raw.clone(),
                Some(package) => package.clone(),
                None => format!("{} ({})", entry.key, entry.file.display()),
            };
            format!("{label}: {}", entry.reason)
        })
        .collect();
    print_unchecked_lines(&lines);
}

/// The JSON `errors` array: one object per failed PyPI lookup, carrying the
/// stable `kind` tag from `FetchErrorKind::as_str` so a consumer can tell
/// `not_found` from `rate_limited` without parsing `message`, followed by one
/// `{"message"}` object per discovery tool that was present but did not
/// answer. A present-but-broken tool must never read as a clean machine.
fn errors_to_json(
    failures: &[FetchError],
    unchecked: &[Unchecked],
    tool_errors: &[String],
) -> Vec<serde_json::Value> {
    failures
        .iter()
        .map(|failure| serde_json::json!(failure.json_error()))
        .chain(
            unchecked
                .iter()
                .map(|entry| serde_json::json!(entry.json_error())),
        )
        .chain(
            tool_errors
                .iter()
                .map(|e| serde_json::json!({"message": e})),
        )
        .collect()
}

/// Print registry failures under a header that matches what actually happened.
///
/// Only a 404 means "not on PyPI". A rate limit, a timeout or an outage says
/// nothing about whether the package exists, and printing those under a
/// "not found" header told the user their dependencies do not exist when the
/// network was down.
fn print_fetch_failures(failures: &[FetchError]) {
    let (missing, unchecked): (Vec<&FetchError>, Vec<&FetchError>) =
        failures.iter().partition(|f| f.kind.is_missing());

    if !missing.is_empty() {
        println!("{}", "Packages not found on PyPI:".dimmed());
        for failure in missing {
            println!("  {}", failure.detail.dimmed());
        }
        println!();
    }
    if !unchecked.is_empty() {
        println!("{}", "Packages that could not be checked:".dimmed());
        for failure in unchecked {
            println!("  {}", failure.detail.dimmed());
        }
        println!();
    }
}

/// Under `--update --force` the writer uses `force_spec`, which `resolve`
/// computes from `latest` - not from `target`, which is capped by the declared
/// constraint. The table printed `target` regardless, so `pcu -uf` reported
/// `requests 2.28.0 -> 2.30.0 (2.32.3 available)` and then wrote 2.32.3, and
/// derived the severity column from the smaller jump as well, so a major bump
/// could display as minor.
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
        RequirementSyntax::Python,
    );
    forced.target = check.latest.clone();
    forced.target_spec = check.force_spec.clone();
    forced.target_released_at = check.latest_released_at.clone();
    forced
}

fn emit_json_project(
    checks: &[DependencyCheck],
    failures: &[FetchError],
    unchecked: &[Unchecked],
    detection_errors: &[String],
    writes: &[WriteOutcome],
) -> Result<()> {
    let report = serde_json::json!({
        "schema_version": SCHEMA_VERSION,
        "tool": TOOL_NAME,
        "mode": "project",
        "checks": checks,
        "errors": errors_to_json(failures, unchecked, detection_errors),
        "writes": writes,
    });
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

fn emit_json_global(
    checks: &[GlobalCheck],
    python_versions: &[UvPythonCheck],
    failures: &[FetchError],
    tool_errors: &[String],
) -> Result<()> {
    let report = serde_json::json!({
        "schema_version": SCHEMA_VERSION,
        "tool": TOOL_NAME,
        "mode": "global",
        "checks": checks,
        "python_versions": python_versions,
        "errors": errors_to_json(failures, &[], tool_errors),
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
    // Warn if -u flag is used
    if args.update && !args.json {
        println!(
            "Note: --update flag is ignored in global mode. Commands will be shown instead.\n"
        );
    }

    // 1. Discover global packages, fetch Python info, and check uv Python
    //    versions concurrently.
    //
    //    All three of these shell out to `uv`/`pipx`/`python`. They used to sit
    //    inside `async { <blocking call> }` blocks, which runs them strictly
    //    serially on one runtime worker while claiming concurrency.
    //    They go on the blocking pool instead. `discover_and_check` is declared
    //    async but is blocking throughout, so it is driven with
    //    `Handle::block_on` from a blocking thread rather than occupying a
    //    runtime worker; tokio here has no `time`/`process` features, so there
    //    is no timeout to wrap any of it in.
    let discovery = GlobalPackageDiscovery::new(args.pre_release);
    let uv_python_discovery = UvPythonDiscovery::new();

    let python_info_task = tokio::task::spawn_blocking(|| get_python_info(true));
    let discovery_task = tokio::task::spawn_blocking(move || discovery.discover());
    let uv_python_task = tokio::task::spawn_blocking(move || {
        tokio::runtime::Handle::current().block_on(uv_python_discovery.discover_and_check())
    });

    let python_info = python_info_task.await.unwrap_or(None);
    let discovery_outcome = discovery_task
        .await
        .map_err(|e| anyhow::anyhow!("global package discovery panicked: {e}"))?;
    let uv_python_checks = match uv_python_task.await {
        Ok(result) => result,
        Err(e) => Err(anyhow::anyhow!("uv Python discovery panicked: {e}")),
    };

    let packages = discovery_outcome.packages;
    // Errors that are not PyPI fetch failures: a discovery tool that is
    // installed but broken, and a failing `uv python list`. Without these the
    // envelope asserts "no packages, no errors" when it simply does not know.
    let mut tool_errors = discovery_outcome.errors;
    if let Err(e) = &uv_python_checks {
        tool_errors.push(format!("uv python list: {e}"));
    }

    // Print Python version header (suppress in JSON mode)
    if !args.json
        && let Some(py_info) = python_info
    {
        println!("{}\n", python_header(&py_info));
    }

    if packages.is_empty() {
        if args.json {
            let uv_checks = uv_python_checks.unwrap_or_default();
            emit_json_global(&[], &uv_checks, &[], &tool_errors)?;
        } else {
            println!("No globally installed packages found.");
            println!("Checked: uv tools, pipx, pip --user");
            print_tool_errors(&tool_errors);
        }
        return Ok(());
    }

    // These discovery sources identify the package manager. A uv, pipx, or
    // pip manager record alone cannot establish the package's original index.
    // Keep the existing PyPI name lookup for these records, except direct
    // references, which PyPI does not own.
    let package_names: Vec<String> = packages
        .iter()
        .filter(|package| package.should_query_pypi())
        .map(|p| p.name.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();

    let pypi_client = PyPiClient::new(args.pre_release);

    let progress_bar = progress_bar(package_names.len() as u64);

    let pb_clone = Arc::new(Mutex::new(progress_bar.clone()));
    let package_names: Vec<_> = package_names
        .into_iter()
        .map(|name| PackageId {
            source: Source::PyPi,
            name,
        })
        .collect();
    let result = pypi_client
        .get_packages(&package_names, move |current, _total| {
            let pb = pb_clone.lock().expect("lock poisoned");
            pb.set_position(current as u64);
        })
        .await?;

    progress_bar.finish_and_clear();

    let package_infos = result.packages;
    let fetch_failures = result.failures;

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

    // 4. Display results (renderer shows "All packages up to date." per section if needed)
    if args.json {
        let uv_checks: Vec<UvPythonCheck> = match &uv_python_checks {
            Ok(v) => v.clone(),
            Err(_) => Vec::new(),
        };
        emit_json_global(&checks, &uv_checks, &fetch_failures, &tool_errors)?;
        return Ok(());
    }

    let renderer = GlobalTableRenderer::new(true);
    renderer.render(&checks);

    // 4b. Display uv Python version checks
    if let Ok(uv_checks) = &uv_python_checks
        && !uv_checks.is_empty()
    {
        println!();
        let uv_renderer = UvPythonTableRenderer::new(true);
        uv_renderer.render(uv_checks);
    }

    // 5. Print upgrade commands
    let mut commands = generate_upgrade_commands(&checks);

    // Add uv Python upgrade commands
    if let Ok(uv_checks) = &uv_python_checks {
        commands.extend(generate_uv_python_upgrade_commands(uv_checks));
    }

    if !commands.is_empty() {
        println!();
        println!("To upgrade, run:\n");
        for cmd in &commands {
            match cmd {
                UpgradeCommand::Command(c) => println!("  $ {c}"),
                UpgradeCommand::Comment(c) => println!("  # {}", c.dimmed()),
            }
        }
    }

    // 6. Print fetch failures at the end
    if !fetch_failures.is_empty() {
        println!();
        print_fetch_failures(&fetch_failures);
    }

    print_tool_errors(&tool_errors);

    Ok(())
}

/// The one-line Python header printed above both tables.
///
/// `PythonInfo::latest` is the newest patch *within the current series*, and
/// the header has to say so: the old text printed "(latest)" for a 3.11.14 on
/// a machine where 3.14 exists, and printed nothing at all when the lookup
/// had failed, which made "uv is broken" and "this is the newest Python"
/// look identical. Every state the struct distinguishes gets its
/// own wording here.
fn python_header(info: &pcu::python::PythonInfo) -> String {
    use pcu::python::PythonSource;

    let mut line = format!("Python {}", info.current);
    if let PythonSource::Venv(path) = &info.source {
        line.push_str(&format!(" in {}", path.display().to_string().dimmed()));
    }

    let series = format!("{}.{}", info.current.major, info.current.minor);
    match (&info.latest, &info.latest_unknown_reason) {
        (Some(latest), _) if info.has_update() => {
            line.push_str(&format!(" ({} available)", latest.to_string().yellow()));
        }
        (Some(_), _) => line.push_str(&format!(" (latest in {series} series)")),
        (None, Some(reason)) => {
            line.push_str(&format!(
                " ({})",
                format!("latest unknown: {reason}").dimmed()
            ));
        }
        (None, None) => {}
    }

    if info.newer_series_available()
        && let Some(overall) = &info.latest_overall
    {
        line.push_str(&format!(
            "; Python {} is available via {}",
            overall.to_string().yellow(),
            "uv python install".cyan()
        ));
    }

    line
}

/// Report discovery tools that are installed but did not answer
///
/// A missing `uv` or `pipx` is silent - that is a clean machine. A present one
/// that failed is not, and must not read as "nothing installed".
fn print_tool_errors(errors: &[String]) {
    if errors.is_empty() {
        return;
    }
    println!();
    println!("{}", "Some sources could not be checked:".dimmed());
    for error in errors {
        println!("  {}", error.dimmed());
    }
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

    // 1. Detect project type and find dependency files
    let detector = ProjectDetector::new(project_path.clone());
    // An unreadable pyproject.toml is reported, and the other manifests are
    // still checked.
    let (detected_files, detection_error) = detector.detect_with_diagnostics();
    let detection_errors: Vec<String> = detection_error
        .iter()
        .map(|error| format!("{error:#}"))
        .collect();
    if !args.json {
        for error in &detection_errors {
            eprintln!("error: {error}");
        }
    }

    if detected_files.is_empty() {
        if args.json {
            emit_json_project(&[], &[], &[], &detection_errors, &[])?;
        } else {
            println!("No dependency files found in {project_path:?}");
        }
        return Ok(());
    }

    let (mut all_dependencies, mut unchecked) = parse_project_dependencies(&detected_files)?;
    // A discovered include can also be parsed standalone. Its standalone
    // default cannot establish PyPI if another traversal found index options.
    let non_public: HashMap<_, _> = all_dependencies
        .iter()
        .filter(|(dep, _)| dep.source != Source::PyPi)
        .filter_map(|(dep, _)| Some((dep.declaration_id()?.clone(), dep.source.clone())))
        .collect();
    let mut seen = HashSet::new();
    all_dependencies.retain_mut(|(dep, _)| {
        let Some(id) = dep.declaration_id().cloned() else {
            return true;
        };
        if let Some(source) = non_public.get(&id) {
            dep.source = source.clone();
        }
        seen.insert(id)
    });

    let lockfile_parser = LockfileParser::new();
    let mut installed_versions = HashMap::new();
    for (dep, manifest) in &all_dependencies {
        if dep.source == Source::PyPi
            && let ManifestBaseline::Locked(path) = &manifest.baseline
        {
            installed_versions.entry(path.as_path()).or_insert_with(|| {
                if path.parent() != Some(project_path.as_path()) {
                    eprintln!("note: using {} for installed versions", path.display());
                }
                lockfile_parser
                    .read(path)
                    .map_err(|error| UnknownReason::UnreadableLock(format!("{error:#}")))
            });
        }
    }

    for (dep, manifest) in &mut all_dependencies {
        if dep.source == Source::PyPi
            && let ManifestBaseline::Locked(path) = &manifest.baseline
            && let Some(Ok(versions)) = installed_versions.get(path.as_path())
            && let Some(source) = versions.source_exception(&dep.name)
        {
            dep.source = source.clone();
        }
    }

    // Only declarations with public registry provenance reach the client.
    all_dependencies.retain(|(dep, _)| {
        if dep.source == Source::PyPi {
            true
        } else {
            unchecked.push(unchecked_dependency(dep));
            false
        }
    });

    if all_dependencies.is_empty() {
        if args.json {
            emit_json_project(&[], &[], &unchecked, &detection_errors, &[])?;
        } else {
            print_unchecked(&unchecked);
            if unchecked.is_empty() {
                println!("No dependencies found in any files");
            } else {
                println!("No PyPI dependencies found in any files");
            }
        }
        return Ok(());
    }

    // 3. Query PyPI for latest versions (and Python version in parallel)
    let package_names: Vec<_> = all_dependencies
        .iter()
        .map(|(dep, _)| PackageId {
            source: dep.source.clone(),
            name: dep.name.clone(),
        })
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();

    let pypi_client = PyPiClient::new(args.pre_release);

    let progress_bar = progress_bar(package_names.len() as u64);

    let progress_bar_clone = Arc::new(Mutex::new(progress_bar.clone()));

    // Fetch package info and Python version
    let python_info = get_python_info(true);
    let pypi_result = pypi_client
        .get_packages(&package_names, move |current, _total| {
            let pb = progress_bar_clone.lock().expect("lock poisoned");
            pb.set_position(current as u64);
        })
        .await;

    let pypi_result = pypi_result?;
    let package_infos = pypi_result.packages;
    let fetch_failures = pypi_result.failures;
    progress_bar.finish_and_clear();

    // Print Python version header (suppress in JSON mode)
    if !args.json
        && let Some(py_info) = python_info
    {
        println!("{}\n", python_header(&py_info));
    }

    // Print fetch failures if any (suppressed in JSON mode; included in payload)
    if !args.json {
        print_fetch_failures(&fetch_failures);
        print_unchecked(&unchecked);
    }

    // 4. Resolve updates
    let resolver = DependencyResolver::new();
    let mut checks: Vec<DependencyCheck> = Vec::new();

    let mut warned = HashSet::new();
    for (dependency, manifest) in &all_dependencies {
        // A package PyPI never answered for keeps a check of its own rather
        // than being dropped: the run was asked about it, and silence about it
        // reads as "up to date" in both the table and the JSON. This is a
        // failed lookup, not the conda case - a conda-channel dependency is
        // never sent to PyPI at all and stays in `errors`.
        let installed = match &manifest.baseline {
            ManifestBaseline::Locked(path) => match &installed_versions[path.as_path()] {
                Ok(versions) => Installed::from(versions.lookup_dependency(dependency)),
                Err(reason) => Installed::Unknown(reason.clone()),
            },
            ManifestBaseline::Unlocked(redirection) => Installed::without_lock(redirection.clone()),
            ManifestBaseline::Unknown(reason) => Installed::Unknown(reason.clone()),
        };
        if !args.json
            && let Some(reason) = installed.unknown_reason()
            && warned.insert((dependency.package_id(), reason.to_string()))
        {
            eprintln!(
                "warning: installed version unknown for {}: {reason}",
                dependency.name
            );
        }
        let check = match package_infos.get(&dependency.name) {
            Some(package_info) => resolver.resolve(
                dependency,
                package_info,
                &installed,
                RequirementSyntax::Python,
            ),
            None => DependencyCheck::unchecked(dependency, installed),
        };
        checks.push(check);
    }

    // 5. Deduplicate for display (same package with same target).
    //
    // Under `-uf` the rows are retargeted onto `latest` first, because that is
    // what the update will write. The retargeting is a display copy; every
    // write below still goes through `checks`.
    let forced_display: Option<Vec<DependencyCheck>> = (args.update
        && update_mode == UpdateMode::Latest)
        .then(|| checks.iter().map(retarget_forced).collect());
    let display_checks: &[DependencyCheck] = forced_display.as_deref().unwrap_or(&checks);

    // 6. If --update, write before rendering so only declarations whose bytes
    // changed are listed. A failure is reported with every outcome, then returned.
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

    let mut seen: HashSet<String> = HashSet::new();
    let deduplicated: Vec<&DependencyCheck> = display_checks
        .iter()
        .filter(|c| {
            // A package that could not be checked is listed outside update
            // mode, where the table is a report of what the run found. Under
            // `-u` the header says "Dependencies updated:", which such a row
            // would contradict; it surfaces in the fetch-failure list instead.
            if c.check_failed {
                return !args.update && seen.insert(format!("unchecked:{}", c.dependency.name));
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
            let key = format!(
                "{}:{:?}:{}",
                c.dependency.name,
                c.installed_withdrawal,
                c.target
                    .as_ref()
                    .map(std::string::ToString::to_string)
                    .unwrap_or_default()
            );
            seen.insert(key)
        })
        .collect();

    // 7. Display results table
    if args.json {
        emit_json_project(
            display_checks,
            &fetch_failures,
            &unchecked,
            &detection_errors,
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
        .map(|c| c.dependency.package_id())
        .collect();
    let skipped = skipped.len();
    let blocked: HashSet<_> = display_checks
        .iter()
        .filter(|c| !c.is_actionable())
        .map(|c| c.dependency.package_id())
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

    // Report the files written, including those written before a failure,
    // and derive sync advice from them.
    if let Some(report) = write_report {
        let modified = report.modified_files();
        println!();
        if !modified.is_empty() {
            println!("Updated {} file(s):", modified.len());
            for file in modified.keys() {
                println!("  - {}", file.display());
            }
        }

        let managers = all_dependencies
            .iter()
            .map(|(dep, manifest)| (dep.source_file.as_path(), &manifest.package_manager))
            .collect();
        print_update_summary(&modified, &checks, &managers);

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

fn parse_project_dependencies(
    files: &[DetectedFile],
) -> Result<ParsedDeclarations<(Dependency, &DetectedFile)>> {
    let requirements = RequirementsParser::new();
    let pyproject = PyProjectParser::new();
    let conda = CondaParser::new();

    let parsed_requirements = files
        .iter()
        .map(|file| {
            requirements
                .can_parse(&file.path)
                .then(|| requirements.parse_with_includes(&file.path))
                .transpose()
        })
        .collect::<Result<Vec<_>>>()?;
    let includes: HashSet<_> = parsed_requirements
        .iter()
        .flatten()
        .flat_map(|parsed| parsed.includes.iter().cloned())
        .collect();

    let mut dependencies = Vec::new();
    let mut unchecked = Vec::new();
    for (file, parsed) in files.iter().zip(parsed_requirements) {
        let (declarations, skipped) = if let Some(parsed) = parsed {
            let path = file
                .path
                .canonicalize()
                .unwrap_or_else(|_| file.path.clone());
            if includes.contains(&(path.clone(), IncludeKind::Constraint))
                && !includes.contains(&(path, IncludeKind::Requirement))
            {
                continue;
            }
            (parsed.dependencies, parsed.unchecked)
        } else if pyproject.can_parse(&file.path) {
            pyproject.parse_all(&file.path)?
        } else if conda.can_parse(&file.path) {
            conda.parse_all(&file.path)?
        } else {
            continue;
        };
        dependencies.extend(declarations.into_iter().map(|dep| (dep, file)));
        unchecked.extend(skipped);
    }
    // A requirements file can be discovered directly and through several includes.
    let mut seen = HashSet::new();
    unchecked.retain(|entry| {
        let file = entry
            .file
            .canonicalize()
            .unwrap_or_else(|_| entry.file.clone());
        seen.insert((
            file,
            entry.section.clone(),
            entry.key.clone(),
            entry.class,
            entry.raw.clone(),
        ))
    });
    Ok((dependencies, unchecked))
}

fn print_update_summary(
    modified: &BTreeMap<PathBuf, BTreeSet<DeclarationId>>,
    checks: &[DependencyCheck],
    managers: &HashMap<&Path, &PackageManager>,
) {
    let mut package_managers = HashSet::new();
    let mut package_files = HashMap::<_, HashSet<_>>::new();
    let dependencies: HashMap<_, _> = checks
        .iter()
        .filter_map(|check| {
            check
                .dependency
                .declaration_id()
                .map(|id| (id, &check.dependency))
        })
        .collect();
    for (path, ids) in modified {
        for dep in ids.iter().filter_map(|id| dependencies.get(id)) {
            package_files
                .entry(dep.name.as_str())
                .or_default()
                .insert(path);
            package_managers.extend(managers.get(dep.source_file.as_path()).copied());
        }
    }
    let mut multi_file_packages: Vec<_> = package_files
        .into_iter()
        .filter_map(|(name, files)| (files.len() > 1).then_some(name))
        .collect();
    multi_file_packages.sort_unstable();

    if multi_file_packages.is_empty() && package_managers.is_empty() {
        return;
    }

    println!();

    if !multi_file_packages.is_empty() {
        println!(
            "Note: The following packages were updated in multiple files: {}",
            multi_file_packages.join(", ")
        );
    }

    for pm in &package_managers {
        let cmd = match pm {
            PackageManager::Pip => "pip install -r requirements.txt",
            PackageManager::Uv => "uv lock",
            PackageManager::Poetry => "poetry lock",
            PackageManager::Pdm => "pdm lock",
            PackageManager::Conda => "conda env update",
        };
        println!("Run {cmd} to sync dependencies");
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use check_updates_core::VersionSpec;
    use pcu::detector::check_unlocked_redirection;
    use std::path::PathBuf;

    fn dep(name: &str, file: &str, section: Option<&str>) -> Dependency {
        Dependency {
            name: name.to_string(),
            version_spec: VersionSpec::Any,
            source_file: PathBuf::from(file),
            line_number: None,
            location: None,
            original_line: String::new(),
            manifest_key: None,
            section: section.map(str::to_string),
            source: check_updates_core::types::Source::PyPi,
        }
    }

    #[test]
    fn requirements_roots_respect_explicit_include_roles() {
        let dir = tempfile::tempdir_in(".").unwrap();
        for (name, content) in [
            (
                "requirements.txt",
                "-c ./requirements-constraints.txt\n-c requirements-both.txt\nbase==1.0\n",
            ),
            ("requirements-dev.txt", "-r ./requirements-both.txt\n"),
            ("requirements-constraints.txt", "constraint==1.0\n"),
            ("requirements-both.txt", "both==1.0\n"),
        ] {
            std::fs::write(dir.path().join(name), content).unwrap();
        }
        let files = ProjectDetector::new(dir.path().to_path_buf())
            .detect()
            .unwrap();
        assert_eq!(files.len(), 4);
        let names: BTreeSet<_> = parse_project_dependencies(&files)
            .unwrap()
            .0
            .into_iter()
            .map(|(dep, _)| dep.name)
            .collect();
        assert_eq!(
            names,
            BTreeSet::from(["base".to_string(), "both".to_string()])
        );
    }

    #[test]
    fn mixed_manifests_use_their_own_locks_and_managers() {
        let dir = tempfile::tempdir_in(".").unwrap();
        for (name, content) in [
            (
                "pyproject.toml",
                "[tool.poetry.dependencies]\nrequests = \"^2.0\"\n",
            ),
            ("requirements.txt", "requests==2.0.0\n"),
            ("requirements.lock", "requests==2.15.0\n"),
            (
                "poetry.lock",
                "[[package]]\nname = \"requests\"\nversion = \"2.20.0\"\n",
            ),
            (
                "uv.lock",
                "[[package]]\nname = \"requests\"\nversion = \"2.30.0\"\n",
            ),
        ] {
            std::fs::write(dir.path().join(name), content).unwrap();
        }
        let files = ProjectDetector::new(dir.path().to_path_buf())
            .detect()
            .unwrap();
        let (declarations, _) = parse_project_dependencies(&files).unwrap();
        assert_eq!(declarations.len(), 2);

        let parser = LockfileParser::new();
        for ((dep, file), (manager, version)) in declarations.into_iter().zip([
            (PackageManager::Poetry, "2.20.0"),
            (PackageManager::Pip, "2.15.0"),
        ]) {
            assert_eq!(file.package_manager, manager);
            let ManifestBaseline::Locked(path) = &file.baseline else {
                panic!("expected a lock for {}", file.path.display());
            };
            let locked = parser.read(path).unwrap();
            assert_eq!(locked.lookup(&dep.name).unwrap().to_string(), version);
        }
    }

    #[test]
    fn unlocked_uv_sources_block_the_declared_floor() {
        let dir = tempfile::tempdir().unwrap();
        assert!(matches!(
            Installed::without_lock(check_unlocked_redirection(dir.path())),
            Installed::Declared(_)
        ));
        std::fs::write(
            dir.path().join("pyproject.toml"),
            "[tool.uv.sources]\nrequests = { path = 'vendor/requests' }\n",
        )
        .unwrap();
        assert!(matches!(
            Installed::without_lock(check_unlocked_redirection(dir.path())),
            Installed::Unknown(UnknownReason::Redirected(_))
        ));
    }

    #[test]
    fn missing_lock_pin_is_unknown_in_json() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("uv.lock"), "version = 1\n").unwrap();
        let versions = LockfileParser::new()
            .find_and_parse(dir.path())
            .unwrap()
            .expect("the empty lock file is present");
        let dependency = dep("requests", "requirements.txt", None);
        let check = DependencyCheck::unchecked(
            &dependency,
            Installed::from(versions.lookup(&dependency.name)),
        );
        let json = serde_json::to_value(&check).unwrap();

        assert_eq!(json["installed_status"], "unknown");
        assert_eq!(json["installed_unknown_kind"], "edge_missing");
        assert_eq!(
            json["installed_unknown_reason"],
            "no readable pin in the selected lock file; regenerate the lock file"
        );
        // An unanswered check is not a blocked update: nothing was withheld.
        assert_eq!(json["updatable"], true);
        assert_eq!(json["check_failed"], true);
    }

    #[test]
    fn conda_parser_distinguishes_conda_and_pip_sources() {
        let dir = tempfile::tempdir_in(".").unwrap();
        let path = dir.path().join("environment.yml");
        std::fs::write(
            &path,
            "dependencies:\n  - numpy=1.24\n  - pip:\n    - requests==2.28.0\n",
        )
        .unwrap();
        let deps = CondaParser::new().parse(&path).unwrap();
        assert_eq!(deps.len(), 2);
        assert_eq!(deps[0].source, Source::Conda);
        assert_eq!(deps[1].source, Source::PyPi);
    }

    /// `-uf` used to print the constraint-capped target and then write
    /// `force_spec`, which is computed from `latest`.
    #[test]
    fn forced_rows_display_the_version_force_will_write() {
        use check_updates_core::{UpdateSeverity, Version};

        let dir = tempfile::tempdir_in(".").unwrap();
        let path = dir.path().join("requirements.txt");
        std::fs::write(&path, "requests==2.28.0\n").unwrap();
        let dependency = RequirementsParser::new()
            .parse(&path)
            .unwrap()
            .pop()
            .unwrap();
        let check = DependencyCheck {
            dependency,
            installed: Installed::Locked(Version::new(2, 28, 0)),
            in_range: Some(Version::new(2, 30, 0)),
            latest: Some(Version::new(3, 0, 0)),
            target: Some(Version::new(2, 30, 0)),
            target_spec: VersionSpec::Pinned(Version::new(2, 30, 0)).rewrite(
                &Version::new(2, 30, 0),
                UpdateMode::Patch,
                RequirementSyntax::Python,
            ),
            severity: Some(UpdateSeverity::Minor),
            force_spec: VersionSpec::Pinned(Version::new(3, 0, 0)).rewrite(
                &Version::new(3, 0, 0),
                UpdateMode::Latest,
                RequirementSyntax::Python,
            ),
            installed_withdrawal: None,
            installed_released_at: None,
            target_released_at: None,
            latest_released_at: Some("2025-01-01".to_string()),
            check_failed: false,
        };

        let forced = retarget_forced(&check);
        assert_eq!(forced.target, Some(Version::new(3, 0, 0)));
        assert_eq!(forced.severity, Some(UpdateSeverity::Major));
        assert!(!forced.has_newer_available());
        assert!(forced.will_update(UpdateMode::Latest));
    }

    #[test]
    fn unchecked_conda_labels_preserve_located_match_specs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("environment.yml");
        std::fs::write(
            &path,
            "dependencies:\n  - numpy=1.24\n  - 'conda-forge::scipy=1.11=py311_0' # build\n",
        )
        .unwrap();
        let dependencies = CondaParser::new().parse(&path).unwrap();
        let labels: Vec<_> = dependencies.iter().map(unchecked_conda_label).collect();
        assert_eq!(labels, ["numpy=1.24", "conda-forge::scipy=1.11=py311_0"]);
    }

    #[test]
    fn unchecked_conda_label_uses_package_name_without_a_source_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("environment.yml");
        std::fs::write(&path, "dependencies: [numpy=1.24]\n").unwrap();
        let dependencies = CondaParser::new().parse(&path).unwrap();
        assert_eq!(unchecked_conda_label(&dependencies[0]), "numpy");
    }

    #[test]
    fn unchecked_unsupported_dependencies_appear_in_the_json_errors_array() {
        let mut conda = dep("pytorch", "/p/environment.yml", Some("dependencies"));
        conda.source = Source::Conda;
        let errors = errors_to_json(&[], &[unchecked_dependency(&conda)], &[]);
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0]["package"], "pytorch");
        assert_eq!(errors[0]["kind"], "registry_unsupported");
        assert_eq!(errors[0]["reason"], "conda-channel");
        assert_eq!(errors[0]["section"], "dependencies");
        assert_eq!(errors[0]["key"], "pytorch");
        assert_eq!(errors[0]["raw"], "pytorch");
    }
}
