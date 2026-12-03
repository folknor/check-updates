use crate::version::{Version, VersionSpec};

/// What a tool knows about the installed version of one dependency.
///
/// Three states, not an `Option`, because "no installed version" used to mean
/// two different things that must be compared differently:
///
/// - [`Installed::Declared`]: nothing was ever locked (no lock file, and
///   no known mechanism that could have redirected resolution). The declaration's floor
///   is the honest baseline, and an update computed from it may be written.
/// - [`Installed::Unknown`]: a lock file or resolution mechanism exists, but
///   this dependency's resolution could not be proven - the lock file has no
///   entry for its importer, the entry is unreadable, or an override mechanism
///   the tool does not model may have redirected it. Any version substituted
///   here could be wrong in the direction that hides a newer release (an
///   override can install *below* the declared floor), so there is no current
///   version at all: the row is reported against `latest` and never written.
///
/// See `reference/resolution-principles.md`, rules 3 and 4.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Installed {
    /// The lock file proves this version is what the declaration resolved to.
    Locked(Version),
    /// Nothing was locked; compare against the declaration's floor.
    Declared(DeclaredFloor),
    /// Resolution exists but could not be proven for this dependency.
    Unknown(UnknownReason),
}

impl Installed {
    /// The proven installed version, if any.
    pub fn version(&self) -> Option<&Version> {
        match self {
            Installed::Locked(v) => Some(v),
            Installed::Declared(_) | Installed::Unknown(_) => None,
        }
    }

    /// The version comparisons start from: the locked version, the declared
    /// floor when nothing was locked, and nothing when resolution is unknown.
    pub fn current<'a>(&'a self, spec: &'a VersionSpec) -> Option<&'a Version> {
        match self {
            Installed::Locked(v) => Some(v),
            Installed::Declared(_) => spec.floor_version(),
            Installed::Unknown(_) => None,
        }
    }

    /// Stable tag for the JSON report.
    pub fn status(&self) -> &'static str {
        match self {
            Installed::Locked(_) => "locked",
            Installed::Declared(_) => "declared",
            Installed::Unknown(_) => "unknown",
        }
    }

    /// Structured diagnostic for an unknown installed version.
    pub fn unknown(&self) -> Option<&UnknownReason> {
        match self {
            Self::Unknown(reason) => Some(reason),
            Self::Locked(_) | Self::Declared(_) => None,
        }
    }

    /// Human-readable diagnostic, also used by the terminal output.
    pub fn unknown_reason(&self) -> Option<&str> {
        self.unknown().map(UnknownReason::message)
    }

    /// Use only after determining that no lock governs the declaration.
    /// The caller must check for ecosystem-specific redirection.
    pub fn without_lock(redirection_check: Result<(), UnknownReason>) -> Self {
        match redirection_check {
            Ok(()) => Self::Declared(DeclaredFloor { _private: () }),
            Err(reason) => Self::Unknown(reason),
        }
    }
}

impl From<Result<Version, UnknownReason>> for Installed {
    fn from(resolution: Result<Version, UnknownReason>) -> Self {
        match resolution {
            Ok(version) => Self::Locked(version),
            Err(reason) => Self::Unknown(reason),
        }
    }
}

/// Evidence that no governing lock or known redirection blocks the floor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclaredFloor {
    _private: (),
}

/// Why an installed version could not be established.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnknownReason {
    UnreadableLock(String),
    UnreadableEntry(String),
    UnclearOwnership(String),
    ConsumerMissing(String),
    EdgeMissing(String),
    Stale(String),
    Ambiguous(String),
    OtherSource(String),
    UnverifiedRegistry(String),
    Redirected(String),
    MembersDisagree(String),
    UnsupportedResolution(String),
}

impl UnknownReason {
    /// Stable kind used in JSON reports.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::UnreadableLock(_) => "unreadable_lock",
            Self::UnreadableEntry(_) => "unreadable_entry",
            Self::UnclearOwnership(_) => "unclear_ownership",
            Self::ConsumerMissing(_) => "consumer_missing",
            Self::EdgeMissing(_) => "edge_missing",
            Self::Stale(_) => "stale",
            Self::Ambiguous(_) => "ambiguous",
            Self::OtherSource(_) => "other_source",
            Self::UnverifiedRegistry(_) => "unverified_registry",
            Self::Redirected(_) => "redirected",
            Self::MembersDisagree(_) => "members_disagree",
            Self::UnsupportedResolution(_) => "unsupported_resolution",
        }
    }

    /// Diagnostic and any ecosystem-specific remediation.
    pub fn message(&self) -> &str {
        match self {
            Self::UnreadableLock(message)
            | Self::UnreadableEntry(message)
            | Self::UnclearOwnership(message)
            | Self::ConsumerMissing(message)
            | Self::EdgeMissing(message)
            | Self::Stale(message)
            | Self::Ambiguous(message)
            | Self::OtherSource(message)
            | Self::UnverifiedRegistry(message)
            | Self::Redirected(message)
            | Self::MembersDisagree(message)
            | Self::UnsupportedResolution(message) => message,
        }
    }
}
