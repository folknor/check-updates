pub mod cargo_config;
mod cargo_home;
pub mod cli;
pub mod detector;
pub mod global;
pub mod output;
pub mod parsers;
pub mod registry;
pub mod source;

// Re-export core types for convenience
pub use check_updates_core::{
    Dependency, DependencyCheck, DependencyResolver, PackageInfo, TableRenderer, UpdateSeverity,
    Version, VersionError, VersionSpec,
};
