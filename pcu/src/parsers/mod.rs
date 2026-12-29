pub mod conda;
pub mod lockfiles;
pub mod pep508;
pub mod pyproject;
mod requirement_lines;
pub mod requirements;

pub use conda::CondaParser;
pub use lockfiles::LockfileParser;
pub use pyproject::PyProjectParser;
pub use requirements::RequirementsParser;

// Re-export Dependency from core for use by parsers
pub use check_updates_core::Dependency;

use anyhow::Context;
use check_updates_core::manifest::{ManifestSource, RequirementLocation};
use check_updates_core::version::RequirementSyntax;
use std::ops::Range;
use std::path::Path;

/// The directory a manifest path names, with `.` for a bare file name.
pub(crate) fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

/// One manifest's text and the source its declarations are located in.
///
/// The directory of the supplied path is the project the manifest was found
/// in. A path that is a symlink to a file outside that directory is still read
/// and checked, but its declarations only record identity: pcu writes only
/// inside the project it was pointed at.
pub(crate) struct ManifestFile {
    pub text: String,
    source: Option<ManifestSource>,
}

impl ManifestFile {
    pub fn read(path: &Path) -> anyhow::Result<Self> {
        let canonical = path.canonicalize().ok();
        let project = parent_dir(path).canonicalize().ok();
        // Read, identify and bound the same resolved file.
        let target = canonical.as_deref().unwrap_or(path);
        let text = std::fs::read_to_string(target)
            .with_context(|| format!("Failed to read file: {}", path.display()))?;
        let source = canonical
            .zip(project)
            .map(|(file, root)| ManifestSource::from_resolved(file, &text).within(&root));
        Ok(Self { text, source })
    }

    /// A writable location, or identity only for a file outside the project.
    pub fn locate(
        &self,
        span: Range<usize>,
        syntax: RequirementSyntax,
    ) -> Option<RequirementLocation> {
        self.source.as_ref()?.locate(span, syntax)
    }

    pub fn identify(&self, span: Range<usize>) -> Option<RequirementLocation> {
        self.source.as_ref()?.identify(span)
    }
}

/// Trait for dependency file parsers
pub trait DependencyParser {
    /// Parse a file and return all dependencies found
    fn parse(&self, path: &Path) -> anyhow::Result<Vec<Dependency>>;

    /// Check if this parser can handle the given file
    fn can_parse(&self, path: &Path) -> bool;
}

fn is_pypi_index(value: &str) -> bool {
    url::Url::parse(value).is_ok_and(|url| {
        url.scheme() == "https"
            && url.host_str() == Some("pypi.org")
            && url.port().is_none()
            && url.path().trim_end_matches('/') == "/simple"
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
    })
}
