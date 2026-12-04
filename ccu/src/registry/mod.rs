//! Asking Cargo registries for a crate's releases.
//!
//! Registry aliases resolve to their index identity before lookup (see
//! `crate::cargo_config` and `crate::source`). crates.io uses its release
//! API. Alternate indexes must support the sparse protocol to be queried.
//!
//! Anything that keeps the registry's identity or answer from being
//! established - an unresolvable name, unreadable configuration, a git index,
//! authentication, an unreadable index record - leaves the dependency not
//! checked or the lookup failed, with the reason. Nothing falls back to
//! crates.io. See `reference/resolution-principles.md`.

pub mod cratesio;
pub mod sparse;

pub use cratesio::CratesIoClient;
pub use sparse::SparseClient;

use crate::cargo_config::ConfigError;
use check_updates_core::PackageInfo;
use check_updates_core::fetch::FetchError;

/// Why a registry lookup could not be attempted.
#[derive(Debug, Clone, PartialEq, Eq, Hash, thiserror::Error)]
pub enum RegistryUnavailable {
    #[error("registry {0} is not configured")]
    Unconfigured(String),
    #[error("registry {0} uses a git index, which ccu cannot read")]
    GitIndex(String),
    #[error(
        "registry {0} has an index URL ccu cannot use (unparsable, or carrying credentials, a query or a fragment)"
    )]
    InvalidUrl(String),
    #[error("registry requires authentication, which ccu does not use")]
    Authentication,
    #[error(transparent)]
    Config(ConfigError),
    #[error("{0}")]
    InvalidSetting(String),
    #[error("registry-index is unstable and not supported by ccu")]
    UnstableIndex,
    #[error("the registry key is not a string")]
    InvalidRegistryKey,
    #[error("crate name '{0}' cannot be placed in a registry index by ccu")]
    InvalidCrateName(String),
    #[error("dependency comes from a git repository or local path")]
    Direct,
}

/// The outcome of asking one registry about one crate.
#[derive(Debug, Clone)]
pub enum RegistryCheck {
    Checked(Box<PackageInfo>),
    /// Deliberately not checked, with the reason.
    NotChecked(RegistryUnavailable),
    Failed(FetchError),
}
