use crate::fetch::FetchErrorKind;
use serde::Serialize;
use std::path::{Path, PathBuf};

/// Why a project declaration could not be checked against a registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum UncheckedClass {
    LocalSource,
    UnsupportedSource,
    CondaChannel,
    AlternateRegistry,
    AmbiguousRegistry,
    InvalidDeclaration,
    UnresolvedWorkspace,
    UnreadableInclude,
    IncludeDepthLimit,
}

/// The raw value can be source text or a structured manifest value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Unchecked<Raw = String> {
    pub file: PathBuf,
    pub section: String,
    pub key: String,
    pub package: Option<String>,
    pub raw: Raw,
    pub registry: Option<String>,
    pub class: UncheckedClass,
    pub reason: String,
}

pub type ParsedDeclarations<T> = (Vec<T>, Vec<Unchecked>);

impl Unchecked {
    pub fn new(
        file: &Path,
        section: &str,
        key: &str,
        raw: impl Into<String>,
        class: UncheckedClass,
        reason: impl Into<String>,
    ) -> Self {
        Self {
            file: file.to_path_buf(),
            section: section.to_string(),
            key: key.to_string(),
            package: None,
            raw: raw.into(),
            registry: None,
            class,
            reason: reason.into(),
        }
    }
}

impl<Raw: Serialize> Unchecked<Raw> {
    /// The common project JSON errors entry. Keep the historical kind stable.
    pub fn json_error(&self) -> impl Serialize + '_ {
        #[derive(Serialize)]
        struct Error<'a, Raw> {
            package: &'a str,
            kind: &'static str,
            reason: UncheckedClass,
            message: &'a str,
            file: &'a Path,
            section: &'a str,
            key: &'a str,
            raw: &'a Raw,
            #[serde(skip_serializing_if = "Option::is_none")]
            registry: Option<&'a str>,
        }

        Error {
            package: self.package.as_deref().unwrap_or(&self.key),
            kind: FetchErrorKind::UnsupportedRegistry.as_str(),
            reason: self.class,
            message: &self.reason,
            file: &self.file,
            section: &self.section,
            key: &self.key,
            raw: &self.raw,
            registry: self.registry.as_deref(),
        }
    }
}
