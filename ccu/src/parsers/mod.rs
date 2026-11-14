pub mod cargo_lock;
pub mod cargo_toml;

pub use cargo_lock::{CargoLock, Expected, LockRequest};
pub use cargo_toml::{CargoTomlParser, Declaration, DeclaredSource};

// Re-export Dependency from core
pub use check_updates_core::Dependency;

use std::path::Path;

/// Trait for dependency file parsers
pub trait DependencyParser {
    /// Parse a file and return all dependencies found
    fn parse(&self, path: &Path) -> anyhow::Result<Vec<Dependency>>;

    /// Check if this parser can handle the given file
    fn can_parse(&self, path: &Path) -> bool;
}
