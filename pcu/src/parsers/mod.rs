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

use std::path::Path;

/// Trait for dependency file parsers
pub trait DependencyParser {
    /// Parse a file and return all dependencies found
    fn parse(&self, path: &Path) -> anyhow::Result<Vec<Dependency>>;

    /// Check if this parser can handle the given file
    fn can_parse(&self, path: &Path) -> bool;
}

fn is_pypi_index(value: &str) -> bool {
    reqwest::Url::parse(value).is_ok_and(|url| {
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
