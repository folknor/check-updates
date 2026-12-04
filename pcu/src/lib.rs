pub mod cli;
pub mod detector;
pub mod global;
mod launcher;
pub mod output;
pub mod parsers;
pub mod pypi;
pub mod python;

// Re-export core types for convenience
pub use check_updates_core::{
    Dependency, DependencyCheck, DependencyResolver, PackageInfo, TableRenderer, UpdateSeverity,
    Version, VersionError, VersionSpec,
};
