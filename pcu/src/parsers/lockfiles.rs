use anyhow::{Context, Result};
use check_updates_core::installed::UnknownReason;
use check_updates_core::types::{Dependency, Source};
use check_updates_core::version::RequirementSyntax;
use check_updates_core::{Version, VersionSpec};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use crate::detector::{LOCK_FILES, ProjectDetector};
use crate::parsers::pep508;
use crate::parsers::requirement_lines::{logical_lines, strip_comment, strip_hashes};
use crate::parsers::requirements::IndexOptions;

/// Parser for various lock files to get installed versions
pub struct LockfileParser;

/// Evidence from a selected lock file.
#[derive(Debug)]
pub struct LockedVersions {
    versions: HashMap<String, Version>,
    unknown: HashMap<String, UnknownReason>,
    candidates: Candidates,
    path: PathBuf,
    uv: Vec<TomlPackage>,
}

impl LockedVersions {
    pub fn source_exception(&self, name: &str) -> Option<&Source> {
        self.candidates
            .source_exceptions
            .get(&pep508::normalize_name(name))
    }

    pub fn lookup(&self, name: &str) -> Result<Version, UnknownReason> {
        let name = pep508::normalize_name(name);
        self.versions.get(&name).cloned().ok_or_else(|| {
            self.unknown.get(&name).cloned().unwrap_or_else(|| {
                if self.source_exception(&name).is_some() {
                    other_source()
                } else {
                    missing_edge()
                }
            })
        })
    }

    /// Resolve using the declaration's section, manifest path and constraint.
    /// The caller selects the governing lock before calling this method.
    pub fn lookup_dependency(&self, dependency: &Dependency) -> Result<Version, UnknownReason> {
        self.resolve_dependency(dependency).1
    }

    /// Return the lock's source exception and pin together. Only a unique uv
    /// edge can rule out an unrelated same-name package from a different source.
    pub fn resolve_dependency(
        &self,
        dependency: &Dependency,
    ) -> (Option<Source>, Result<Version, UnknownReason>) {
        let name = pep508::normalize_name(&dependency.name);
        let fallback = self.source_exception(&name).cloned();
        let section = dependency.section.as_deref();
        if section == Some("build-system.requires") {
            return (
                fallback,
                Err(UnknownReason::UnsupportedResolution(
                    "project locks do not resolve build-system requirements".to_string(),
                )),
            );
        }
        let spec = &dependency.version_spec;
        let format = self.path.file_name().and_then(|name| name.to_str());
        let pin = match format {
            Some("uv.lock") => {
                let edges = match self.uv_edges(dependency) {
                    Ok(edges) => edges,
                    Err(reason) => return (fallback, Err(reason)),
                };
                let package = match resolve_uv_edge(&self.uv, edges, &name) {
                    Ok(package) => package,
                    Err(reason) => {
                        // An incomplete lock may still identify a private
                        // dependency on the edge, even without a package.
                        let source = matching_uv_edges(edges, &name)
                            .filter_map(|edge| edge.get("source"))
                            .find_map(uv_source_exception);
                        return (source.or(fallback), Err(reason));
                    }
                };
                let source = LockfileParser::source_exception(package, "uv.lock");
                let pin = uv_version(package).and_then(|version| {
                    check_constraint(spec, &version)?;
                    Ok(version)
                });
                return (source, pin);
            }
            Some("conda-lock.yml" | "conda-lock.yaml") => {
                if section != Some("dependencies.pip") {
                    return (fallback, Err(missing_edge()));
                }
                self.lookup(&name).and_then(|version| {
                    check_constraint(spec, &version)?;
                    Ok(version)
                })
            }
            _ if fallback.is_some() => Err(other_source()),
            Some("poetry.lock" | "pdm.lock") if has_environment_selector(dependency) => {
                Err(conditional_pin())
            }
            _ => self
                .candidates
                .resolve(&name, spec, lock_group(format, section)),
        };
        (fallback, pin)
    }

    fn uv_edges(&self, dependency: &Dependency) -> Result<Option<&toml::Value>, UnknownReason> {
        let section = dependency.section.as_deref();
        // The detector supplies the governing lock, which for a uv
        // workspace member sits in an ancestor directory. Compare
        // canonical paths, since either side may be relative.
        let canonical = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        let parent = canonical(dependency.source_file.parent().unwrap_or(Path::new(".")));
        let root = canonical(self.path.parent().unwrap_or(Path::new(".")));
        let relative = parent.strip_prefix(&root).map_err(|_| missing_consumer())?;
        let mut members = self.uv.iter().filter(|package| {
            package.member_path().is_some_and(|path| {
                Path::new(path) == relative || (path == "." && relative.as_os_str().is_empty())
            })
        });
        let member = members.next().ok_or_else(missing_consumer)?;
        if members.next().is_some() {
            return Err(ambiguous_pin());
        }
        check_importer_name(&dependency.source_file, &member.name)?;

        let edges = match section {
            Some("project.dependencies") => member.dependencies.as_ref(),
            Some("tool.uv.dev-dependencies") => member
                .dev_dependencies
                .as_ref()
                .and_then(|table| table.get("dev")),
            Some(section) => {
                if let Some(extra) = section.strip_prefix("project.optional-dependencies.") {
                    member
                        .optional_dependencies
                        .as_ref()
                        .and_then(|table| table.get(extra))
                } else if let Some(group) = section.strip_prefix("dependency-groups.") {
                    member
                        .dev_dependencies
                        .as_ref()
                        .and_then(|table| table.get(group))
                } else {
                    return Err(missing_edge());
                }
            }
            None => return Err(missing_edge()),
        };
        Ok(edges)
    }
}

/// A uv lock entry at the importer's path belongs to it only if the names
/// agree: a project replaced at the same path inherits a stale entry whose
/// pins may still happen to satisfy the new ranges. A manifest without
/// `[project].name` (a virtual workspace root) is matched by path alone.
fn check_importer_name(manifest: &Path, locked_name: &str) -> Result<(), UnknownReason> {
    let unclear = |error: String| {
        UnknownReason::UnclearOwnership(format!(
            "could not read {} to confirm its uv lock entry: {error}",
            manifest.display()
        ))
    };
    let content = fs::read_to_string(manifest).map_err(|error| unclear(error.to_string()))?;
    let document =
        toml::from_str::<toml::Table>(&content).map_err(|error| unclear(error.to_string()))?;
    let name = document
        .get("project")
        .and_then(|project| project.get("name"));
    match name {
        None => Ok(()),
        Some(name) => {
            let name = name
                .as_str()
                .ok_or_else(|| unclear("project.name is not a string".to_string()))?;
            if pep508::normalize_name(name) == pep508::normalize_name(locked_name) {
                Ok(())
            } else {
                Err(missing_consumer())
            }
        }
    }
}

fn missing_edge() -> UnknownReason {
    UnknownReason::EdgeMissing(
        "no readable pin in the selected lock file; regenerate the lock file".to_string(),
    )
}

fn missing_consumer() -> UnknownReason {
    UnknownReason::ConsumerMissing("the selected uv lock has no matching project entry".to_string())
}

fn ambiguous_pin() -> UnknownReason {
    UnknownReason::Ambiguous("multiple lock records could satisfy this dependency".to_string())
}

fn other_source() -> UnknownReason {
    UnknownReason::OtherSource("the selected lock uses a non-PyPI source".to_string())
}

fn unreadable_entry() -> UnknownReason {
    UnknownReason::UnreadableEntry("the selected lock contains an unreadable pin".to_string())
}

fn check_constraint(spec: &VersionSpec, version: &Version) -> Result<(), UnknownReason> {
    let satisfied = match spec {
        // The shared version model keeps a multi-clause specifier set as raw
        // text. Evaluate it here only when every clause is plain PEP 440; a
        // fork or stale lock must not be resolved using a guessed range.
        VersionSpec::Complex(raw) => specifier_set_contains(raw, version).ok_or_else(|| {
            UnknownReason::UnsupportedResolution(
                "cannot evaluate this version constraint against the selected lock".to_string(),
            )
        })?,
        _ => spec.satisfies_with_syntax(version, RequirementSyntax::Python),
    };
    if !satisfied {
        return Err(UnknownReason::Stale(
            "no pin satisfies the version constraint; regenerate the lock file".to_string(),
        ));
    }
    Ok(())
}

/// Decide whether a lock pin satisfies a comma-joined PEP 440 specifier set.
///
/// Every clause must use a PEP 440 operator with a well-formed operand, so
/// Poetry's caret, tilde, `||` and space-separated forms fall out as `None`.
/// Arbitrary equality (`===`) compares strings rather than versions and is not
/// evaluated. Single clauses reuse the shared Python matcher, except prefix
/// matches (`==X.*`, `!=X.*`), which compare the epoch and the zero-padded
/// release here using the precision of the original clause.
fn specifier_set_contains(raw: &str, version: &Version) -> Option<bool> {
    // PEP 508 allows one trailing comma after the last clause.
    let raw = raw.trim();
    let raw = raw.strip_suffix(',').unwrap_or(raw);
    let mut all = true;
    for clause in raw.split(',') {
        all &= clause_contains(clause.trim(), version)?;
    }
    Some(all)
}

/// Strip PEP 440's optional `v` prefix and reject operands the shared parser
/// would accept but PEP 440 does not: a local label on an ordered comparison,
/// or a local label that is empty or holds other than ASCII alphanumerics and
/// separators.
fn pep440_operand<'a>(operator: &str, operand: &'a str) -> Option<&'a str> {
    let operand = operand
        .strip_prefix(['v', 'V'])
        .filter(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
        .unwrap_or(operand);
    if let Some((_, local)) = operand.split_once('+') {
        let valid_label = !local.is_empty()
            && local
                .split(['.', '-', '_'])
                .all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_alphanumeric()));
        if !matches!(operator, "==" | "!=") || !valid_label || operand.ends_with(".*") {
            return None;
        }
    }
    Some(operand)
}

fn clause_contains(clause: &str, version: &Version) -> Option<bool> {
    if clause.starts_with("===") {
        return None;
    }
    let (operator, operand) = ["~=", "==", "!=", "<=", ">=", "<", ">"]
        .into_iter()
        .find_map(|operator| {
            clause
                .strip_prefix(operator)
                .map(|operand| (operator, operand.trim()))
        })?;
    if operand.is_empty() || operand.contains(char::is_whitespace) {
        return None;
    }
    let operand = pep440_operand(operator, operand)?;
    if let Some(prefix) = operand.strip_suffix(".*") {
        if !matches!(operator, "==" | "!=") {
            return None;
        }
        let prefix = Version::from_str(prefix).ok()?;
        if prefix.pre_release.is_some()
            || prefix.post.is_some()
            || prefix.dev.is_some()
            || prefix.local.is_some()
        {
            return None;
        }
        let matches = version.epoch == prefix.epoch
            && prefix.release.iter().enumerate().all(|(index, segment)| {
                version.release.get(index).copied().unwrap_or(0) == *segment
            });
        return Some(matches == (operator == "=="));
    }
    if operand.contains('*') {
        return None;
    }
    let spec = VersionSpec::parse(&format!("{operator}{operand}")).ok()?;
    match &spec {
        VersionSpec::Complex(_) => None,
        // PEP 440 requires at least two release segments for `~=`.
        VersionSpec::Compatible(base) if base.release.len() < 2 => None,
        _ => Some(spec.satisfies_with_syntax(version, RequirementSyntax::Python)),
    }
}

// A version match alone cannot prove that an environment-specific
// declaration and a lock record apply under the same conditions.
fn conditional_pin() -> UnknownReason {
    UnknownReason::UnsupportedResolution(
        "cannot establish environment marker coverage for this lock entry".to_string(),
    )
}

fn has_environment_selector(dep: &Dependency) -> bool {
    if dep
        .section
        .as_deref()
        .is_some_and(|section| section.starts_with("tool.poetry."))
    {
        // Poetry tables attach selectors alongside the version. Restrict
        // this check to the parsed keys, since extras can include those words.
        let text = dep.original_line.trim();
        let keys = ["markers", "python", "platform"];
        if !keys.iter().any(|key| text.contains(key)) {
            return false;
        }
        let document = if text.starts_with('{') {
            format!("dependency = {text}")
        } else {
            format!("[dependency]\n{text}")
        };
        return toml::from_str::<toml::Table>(&document).map_or(true, |doc| {
            keys.iter().any(|key| doc["dependency"].get(*key).is_some())
        });
    }
    dep.original_line.contains(';')
}

/// A lock can explicitly exclude a group even when a transitive package
/// satisfies its constraint. Older locks may omit group metadata entirely.
/// Group membership alone does not disambiguate environment markers.
fn lock_group<'a>(format: Option<&str>, section: Option<&'a str>) -> Option<&'a str> {
    let section = section?;
    match format? {
        "pdm.lock" => match section {
            "project.dependencies" | "tool.pdm.dependencies" => Some("default"),
            _ => section
                .strip_prefix("project.optional-dependencies.")
                .or_else(|| section.strip_prefix("tool.pdm.dev-dependencies."))
                .or_else(|| section.strip_prefix("dependency-groups.")),
        },
        "poetry.lock" => match section {
            "project.dependencies" | "tool.poetry.dependencies" => Some("main"),
            "tool.poetry.dev-dependencies" => Some("dev"),
            _ if section.starts_with("project.optional-dependencies.") => Some("main"),
            _ => section.strip_prefix("dependency-groups.").or_else(|| {
                section
                    .strip_prefix("tool.poetry.group.")?
                    .strip_suffix(".dependencies")
            }),
        },
        _ => None,
    }
}

fn includes_group(groups: Option<&toml::Value>, group: &str) -> Result<bool, UnknownReason> {
    let Some(groups) = groups else {
        return Ok(true);
    };
    let groups = groups.as_array().ok_or_else(unreadable_entry)?;
    if !groups.iter().all(toml::Value::is_str) {
        return Err(unreadable_entry());
    }
    Ok(groups.iter().any(|value| value.as_str() == Some(group)))
}

#[derive(Debug)]
struct Pin {
    version: Version,
    groups: Option<toml::Value>,
    conditional: bool,
}

#[derive(Debug, Default)]
struct Candidates {
    versions: HashMap<String, Vec<Pin>>,
    groups: Option<toml::Value>,
    unreadable: HashMap<String, Vec<String>>,
    allow_agreeing_pins: bool,
    source_exceptions: HashMap<String, Source>,
}

impl Candidates {
    fn add(&mut self, name: &str, version: Option<&str>) {
        self.add_pin(name, version, None, false);
    }

    fn add_pin(
        &mut self,
        name: &str,
        version: Option<&str>,
        groups: Option<toml::Value>,
        conditional: bool,
    ) {
        let name = pep508::normalize_name(name);
        if let Some(version) = version.and_then(|value| Version::from_str(value).ok()) {
            self.versions.entry(name).or_default().push(Pin {
                version,
                groups,
                conditional,
            });
        } else {
            let pin = version.unwrap_or("<missing version>");
            self.unreadable
                .entry(name.clone())
                .or_default()
                .push(format!("{name}@{pin}"));
        }
    }

    fn record_source(&mut self, name: &str, source: Source) {
        self.source_exceptions
            .entry(pep508::normalize_name(name))
            .and_modify(|previous| {
                if *previous != source {
                    *previous = Source::AmbiguousRegistry;
                }
            })
            .or_insert(source);
    }

    fn resolve(
        &self,
        name: &str,
        spec: &VersionSpec,
        group: Option<&str>,
    ) -> Result<Version, UnknownReason> {
        if let Some(group) = group
            && !includes_group(self.groups.as_ref(), group)?
        {
            return Err(missing_edge());
        }
        if self.unreadable.contains_key(name) {
            return Err(unreadable_entry());
        }
        let candidates = self.versions.get(name).ok_or_else(missing_edge)?;
        let mut selected = None;
        let mut stale = None;
        for Pin {
            version,
            groups,
            conditional,
        } in candidates
        {
            if let Some(group) = group
                && !includes_group(groups.as_ref(), group)?
            {
                continue;
            }
            match check_constraint(spec, version) {
                Ok(()) if *conditional => return Err(conditional_pin()),
                Ok(())
                    if groups.is_none()
                        && self.groups.is_none()
                        && group.is_some_and(|name| !matches!(name, "main" | "default")) =>
                {
                    return Err(UnknownReason::UnclearOwnership(
                        "the lock does not record which dependency groups it covers".to_string(),
                    ));
                }
                Ok(())
                    if selected.is_some_and(|previous| {
                        !self.allow_agreeing_pins || previous != version
                    }) =>
                {
                    return Err(ambiguous_pin());
                }
                Ok(()) => selected = Some(version),
                Err(reason @ UnknownReason::Stale(_)) => stale = Some(reason),
                Err(reason) => return Err(reason),
            }
        }
        selected
            .cloned()
            .ok_or_else(|| stale.unwrap_or_else(missing_edge))
    }

    fn finish(self, path: &Path) -> LockedVersions {
        let mut versions = HashMap::new();
        let mut unknown = HashMap::new();
        let mut unparsed: Vec<_> = self
            .unreadable
            .values()
            .flatten()
            .map(String::as_str)
            .collect();
        unparsed.sort_unstable();
        warn_unparsed(path, &unparsed);
        for name in self.versions.keys().chain(
            self.unreadable
                .keys()
                .filter(|name| !self.versions.contains_key(*name)),
        ) {
            let result = if self.source_exceptions.contains_key(name) {
                Err(other_source())
            } else {
                self.resolve(name, &VersionSpec::Any, None)
            };
            match result {
                Ok(version) => {
                    versions.insert(name.clone(), version);
                }
                Err(reason) => {
                    unknown.insert(name.clone(), reason);
                }
            }
        }
        LockedVersions {
            versions,
            unknown,
            candidates: self,
            path: path.to_path_buf(),
            uv: Vec::new(),
        }
    }
}

/// Report lock entries whose version could not be read, on stderr so `--json`
/// on stdout stays valid. Silence here is indistinguishable from "not
/// installed", which changes what the tool reports as available.
fn warn_unparsed(path: &Path, unparsed: &[&str]) {
    if unparsed.is_empty() {
        return;
    }
    let shown = &unparsed[..unparsed.len().min(3)];
    let more = unparsed.len().saturating_sub(shown.len());
    let suffix = if more > 0 {
        format!(" (and {more} more)")
    } else {
        String::new()
    };
    eprintln!(
        "warning: {}: {} entr{} had an unreadable version and were skipped: {}{}",
        path.display(),
        unparsed.len(),
        if unparsed.len() == 1 { "y" } else { "ies" },
        shown.join(", "),
        suffix
    );
}

/// Shared package fields, with format-specific tables kept as TOML values.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case")]
struct TomlPackage {
    name: String,
    version: Option<toml::Value>,
    source: Option<toml::Value>,
    dependencies: Option<toml::Value>,
    dev_dependencies: Option<toml::Value>,
    optional_dependencies: Option<toml::Value>,
    #[serde(flatten)]
    other: HashMap<String, toml::Value>,
}

impl TomlPackage {
    fn version(&self) -> Option<&str> {
        self.version.as_ref().and_then(toml::Value::as_str)
    }

    fn member_path(&self) -> Option<&str> {
        let source = self.source.as_ref()?;
        ["editable", "virtual"]
            .into_iter()
            .find_map(|key| source.get(key).and_then(toml::Value::as_str))
    }
}

#[derive(Debug, Deserialize)]
struct TomlLockFile {
    metadata: Option<toml::Value>,
    #[serde(default)]
    package: Vec<TomlPackage>,
    #[serde(default)]
    packages: Vec<TomlPackage>,
}

fn uv_edge_names(edges: Option<&toml::Value>) -> impl Iterator<Item = String> {
    edges
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|edge| edge.get("name").and_then(toml::Value::as_str))
        .map(pep508::normalize_name)
}

fn uv_source_exception(source: &toml::Value) -> Option<Source> {
    let Some(table) = source.as_table().filter(|table| table.len() == 1) else {
        return Some(Source::AmbiguousRegistry);
    };
    if let Some(registry) = table.get("registry").and_then(toml::Value::as_str) {
        return (!super::is_pypi_index(registry)).then_some(Source::AlternateRegistry);
    }
    if [
        "editable",
        "virtual",
        "directory",
        "path",
        "file",
        "git",
        "url",
    ]
    .iter()
    .any(|key| table.contains_key(*key))
    {
        return Some(Source::Direct);
    }
    Some(Source::AmbiguousRegistry)
}

fn matching_uv_edges<'a>(
    edges: Option<&'a toml::Value>,
    name: &'a str,
) -> impl Iterator<Item = &'a toml::Value> {
    edges
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter(move |edge| {
            edge.get("name")
                .and_then(toml::Value::as_str)
                .is_some_and(|edge_name| pep508::normalize_name(edge_name) == name)
        })
}

fn resolve_uv_edge<'a>(
    packages: &'a [TomlPackage],
    edges: Option<&toml::Value>,
    name: &str,
) -> Result<&'a TomlPackage, UnknownReason> {
    let mut matching = matching_uv_edges(edges, name);
    let edge = matching.next().ok_or_else(missing_edge)?;
    // uv can simplify markers relative to its resolution environment. Without
    // evaluating those markers, declaration text cannot reliably select a fork.
    if matching.next().is_some() {
        return Err(ambiguous_pin());
    }
    let version = edge
        .get("version")
        .map(|version| {
            version
                .as_str()
                .filter(|value| Version::from_str(value).is_ok())
                .ok_or_else(unreadable_entry)
        })
        .transpose()?;
    let mut matching = packages.iter().filter(|package| {
        pep508::normalize_name(&package.name) == name
            && version.is_none_or(|version| Some(version) == package.version())
            && edge
                .get("source")
                .is_none_or(|source| Some(source) == package.source.as_ref())
    });
    let package = matching.next().ok_or_else(|| {
        if packages.iter().any(|package| {
            pep508::normalize_name(&package.name) == name
                && edge
                    .get("source")
                    .is_none_or(|source| Some(source) == package.source.as_ref())
                && package
                    .version()
                    .is_none_or(|version| Version::from_str(version).is_err())
        }) {
            unreadable_entry()
        } else {
            missing_edge()
        }
    })?;
    if matching.next().is_some() {
        return Err(ambiguous_pin());
    }
    Ok(package)
}

fn uv_version(package: &TomlPackage) -> Result<Version, UnknownReason> {
    if LockfileParser::source_exception(package, "uv.lock").is_some() {
        return Err(if package.source.is_some() {
            other_source()
        } else {
            UnknownReason::UnverifiedRegistry("uv pin does not identify its registry".to_string())
        });
    }
    package
        .version()
        .and_then(|version| Version::from_str(version).ok())
        .ok_or_else(unreadable_entry)
}

fn check_uv_root_constraint(
    root: &TomlPackage,
    name: &str,
    version: &Version,
) -> Result<(), UnknownReason> {
    let Some(requirements) = root
        .other
        .get("metadata")
        .and_then(|metadata| metadata.get("requires-dist"))
        .and_then(toml::Value::as_array)
    else {
        return Ok(());
    };
    // The name-only caller cannot tell which marked declaration it is handling.
    // Metadata can rule out a pin, but cannot manufacture or select an edge.
    for requirement in requirements {
        if requirement
            .get("name")
            .and_then(toml::Value::as_str)
            .is_some_and(|other| pep508::normalize_name(other) == name)
            && let Some(raw) = requirement.get("specifier").and_then(toml::Value::as_str)
        {
            let spec =
                VersionSpec::parse(raw).unwrap_or_else(|_| VersionSpec::Complex(raw.to_string()));
            check_constraint(&spec, version)?;
        }
    }
    Ok(())
}

impl LockfileParser {
    pub fn new() -> Self {
        Self
    }

    /// Return the pins that are unambiguous with name-only lookup.
    pub fn parse(&self, path: &Path) -> Result<HashMap<String, Version>> {
        self.read(path).map(|locked| locked.versions)
    }

    /// Read installed pins and source exceptions from the selected lock.
    pub fn read(&self, path: &Path) -> Result<LockedVersions> {
        let filename = path
            .file_name()
            .and_then(|n| n.to_str())
            .context("Invalid lock file path")?;
        let candidates = match filename {
            "uv.lock" | "poetry.lock" | "pdm.lock" | "pylock.toml" => {
                return self.parse_toml_lock(path, filename);
            }
            "requirements.lock" => self.parse_pinned_requirements(path),
            "conda-lock.yml" | "conda-lock.yaml" => self.parse_conda_lock(path),
            _ => anyhow::bail!("Unsupported lock file: {filename}"),
        }?;
        Ok(candidates.finish(path))
    }

    /// Try to find and parse a lock file for the given project.
    ///
    /// This single-lock convenience API propagates read failures. Project
    /// mode uses `read` per governing lock and retains each failure as an
    /// unknown baseline for only the declarations that depend on it.
    ///
    /// The project root is checked first, in preference order. If it has none,
    /// the search continues into subdirectories to a bounded depth rather than
    /// concluding that nothing is installed - deciding "no lock file" when one
    /// exists two lines away means every row is compared against its declared
    /// spec instead of against what is installed.
    ///
    /// The descent is deliberately narrow. `detect` only finds manifests at the
    /// project root, so a lock file belonging to a *sibling distribution* one
    /// directory down would be matched against the root's dependency list and
    /// report versions this project does not have. A subdirectory is therefore
    /// only eligible if it carries no manifest of its own: `src/`, `app/` and
    /// their kin, which are layout, not a separate project. Using one is
    /// reported on stderr, because the user should know where the installed
    /// column came from.
    pub fn find_and_parse(&self, dir: &Path) -> Result<Option<LockedVersions>> {
        match ProjectDetector::locate_lock(dir, &LOCK_FILES) {
            Some(path) => {
                if path.parent() != Some(dir) {
                    eprintln!(
                        "note: no lock file in {}; using {} for installed versions",
                        dir.display(),
                        path.display()
                    );
                }
                self.read(&path).map(Some)
            }
            None => Ok(None),
        }
    }

    fn parse_toml_lock(&self, path: &Path, format: &str) -> Result<LockedVersions> {
        let content = fs::read_to_string(path)
            .with_context(|| format!("Failed to read {}", path.display()))?;
        let lock_file: TomlLockFile = toml::from_str(&content)
            .with_context(|| format!("Failed to parse {}", path.display()))?;
        let packages = if format == "pylock.toml" {
            lock_file.packages
        } else {
            lock_file.package
        };
        let mut candidates = Candidates::default();
        if format == "pdm.lock" {
            candidates.groups = lock_file
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.get("groups"))
                .cloned();
        }
        for package in &packages {
            if let Some(source) = Self::source_exception(package, format) {
                candidates.record_source(&package.name, source);
            }
            if format != "uv.lock" {
                let groups = package.other.get("groups").cloned().or_else(|| {
                    if format == "poetry.lock" {
                        package
                            .other
                            .get("category")
                            .map(|value| toml::Value::Array(vec![value.clone()]))
                    } else {
                        None
                    }
                });
                let conditional = matches!(format, "poetry.lock" | "pdm.lock")
                    && ["marker", "markers"]
                        .iter()
                        .any(|key| package.other.contains_key(*key));
                candidates.add_pin(&package.name, package.version(), groups, conditional);
            }
        }

        let mut locked = candidates.finish(path);
        if format == "uv.lock" {
            let mut members = packages
                .iter()
                .filter(|package| package.member_path().is_some());
            let root = members
                .next()
                .filter(|member| member.member_path() == Some("."));
            if let Some(root) = root
                && members.next().is_none()
            {
                // The legacy name-only caller can use the root runtime table
                // only when no other section could own the declaration.
                let edges = root.dependencies.as_ref();
                let other_names: HashSet<_> = [&root.dev_dependencies, &root.optional_dependencies]
                    .into_iter()
                    .filter_map(|table| table.as_ref().and_then(toml::Value::as_table))
                    .flat_map(|groups| groups.values())
                    .flat_map(|edges| uv_edge_names(Some(edges)))
                    .collect();
                let names: HashSet<_> = uv_edge_names(edges)
                    .chain(other_names.iter().cloned())
                    .collect();
                for name in names {
                    let result = if other_names.contains(&name) {
                        Err(ambiguous_pin())
                    } else {
                        resolve_uv_edge(&packages, edges, &name)
                            .and_then(uv_version)
                            .and_then(|version| {
                                check_uv_root_constraint(root, &name, &version)?;
                                Ok(version)
                            })
                    };
                    match result {
                        Ok(version) => {
                            locked.versions.insert(name, version);
                        }
                        Err(reason) => {
                            locked.unknown.insert(name, reason);
                        }
                    }
                }
            } else {
                for package in &packages {
                    locked
                        .unknown
                        .insert(pep508::normalize_name(&package.name), missing_consumer());
                }
            }
            locked.uv = packages;
        }
        Ok(locked)
    }

    fn source_exception(package: &TomlPackage, format: &str) -> Option<Source> {
        let direct_keys: &[&str] = match format {
            "pylock.toml" => &["vcs", "directory", "archive"],
            "pdm.lock" => &["git", "hg", "svn", "bzr", "path", "url"],
            _ => &[],
        };
        if direct_keys
            .iter()
            .any(|key| package.other.contains_key(*key))
        {
            return Some(Source::Direct);
        }
        if format == "pylock.toml" {
            return match package.other.get("index").and_then(toml::Value::as_str) {
                Some(index) if super::is_pypi_index(index) => None,
                Some(_) => Some(Source::AlternateRegistry),
                None => Some(Source::AmbiguousRegistry),
            };
        }
        let Some(source) = package.source.as_ref() else {
            return (format == "uv.lock").then_some(Source::AmbiguousRegistry);
        };
        if format == "uv.lock" {
            return uv_source_exception(source);
        }
        let Some(source) = source.as_table() else {
            return Some(Source::AmbiguousRegistry);
        };
        let registry = source.get("registry").or_else(|| {
            (source.get("type").and_then(toml::Value::as_str) == Some("legacy"))
                .then(|| source.get("url"))
                .flatten()
        });
        if let Some(registry) = registry {
            return (!registry.as_str().is_some_and(super::is_pypi_index))
                .then_some(Source::AlternateRegistry);
        }
        if [
            "editable",
            "virtual",
            "directory",
            "path",
            "file",
            "git",
            "url",
        ]
        .into_iter()
        .any(|key| source.contains_key(key))
        {
            return Some(Source::Direct);
        }
        Some(Source::AmbiguousRegistry)
    }

    /// Parse a fully pinned requirements file used as a lock file: rye's
    /// `requirements.lock`, and anything `pip-compile` produced.
    fn parse_pinned_requirements(&self, path: &Path) -> Result<Candidates> {
        let content = fs::read_to_string(path)
            .with_context(|| format!("Failed to read {}", path.display()))?;

        let mut candidates = Candidates::default();
        let mut indexes = IndexOptions::default();
        for logical in logical_lines(&content) {
            let body = strip_comment(&logical.text).trim();
            if body.starts_with('-') {
                indexes.observe(body);
                continue;
            }
            if body.is_empty() {
                continue;
            }
            let body = strip_hashes(body);
            let Some(req) = pep508::parse(&body) else {
                continue;
            };
            if req.is_direct_reference() && !req.name.is_empty() {
                candidates.record_source(&req.name, Source::Direct);
                continue;
            }
            let Some(pinned) = req.specifier.strip_prefix("==") else {
                // Not a pin. A lock file that is not pinned is not telling us
                // what is installed, so there is nothing to record.
                continue;
            };
            candidates.add(&req.name, Some(pinned.trim()));
        }

        let source = indexes.source();
        if source != Source::PyPi {
            let names: Vec<_> = candidates.versions.keys().cloned().collect();
            for name in names {
                candidates.record_source(&name, source.clone());
            }
        }
        Ok(candidates)
    }

    /// Only pip records participate. The caller supplies no target platform,
    /// so disagreeing versions across platforms are ambiguous.
    fn parse_conda_lock(&self, path: &Path) -> Result<Candidates> {
        let content = fs::read_to_string(path)
            .with_context(|| format!("Failed to read {}", path.display()))?;

        let parsed: serde_yaml::Value = serde_yaml::from_str(&content)
            .with_context(|| format!("Failed to parse {}", path.display()))?;

        let mut candidates = Candidates {
            allow_agreeing_pins: true,
            ..Candidates::default()
        };
        if let Some(packages) = parsed.get("package").and_then(|p| p.as_sequence()) {
            for package in packages {
                let Some(name) = package.get("name").and_then(|n| n.as_str()) else {
                    continue;
                };
                if package.get("manager").and_then(|value| value.as_str()) != Some("pip") {
                    continue;
                }
                if package.get("source").is_some_and(|value| !value.is_null()) {
                    candidates.record_source(name, Source::Direct);
                } else if !package
                    .get("url")
                    .and_then(|value| value.as_str())
                    .and_then(|value| url::Url::parse(value).ok())
                    .is_some_and(|url| {
                        url.scheme() == "https" && url.host_str() == Some("files.pythonhosted.org")
                    })
                {
                    candidates.record_source(name, Source::AmbiguousRegistry);
                }
                candidates.add(
                    name,
                    package.get("version").and_then(|value| value.as_str()),
                );
            }
        }

        Ok(candidates)
    }
}

impl Default for LockfileParser {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    fn write_lock(dir: &Path, name: &str, content: &str) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, content).unwrap();
        path
    }

    /// A declaration in `path`, creating a nameless manifest there if absent.
    fn dependency(path: PathBuf, section: &str, spec: &str) -> Dependency {
        if !path.exists() {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, "").unwrap();
        }
        Dependency {
            name: "numpy".to_string(),
            version_spec: VersionSpec::parse(spec).unwrap(),
            source_file: path,
            line_number: None,
            location: None,
            original_line: format!("numpy{spec}"),
            manifest_key: None,
            section: Some(section.to_string()),
            source: Source::PyPi,
        }
    }

    #[test]
    fn uv_workspace_members_and_sections_resolve_their_own_edges() {
        let dir = tempfile::tempdir_in(".").unwrap();
        let path = write_lock(
            dir.path(),
            "uv.lock",
            r#"
[[package]]
name = "root"
source = { virtual = "." }
dependencies = [{ name = "numpy", version = "1.26.4" }]
[package.dev-dependencies]
dev = [{ name = "numpy", version = "2.1.0" }]

[[package]]
name = "member"
source = { editable = "packages/member" }
dependencies = [{ name = "numpy", version = "2.1.0" }]

[[package]]
name = "numpy"
version = "1.26.4"
source = { registry = "https://pypi.org/simple" }

[[package]]
name = "numpy"
version = "2.1.0"
source = { registry = "https://pypi.org/simple" }
"#,
        );
        let locked = LockfileParser::new().read(&path).unwrap();
        for (manifest, section, expected) in [
            ("pyproject.toml", "project.dependencies", "1.26.4"),
            ("pyproject.toml", "dependency-groups.dev", "2.1.0"),
            (
                "packages/member/pyproject.toml",
                "project.dependencies",
                "2.1.0",
            ),
        ] {
            let dep = dependency(dir.path().join(manifest), section, ">=1");
            assert_eq!(
                locked.lookup_dependency(&dep).unwrap().to_string(),
                expected
            );
        }
        assert!(matches!(
            locked.lookup("numpy"),
            Err(UnknownReason::ConsumerMissing(_))
        ));
    }

    #[test]
    fn uv_sources_follow_the_member_edge_even_for_identical_versions() {
        let dir = tempfile::tempdir_in(".").unwrap();
        let path = write_lock(
            dir.path(),
            "uv.lock",
            r#"
[[package]]
name = "root"
source = { virtual = "." }
dependencies = [{ name = "numpy", version = "1.26.4", source = { registry = "https://pypi.org/simple" } }]
[package.dev-dependencies]
dev = [{ name = "numpy" }]

[[package]]
name = "member"
source = { editable = "member" }
dependencies = [{ name = "numpy", version = "1.26.4", source = { registry = "https://private.example/simple" } }]

[[package]]
name = "numpy"
version = "1.26.4"
source = { registry = "https://private.example/simple" }

[[package]]
name = "numpy"
version = "1.26.4"
source = { registry = "https://pypi.org/simple" }
"#,
        );
        let locked = LockfileParser::new().read(&path).unwrap();
        let root = dir.path().join("pyproject.toml");
        let public = dependency(root.clone(), "project.dependencies", ">=1");
        let (source, pin) = locked.resolve_dependency(&public);
        assert_eq!(source, None);
        assert_eq!(pin.unwrap().to_string(), "1.26.4");

        let stale = dependency(root.clone(), "project.dependencies", ">=2");
        assert!(matches!(
            locked.resolve_dependency(&stale),
            (None, Err(UnknownReason::Stale(_)))
        ));
        let private = dependency(
            dir.path().join("member/pyproject.toml"),
            "project.dependencies",
            ">=1",
        );
        assert!(matches!(
            locked.resolve_dependency(&private),
            (
                Some(Source::AlternateRegistry),
                Err(UnknownReason::OtherSource(_))
            )
        ));
        let ambiguous = dependency(root, "dependency-groups.dev", ">=1");
        assert!(matches!(
            locked.resolve_dependency(&ambiguous),
            (Some(_), Err(UnknownReason::Ambiguous(_)))
        ));
    }

    #[test]
    fn a_private_uv_edge_without_its_package_stays_unchecked() {
        let dir = tempfile::tempdir_in(".").unwrap();
        let path = write_lock(
            dir.path(),
            "uv.lock",
            r#"
[[package]]
name = "root"
source = { virtual = "." }
dependencies = [{ name = "numpy", source = { registry = "https://private.example/simple" } }]

[[package]]
name = "numpy"
version = "1.26.4"
source = { registry = "https://pypi.org/simple" }
"#,
        );
        let locked = LockfileParser::new().read(&path).unwrap();
        let dep = dependency(
            dir.path().join("pyproject.toml"),
            "project.dependencies",
            ">=1",
        );
        assert!(matches!(
            locked.resolve_dependency(&dep),
            (
                Some(Source::AlternateRegistry),
                Err(UnknownReason::EdgeMissing(_))
            )
        ));
    }

    #[test]
    fn conditional_declarations_and_pins_require_marker_evidence() {
        let dir = tempfile::tempdir_in(".").unwrap();
        let manifest = dir.path().join("pyproject.toml");
        for (format, section, marker) in [
            ("pdm.lock", "project.dependencies", "marker"),
            ("poetry.lock", "tool.poetry.dependencies", "markers"),
        ] {
            let text = "[[package]]\nname = 'numpy'\nversion = '1.5'\n";
            let path = write_lock(
                dir.path(),
                format,
                &format!("{text}{marker} = 'some condition'\n"),
            );
            let mut dep = dependency(manifest.clone(), section, ">=1");
            let locked = LockfileParser::new().read(&path).unwrap();
            assert!(matches!(
                locked.lookup_dependency(&dep),
                Err(UnknownReason::UnsupportedResolution(_))
            ));
            let path = write_lock(dir.path(), format, text);
            let locked = LockfileParser::new().read(&path).unwrap();
            dep.original_line = if format == "pdm.lock" {
                "numpy>=1 ; python_version < '3.12'".into()
            } else {
                "{version = '>=1', python = '<3.12'}".into()
            };
            assert!(matches!(
                locked.lookup_dependency(&dep),
                Err(UnknownReason::UnsupportedResolution(_))
            ));
        }
    }

    #[test]
    fn pdm_default_only_lock_cannot_supply_a_dev_pin() {
        let dir = tempfile::tempdir_in(".").unwrap();
        let path = write_lock(
            dir.path(),
            "pdm.lock",
            r#"
[metadata]
groups = ["default"]
[[package]]
name = "numpy"
version = "1.26.4"
"#,
        );
        let locked = LockfileParser::new().read(&path).unwrap();
        let manifest = dir.path().join("pyproject.toml");
        let dep = dependency(manifest.clone(), "project.dependencies", ">=1");
        assert_eq!(
            locked.lookup_dependency(&dep).unwrap().to_string(),
            "1.26.4"
        );
        for section in [
            "dependency-groups.dev",
            "tool.pdm.dev-dependencies.dev",
            "project.optional-dependencies.dev",
        ] {
            let dep = dependency(manifest.clone(), section, ">=1");
            assert!(matches!(
                locked.lookup_dependency(&dep),
                Err(UnknownReason::EdgeMissing(_))
            ));
        }
    }

    #[test]
    fn package_groups_limit_which_pins_can_satisfy_a_declaration() {
        let dir = tempfile::tempdir_in(".").unwrap();
        for (format, section) in [
            ("pdm.lock", "dependency-groups.dev"),
            ("poetry.lock", "tool.poetry.group.dev.dependencies"),
        ] {
            let path = write_lock(
                dir.path(),
                format,
                r#"
[[package]]
name = "numpy"
version = "1.26.4"
groups = ["dev"]
[[package]]
name = "numpy"
version = "2.1.0"
groups = ["docs"]
"#,
            );
            let locked = LockfileParser::new().read(&path).unwrap();
            let manifest = dir.path().join("pyproject.toml");
            let dep = dependency(manifest.clone(), section, ">=1");
            assert_eq!(
                locked.lookup_dependency(&dep).unwrap().to_string(),
                "1.26.4"
            );
            let dep = dependency(manifest, "project.dependencies", ">=1");
            assert!(matches!(
                locked.lookup_dependency(&dep),
                Err(UnknownReason::EdgeMissing(_))
            ));
        }
    }

    #[test]
    fn uv_forks_remain_ambiguous_even_if_one_pin_is_newer() {
        let dir = tempfile::tempdir_in(".").unwrap();
        let path = write_lock(
            dir.path(),
            "uv.lock",
            r#"
[[package]]
name = "root"
source = { virtual = "." }
dependencies = [
    { name = "numpy", version = "1.26.4", marker = "sys_platform == 'linux'" },
    { name = "numpy", version = "2.1.0", marker = "sys_platform != 'linux'" },
]

[[package]]
name = "numpy"
version = "1.26.4"
source = { registry = "https://pypi.org/simple" }

[[package]]
name = "numpy"
version = "2.1.0"
source = { registry = "https://pypi.org/simple" }
"#,
        );
        let locked = LockfileParser::new().read(&path).unwrap();
        let dep = dependency(
            dir.path().join("pyproject.toml"),
            "project.dependencies",
            ">=1.20,<2,!=1.24",
        );
        assert!(matches!(
            locked.lookup("numpy"),
            Err(UnknownReason::Ambiguous(_))
        ));
        assert!(matches!(
            locked.lookup_dependency(&dep),
            Err(UnknownReason::Ambiguous(_))
        ));
    }

    #[test]
    fn pep440_specifier_sets_are_evaluated_clause_by_clause() {
        let version = |text: &str| Version::from_str(text).unwrap();
        for (raw, pin, expected) in [
            (">=1.20,<2,!=1.24", "1.26.4", Some(true)),
            (">=1.20,<2,!=1.24", "1.24", Some(false)),
            (">=1.20,<2,!=1.24.*", "1.24.3", Some(false)),
            ("==1.2.*,>=1.2", "1.2.3", Some(true)),
            // Prefix matching compares the epoch.
            ("==1.2.*,>=1.2", "1!1.2.3", Some(false)),
            ("~=1.4.2,!=1.4.5", "1.4.6", Some(true)),
            ("~=1.4.2,!=1.4.5", "1.5.0", Some(false)),
            // Not PEP 440, or not evaluated.
            ("~=1,<3", "1.5", None),
            ("^1.2,<1.5", "1.3", None),
            (">=1.2 <2,!=1.3", "1.4", None),
            ("===1.0,>=1", "1.0", None),
            (">=1.*,<2", "1.5", None),
            // PEP 508 permits one trailing comma, and PEP 440 a `v` prefix.
            (">=1,", "1.5", Some(true)),
            (">=v1,<2,!=1.5", "1.6", Some(true)),
            (">=1,,<2", "1.5", None),
            // Local labels only on equality, and only well-formed.
            ("==1.2+cpu,>=1", "1.2+cpu", Some(true)),
            (">=1+cpu,<2,!=1.5", "1.6", None),
            ("==1.2+,>=1", "1.2", None),
        ] {
            assert_eq!(
                specifier_set_contains(raw, &version(pin)),
                expected,
                "{raw} against {pin}"
            );
        }
    }

    #[test]
    fn a_multi_clause_range_checks_the_importers_edge() {
        let dir = tempfile::tempdir_in(".").unwrap();
        let path = write_lock(
            dir.path(),
            "uv.lock",
            r#"
[[package]]
name = "root"
source = { virtual = "." }
dependencies = [{ name = "numpy", version = "1.26.4" }]

[[package]]
name = "numpy"
version = "1.26.4"
source = { registry = "https://pypi.org/simple" }
"#,
        );
        let locked = LockfileParser::new().read(&path).unwrap();
        let manifest = dir.path().join("pyproject.toml");
        let dep = dependency(
            manifest.clone(),
            "project.dependencies",
            ">=1.20,<2,!=1.24.0",
        );
        assert!(matches!(dep.version_spec, VersionSpec::Complex(_)));
        assert_eq!(
            locked.lookup_dependency(&dep).unwrap().to_string(),
            "1.26.4"
        );
        let dep = dependency(manifest, "project.dependencies", ">=1.20,<2,!=1.26.*");
        assert!(matches!(
            locked.lookup_dependency(&dep),
            Err(UnknownReason::Stale(_))
        ));
    }

    #[test]
    fn a_uv_entry_under_another_project_name_is_not_the_importer() {
        let dir = tempfile::tempdir_in(".").unwrap();
        let path = write_lock(
            dir.path(),
            "uv.lock",
            r#"
[[package]]
name = "old-member"
source = { editable = "packages/member" }
dependencies = [{ name = "numpy", version = "2.1.0" }]

[[package]]
name = "numpy"
version = "2.1.0"
source = { registry = "https://pypi.org/simple" }
"#,
        );
        let manifest = dir.path().join("packages/member/pyproject.toml");
        fs::create_dir_all(manifest.parent().unwrap()).unwrap();
        fs::write(&manifest, "[project]\nname = \"new-member\"\n").unwrap();
        let locked = LockfileParser::new().read(&path).unwrap();
        let dep = dependency(manifest.clone(), "project.dependencies", ">=1");
        assert!(matches!(
            locked.lookup_dependency(&dep),
            Err(UnknownReason::ConsumerMissing(_))
        ));

        fs::write(&manifest, "[project]\nname = \"Old_Member\"\n").unwrap();
        assert_eq!(locked.lookup_dependency(&dep).unwrap().to_string(), "2.1.0");

        fs::write(&manifest, "[project\n").unwrap();
        assert!(matches!(
            locked.lookup_dependency(&dep),
            Err(UnknownReason::UnclearOwnership(_))
        ));
    }

    #[test]
    fn poetry_range_selects_a_unique_pin_or_reports_stale() {
        let dir = tempfile::tempdir_in(".").unwrap();
        let path = write_lock(
            dir.path(),
            "poetry.lock",
            r#"
[[package]]
name = "numpy"
version = "1.26.4"

[[package]]
name = "numpy"
version = "2.1.0"
"#,
        );
        let locked = LockfileParser::new().read(&path).unwrap();
        let manifest = dir.path().join("pyproject.toml");
        let dep = dependency(manifest.clone(), "project.dependencies", "<2");
        assert_eq!(
            locked.lookup_dependency(&dep).unwrap().to_string(),
            "1.26.4"
        );
        let dep = dependency(manifest, "project.dependencies", ">=3");
        assert!(matches!(
            locked.lookup_dependency(&dep),
            Err(UnknownReason::Stale(_))
        ));
    }

    #[test]
    fn test_parse_uv_lock() {
        let lock_content = r#"
version = 1

[[package]]
name = "project"
source = { virtual = "." }
dependencies = [{ name = "requests" }, { name = "numpy" }, { name = "flask" }]

[[package]]
name = "requests"
version = "2.31.0"
source = { registry = "https://pypi.org/simple" }

[[package]]
name = "numpy"
version = "1.24.3"
source = { registry = "https://pypi.org/simple" }

[[package]]
name = "flask"
version = "2.3.0"
source = { registry = "https://pypi.org/simple" }
"#;

        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(lock_content.as_bytes()).unwrap();
        let path = temp_file.path().to_path_buf();

        let parser = LockfileParser::new();
        let versions = parser.parse_toml_lock(&path, "uv.lock").unwrap().versions;

        assert_eq!(versions.len(), 3);
        assert_eq!(versions.get("requests").unwrap().to_string(), "2.31.0");
        assert_eq!(versions.get("numpy").unwrap().to_string(), "1.24.3");
        assert_eq!(versions.get("flask").unwrap().to_string(), "2.3.0");
    }

    #[test]
    fn test_parse_poetry_lock() {
        let lock_content = r#"
[[package]]
name = "requests"
version = "2.31.0"
description = "Python HTTP for Humans."

[package.dependencies]
urllib3 = ">=1.21.1,<3"

[[package]]
name = "Django"
version = "4.2.0"
description = "A high-level Python Web framework"
"#;

        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(lock_content.as_bytes()).unwrap();
        let path = temp_file.path().to_path_buf();

        let parser = LockfileParser::new();
        let versions = parser
            .parse_toml_lock(&path, "poetry.lock")
            .unwrap()
            .versions;

        assert_eq!(versions.len(), 2);
        assert_eq!(versions.get("requests").unwrap().to_string(), "2.31.0");
        assert_eq!(versions.get("django").unwrap().to_string(), "4.2.0");
    }

    #[test]
    fn test_parse_pdm_lock() {
        let lock_content = r#"
[[package]]
name = "click"
version = "8.1.3"
dependencies = ["colorama; platform_system == \"Windows\""]

[[package]]
name = "Flask"
version = "2.3.0"
"#;

        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(lock_content.as_bytes()).unwrap();
        let path = temp_file.path().to_path_buf();

        let parser = LockfileParser::new();
        let versions = parser.parse_toml_lock(&path, "pdm.lock").unwrap().versions;

        assert_eq!(versions.len(), 2);
        assert_eq!(versions.get("click").unwrap().to_string(), "8.1.3");
        assert_eq!(versions.get("flask").unwrap().to_string(), "2.3.0");
    }

    #[test]
    fn pylock_packages_array_is_read() {
        let lock_content = r#"
lock-version = "1.0"

[[packages]]
name = "attrs"
version = "25.1.0"
index = "https://pypi.org/simple"
"#;
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(lock_content.as_bytes()).unwrap();

        let versions = LockfileParser::new()
            .parse_toml_lock(temp_file.path(), "pylock.toml")
            .unwrap()
            .versions;
        assert_eq!(versions.get("attrs").unwrap().to_string(), "25.1.0");
    }

    #[test]
    fn every_discoverable_lockfile_can_be_parsed() {
        let parser = LockfileParser::new();
        let temp_dir = tempfile::tempdir().unwrap();

        for name in LOCK_FILES {
            // Every discoverable name must have a parse arm. The content below is
            // an empty but valid document in each format, so the only way this
            // errors is a missing arm.
            let path = write_lock(temp_dir.path(), name, "");
            assert!(
                parser.parse(&path).is_ok(),
                "parse refused discoverable lock file {name}"
            );
        }
    }

    #[test]
    fn test_find_and_parse() {
        let temp_dir = tempfile::tempdir().unwrap();
        write_lock(
            temp_dir.path(),
            "poetry.lock",
            "[[package]]\nname = \"requests\"\nversion = \"2.31.0\"\n",
        );

        let versions = LockfileParser::new()
            .find_and_parse(temp_dir.path())
            .unwrap()
            .unwrap();

        assert_eq!(versions.versions.len(), 1);
        assert_eq!(versions.lookup("requests").unwrap().to_string(), "2.31.0");
    }

    #[test]
    fn empty_lock_is_present_but_cannot_prove_a_version() {
        let dir = tempfile::tempdir().unwrap();
        write_lock(dir.path(), "uv.lock", "version = 1\n");
        let locked = LockfileParser::new()
            .find_and_parse(dir.path())
            .unwrap()
            .unwrap();

        assert!(matches!(
            locked.lookup("requests"),
            Err(UnknownReason::EdgeMissing(_))
        ));
    }

    #[test]
    fn test_find_and_parse_no_lockfile() {
        let temp_dir = tempfile::tempdir().unwrap();

        let versions = LockfileParser::new()
            .find_and_parse(temp_dir.path())
            .unwrap();

        assert!(versions.is_none());
    }

    #[test]
    fn a_lock_file_one_directory_down_is_found() {
        let temp_dir = tempfile::tempdir().unwrap();
        let nested = temp_dir.path().join("src");
        fs::create_dir(&nested).unwrap();
        write_lock(
            &nested,
            "poetry.lock",
            "[[package]]\nname = \"requests\"\nversion = \"2.31.0\"\n",
        );

        let versions = LockfileParser::new()
            .find_and_parse(temp_dir.path())
            .unwrap()
            .unwrap();
        assert_eq!(versions.lookup("requests").unwrap().to_string(), "2.31.0");
    }

    #[test]
    fn a_sibling_distributions_lock_file_is_not_borrowed() {
        let temp_dir = tempfile::tempdir().unwrap();
        let sibling = temp_dir.path().join("other-project");
        fs::create_dir(&sibling).unwrap();
        write_lock(&sibling, "pyproject.toml", "[project]\nname = \"other\"\n");
        write_lock(
            &sibling,
            "poetry.lock",
            "[[package]]\nname = \"requests\"\nversion = \"2.31.0\"\n",
        );

        let versions = LockfileParser::new()
            .find_and_parse(temp_dir.path())
            .unwrap();
        assert!(versions.is_none());
    }

    // The gate has to recognise every manifest shape the detector does. A
    // sibling declared only through `requirements-dev.txt` or
    // `environment.yaml` is still a separate distribution.
    #[test]
    fn a_sibling_declared_by_a_requirements_variant_is_not_borrowed() {
        for manifest in ["requirements-dev.txt", "environment.yaml"] {
            let temp_dir = tempfile::tempdir().unwrap();
            let sibling = temp_dir.path().join("other-project");
            fs::create_dir(&sibling).unwrap();
            write_lock(&sibling, manifest, "");
            write_lock(
                &sibling,
                "poetry.lock",
                "[[package]]\nname = \"requests\"\nversion = \"2.31.0\"\n",
            );

            let versions = LockfileParser::new()
                .find_and_parse(temp_dir.path())
                .unwrap();
            assert!(versions.is_none(), "{manifest} did not gate the descent");
        }
    }

    #[test]
    fn virtualenvs_are_not_searched() {
        let temp_dir = tempfile::tempdir().unwrap();
        let venv = temp_dir.path().join(".venv");
        fs::create_dir(&venv).unwrap();
        write_lock(
            &venv,
            "poetry.lock",
            "[[package]]\nname = \"requests\"\nversion = \"2.31.0\"\n",
        );

        let versions = LockfileParser::new()
            .find_and_parse(temp_dir.path())
            .unwrap();
        assert!(versions.is_none());
    }

    #[test]
    fn pipfile_lock_is_ignored_by_discovery_and_rejected_by_reader() {
        let dir = tempfile::tempdir().unwrap();
        write_lock(dir.path(), "Pipfile", "[packages]\nrequests = \"*\"\n");
        let lock = write_lock(dir.path(), "Pipfile.lock", "{}");

        let parser = LockfileParser::new();
        assert!(parser.find_and_parse(dir.path()).unwrap().is_none());
        assert_eq!(
            parser.parse(&lock).unwrap_err().to_string(),
            "Unsupported lock file: Pipfile.lock"
        );
    }

    #[test]
    fn conda_lock_ignores_conda_records_and_rejects_disagreeing_pip_pins() {
        let temp_dir = tempfile::tempdir().unwrap();
        write_lock(
            temp_dir.path(),
            "conda-lock.yml",
            r"version: 1
package:
  - name: requests
    manager: conda
    version: 9.0
    platform: linux-64
  - name: requests
    manager: pip
    version: 2.31.0
    platform: linux-64
    url: https://files.pythonhosted.org/requests.whl
  - name: numpy
    manager: pip
    version: 1.24.3
    platform: linux-64
    url: https://files.pythonhosted.org/numpy-linux.whl
  - name: numpy
    manager: pip
    version: 1.24.4
    platform: osx-64
    url: https://files.pythonhosted.org/numpy-mac.whl
",
        );

        let versions = LockfileParser::new()
            .find_and_parse(temp_dir.path())
            .unwrap()
            .unwrap();
        assert_eq!(versions.lookup("requests").unwrap().to_string(), "2.31.0");
        assert!(matches!(
            versions.lookup("numpy"),
            Err(UnknownReason::Ambiguous(_))
        ));
        let dep = dependency(temp_dir.path().join("environment.yml"), "dependencies", "*");
        assert!(matches!(
            versions.lookup_dependency(&dep),
            Err(UnknownReason::EdgeMissing(_))
        ));
    }

    #[test]
    fn conda_lock_yaml_is_discovered_after_yml() {
        let temp_dir = tempfile::tempdir().unwrap();
        let dir = temp_dir.path();
        write_lock(
            dir,
            "conda-lock.yaml",
            "package:\n  - name: numpy\n    version: 1.24.4\n    manager: pip\n    url: https://files.pythonhosted.org/numpy.whl\n",
        );

        let parser = LockfileParser::new();
        let versions = parser.find_and_parse(dir).unwrap().unwrap();
        assert_eq!(versions.lookup("numpy").unwrap().to_string(), "1.24.4");

        write_lock(
            dir,
            "conda-lock.yml",
            "package:\n  - name: numpy\n    version: 1.24.3\n    manager: pip\n    url: https://files.pythonhosted.org/numpy.whl\n",
        );
        let versions = parser.find_and_parse(dir).unwrap().unwrap();
        assert_eq!(versions.lookup("numpy").unwrap().to_string(), "1.24.3");
    }

    #[test]
    fn pinned_requirements_lock_is_read() {
        let temp_dir = tempfile::tempdir().unwrap();
        write_lock(
            temp_dir.path(),
            "requirements.lock",
            "# generated by rye\n-e file:.\nrequests==2.31.0\nflask==2.3.0  # via -r\nunpinned>=1.0\n",
        );

        let versions = LockfileParser::new()
            .find_and_parse(temp_dir.path())
            .unwrap()
            .unwrap();
        assert_eq!(versions.lookup("requests").unwrap().to_string(), "2.31.0");
        assert_eq!(versions.lookup("flask").unwrap().to_string(), "2.3.0");
        assert!(matches!(
            versions.lookup("unpinned"),
            Err(UnknownReason::EdgeMissing(_))
        ));
    }

    #[test]
    fn hashed_requirements_lock_is_read() {
        let temp_dir = tempfile::tempdir().unwrap();
        write_lock(
            temp_dir.path(),
            "requirements.lock",
            r"# generated by pip-compile
--index-url https://pypi.org/simple
Requests[security]==2.31.0 \
    --hash=sha256:abc \
    --hash=sha256:def
    # via -r requirements.in
Flask==2.3.0 --hash=sha256:ghi  # via -r requirements.in
unpinned>=1.0 --hash=sha256:jkl
",
        );

        let versions = LockfileParser::new()
            .find_and_parse(temp_dir.path())
            .unwrap()
            .unwrap();
        assert_eq!(versions.versions.len(), 2);
        assert_eq!(versions.lookup("requests").unwrap().to_string(), "2.31.0");
        assert_eq!(versions.lookup("flask").unwrap().to_string(), "2.3.0");
    }

    #[test]
    fn an_uv_range_without_an_edge_does_not_prove_a_pin() {
        let lock_content = r#"
version = 1

[[package]]
name = "myproject"
version = "0.1.0"
source = { editable = "." }

[package.metadata]
requires-dist = [{ name = "numpy", specifier = "<2" }]

[[package]]
name = "numpy"
version = "1.26.4"
source = { registry = "https://pypi.org/simple" }

[[package]]
name = "numpy"
version = "2.1.0"
source = { registry = "https://pypi.org/simple" }
"#;
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(lock_content.as_bytes()).unwrap();

        let versions = LockfileParser::new()
            .parse_toml_lock(temp_file.path(), "uv.lock")
            .unwrap();
        assert!(matches!(
            versions.lookup("numpy"),
            Err(UnknownReason::EdgeMissing(_))
        ));
    }

    #[test]
    fn the_root_resolved_edge_beats_a_newer_fork_in_range() {
        let lock_content = r#"
version = 1

[[package]]
name = "myproject"
version = "0.1.0"
source = { virtual = "." }
dependencies = [{ name = "numpy", version = "1.26.4" }]

[package.metadata]
requires-dist = [{ name = "numpy", specifier = ">=1.26" }]

[[package]]
name = "numpy"
version = "1.26.4"
source = { registry = "https://pypi.org/simple" }

[[package]]
name = "numpy"
version = "2.1.0"
source = { registry = "https://pypi.org/simple" }
"#;
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(lock_content.as_bytes()).unwrap();

        let versions = LockfileParser::new()
            .parse_toml_lock(temp_file.path(), "uv.lock")
            .unwrap()
            .versions;
        // Highest-satisfying alone would report 2.1.0.
        assert_eq!(versions.get("numpy").unwrap().to_string(), "1.26.4");
    }

    #[test]
    fn competing_package_records_are_ambiguous() {
        let lock_content = r#"
[[package]]
name = "numpy"
version = "1.26.4"

[[package]]
name = "numpy"
version = "1.24.3"
"#;
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(lock_content.as_bytes()).unwrap();

        let versions = LockfileParser::new()
            .parse_toml_lock(temp_file.path(), "poetry.lock")
            .unwrap();
        assert!(matches!(
            versions.lookup("numpy"),
            Err(UnknownReason::Ambiguous(_))
        ));
    }

    #[test]
    fn unreadable_versions_are_skipped_and_the_rest_survive() {
        let lock_content = r#"
[[package]]
name = "broken"
version = 123

[[package]]
name = "fine"
version = "1.2.3"
"#;
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(lock_content.as_bytes()).unwrap();

        let versions = LockfileParser::new()
            .parse_toml_lock(temp_file.path(), "poetry.lock")
            .unwrap();
        assert!(matches!(
            versions.lookup("broken"),
            Err(UnknownReason::UnreadableEntry(_))
        ));
        assert_eq!(versions.lookup("fine").unwrap().to_string(), "1.2.3");
    }

    #[test]
    fn names_are_normalized_the_same_way_as_the_manifest_parsers() {
        let lock_content = r#"
[[package]]
name = "Typing_Extensions"
version = "4.12.2"
"#;
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(lock_content.as_bytes()).unwrap();

        let versions = LockfileParser::new()
            .parse_toml_lock(temp_file.path(), "poetry.lock")
            .unwrap()
            .versions;
        assert_eq!(
            versions
                .get(&pep508::normalize_name("typing-extensions"))
                .unwrap()
                .to_string(),
            "4.12.2"
        );
    }

    #[test]
    fn a_dotted_lock_entry_keys_as_its_pep_503_name() {
        // Lock files write the distribution name in whatever form the resolver
        // recorded. `zope.interface` and `zope-interface` are the same
        // distribution and must land on the key the manifest parser produces,
        // or the dependency reports as uninstalled.
        let lock_content = r#"
[[package]]
name = "zope.interface"
version = "6.1"

[[package]]
name = "ruamel.yaml.clib"
version = "0.2.8"
"#;
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(lock_content.as_bytes()).unwrap();

        let versions = LockfileParser::new()
            .parse_toml_lock(temp_file.path(), "poetry.lock")
            .unwrap()
            .versions;
        assert_eq!(versions.get("zope-interface").unwrap().to_string(), "6.1");
        assert_eq!(
            versions.get("ruamel-yaml-clib").unwrap().to_string(),
            "0.2.8"
        );
    }
}
