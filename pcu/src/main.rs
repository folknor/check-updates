use anyhow::Result;
use check_updates_core::concurrent::TaskPanic;
use check_updates_core::global::CommandLine;
use check_updates_core::installed::UnknownReason;
use check_updates_core::manifest::{
    DeclarationId, WriteOutcome, WriteReport, write_requirements_report,
};
use check_updates_core::output::{print_tally, print_unchecked_lines};
use check_updates_core::plan::{Tally, hint_policies, planned_edits, written_declarations};
use check_updates_core::types::{PackageId, Source, UpdateMode};
use check_updates_core::unchecked::{Unchecked, UncheckedClass};
use check_updates_core::version::RequirementSyntax;
use check_updates_core::{
    Dependency, DependencyCheck, DependencyResolver, Installed, Row, View, progress_bar,
};
use clap::Parser;
use colored::Colorize;
use pcu::cli::Args;
use pcu::detector::{DetectedFile, ManifestBaseline, PackageManager, ProjectDetector};
use pcu::global::{GlobalCheck, GlobalPackageDiscovery, UpgradeCommand, generate_upgrade_commands};
use pcu::output::{GlobalTableRenderer, TableRenderer, UvPythonTableRenderer, python_header};
use pcu::parsers::requirements::IncludeKind;
use pcu::parsers::{
    CondaParser, DependencyParser, LockfileParser, PyProjectParser, RequirementsParser,
};
use pcu::pypi::{FetchError, PyPiClient};
use pcu::python::installed::{
    InstalledPythons, UvPythonCheck, check_installed_pythons, generate_uv_python_upgrade_commands,
};
use pcu::python::interpreter::PythonContext;
use pcu::python::{PythonReport, python_report};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::thread;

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

fn emit_json_project(
    checks: &[Row<'_>],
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

// Serialize the shared GlobalCheck rows directly. A failed lookup has
// no target or severity, even when the installed version is known.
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

fn main() -> Result<()> {
    let args = Args::parse();
    let update_mode = UpdateMode::from_flags(args.minor, args.force);

    if args.global {
        run_global_mode(&args, update_mode)
    } else {
        run_project_mode(&args, update_mode)
    }
}

fn run_global_mode(args: &Args, update_mode: UpdateMode) -> Result<()> {
    // Warn if -u flag is used
    if args.update {
        eprintln!("warning: --update is ignored in global mode");
    }

    // 1. Discover global packages, describe the machine's Python, and check
    //    uv's Pythons concurrently.
    //
    //    All three shell out to `uv`/`pipx`/`python` and block, so each gets a
    //    thread, without a timeout. The header is not part of the JSON
    //    envelope, so `--json` does not look for it.
    let discovery = GlobalPackageDiscovery::new(args.pre_release);
    let include_prerelease = args.pre_release;

    let python_task = (!args.json)
        .then(|| thread::spawn(move || python_report(PythonContext::Global, include_prerelease)));
    let discovery_task = thread::spawn(move || discovery.discover());
    let uv_python_task = thread::spawn(move || check_installed_pythons(include_prerelease));

    let python = join_python_report(python_task);
    let discovery_outcome = discovery_task
        .join()
        .map_err(|e| anyhow::anyhow!("global package discovery {}", TaskPanic::from(e)))?;

    let packages = discovery_outcome.packages;
    // Errors that are not PyPI fetch failures: a discovery tool that is
    // installed but broken, a series uv could not be checked for, and a
    // failing uv query. Without these the envelope asserts "no packages, no
    // errors" when it simply does not know.
    let mut tool_errors = discovery_outcome.errors;
    let uv_checks = match uv_python_task.join() {
        Ok(Ok(InstalledPythons {
            checks,
            diagnostics,
        })) => {
            tool_errors.extend(diagnostics);
            checks
        }
        Ok(Err(e)) => {
            tool_errors.push(format!("uv Python installations unchecked: {e}"));
            Vec::new()
        }
        Err(e) => {
            tool_errors.push(format!(
                "uv Python installations unchecked: check {}",
                TaskPanic::from(e)
            ));
            Vec::new()
        }
    };

    print_python_header(python);

    // No packages is not the end of the report: uv's Pythons are checked
    // either way, and the human path and the JSON path show the same rows.
    let (checks, fetch_failures) = if packages.is_empty() {
        (Vec::new(), Vec::new())
    } else {
        check_global_packages(args, update_mode, packages)?
    };

    // 4. Display results (renderer shows "All packages up to date." per section if needed)
    if args.json {
        emit_json_global(&checks, &uv_checks, &fetch_failures, &tool_errors)?;
        return Ok(());
    }

    if checks.is_empty() {
        println!("No globally installed packages found.");
        println!("Checked: uv tools, pipx, pip --user");
    } else {
        let renderer = GlobalTableRenderer::new(true);
        renderer.render(&checks);
    }

    // 4b. Display uv Python version checks
    if !uv_checks.is_empty() {
        println!();
        let uv_renderer = UvPythonTableRenderer::new(true);
        uv_renderer.render(&uv_checks);
    }

    // 5. Print upgrade commands
    let mut commands = generate_upgrade_commands(&checks);
    commands.extend(generate_uv_python_upgrade_commands(&uv_checks));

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

/// Look up globally installed packages on PyPI and give each a verdict.
fn check_global_packages(
    args: &Args,
    update_mode: UpdateMode,
    packages: Vec<pcu::global::GlobalPackage>,
) -> Result<(Vec<GlobalCheck>, Vec<FetchError>)> {
    // These discovery sources identify the package manager. A uv, pipx, or
    // pip manager record alone cannot establish the package's original index.
    // Keep the existing PyPI name lookup for these records, except direct
    // references, which PyPI does not own.
    let package_names: Vec<String> = packages
        .iter()
        .filter(|package| package.should_query_pypi())
        .map(|p| p.name.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    let pypi_client = PyPiClient::new(args.pre_release);

    let progress_bar = progress_bar(package_names.len() as u64);

    let package_names: Vec<_> = package_names
        .into_iter()
        .map(|name| PackageId {
            source: Source::PyPi,
            name,
        })
        .collect();
    let result = pypi_client.get_packages(&package_names, || progress_bar.inc(1))?;

    progress_bar.finish_and_clear();

    let package_infos = result.packages;
    let checks = packages
        .into_iter()
        .map(|package| {
            let verdict = package.registry_verdict(
                package_infos.get(&package.name),
                update_mode == UpdateMode::Minor,
            );
            GlobalCheck { package, verdict }
        })
        .collect();
    Ok((checks, result.failures))
}

/// Wait for a header lookup started earlier, if one was.
///
/// A lookup that panicked still says so: a missing header with no reason would
/// read like a machine without Python.
fn join_python_report(task: Option<thread::JoinHandle<PythonReport>>) -> Option<PythonReport> {
    match task?.join() {
        Ok(report) => Some(report),
        Err(e) => Some(PythonReport {
            info: None,
            diagnostics: vec![format!("Python lookup {}", TaskPanic::from(e))],
        }),
    }
}

/// Print the Python header and why any interpreter was passed over.
fn print_python_header(report: Option<PythonReport>) {
    let Some(report) = report else {
        return;
    };
    if let Some(info) = &report.info {
        println!("{}", python_header(info));
    }
    for diagnostic in &report.diagnostics {
        println!("  {}", diagnostic.dimmed());
    }
    if report.info.is_some() || !report.diagnostics.is_empty() {
        println!();
    }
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

fn run_project_mode(args: &Args, update_mode: UpdateMode) -> Result<()> {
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

    let ParsedProject {
        dependencies: mut all_dependencies,
        mut unchecked,
        pip_roots,
    } = parse_project_dependencies(&detected_files)?;
    // A shared include is written once, but each requirements root that
    // consumes it needs its own install command. Keep those before dedup.
    let mut roots = HashMap::<DeclarationId, Vec<&DetectedFile>>::new();
    if args.update && !args.json {
        for (dep, manifest) in &all_dependencies {
            if let Some(id) = dep.declaration_id() {
                roots.entry(id.clone()).or_default().push(manifest);
            }
        }
    }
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
    // A malformed lock affects only declarations using that lock. Keep
    // its error as evidence so other manifests still get their own checks.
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

    // Resolve each public declaration once, before deciding whether its
    // package can be sent to PyPI. A uv edge determines both source and pin.
    let mut public = Vec::new();
    for (mut dep, manifest) in all_dependencies {
        if dep.source != Source::PyPi {
            unchecked.push(unchecked_dependency(&dep));
            continue;
        }
        let installed = match &manifest.baseline {
            ManifestBaseline::Locked(path) => match &installed_versions[path.as_path()] {
                Ok(versions) => {
                    let (source, pin) = versions.resolve_dependency(&dep);
                    if let Some(source) = source {
                        dep.source = source;
                        unchecked.push(unchecked_dependency(&dep));
                        continue;
                    }
                    // Keep private-source evidence even when ownership is
                    // ambiguous. A shared lock cannot prove a public pin for
                    // any one of several independent inputs.
                    if manifest.package_manager == PackageManager::Pip && pip_roots != 1 {
                        Installed::Unknown(UnknownReason::UnclearOwnership(format!(
                            "cannot establish which requirements root produced {}",
                            path.display()
                        )))
                    } else {
                        Installed::from(pin)
                    }
                }
                Err(reason) => Installed::Unknown(reason.clone()),
            },
            ManifestBaseline::Unlocked(redirection) => Installed::without_lock(redirection.clone()),
            ManifestBaseline::Unknown(reason) => Installed::Unknown(reason.clone()),
        };
        public.push((dep, installed));
    }

    if public.is_empty() {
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

    // 3. Query PyPI for latest versions (and describe the Python in parallel)
    let mut package_names: Vec<_> = public
        .iter()
        .map(|(dep, _)| PackageId {
            source: dep.source.clone(),
            name: dep.name.clone(),
        })
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();

    package_names.sort_by(|a, b| a.name.cmp(&b.name));
    let pypi_client = PyPiClient::new(args.pre_release);

    let progress_bar = progress_bar(package_names.len() as u64);

    // The Python header runs `python` and `uv` subprocesses. It starts on its
    // own thread before the PyPI requests and is joined after them, so
    // neither waits for the other. It is not part of the JSON envelope, so
    // `--json` does not start it.
    let python_task = (!args.json).then(|| {
        let project = project_path.clone();
        let include_prerelease = args.pre_release;
        thread::spawn(move || python_report(PythonContext::Project(&project), include_prerelease))
    });
    let pypi_result = pypi_client.get_packages(&package_names, || progress_bar.inc(1))?;
    let package_infos = pypi_result.packages;
    let fetch_failures = pypi_result.failures;
    progress_bar.finish_and_clear();

    print_python_header(join_python_report(python_task));

    // Print fetch failures if any (suppressed in JSON mode; included in payload)
    if !args.json {
        print_fetch_failures(&fetch_failures);
        print_unchecked(&unchecked);
    }

    // 4. Resolve updates
    let resolver = DependencyResolver::new();
    let mut checks: Vec<DependencyCheck> = Vec::new();

    let mut warned = HashSet::new();
    for (dependency, installed) in &public {
        // A package PyPI never answered for keeps a check of its own rather
        // than being dropped: the run was asked about it, and silence about it
        // reads as "up to date" in both the table and the JSON. This is a
        // failed lookup, not the conda case - a conda-channel dependency is
        // never sent to PyPI at all and stays in `errors`.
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
                installed,
                RequirementSyntax::Python,
            ),
            None => DependencyCheck::lookup_failed(dependency, installed.clone()),
        };
        checks.push(check);
    }

    // 5. Plan every declaration once for this run. Under `-uf` a row shows
    // the forced version, because that is what the update writes.
    let view = View::from_flags(args.update, update_mode);
    let rows: Vec<Row> = checks.iter().map(|check| check.row(view)).collect();

    // 6. If --update, write before rendering so only declarations whose bytes
    // changed are listed. A failure is reported with every outcome, then returned.
    let write_report = args
        .update
        .then(|| write_requirements_report(planned_edits(&rows)));
    let written = written_declarations(write_report.as_ref());
    let table: Vec<&Row> = rows.iter().filter(|row| row.in_table(&written)).collect();

    // 7. Display results table
    if args.json {
        emit_json_project(
            &rows,
            &fetch_failures,
            &unchecked,
            &detection_errors,
            write_report
                .as_ref()
                .map_or(&[][..], |report| report.outcomes.as_slice()),
        )?;
        return write_report.map_or(Ok(()), WriteReport::into_result);
    }

    let tally = Tally::count(&rows, |check| check.dependency().package_id());

    let renderer = TableRenderer::new(true);
    renderer.render_project(
        &table,
        args.update,
        !unchecked.is_empty() || !detection_errors.is_empty() || !fetch_failures.is_empty(),
    );
    if args.update {
        renderer.render_withdrawals_without_updates(&rows, &written);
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

        print_update_summary(&modified, &checks, &roots);

        print_tally(tally, update_mode);
        report.into_result()?;
    } else {
        renderer.print_update_hint(&hint_policies(&table));
    }

    Ok(())
}

struct ParsedProject<'a> {
    dependencies: Vec<(Dependency, &'a DetectedFile)>,
    unchecked: Vec<Unchecked>,
    pip_roots: usize,
}

fn parse_project_dependencies(files: &[DetectedFile]) -> Result<ParsedProject<'_>> {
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

    // Each traversal already includes its descendants. A discovered
    // requirements*.txt reached from a root must inherit that root's
    // evidence and sync command. Keep standalone traversals for isolated
    // cycles so their declarations do not disappear.
    let covered: HashSet<_> = files
        .iter()
        .zip(&parsed_requirements)
        .filter_map(|(file, parsed)| {
            let parsed = parsed.as_ref()?;
            let path = file.path.canonicalize().ok()?;
            (!includes.iter().any(|(included, _)| *included == path)).then_some(parsed)
        })
        .flat_map(|parsed| parsed.includes.iter().map(|(path, _)| path.clone()))
        .collect();
    let mut dependencies = Vec::new();
    let mut unchecked = Vec::new();
    let mut pip_roots = 0;
    for (file, parsed) in files.iter().zip(parsed_requirements) {
        let (declarations, skipped) = if let Some(parsed) = parsed {
            let path = file
                .path
                .canonicalize()
                .unwrap_or_else(|_| file.path.clone());
            if covered.contains(&path)
                || (includes.contains(&(path.clone(), IncludeKind::Constraint))
                    && !includes.contains(&(path, IncludeKind::Requirement)))
            {
                continue;
            }
            pip_roots += 1;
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
    Ok(ParsedProject {
        dependencies,
        unchecked,
        pip_roots,
    })
}

fn sync_command(manifest: &DetectedFile) -> String {
    let path = manifest.path.to_string_lossy();
    match manifest.package_manager {
        PackageManager::Pip => CommandLine::new("pip", ["install", "-r", &path]).to_string(),
        PackageManager::Uv => "uv lock".to_string(),
        PackageManager::Poetry => "poetry lock".to_string(),
        PackageManager::Pdm => "pdm lock".to_string(),
        PackageManager::Conda => {
            CommandLine::new("conda", ["env", "update", "-f", &path]).to_string()
        }
    }
}

fn print_update_summary(
    modified: &BTreeMap<PathBuf, BTreeSet<DeclarationId>>,
    checks: &[DependencyCheck],
    roots: &HashMap<DeclarationId, Vec<&DetectedFile>>,
) {
    let mut commands = BTreeSet::new();
    let mut package_files = HashMap::<_, HashSet<_>>::new();
    let dependencies: HashMap<_, _> = checks
        .iter()
        .filter_map(|check| {
            let dependency = check.dependency();
            dependency.declaration_id().map(|id| (id, dependency))
        })
        .collect();
    for (path, ids) in modified {
        for id in ids {
            commands.extend(
                roots
                    .get(id)
                    .into_iter()
                    .flatten()
                    .map(|file| sync_command(file)),
            );
            let Some(dep) = dependencies.get(id) else {
                continue;
            };
            package_files
                .entry(dep.name.as_str())
                .or_default()
                .insert(path);
        }
    }
    let mut multi_file_packages: Vec<_> = package_files
        .into_iter()
        .filter_map(|(name, files)| (files.len() > 1).then_some(name))
        .collect();
    multi_file_packages.sort_unstable();

    if multi_file_packages.is_empty() && commands.is_empty() {
        return;
    }

    println!();

    if !multi_file_packages.is_empty() {
        println!(
            "Note: The following packages were updated in multiple files: {}",
            multi_file_packages.join(", ")
        );
    }

    for cmd in commands {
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
    fn sync_advice_uses_the_requirements_root_of_an_include() {
        let dir = tempfile::tempdir_in(".").unwrap();
        let root = dir.path().join("requirements dev.txt");
        std::fs::write(&root, "-r base.txt\n").unwrap();
        std::fs::write(dir.path().join("base.txt"), "requests==1.0\n").unwrap();
        let files = ProjectDetector::new(dir.path().to_path_buf())
            .detect()
            .unwrap();
        let deps = parse_project_dependencies(&files).unwrap().dependencies;
        assert!(deps[0].0.source_file.ends_with("base.txt"));
        assert_eq!(
            sync_command(deps[0].1),
            format!("pip install -r '{}'", root.display())
        );
    }

    #[test]
    fn requirements_lock_ownership_counts_independent_inputs_only() {
        let dir = tempfile::tempdir_in(".").unwrap();
        let root = dir.path().join("requirements.txt");
        std::fs::write(&root, "-r requirements-base.txt\n").unwrap();
        std::fs::write(dir.path().join("requirements-base.txt"), "requests>=1\n").unwrap();
        std::fs::write(dir.path().join("requirements.lock"), "requests==1.0\n").unwrap();
        let detector = ProjectDetector::new(dir.path().to_path_buf());
        let files = detector.detect().unwrap();
        let parsed = parse_project_dependencies(&files).unwrap();
        assert_eq!(parsed.pip_roots, 1);
        assert_eq!(parsed.dependencies.len(), 1);
        assert_eq!(parsed.dependencies[0].1.path, root);
        std::fs::write(dir.path().join("requirements-dev.txt"), "requests>=1\n").unwrap();
        let files = detector.detect().unwrap();
        assert_eq!(parse_project_dependencies(&files).unwrap().pip_roots, 2);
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
            .dependencies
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
        let declarations = parse_project_dependencies(&files).unwrap().dependencies;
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
        let check = DependencyCheck::lookup_failed(
            &dependency,
            Installed::from(versions.lookup(&dependency.name)),
        );
        let json = serde_json::to_value(check.row(View::Report)).unwrap();

        assert_eq!(json["installed_status"], "unknown");
        assert_eq!(json["installed_unknown_kind"], "edge_missing");
        assert_eq!(
            json["installed_unknown_reason"],
            "no readable pin in the selected lock file; regenerate the lock file"
        );
        // An unanswered check is neither blocked nor writable: nothing was
        // withheld, and nothing is offered.
        assert_eq!(json["updatable"], false);
        assert_eq!(json.get("blocked_reason"), None);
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

    /// `-uf` used to print the constraint-capped target and then write the
    /// replacement computed from `latest`.
    #[test]
    fn forced_rows_display_the_version_force_will_write() {
        use check_updates_core::fetch::{Registry, Release, package_info};
        use check_updates_core::{UpdateSeverity, Version};

        let dir = tempfile::tempdir_in(".").unwrap();
        let path = dir.path().join("requirements.txt");
        std::fs::write(&path, "requests>=2.28.0,<2.31\n").unwrap();
        let dependency = RequirementsParser::new()
            .parse(&path)
            .unwrap()
            .pop()
            .unwrap();
        let info = package_info(
            Registry::PyPi,
            "requests",
            ["2.28.0", "2.30.0", "3.0.0"]
                .into_iter()
                .map(|version| Release {
                    version,
                    published_at: (version == "3.0.0").then_some("2025-01-01"),
                    withdrawal: None,
                }),
            false,
        )
        .unwrap();
        let check = DependencyResolver::new().resolve(
            &dependency,
            &info,
            &Installed::Locked(Version::new(2, 28, 0)),
            RequirementSyntax::Python,
        );

        let report = check.row(View::Report);
        assert_eq!(report.target(), Some(&Version::new(2, 30, 0)));
        assert_eq!(report.severity(), Some(UpdateSeverity::Minor));

        let forced = check.row(View::Apply(UpdateMode::Latest));
        assert_eq!(forced.target(), Some(&Version::new(3, 0, 0)));
        assert_eq!(forced.severity(), Some(UpdateSeverity::Major));
        assert!(!forced.has_newer_available());
        assert!(forced.edit().is_some());
        let json = serde_json::to_value(forced).unwrap();
        assert_eq!(json["target_released_at"], "2025-01-01");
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
