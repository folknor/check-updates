//! Cargo source identity: what a manifest alias resolves to, or what
//! Cargo.lock records, compared by canonical index identity.

/// A Cargo source after resolving a manifest alias, or as recorded by Cargo.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum CargoSource {
    CratesIo,
    Sparse(RegistryId),
    GitIndex,
    InvalidRegistry,
    Git,
    Path,
    Unknown,
}

const CRATES_IO_INDEX: &str = "https://index.crates.io";

impl CargoSource {
    /// Both crates.io lockfile spellings use the public sparse index.
    pub fn sparse_index(&self) -> Option<&RegistryId> {
        match self {
            Self::CratesIo => Some(RegistryId::crates_io()),
            Self::Sparse(id) => Some(id),
            _ => None,
        }
    }

    pub fn from_record(source: Option<&str>) -> Self {
        let Some(source) = source else {
            return Self::Path;
        };
        if let Some(index) = source.strip_prefix("registry+") {
            return Self::from_index(index);
        }
        if source.starts_with("sparse+") {
            return Self::from_index(source);
        }
        if source.starts_with("git+") {
            return Self::Git;
        }
        if source.starts_with("path+") {
            return Self::Path;
        }
        Self::Unknown
    }

    /// Classify an index URL as configured or recorded: `sparse+...` or a
    /// git index URL.
    pub(crate) fn from_index(index: &str) -> Self {
        if let Some(url) = index.strip_prefix("sparse+") {
            if canonical_url(url).as_deref() == Some(CRATES_IO_INDEX) {
                return Self::CratesIo;
            }
            return RegistryId::sparse(index).map_or(Self::InvalidRegistry, Self::Sparse);
        }
        if canonical_url(index).as_deref() == Some("https://github.com/rust-lang/crates.io-index") {
            return Self::CratesIo;
        }
        match url::Url::parse(index) {
            Ok(url) if matches!(url.scheme(), "https" | "http" | "ssh" | "git" | "file") => {
                Self::GitIndex
            }
            _ => Self::InvalidRegistry,
        }
    }

    pub fn is_registry(&self) -> bool {
        matches!(
            self,
            Self::CratesIo | Self::Sparse(_) | Self::GitIndex | Self::InvalidRegistry
        )
    }
}

/// A resolved sparse registry: the index URL as configured (used for
/// fetching) and the canonical identity it is compared by.
///
/// URLs never appear in diagnostics: an index URL can carry credentials.
/// Messages name the registry and the endpoint's role instead.
#[derive(Debug, Clone)]
pub struct RegistryId {
    /// The URL exactly as configured, without the `sparse+` prefix.
    fetch: String,
    /// Scheme, host and port normalized by URL parsing, path without a
    /// trailing slash. Two spellings of one index compare equal.
    canonical: String,
}

impl PartialEq for RegistryId {
    fn eq(&self, other: &Self) -> bool {
        self.canonical == other.canonical
    }
}
impl Eq for RegistryId {}
impl std::hash::Hash for RegistryId {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.canonical.hash(state);
    }
}

/// Canonical form of an index URL, or `None` when it does not parse or is
/// not one ccu accepts. The same rule serves configured indexes and
/// Cargo.lock sources, so the two cannot disagree: credentials would let one
/// identity stand for several users, and a query or fragment would swallow
/// every endpoint path appended to the base.
fn canonical_url(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    if !matches!(parsed.scheme(), "http" | "https")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return None;
    }
    let mut canonical = format!(
        "{}://{}",
        parsed.scheme(),
        parsed.host_str()?.to_ascii_lowercase()
    );
    if let Some(port) = parsed.port() {
        canonical.push_str(&format!(":{port}"));
    }
    canonical.push_str(parsed.path().trim_end_matches('/'));
    Some(canonical)
}

impl RegistryId {
    pub fn crates_io() -> &'static Self {
        static PUBLIC: std::sync::LazyLock<RegistryId> = std::sync::LazyLock::new(|| RegistryId {
            fetch: CRATES_IO_INDEX.to_owned(),
            canonical: CRATES_IO_INDEX.to_owned(),
        });
        &PUBLIC
    }

    /// Build from a `sparse+...` index URL. `None` if the URL does not parse.
    pub fn sparse(index: &str) -> Option<Self> {
        let fetch = index.strip_prefix("sparse+")?.to_string();
        let canonical = canonical_url(&fetch)?;
        Some(Self { fetch, canonical })
    }

    /// The fetch base, without a trailing slash.
    pub(crate) fn base(&self) -> &str {
        self.fetch.trim_end_matches('/')
    }

    /// The comparison identity.
    pub fn canonical(&self) -> &str {
        &self.canonical
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn crates_io_spellings_share_a_source() {
        for source in [
            "registry+https://github.com/rust-lang/crates.io-index",
            "sparse+https://INDEX.CRATES.IO:443/",
        ] {
            let resolved = CargoSource::from_record(Some(source));
            assert_eq!(resolved, CargoSource::CratesIo);
            assert_eq!(
                resolved.sparse_index().unwrap().base(),
                "https://index.crates.io"
            );
        }
    }

    #[test]
    fn lock_sources_match_on_canonical_sparse_identity_only() {
        let id = RegistryId::sparse("sparse+https://example.test/index/").unwrap();
        assert_eq!(
            CargoSource::Sparse(id.clone()),
            CargoSource::from_record(Some("sparse+https://example.test/index/"))
        );
        assert_eq!(
            CargoSource::Sparse(id.clone()),
            CargoSource::from_record(Some("sparse+https://example.test/index"))
        );
        assert_eq!(
            CargoSource::Sparse(id.clone()),
            CargoSource::from_record(Some("sparse+https://EXAMPLE.test:443/index/"))
        );
        assert_ne!(
            CargoSource::Sparse(id.clone()),
            CargoSource::from_record(Some("registry+https://example.test/index/"))
        );
        assert_ne!(
            CargoSource::Sparse(id.clone()),
            CargoSource::from_record(Some("sparse+https://other.test/index/"))
        );
        assert_ne!(
            CargoSource::Sparse(id.clone()),
            CargoSource::from_record(Some("sparse+https://alice@example.test/index/"))
        );
        for unusable in [
            "sparse+https://alice@example.test/index/",
            "sparse+https://example.test/index/?tenant=a",
            "sparse+https://example.test/index/#frag",
        ] {
            assert!(RegistryId::sparse(unusable).is_none(), "{unusable}");
        }
        assert_eq!(
            id,
            RegistryId::sparse("sparse+https://Example.Test/index").unwrap(),
            "two spellings of one index are one registry"
        );
    }
}
