use super::pep508;
use super::requirement_lines::{logical_lines, strip_comment, strip_hashes};
use super::{Dependency, DependencyParser};
use anyhow::{Context, Result};
use check_updates_core::manifest::{ManifestSource, substring_span};
use check_updates_core::types::Source;
use check_updates_core::unchecked::{Unchecked, UncheckedClass};
use check_updates_core::version::RequirementSyntax;
use std::borrow::Cow;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

/// How many levels of `-r` / `-c` includes to follow before giving up. Deep
/// requirement trees are rare; a cycle is not, and the visited set already
/// catches those, so this is a belt-and-braces bound on pathological input.
const MAX_INCLUDE_DEPTH: usize = 16;

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
pub enum IncludeKind {
    Requirement,
    Constraint,
}

/// Parsed declarations and explicit include roles, keyed by canonical target.
#[derive(Default)]
pub struct ParsedRequirements {
    pub dependencies: Vec<Dependency>,
    pub unchecked: Vec<Unchecked>,
    pub includes: HashSet<(PathBuf, IncludeKind)>,
    index_options: IndexOptions,
}

#[derive(Default)]
pub(crate) struct IndexOptions {
    alternate: bool,
    ambiguous: bool,
}

impl IndexOptions {
    pub(crate) fn observe(&mut self, line: &str) {
        let (flag, value) = line
            .split_once(|ch: char| ch == '=' || ch.is_whitespace())
            .map_or((line, ""), |(flag, value)| (flag, value.trim()));
        if line.starts_with("-f") && !line.starts_with("--") {
            self.observe_flag("-f", "");
        } else if let Some(value) = flag.strip_prefix("-i").filter(|value| !value.is_empty()) {
            self.observe_flag("-i", value);
        } else {
            self.observe_flag(flag, value);
        }
    }

    pub(crate) fn observe_flag(&mut self, flag: &str, value: &str) {
        match flag {
            "--no-index" | "--extra-index-url" | "--find-links" | "-f" => self.ambiguous = true,
            "--index-url" | "-i" => self.alternate |= !super::is_pypi_index(value),
            _ => {}
        }
    }

    pub(crate) fn source(&self) -> Source {
        if self.ambiguous {
            Source::AmbiguousRegistry
        } else if self.alternate {
            Source::AlternateRegistry
        } else {
            Source::PyPi
        }
    }
}

/// Parser for requirements.txt files
pub struct RequirementsParser;

impl Default for RequirementsParser {
    fn default() -> Self {
        Self::new()
    }
}

impl RequirementsParser {
    pub fn new() -> Self {
        Self
    }

    /// Read index options with their requirements and constraints includes.
    /// Process-wide pip configuration and flags from a previous install are
    /// outside the source evidence supplied by this file tree. `pip.conf` and
    /// `PIP_*` variables in pcu's own environment are not read: a requirements
    /// file may be installed by pip or by uv, each with its own settings.
    pub fn parse_with_includes(&self, path: &Path) -> Result<ParsedRequirements> {
        // Project discovery supplies top-level requirements files. Use the
        // directory of the supplied path, even when the file is a symlink.
        let project = parent_dir(path)
            .canonicalize()
            .with_context(|| format!("Failed to resolve requirements directory for {path:?}"))?;
        let canonical = path
            .canonicalize()
            .with_context(|| format!("Failed to resolve requirements file: {path:?}"))?;
        let mut parsed = ParsedRequirements::default();
        if !canonical.starts_with(&project) {
            parsed.unchecked.push(Unchecked::new(
                path,
                "",
                "requirements file",
                path.to_string_lossy(),
                UncheckedClass::UnsupportedSource,
                "requirements file is outside the project directory",
            ));
            return Ok(parsed);
        }

        Self::parse_into(
            path,
            &canonical,
            &project,
            IncludeKind::Requirement,
            &mut HashSet::new(),
            &mut parsed,
            0,
        )?;
        let source = parsed.index_options.source();
        for dep in &mut parsed.dependencies {
            if dep.source == Source::PyPi {
                dep.source = source.clone();
            }
        }
        Ok(parsed)
    }

    /// Follow includes and append declarations read in requirement mode.
    fn parse_into(
        path: &Path,
        canonical: &Path,
        project: &Path,
        kind: IncludeKind,
        visited: &mut HashSet<(PathBuf, IncludeKind)>,
        parsed: &mut ParsedRequirements,
        depth: usize,
    ) -> Result<()> {
        // Canonical identity makes `a.txt` and `./a.txt` the same node and
        // terminates mutual includes.
        // A file can be included in both modes, with different results.
        // Root mode is implicit. An include records its role even if a
        // previous visit already walked the target in that mode.
        if depth > 0 {
            parsed.includes.insert((canonical.to_path_buf(), kind));
        }
        if !visited.insert((canonical.to_path_buf(), kind)) {
            return Ok(());
        }

        let content = fs::read_to_string(canonical)
            .with_context(|| format!("Failed to read requirements file: {path:?}"))?;

        let source = ManifestSource::new(canonical, &content);
        for logical in logical_lines(&content) {
            let body = strip_comment(&logical.text).trim();
            if body.is_empty() {
                continue;
            }

            let label = || format!("line {}", logical.line_number);
            let unchecked =
                |class, reason: &str| Unchecked::new(path, "", &label(), body, class, reason);

            if let Some((include, nested_kind)) = include_target(body) {
                if depth >= MAX_INCLUDE_DEPTH {
                    parsed.unchecked.push(unchecked(
                        UncheckedClass::IncludeDepthLimit,
                        "requirements include depth limit reached",
                    ));
                } else {
                    let included = parent_dir(path).join(include);
                    match included.canonicalize() {
                        Ok(target) if !target.starts_with(project) => {
                            parsed.unchecked.push(unchecked(
                                UncheckedClass::UnreadableInclude,
                                "included requirements path is outside the project directory",
                            ));
                        }
                        Ok(target) if target.is_file() => Self::parse_into(
                            &included,
                            &target,
                            project,
                            nested_kind,
                            visited,
                            parsed,
                            depth + 1,
                        )?,
                        _ => parsed.unchecked.push(unchecked(
                            UncheckedClass::UnreadableInclude,
                            "included requirements path could not be resolved to a file",
                        )),
                    }
                }
                continue;
            }

            parsed.index_options.observe(body);

            // Constraints limit pip's resolver without requesting an install.
            // Leave them out of pcu's dependency checks and update candidates.
            // Explicit nested includes above take their mode from their own flag.
            if kind == IncludeKind::Constraint {
                continue;
            }

            if body.starts_with('-') {
                if pep508::is_editable(body) {
                    parsed.unchecked.push(unchecked(
                        UncheckedClass::UnsupportedSource,
                        "editable install",
                    ));
                } else if matches!(body, "-r" | "--requirement" | "-c" | "--constraint") {
                    parsed.unchecked.push(unchecked(
                        UncheckedClass::InvalidDeclaration,
                        "include has no target",
                    ));
                }
                continue;
            }

            // `--hash=sha256:...` arrives as a continuation of the requirement
            // itself once physical lines are joined; strip it before parsing so
            // it is not mistaken for trailing garbage.
            let requirement = if check_updates_core::types::has_pip_hash(body) {
                Cow::Owned(strip_hashes(body))
            } else {
                Cow::Borrowed(body)
            };
            if requirement.is_empty() {
                continue;
            }

            let (req, package_source) = match pep508::parse_declaration(&requirement) {
                Ok(declaration) => declaration,
                Err((class, reason)) => {
                    parsed.unchecked.push(unchecked(class, reason));
                    continue;
                }
            };

            let location = req
                .specifier_span
                .clone()
                .and_then(|span| {
                    let base = substring_span(&logical.text, &requirement)?.start;
                    logical.source_span(base + span.start..base + span.end)
                })
                .and_then(|span| source.as_ref()?.locate(span, RequirementSyntax::Python))
                .or_else(|| source.as_ref()?.identify(logical.declaration_span()?));

            // Two entries for the same distribution under different markers
            // (`pkg==1.0; python_version<'3.8'` and `pkg==2.0` otherwise) are
            // distinct requirements on distinct lines. Both are kept so each
            // can be reported and rewritten where it actually lives.
            parsed.dependencies.push(Dependency {
                name: req.normalized_name(),
                version_spec: req.version_spec(),
                source_file: path.to_path_buf(),
                line_number: Some(logical.line_number),
                location,
                // Retain per-requirement options for rewrite eligibility.
                original_line: body.to_string(),
                manifest_key: None,
                source: package_source,
                // requirements.txt is a flat list; there is no section to scope to.
                section: None,
            });
        }

        Ok(())
    }
}

fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

/// The target and mode of a requirements or constraints include.
fn include_target(line: &str) -> Option<(&str, IncludeKind)> {
    for (short, long, kind) in [
        ("-r", "--requirement", IncludeKind::Requirement),
        ("-c", "--constraint", IncludeKind::Constraint),
    ] {
        // Long flags need a separator. Short flags also accept attached paths.
        let rest = line
            .strip_prefix(long)
            .and_then(|rest| {
                rest.strip_prefix('=')
                    .or_else(|| rest.strip_prefix(char::is_whitespace))
            })
            .or_else(|| {
                line.strip_prefix(short)
                    .filter(|rest| !rest.trim_start().starts_with('-'))
            });
        if let Some(target) = rest.map(str::trim).filter(|target| !target.is_empty()) {
            return Some((target, kind));
        }
    }

    None
}

impl DependencyParser for RequirementsParser {
    fn parse(&self, path: &Path) -> Result<Vec<Dependency>> {
        Ok(self.parse_with_includes(path)?.dependencies)
    }

    fn can_parse(&self, path: &Path) -> bool {
        path.file_name()
            .and_then(|n| n.to_str())
            .map(|n| n.starts_with("requirements") && n.ends_with(".txt"))
            .unwrap_or(false)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use check_updates_core::VersionSpec;
    use std::io::Write;
    use tempfile::{NamedTempFile, TempDir};

    #[test]
    fn test_parse_simple_package() {
        let mut file = NamedTempFile::new().unwrap();
        writeln!(file, "requests==2.28.0").unwrap();
        writeln!(file, "numpy>=1.24.0").unwrap();
        writeln!(file, "flask").unwrap();

        let parser = RequirementsParser::new();
        let deps = parser.parse(file.path()).unwrap();

        assert_eq!(deps.len(), 3);
        assert_eq!(deps[0].name, "requests");
        assert!(matches!(deps[0].version_spec, VersionSpec::Pinned(_)));
        assert_eq!(deps[1].name, "numpy");
        assert!(matches!(deps[1].version_spec, VersionSpec::Minimum(_)));
        assert_eq!(deps[2].name, "flask");
        assert!(matches!(deps[2].version_spec, VersionSpec::Any));
    }

    #[test]
    fn test_parse_with_extras() {
        let mut file = NamedTempFile::new().unwrap();
        writeln!(file, "requests[security]>=2.0.0").unwrap();
        writeln!(file, "celery[redis,msgpack]==5.2.0").unwrap();

        let parser = RequirementsParser::new();
        let deps = parser.parse(file.path()).unwrap();

        assert_eq!(deps.len(), 2);
        assert_eq!(deps[0].name, "requests");
        assert!(matches!(deps[0].version_spec, VersionSpec::Minimum(_)));
        assert_eq!(deps[1].name, "celery");
        assert!(matches!(deps[1].version_spec, VersionSpec::Pinned(_)));
    }

    #[test]
    fn test_parse_with_comments() {
        let mut file = NamedTempFile::new().unwrap();
        writeln!(file, "# This is a comment").unwrap();
        writeln!(file, "requests==2.28.0  # inline comment").unwrap();
        writeln!(file).unwrap();
        writeln!(file, "numpy>=1.24.0").unwrap();

        let parser = RequirementsParser::new();
        let deps = parser.parse(file.path()).unwrap();

        assert_eq!(deps.len(), 2);
        assert_eq!(deps[0].name, "requests");
        assert_eq!(deps[1].name, "numpy");
    }

    #[test]
    fn test_parse_with_environment_markers() {
        let mut file = NamedTempFile::new().unwrap();
        writeln!(file, "dataclasses>=0.6; python_version < '3.7'").unwrap();
        writeln!(file, "typing-extensions>=3.7; python_version >= '3.8'").unwrap();

        let parser = RequirementsParser::new();
        let deps = parser.parse(file.path()).unwrap();

        assert_eq!(deps.len(), 2);
        assert_eq!(deps[0].name, "dataclasses");
        assert_eq!(deps[1].name, "typing-extensions");
    }

    #[test]
    fn reports_unchecked_requirements_and_includes() {
        let dir = tempfile::tempdir_in(".").unwrap();
        let path = dir.path().join("requirements.txt");
        fs::write(
            &path,
            "requests==2.0\n-e ./local\nhttps://example.invalid/pkg.whl\ninvalid requirement\n-r missing.txt\n-r level-1.txt\n",
        )
        .unwrap();
        for depth in 1..=MAX_INCLUDE_DEPTH {
            fs::write(
                dir.path().join(format!("level-{depth}.txt")),
                format!("-r level-{}.txt\n", depth + 1),
            )
            .unwrap();
        }

        let parsed = RequirementsParser::new()
            .parse_with_includes(&path)
            .unwrap();
        assert_eq!(parsed.dependencies.len(), 1);
        let classes: Vec<_> = parsed.unchecked.iter().map(|entry| entry.class).collect();
        assert_eq!(
            classes,
            [
                UncheckedClass::UnsupportedSource,
                UncheckedClass::UnsupportedSource,
                UncheckedClass::InvalidDeclaration,
                UncheckedClass::UnreadableInclude,
                UncheckedClass::IncludeDepthLimit,
            ],
        );
    }

    #[test]
    fn test_parse_skip_directives() {
        let mut file = NamedTempFile::new().unwrap();
        writeln!(file, "--index-url https://pypi.org/simple").unwrap();
        writeln!(file, "-e .").unwrap();
        writeln!(file, "--find-links ./wheels").unwrap();
        writeln!(file, "requests==2.28.0").unwrap();

        let parser = RequirementsParser::new();
        let deps = parser.parse(file.path()).unwrap();

        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0].name, "requests");
    }

    #[test]
    fn test_parse_complex_version_specs() {
        let mut file = NamedTempFile::new().unwrap();
        writeln!(file, "django>=2.0,<3.0").unwrap();
        writeln!(file, "pytest~=7.0").unwrap();
        writeln!(file, "click!=8.0.0").unwrap();

        let parser = RequirementsParser::new();
        let deps = parser.parse(file.path()).unwrap();

        assert_eq!(deps.len(), 3);
        assert_eq!(deps[0].name, "django");
        assert!(matches!(deps[0].version_spec, VersionSpec::Range { .. }));
        assert_eq!(deps[1].name, "pytest");
        assert_eq!(deps[2].name, "click");
    }

    /// An operator-list scan names this package `django<3.0,`.
    #[test]
    fn test_reversed_range_does_not_corrupt_the_name() {
        let mut file = NamedTempFile::new().unwrap();
        writeln!(file, "django<3.0,>=2.0").unwrap();
        writeln!(file, "pkg>1.0,<=2.0").unwrap();

        let parser = RequirementsParser::new();
        let deps = parser.parse(file.path()).unwrap();

        assert_eq!(deps.len(), 2);
        assert_eq!(deps[0].name, "django");
        assert_eq!(deps[1].name, "pkg");
    }

    #[test]
    fn test_line_numbers() {
        let mut file = NamedTempFile::new().unwrap();
        writeln!(file, "# Comment line").unwrap();
        writeln!(file, "requests==2.28.0").unwrap();
        writeln!(file).unwrap();
        writeln!(file, "numpy>=1.24.0").unwrap();

        let parser = RequirementsParser::new();
        let deps = parser.parse(file.path()).unwrap();

        assert_eq!(deps.len(), 2);
        assert_eq!(deps[0].line_number, Some(2));
        assert_eq!(deps[1].line_number, Some(4));
    }

    /// A `\` continuation used to leave the backslash inside the
    /// version string. The joined line parses, and the recorded line number is
    /// where the requirement starts.
    #[test]
    fn test_line_continuations_are_joined() {
        let mut file = NamedTempFile::new().unwrap();
        writeln!(file, "requests==2.28.0 \\").unwrap();
        writeln!(file, "    --hash=sha256:abc \\").unwrap();
        writeln!(file, "    --hash=sha256:def").unwrap();

        let parser = RequirementsParser::new();
        let deps = parser.parse(file.path()).unwrap();

        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0].name, "requests");
        assert_eq!(deps[0].line_number, Some(1));
        assert!(matches!(deps[0].version_spec, VersionSpec::Pinned(_)));
    }

    #[test]
    fn only_requirement_hash_options_block_rewrites() {
        use check_updates_core::types::UpdateBlocker;

        let mut file = NamedTempFile::new().unwrap();
        writeln!(file, "requests==2.28.0 --hash=sha256:abc").unwrap();
        writeln!(file, "numpy==1.24.0 # --hash=sha256:def").unwrap();
        let deps = RequirementsParser::new().parse(file.path()).unwrap();

        assert_eq!(deps.len(), 2);
        assert_eq!(
            deps[0].declaration_blocker(),
            Some(UpdateBlocker::HashPinned)
        );
        assert_eq!(deps[1].declaration_blocker(), None);
    }

    /// `#egg=` fragments used to be truncated by a first-`#` cut.
    #[test]
    fn test_url_requirements_are_not_turned_into_package_names() {
        let mut file = NamedTempFile::new().unwrap();
        writeln!(file, "https://example.com/pkg-1.0.whl").unwrap();
        writeln!(file, "mypkg @ git+https://github.com/o/r.git#egg=mypkg").unwrap();
        writeln!(file, "requests==2.28.0").unwrap();

        let parser = RequirementsParser::new();
        let deps = parser.parse(file.path()).unwrap();

        assert_eq!(deps.len(), 2);
        assert_eq!(deps[0].name, "mypkg");
        assert_eq!(deps[0].source, Source::Direct);
        assert_eq!(deps[1].name, "requests");
    }

    /// `-r` includes are followed, and each dependency keeps the file
    /// it actually lives in so the updater rewrites the right one.
    #[test]
    fn test_includes_are_followed() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("base.txt"), "requests==2.28.0\n").unwrap();
        fs::write(
            dir.path().join("requirements.txt"),
            "-r base.txt\nnumpy>=1.24.0\n",
        )
        .unwrap();

        let parser = RequirementsParser::new();
        let deps = parser.parse(&dir.path().join("requirements.txt")).unwrap();

        assert_eq!(deps.len(), 2);
        let requests = deps.iter().find(|d| d.name == "requests").unwrap();
        assert!(requests.source_file.ends_with("base.txt"));
        assert_eq!(requests.line_number, Some(1));
        let numpy = deps.iter().find(|d| d.name == "numpy").unwrap();
        assert!(numpy.source_file.ends_with("requirements.txt"));
        assert_eq!(numpy.line_number, Some(2));
    }

    #[test]
    fn skips_external_requirement_and_constraint_includes() {
        let dir = tempfile::tempdir_in(".").unwrap();
        let project = dir.path().join("project");
        let shared = dir.path().join("project-shared");
        fs::create_dir_all(project.join("nested")).unwrap();
        fs::create_dir(&shared).unwrap();
        let outside = shared.join("base.txt");
        fs::write(&outside, "external==1.0\n").unwrap();
        fs::write(shared.join("constraints.txt"), "--no-index\n-r base.txt\n").unwrap();
        fs::write(project.join("base.txt"), "internal==1.0\n").unwrap();
        fs::write(project.join("nested/dev.txt"), "-r ../base.txt\n").unwrap();
        let root = project.join("requirements.txt");
        let absolute_target = outside.canonicalize().unwrap();
        fs::write(
            &root,
            format!(
                "-r {}\n-c ../project-shared/constraints.txt\n-r nested/dev.txt\n",
                absolute_target.display()
            ),
        )
        .unwrap();

        let parsed = RequirementsParser::new()
            .parse_with_includes(&root)
            .unwrap();
        assert_eq!(parsed.dependencies.len(), 1);
        assert_eq!(parsed.dependencies[0].name, "internal");
        assert_eq!(parsed.dependencies[0].source, Source::PyPi);
        assert_eq!(parsed.includes.len(), 2);
        assert_eq!(parsed.unchecked.len(), 2);
        for (entry, label) in parsed.unchecked.iter().zip(["line 1", "line 2"]) {
            assert_eq!(entry.file, root);
            assert_eq!(entry.key, label);
            assert_eq!(entry.class, UncheckedClass::UnreadableInclude);
            assert_eq!(
                entry.reason,
                "included requirements path is outside the project directory"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn skips_external_symlinks_as_includes_and_discovered_roots() {
        let dir = tempfile::tempdir_in(".").unwrap();
        let project = dir.path().join("project");
        fs::create_dir(&project).unwrap();
        fs::write(dir.path().join("shared.txt"), "external==1.0\n").unwrap();
        let link = project.join("requirements-shared.txt");
        std::os::unix::fs::symlink("../shared.txt", &link).unwrap();
        let root = project.join("requirements.txt");
        fs::write(&root, "-r requirements-shared.txt\n").unwrap();

        let parser = RequirementsParser::new();
        let parsed = parser.parse_with_includes(&root).unwrap();
        assert!(parsed.dependencies.is_empty());
        assert!(parsed.includes.is_empty());
        assert_eq!(parsed.unchecked.len(), 1);
        assert_eq!(parsed.unchecked[0].class, UncheckedClass::UnreadableInclude);

        let parsed = parser.parse_with_includes(&link).unwrap();
        assert!(parsed.dependencies.is_empty());
        assert_eq!(parsed.unchecked.len(), 1);
        assert_eq!(parsed.unchecked[0].class, UncheckedClass::UnsupportedSource);
    }

    #[test]
    fn test_constraint_includes_only_emit_explicit_requirements() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("requirements.txt");
        fs::write(
            &root,
            "-c shared.txt\n--constraint=constraints.txt\n-rshared.txt\nrequests>=2.0\n",
        )
        .unwrap();
        fs::write(dir.path().join("shared.txt"), "numpy==1.24.0\n").unwrap();
        fs::write(
            dir.path().join("constraints.txt"),
            "requests==2.28.0\n--constraint nested.txt\n--requirement=base.txt\n",
        )
        .unwrap();
        fs::write(dir.path().join("nested.txt"), "flask==2.0.0\n").unwrap();
        fs::write(dir.path().join("base.txt"), "pytest==7.0.0\n").unwrap();

        let deps = RequirementsParser::new().parse(&root).unwrap();
        let names: Vec<_> = deps.iter().map(|dep| dep.name.as_str()).collect();
        assert_eq!(names, ["pytest", "numpy", "requests"]);
        assert_eq!(deps[2].source_file, root);
        assert!(matches!(deps[2].version_spec, VersionSpec::Minimum(_)));
    }

    #[test]
    fn test_include_cycles_terminate() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("a.txt"), "-r b.txt\nrequests==2.28.0\n").unwrap();
        fs::write(dir.path().join("b.txt"), "-r a.txt\nnumpy>=1.24.0\n").unwrap();

        let parser = RequirementsParser::new();
        let deps = parser.parse(&dir.path().join("a.txt")).unwrap();

        assert_eq!(deps.len(), 2);
    }

    #[test]
    fn test_can_parse() {
        let parser = RequirementsParser::new();
        assert!(parser.can_parse(&PathBuf::from("requirements.txt")));
        assert!(parser.can_parse(&PathBuf::from("requirements-dev.txt")));
        assert!(parser.can_parse(&PathBuf::from("requirements-test.txt")));
        assert!(!parser.can_parse(&PathBuf::from("pyproject.toml")));
        assert!(!parser.can_parse(&PathBuf::from("setup.py")));
    }
}
