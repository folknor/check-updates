//! Source locations and byte-preserving writes for manifest requirements.

use crate::fs::write_if_unchanged;
use crate::version::{RequirementSyntax, WritableSpec};
use anyhow::{Context, Result, ensure};
use serde::{Serialize, Serializer};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The file and byte interval of one written requirement.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub struct DeclarationId {
    #[serde(serialize_with = "serialize_manifest_path")]
    file: PathBuf,
    start: usize,
    end: usize,
}

// Manifest paths can contain non-UTF-8 bytes. Reports use their display form.
fn serialize_manifest_path<S: Serializer>(path: &Path, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_str(&path.display())
}

/// A source snapshot shared by all declarations parsed from a file.
pub struct ManifestSource {
    file: PathBuf,
    text: Arc<str>,
    outside_project: bool,
}

impl ManifestSource {
    pub fn new(path: &Path, text: &str) -> Option<Self> {
        Some(Self::from_resolved(fs::canonicalize(path).ok()?, text))
    }

    /// Keep the exact canonical path used for containment and reading.
    pub fn from_resolved(file: PathBuf, text: &str) -> Self {
        Self {
            file,
            text: Arc::from(text),
            outside_project: false,
        }
    }

    /// Restrict edits to the canonical project directory.
    pub fn within(mut self, project: &Path) -> Self {
        self.outside_project |= !self.file.starts_with(project);
        self
    }

    /// Record identity when the source interval is known but cannot be edited.
    pub fn identify(&self, span: Range<usize>) -> Option<RequirementLocation> {
        self.location(span, None)
    }

    pub fn locate(
        &self,
        span: Range<usize>,
        syntax: RequirementSyntax,
    ) -> Option<RequirementLocation> {
        self.location(span, Some(syntax))
    }

    fn location(
        &self,
        span: Range<usize>,
        syntax: Option<RequirementSyntax>,
    ) -> Option<RequirementLocation> {
        let original = self.text.get(span.clone())?;
        if original.is_empty() {
            return None;
        }
        Some(RequirementLocation {
            id: DeclarationId {
                file: self.file.clone(),
                start: span.start,
                end: span.end,
            },
            snapshot: Arc::clone(&self.text),
            syntax: syntax.filter(|_| !self.outside_project),
            outside_project: self.outside_project,
            spelling: Spelling::Standard,
        })
    }
}

/// A parser-proven declaration interval and the source text it was measured against.
#[derive(Clone)]
pub struct RequirementLocation {
    id: DeclarationId,
    snapshot: Arc<str>,
    syntax: Option<RequirementSyntax>,
    pub(crate) outside_project: bool,
    // Conda's single-equals spelling can imply a wildcard without writing it.
    spelling: Spelling,
}

impl std::fmt::Debug for RequirementLocation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RequirementLocation")
            .field("id", &self.id)
            .field("syntax", &self.syntax)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy)]
pub enum CondaPrefix {
    Explicit,
    ImplicitWildcard,
}

#[derive(Debug, Clone, Copy)]
enum Spelling {
    Standard,
    Poetry,
    Conda(CondaPrefix),
}

impl RequirementLocation {
    pub fn is_writable(&self) -> bool {
        self.syntax.is_some()
    }

    pub fn id(&self) -> &DeclarationId {
        &self.id
    }

    pub fn with_poetry_spelling(mut self) -> Self {
        self.spelling = Spelling::Poetry;
        self
    }

    pub fn with_conda_prefix(mut self, prefix: CondaPrefix) -> Self {
        self.spelling = Spelling::Conda(prefix);
        self
    }

    /// The exact text a write of `spec` puts in this interval.
    ///
    /// The writer and the JSON report both call this, so a reported
    /// `target_spec` is the text `-u` writes, spelling included.
    pub fn replacement<'a>(&self, spec: &'a WritableSpec) -> Result<&'a str> {
        let syntax = self
            .syntax
            .context("Planned write has no writable interval")?;
        let replacement = spec
            .requirement(syntax)
            .context("Planned requirement syntax differs from its location")?;
        Ok(match self.spelling {
            Spelling::Conda(prefix) => {
                let single = replacement
                    .strip_prefix('=')
                    .filter(|value| value.starts_with('='))
                    .context("Conda prefix requires an equality specifier")?;
                match prefix {
                    CondaPrefix::Explicit => single,
                    CondaPrefix::ImplicitWildcard => single
                        .strip_suffix(".*")
                        .context("Conda prefix requires a wildcard specifier")?,
                }
            }
            Spelling::Poetry => replacement.strip_prefix("==").unwrap_or(replacement),
            Spelling::Standard => replacement,
        })
    }
}

/// The contents of a TOML string token, excluding its delimiters and the
/// optional newline following a multiline opener.
pub fn toml_string_span(text: &str, span: Range<usize>) -> Option<Range<usize>> {
    let token = text.get(span)?;
    let quote = token.chars().next()?;
    if !matches!(quote, '\'' | '"') {
        return None;
    }
    let inner = if token.starts_with("\"\"\"") || token.starts_with("'''") {
        let body = token.get(3..token.len().checked_sub(3)?)?;
        body.strip_prefix("\r\n")
            .or_else(|| body.strip_prefix('\n'))
            .unwrap_or(body)
    } else {
        token.strip_prefix(quote)?.strip_suffix(quote)?
    };
    substring_span(text, inner)
}

/// Translate a borrowed substring to offsets in its source.
pub fn substring_span(source: &str, part: &str) -> Option<Range<usize>> {
    let start = (part.as_ptr() as usize).checked_sub(source.as_ptr() as usize)?;
    let end = start.checked_add(part.len())?;
    source.get(start..end).filter(|slice| *slice == part)?;
    Some(start..end)
}

type ModifiedFiles = BTreeMap<PathBuf, BTreeSet<DeclarationId>>;

/// The result for each distinct declaration submitted to the writer.
#[derive(Debug, Serialize)]
pub struct WriteOutcome {
    pub declaration: DeclarationId,
    #[serde(flatten)]
    pub status: WriteStatus,
}

#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum WriteStatus {
    Written,
    Unchanged,
    Failed { reason: String },
    Skipped,
}

/// The full result of a write attempt, including files written before a failure.
#[derive(Debug, Serialize)]
pub struct WriteReport {
    pub outcomes: Vec<WriteOutcome>,
    #[serde(skip)]
    error: Option<anyhow::Error>,
}

impl WriteReport {
    pub fn modified_files(&self) -> ModifiedFiles {
        let mut modified = ModifiedFiles::new();
        for outcome in &self.outcomes {
            if matches!(outcome.status, WriteStatus::Written) {
                let id = &outcome.declaration;
                modified
                    .entry(id.file.clone())
                    .or_default()
                    .insert(id.clone());
            }
        }
        modified
    }

    /// Return the first failure, after the caller has reported the outcomes.
    pub fn into_result(self) -> Result<()> {
        self.error.map_or(Ok(()), Err)
    }
}

/// Prepare all file edits, then replace each changed file atomically.
pub fn write_requirements<'a>(
    writes: impl IntoIterator<Item = (&'a RequirementLocation, &'a WritableSpec)>,
) -> Result<BTreeMap<PathBuf, BTreeSet<DeclarationId>>> {
    let report = write_requirements_report(writes);
    let modified = report.modified_files();
    report.into_result()?;
    Ok(modified)
}

/// Report every planned declaration, including those skipped after a failure.
/// Input is already selected by the caller's update policy. Duplicate plans
/// for the same declaration are represented by a single outcome.
pub fn write_requirements_report<'a>(
    writes: impl IntoIterator<Item = (&'a RequirementLocation, &'a WritableSpec)>,
) -> WriteReport {
    let mut files = BTreeMap::<_, Vec<_>>::new();
    let mut outcomes = BTreeMap::new();
    for (location, spec) in writes {
        outcomes.insert(&location.id, WriteStatus::Skipped);
        files
            .entry(&location.id.file)
            .or_default()
            .push((location, spec));
    }

    let error = (|| {
        let mut prepared = Vec::new();
        for (file, writes) in files {
            let ids: BTreeSet<_> = writes.iter().map(|(location, _)| &location.id).collect();
            let edit = prepare_file(file, writes).inspect_err(|error| {
                mark_failed(&mut outcomes, &ids, error);
            })?;
            prepared.push((file, ids, edit));
        }

        let mut modified = Vec::new();
        for (file, ids, edit) in prepared {
            if !edit.changed.is_empty() {
                write_if_unchanged(file, edit.updated.as_bytes(), edit.original.as_bytes())
                    .with_context(|| {
                        let mut message = format!("Failed to update {}", file.display());
                        if !modified.is_empty() {
                            message
                                .push_str(&format!(" (already updated {})", modified.join(", ")));
                        }
                        message
                    })
                    .inspect_err(|error| mark_failed(&mut outcomes, &ids, error))?;
                modified.push(file.display().to_string());
            }
            for id in ids {
                let status = if edit.changed.contains(id) {
                    WriteStatus::Written
                } else {
                    WriteStatus::Unchanged
                };
                outcomes.insert(id, status);
            }
        }
        Ok::<(), anyhow::Error>(())
    })()
    .err();

    WriteReport {
        outcomes: outcomes
            .into_iter()
            .map(|(id, status)| WriteOutcome {
                declaration: id.clone(),
                status,
            })
            .collect(),
        error,
    }
}

fn mark_failed<'a>(
    outcomes: &mut BTreeMap<&'a DeclarationId, WriteStatus>,
    ids: &BTreeSet<&'a DeclarationId>,
    error: &anyhow::Error,
) {
    let reason = format!("{error:#}");
    for &id in ids {
        outcomes.insert(
            id,
            WriteStatus::Failed {
                reason: reason.clone(),
            },
        );
    }
}

struct PreparedFile {
    original: String,
    updated: String,
    changed: BTreeSet<DeclarationId>,
}

fn prepare_file(
    file: &Path,
    writes: Vec<(&RequirementLocation, &WritableSpec)>,
) -> Result<PreparedFile> {
    let original =
        fs::read_to_string(file).with_context(|| format!("Failed to read {}", file.display()))?;
    let mut edits = BTreeMap::new();
    let mut snapshots = BTreeSet::new();
    for (location, spec) in writes {
        ensure!(
            !snapshots.insert(location.snapshot.as_ptr()) || original == *location.snapshot,
            "{} changed since it was parsed",
            file.display()
        );
        let replacement = location.replacement(spec)?;
        if let Some(previous) = edits.insert(&location.id, replacement) {
            ensure!(
                previous == replacement,
                "Conflicting writes in {} at byte {}",
                file.display(),
                location.id.start
            );
        }
    }

    let mut updated = original.clone();
    let mut boundary = original.len();
    let mut changed = BTreeSet::new();
    for (id, replacement) in edits.into_iter().rev() {
        let (start, end) = (id.start, id.end);
        ensure!(
            end <= boundary,
            "Overlapping writes in {} at byte {start}",
            file.display()
        );
        if &original[start..end] != replacement {
            updated.replace_range(start..end, replacement);
            changed.insert(id.clone());
        }
        boundary = start;
    }
    if updated == original {
        changed.clear();
    }
    Ok(PreparedFile {
        original,
        updated,
        changed,
    })
}

#[cfg(test)]
pub(crate) fn test_location(syntax: RequirementSyntax) -> Option<RequirementLocation> {
    ManifestSource {
        file: PathBuf::from("manifest"),
        text: Arc::from("1"),
        outside_project: false,
    }
    .locate(0..1, syntax)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::{Version, VersionSpec, types::UpdateMode};

    fn updated_to(patch: u64) -> WritableSpec {
        let spec = VersionSpec::parse("^1.0.0").unwrap();
        spec.rewrite(
            &Version::new(1, 0, patch),
            UpdateMode::Patch,
            RequirementSyntax::Npm,
        )
        .unwrap()
    }

    #[test]
    fn rejects_stale_files_before_writing_any_manifest() {
        let dir = tempfile::tempdir_in(".").unwrap();
        let first = dir.path().join("a");
        let second = dir.path().join("b");
        let text = "foo ^1.0.0\n";
        fs::write(&first, text).unwrap();
        fs::write(&second, text).unwrap();
        let first_location = ManifestSource::new(&first, text)
            .unwrap()
            .locate(4..10, RequirementSyntax::Npm)
            .unwrap();
        let second_location = ManifestSource::new(&second, text)
            .unwrap()
            .locate(4..10, RequirementSyntax::Npm)
            .unwrap();
        fs::write(&second, "foo ^1.0.0\n# changed\n").unwrap();

        let spec = updated_to(1);
        let err =
            write_requirements([(&first_location, &spec), (&second_location, &spec)]).unwrap_err();
        assert!(err.to_string().contains("changed since it was parsed"));
        assert_eq!(fs::read_to_string(first).unwrap(), text);
        assert_eq!(
            fs::read_to_string(second).unwrap(),
            "foo ^1.0.0\n# changed\n"
        );
    }

    #[test]
    fn reports_no_op_for_duplicate_plans() {
        let dir = tempfile::tempdir_in(".").unwrap();
        let path = dir.path().join("manifest");
        let text = "foo ^1.0.1\n";
        fs::write(&path, text).unwrap();
        let location = ManifestSource::new(&path, text)
            .unwrap()
            .locate(4..10, RequirementSyntax::Npm)
            .unwrap();
        let spec = updated_to(1);

        let report = write_requirements_report([(&location, &spec), (&location, &spec)]);

        assert_eq!(report.outcomes.len(), 1);
        assert!(matches!(report.outcomes[0].status, WriteStatus::Unchanged));
        assert!(report.modified_files().is_empty());
        report.into_result().unwrap();
        assert_eq!(fs::read_to_string(path).unwrap(), text);
    }

    #[test]
    #[cfg(unix)]
    fn updates_a_symlinked_manifest_through_its_target() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir_in(".").unwrap();
        let real = dir.path().join("real.txt");
        let link = dir.path().join("link.txt");
        let text = "foo ^1.0.0\n";
        fs::write(&real, text).unwrap();
        symlink("real.txt", &link).unwrap();
        let location = ManifestSource::new(&link, text)
            .unwrap()
            .locate(4..10, RequirementSyntax::Npm)
            .unwrap();

        write_requirements([(&location, &updated_to(1))]).unwrap();

        assert_eq!(fs::read_link(&link).unwrap(), Path::new("real.txt"));
        assert_eq!(fs::read_to_string(&real).unwrap(), "foo ^1.0.1\n");
    }

    #[test]
    #[cfg(unix)]
    fn refuses_a_redirected_destination_even_when_contents_match() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir_in(".").unwrap();
        let first = dir.path().join("a");
        let second = dir.path().join("b");
        let third = dir.path().join("c");
        let text = "foo ^1.0.0\n";
        let locations = [&first, &second, &third].map(|path| {
            fs::write(path, text).unwrap();
            ManifestSource::new(path, text)
                .unwrap()
                .locate(4..10, RequirementSyntax::Npm)
                .unwrap()
        });

        // The second path still yields the expected bytes during preflight,
        // but no longer names the file we agreed to edit.
        fs::remove_file(&second).unwrap();
        symlink("c", &second).unwrap();

        let spec = updated_to(1);
        let report = write_requirements_report(locations.iter().map(|location| (location, &spec)));

        assert!(matches!(report.outcomes[0].status, WriteStatus::Written));
        assert!(matches!(
            report.outcomes[1].status,
            WriteStatus::Failed { .. }
        ));
        assert!(matches!(report.outcomes[2].status, WriteStatus::Skipped));
        assert_eq!(report.modified_files().len(), 1);
        assert!(
            report
                .into_result()
                .unwrap_err()
                .to_string()
                .contains("already updated")
        );
        assert_eq!(fs::read_to_string(first).unwrap(), "foo ^1.0.1\n");
        assert_eq!(fs::read_link(second).unwrap(), Path::new("c"));
        assert_eq!(fs::read_to_string(third).unwrap(), text);
    }

    #[test]
    fn rejects_conflicts_and_overlapping_locations() {
        let dir = tempfile::tempdir_in(".").unwrap();
        let path = dir.path().join("manifest");
        let text = "foo ^1.0.0\n";
        fs::write(&path, text).unwrap();
        let source = ManifestSource::new(&path, text).unwrap();
        let location = source.locate(4..10, RequirementSyntax::Npm).unwrap();
        let overlap = source.locate(5..10, RequirementSyntax::Npm).unwrap();
        let first = updated_to(1);
        let second = updated_to(2);

        let err = write_requirements([(&location, &first), (&location, &second)]).unwrap_err();
        assert!(err.to_string().contains("Conflicting writes"));
        let err = write_requirements([(&location, &first), (&overlap, &second)]).unwrap_err();
        assert!(err.to_string().contains("Overlapping writes"));
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
    }
}
