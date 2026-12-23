pub mod concurrent;
pub mod fetch;
pub mod fs;
pub mod global;
pub mod installed;
pub mod manifest;
pub mod output;
pub mod plan;
pub mod progress;
pub mod resolver;
pub mod types;
pub mod unchecked;
pub mod version;

// Re-export commonly used types at crate root
pub use fs::{AtomicWriteError, write_atomically};
pub use output::TableRenderer;
pub use plan::{Row, View};
pub use progress::progress_bar;
pub use resolver::DependencyResolver;
pub use types::{Dependency, DependencyCheck, Installed, PackageInfo, UpdateSeverity};
pub use version::{Version, VersionError, VersionSpec};
