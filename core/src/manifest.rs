//! Source locations and byte-preserving writes for manifest requirements.

use crate::fs::write_atomically;
use crate::version::{RequirementSyntax, WritableSpec};
use anyhow::{Context, Result, ensure};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The file and byte interval of one written requirement.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DeclarationId {
    file: PathBuf,
    start: usize,
    end: usize,
}

/// A source snapshot shared by all declarations parsed from a file.
pub struct ManifestSource {
    file: PathBuf,
    text: Arc<str>,
}

impl ManifestSource {
    pub fn new(path: &Path, text: &str) -> Option<Self> {
        Some(Self {
            file: fs::canonicalize(path).ok()?,
            text: Arc::from(text),
        })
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
            syntax,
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

/// Prepare all file edits, then replace each changed file atomically.
/// Input is already selected by the caller's update policy.
pub fn write_requirements<'a>(
    writes: impl IntoIterator<Item = (&'a RequirementLocation, &'a WritableSpec)>,
) -> Result<BTreeMap<PathBuf, BTreeSet<DeclarationId>>> {
    let mut files = BTreeMap::<_, Vec<_>>::new();
    for (location, spec) in writes {
        files
            .entry(&location.id.file)
            .or_default()
            .push((location, spec));
    }

    let mut prepared = Vec::new();
    for (file, writes) in files {
        let original = fs::read_to_string(file)
            .with_context(|| format!("Failed to read {}", file.display()))?;
        let mut edits = BTreeMap::new();
        let mut snapshots = BTreeSet::new();
        for (location, spec) in writes {
            ensure!(
                !snapshots.insert(location.snapshot.as_ptr()) || original == *location.snapshot,
                "{} changed since it was parsed",
                file.display()
            );
            let syntax = location
                .syntax
                .context("Planned write has no writable interval")?;
            let replacement = spec
                .requirement(syntax)
                .context("Planned requirement syntax differs from its location")?;
            let replacement = match location.spelling {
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
            };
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
        if updated != original {
            prepared.push((file, original, updated, changed));
        }
    }

    let mut modified = BTreeMap::new();
    for (file, original, updated, changed) in prepared {
        let replace = || -> Result<()> {
            ensure!(
                fs::read_to_string(file)? == original,
                "{} changed before writing",
                file.display()
            );
            write_atomically(file, updated.as_bytes())?;
            Ok(())
        };
        replace().with_context(|| {
            let mut message = format!("Failed to update {}", file.display());
            if !modified.is_empty() {
                let paths = modified
                    .keys()
                    .map(|path: &PathBuf| path.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                message.push_str(&format!(" (already updated {paths})"));
            }
            message
        })?;
        modified.insert(file.clone(), changed);
    }
    Ok(modified)
}

#[cfg(test)]
pub(crate) fn test_location(syntax: RequirementSyntax) -> Option<RequirementLocation> {
    ManifestSource {
        file: PathBuf::from("manifest"),
        text: Arc::from("1"),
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
