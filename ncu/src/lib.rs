pub mod cli;
pub mod detector;
pub mod global;
pub mod installed;
mod jsonc;
pub mod npm;
pub mod output;
pub mod parsers;
pub mod specifier;

pub use check_updates_core::{
    Dependency, DependencyCheck, DependencyResolver, PackageInfo, TableRenderer, UpdateSeverity,
    Version, VersionError, VersionSpec,
};
