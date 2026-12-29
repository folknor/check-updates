use crate::types::UpdateMode;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::fmt;
use std::str::FromStr;
use thiserror::Error;

#[derive(Error, Debug)]
pub enum VersionError {
    #[error("Invalid version string: {0}")]
    InvalidVersion(String),
}

/// A parsed version.
///
/// The parsed fields and shared ordering use Python version semantics.
/// Cargo and npm use the original spelling for SemVer prerelease identifiers.
#[derive(Debug, Clone)]
pub struct Version {
    /// PEP 440 epoch (`1!2.0.0`). Zero for everything that does not spell one.
    pub epoch: u64,
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    /// The full release tuple as written, which may be shorter or longer than
    /// three segments. `major`/`minor`/`patch` are the first three, zero-filled;
    /// comparison uses this, so `1.2.3.4` and `1.2.3.5` are no longer equal.
    pub release: Vec<u64>,
    /// Pre-release identifiers (`rc1`, `alpha.1`, semver's post-`-` body).
    pub pre_release: Option<String>,
    /// PEP 440 post-release number (`1.0.post1`). A post-release is strictly
    /// *newer* than its base release, which is why it cannot live in
    /// `pre_release`.
    pub post: Option<u64>,
    /// PEP 440 dev-release number (`1.0.dev1`), which sorts below everything
    /// else at the same release/pre/post position.
    pub dev: Option<u64>,
    /// Local version segment (Python) or build metadata (Cargo)
    pub local: Option<String>,
    /// Original string representation
    pub original: String,
}

impl Serialize for Version {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Version {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Version::from_str(&s).map_err(serde::de::Error::custom)
    }
}

impl PartialEq for Version {
    fn eq(&self, other: &Self) -> bool {
        // Defined in terms of `Ord` so that equality and ordering can never
        // disagree about two pre-release strings that normalize to the same
        // identifier sequence (`1.2.3-rc1` and `1.2.3rc1`).
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Version {}

impl Version {
    /// Epoch changes start a new series even when the major number repeats.
    pub(crate) fn major_series(&self) -> (u64, u64) {
        (self.epoch, self.major)
    }

    pub fn new(major: u64, minor: u64, patch: u64) -> Self {
        Self {
            epoch: 0,
            major,
            minor,
            patch,
            release: vec![major, minor, patch],
            pre_release: None,
            post: None,
            dev: None,
            local: None,
            original: format!("{major}.{minor}.{patch}"),
        }
    }

    /// Check for a Python prerelease or development release.
    /// Use RequirementSyntax::is_prerelease with a known ecosystem.
    pub fn is_prerelease(&self) -> bool {
        self.pre_release.is_some() || self.dev.is_some()
    }
}

impl FromStr for Version {
    type Err = VersionError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.trim();

        // Split off the local label (Python) or build metadata (SemVer) at
        // the first `+`, and validate it. Unvalidated, it swallowed the rest of
        // a requirement: `>=1.2.3+build <2.0.0` read as a bare floor whose
        // metadata was `build <2.0.0`, so a rewrite replaced the whole text and
        // dropped the ceiling.
        let (version_part, local) = if let Some(idx) = s.find('+') {
            let label = &s[idx + 1..];
            if !is_metadata_label(label) {
                return Err(VersionError::InvalidVersion(s.to_string()));
            }
            (&s[..idx], Some(label.to_string()))
        } else {
            (s, None)
        };

        // Strip the PEP 440 epoch (`1!2.0.0`). Before this existed the `!`
        // landed in the release core, the parse failed, and every release
        // published after an epoch reset was dropped - so the tool named an
        // older version as latest with total confidence.
        let (epoch, version_part) =
            split_epoch(version_part).ok_or_else(|| VersionError::InvalidVersion(s.to_string()))?;

        // Split the numeric release core from whatever follows it. The release
        // core is the longest leading `\d+(\.\d+)*`; the remainder must be a
        // recognizable pre/post/dev suffix or the whole string is rejected.
        let (base_part, suffix) = split_release(version_part);
        if base_part.is_empty() {
            return Err(VersionError::InvalidVersion(s.to_string()));
        }
        let parsed_suffix =
            parse_suffix(suffix).ok_or_else(|| VersionError::InvalidVersion(s.to_string()))?;

        // Parse the release tuple. Every segment here is a digit run by
        // construction, so a parse failure means numeric overflow and is an
        // error - never a silent `0`. The tuple is kept whole: truncating at
        // three made `1.2.3.4` compare equal to `1.2.3.5`.
        let mut release = Vec::new();
        for seg in base_part.split('.') {
            release.push(
                seg.parse::<u64>()
                    .map_err(|_| VersionError::InvalidVersion(s.to_string()))?,
            );
        }
        if release.is_empty() {
            return Err(VersionError::InvalidVersion(s.to_string()));
        }

        let at = |i: usize| release.get(i).copied().unwrap_or(0);

        Ok(Version {
            epoch,
            major: at(0),
            minor: at(1),
            patch: at(2),
            release,
            pre_release: parsed_suffix.pre,
            post: parsed_suffix.post,
            dev: parsed_suffix.dev,
            local,
            original: s.to_string(),
        })
    }
}

/// Whether `label` (the text after `+`) is a local label or build metadata.
///
/// One grammar covers both ecosystems: dot-separated, non-empty identifiers of
/// ASCII alphanumerics, `-` and `_`. SemVer build metadata is
/// `[0-9A-Za-z-]+` identifiers joined by `.`; a PEP 440 local label is
/// alphanumeric runs joined by `.`, `_` or `-`. Every valid spelling of either
/// passes. The union also admits a few spellings neither ecosystem accepts
/// (`+_`, `+a__b`); what it exists to reject is whitespace, operators and a
/// second `+`, so a requirement's next clause can never become metadata.
fn is_metadata_label(label: &str) -> bool {
    label.split('.').all(|identifier| {
        !identifier.is_empty()
            && identifier
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    })
}

/// Split a leading `N!` epoch off a version string.
///
/// Returns `None` when a `!` is present but is not preceded by a pure digit run
/// - that is malformed input, not an epoch, and must not be silently absorbed.
fn split_epoch(s: &str) -> Option<(u64, &str)> {
    match s.find('!') {
        None => Some((0, s)),
        Some(idx) => {
            let head = &s[..idx];
            if head.is_empty() || !head.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            Some((head.parse().ok()?, &s[idx + 1..]))
        }
    }
}

/// Split off the leading numeric release core, `\d+(\.\d+)*`.
///
/// Returns `(release, remainder)`. A `.` is only consumed when it is followed
/// by a digit, so `1.0.0.post1` yields `("1.0.0", ".post1")` and `1.x` yields
/// `("1", ".x")`. All scanning is on bytes of the original string - no
/// lowercased copy is produced, so no byte index taken from one string is ever
/// used to slice another.
fn split_release(s: &str) -> (&str, &str) {
    let bytes = s.as_bytes();
    let mut end = 0;
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            end = i;
            // Continue only across a dot that introduces another digit run.
            if i + 1 < bytes.len() && bytes[i] == b'.' && bytes[i + 1].is_ascii_digit() {
                i += 1;
                continue;
            }
            break;
        }
        break;
    }

    (&s[..end], &s[end..])
}

const PYTHON_PRE_MARKERS: &[&str] = &["alpha", "a", "beta", "b", "rc", "c", "preview", "pre"];
const POST_MARKERS: &[&str] = &["post", "rev", "r"];

#[derive(Default)]
struct Suffix {
    pre: Option<String>,
    post: Option<u64>,
    dev: Option<u64>,
}

fn strip_suffix_separator(s: &str) -> &str {
    s.strip_prefix(['.', '-', '_']).unwrap_or(s)
}

fn split_digits(s: &str) -> (&str, &str) {
    s.split_at(s.bytes().take_while(u8::is_ascii_digit).count())
}

fn split_python_marker<'a>(s: &'a str, markers: &[&str]) -> Option<(&'a str, u64, &'a str)> {
    let body = strip_suffix_separator(s);
    let marker = markers.iter().find(|marker| {
        body.get(..marker.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(marker))
    })?;
    let rest = &body[marker.len()..];

    // A separator belongs to the number only when digits follow it.
    let (digits, tail) = split_digits(strip_suffix_separator(rest));
    let (number, tail) = if digits.is_empty() {
        (0, rest)
    } else {
        (digits.parse().ok()?, tail)
    };
    Some((&body[..body.len() - tail.len()], number, tail))
}

fn parse_python_suffix(mut rest: &str) -> Option<Suffix> {
    let mut suffix = Suffix::default();
    if let Some((pre, _, tail)) = split_python_marker(rest, PYTHON_PRE_MARKERS) {
        suffix.pre = Some(pre.to_string());
        rest = tail;
    }
    if let Some((_, post, tail)) = split_python_marker(rest, POST_MARKERS) {
        suffix.post = Some(post);
        rest = tail;
    } else if let Some(body) = rest.strip_prefix('-') {
        let (digits, tail) = split_digits(body);
        if !digits.is_empty() {
            suffix.post = Some(digits.parse().ok()?);
            rest = tail;
        }
    }
    if let Some((_, dev, tail)) = split_python_marker(rest, &["dev"]) {
        suffix.dev = Some(dev);
        rest = tail;
    }
    rest.is_empty().then_some(suffix)
}

fn parse_suffix(suffix: &str) -> Option<Suffix> {
    parse_python_suffix(suffix).or_else(|| {
        // Keep arbitrary SemVer tags parseable, including tags outside PEP 440.
        let pre = suffix.strip_prefix('-')?;
        if pre.is_empty()
            || !pre
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        {
            return None;
        }
        Some(Suffix {
            pre: Some(pre.to_string()),
            ..Suffix::default()
        })
    })
}

fn python_prerelease_key(s: &str) -> Option<(u8, u64)> {
    let (_, number, tail) = split_python_marker(s, PYTHON_PRE_MARKERS)?;
    if !tail.is_empty() {
        return None;
    }
    let rank = match s.as_bytes().first()?.to_ascii_lowercase() {
        b'a' => 0,
        b'b' => 1,
        _ => 2,
    };
    Some((rank, number))
}

fn compare_prerelease(a: &str, b: &str) -> Ordering {
    let left = python_prerelease_key(a);
    let right = python_prerelease_key(b);
    match (left, right) {
        (None, None) => a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase()),
        _ => left.cmp(&right),
    }
}

/// Compare two release tuples of possibly different length, zero-padding the
/// shorter one so `1.2` and `1.2.0` stay equal while `1.2.3.4` and `1.2.3` do
/// not.
fn compare_release(a: &[u64], b: &[u64]) -> Ordering {
    let len = a.len().max(b.len());
    for i in 0..len {
        let ord = a
            .get(i)
            .copied()
            .unwrap_or(0)
            .cmp(&b.get(i).copied().unwrap_or(0));
        if ord != Ordering::Equal {
            return ord;
        }
    }
    Ordering::Equal
}

/// Which side of the base release a version sits on.
///
/// The phases are ordered exactly as PEP 440 orders them:
/// `1.0.dev1 < 1.0a1.dev1 < 1.0a1 < 1.0 < 1.0.post1`. A bare dev-release is its
/// own phase because it sorts below *every* pre-release, while a dev-release
/// attached to a pre-release sorts within that pre-release.
fn phase(v: &Version) -> u8 {
    if v.pre_release.is_some() {
        1
    } else if v.post.is_some() {
        3
    } else if v.dev.is_some() {
        0
    } else {
        2
    }
}

/// Compare PEP 440 local version segments (`1.0+cu118` vs `1.0+cpu`).
///
/// Absent sorts below present, numeric segments sort above alphabetic ones and
/// compare numerically. Semver would call these equal; see the type-level note
/// on [`Version`] for why ordering them is the informing choice.
fn compare_local(a: Option<&String>, b: Option<&String>) -> Ordering {
    match (a, b) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Less,
        (Some(_), None) => Ordering::Greater,
        (Some(x), Some(y)) => {
            // PEP 440 permits arbitrary-length decimal identifiers. Strip
            // leading zeroes before comparing their length and digits.
            fn key(part: &str) -> (bool, usize, String) {
                if !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()) {
                    let digits = part.trim_start_matches('0');
                    (true, digits.len(), digits.to_owned())
                } else {
                    (false, 0, part.to_ascii_lowercase())
                }
            }
            x.split(['.', '-', '_'])
                .map(key)
                .cmp(y.split(['.', '-', '_']).map(key))
        }
    }
}

/// Compare two versions on everything *except* the local segment.
///
/// This is the comparison PEP 440 uses for version matching: a specifier that
/// carries no local segment matches a candidate regardless of the candidate's
/// local segment, so `==1.0.0` matches `1.0.0+cu118`. Ordering still takes the
/// local segment into account - see the note on [`Version`] - and that is a
/// different question from whether a specifier matches.
fn cmp_ignoring_local(a: &Version, b: &Version) -> Ordering {
    match a.epoch.cmp(&b.epoch) {
        Ordering::Equal => {}
        ord => return ord,
    }
    match compare_release(&a.release, &b.release) {
        Ordering::Equal => {}
        ord => return ord,
    }

    match phase(a).cmp(&phase(b)) {
        Ordering::Equal => {}
        ord => return ord,
    }

    // Within a phase both sides carry the same kind of marker, so each part
    // is compared in PEP 440's order: pre, then post, then dev.
    let pre = match (&a.pre_release, &b.pre_release) {
        (Some(x), Some(y)) => compare_prerelease(x, y),
        _ => Ordering::Equal,
    };
    if pre != Ordering::Equal {
        return pre;
    }

    // A post-release is newer than the release it patches, so absent sorts
    // below present here.
    match a.post.cmp(&b.post) {
        Ordering::Equal => {}
        ord => return ord,
    }

    // A dev-release is older than the thing it leads up to, so present
    // sorts below absent - the reverse of `post`.
    match (a.dev, b.dev) {
        (Some(x), Some(y)) => x.cmp(&y),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

/// Whether `version` matches the version named by a specifier, under PEP 440's
/// local-segment rule: a specifier with no local segment ignores the
/// candidate's, while one that names a local segment requires it exactly.
fn matches_specifier_version(version: &Version, spec: &Version) -> bool {
    if spec.local.is_none() {
        cmp_ignoring_local(version, spec) == Ordering::Equal
    } else {
        version == spec
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        match cmp_ignoring_local(self, other) {
            Ordering::Equal => {}
            ord => return ord,
        }
        compare_local(self.local.as_ref(), other.local.as_ref())
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.original)
    }
}

/// Version specification (constraint)
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VersionSpec {
    /// ==1.2.3
    Pinned(Version),
    /// >=1.2.3
    Minimum(Version),
    /// <=1.2.3
    Maximum(Version),
    /// >1.2.3
    GreaterThan(Version),
    /// <1.2.3
    LessThan(Version),
    /// >=1.2.3,<2.0.0
    Range { min: Version, max: Version },
    /// ^1.2.3 (caret - same major)
    Caret(Version),
    /// ~1.2.3 (tilde - same minor)
    Tilde(Version),
    /// ~=1.2.3 (compatible release - Python)
    Compatible(Version),
    /// `==1.2.*` - a prefix match.
    ///
    /// `prefix` is the numeric prefix with no operator and no trailing `.*`
    /// (`"1.2"`); its segment count is the declared precision and is what
    /// decides which fields [`VersionSpec::satisfies`] compares.
    /// `base` is `prefix` parsed as a version, zero-filled
    /// (`1.2` -> `1.2.0`), so a wildcard has a base version like every other
    /// bounded variant; without it a wildcard dependency in a lock-less project
    /// had no `current` at all and could never be reported as updatable.
    Wildcard { prefix: String, base: Version },
    /// `!=1.2.*` - a prefix exclusion with the same precision as a wildcard pin.
    NotEqualWildcard { prefix: String, base: Version },
    /// !=1.2.3
    NotEqual(Version),
    /// Complex constraint we store as raw string
    Complex(String),
    /// Any version (no constraint or *)
    Any,
}

/// Requirement syntax used by a project writer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequirementSyntax {
    Cargo,
    Npm,
    Python,
}

impl RequirementSyntax {
    pub(crate) fn compare(self, left: &Version, right: &Version) -> Ordering {
        match self {
            Self::Cargo | Self::Npm => compare_semver(left, right),
            Self::Python => left.cmp(right),
        }
    }

    /// Classify a prerelease using this ecosystem's version syntax.
    pub fn is_prerelease(self, version: &Version) -> bool {
        match self {
            Self::Cargo | Self::Npm => semver_prerelease(version).is_some(),
            Self::Python => version.is_prerelease(),
        }
    }
}

/// A replacement requirement validated against its target before rendering.
///
/// Serializes as its requirement text in the writer's syntax, never as the
/// Python-spelled `Display` of the inner spec.
#[derive(Debug, Clone)]
pub struct WritableSpec {
    spec: VersionSpec,
    target: String,
    requirement: String,
    syntax: RequirementSyntax,
}

impl Serialize for WritableSpec {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.requirement)
    }
}

impl WritableSpec {
    pub(crate) fn targets(&self, version: &Version) -> bool {
        self.target == version.original
    }

    /// Get the validated text for a writer using this syntax.
    pub fn requirement(&self, syntax: RequirementSyntax) -> Option<&str> {
        (self.syntax == syntax).then_some(self.requirement.as_str())
    }

    /// The validated text in the syntax this replacement was built for.
    pub fn requirement_text(&self) -> &str {
        &self.requirement
    }
}

impl fmt::Display for WritableSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.spec, f)
    }
}

/// Parse a wildcard pin or a Python wildcard exclusion.
///
/// Returns `None` when the text left of the `*` is not a numeric prefix - a
/// `~=1.2.*` or a `>=1.2.*` is a constraint this type does not model, and the
/// caller keeps it as `Complex` rather than inventing a prefix out of the
/// operator characters.
fn parse_wildcard(s: &str) -> Option<VersionSpec> {
    if let Some(operand) = s.strip_prefix("!=") {
        let prefix = operand.trim().strip_suffix(".*")?;
        let body = prefix.strip_prefix(['v', 'V']).unwrap_or(prefix);
        let (_, release) = split_epoch(body)?;
        let (release_core, suffix) = split_release(release);
        if release_core.is_empty() || !suffix.is_empty() {
            return None;
        }
        return Some(VersionSpec::NotEqualWildcard {
            prefix: prefix.to_string(),
            base: Version::from_str(body).ok()?,
        });
    }

    let body = s
        .strip_prefix("==")
        .or_else(|| s.strip_prefix('='))
        .unwrap_or(s)
        .trim();
    let prefix = body.trim_end_matches('*').trim_end_matches('.');
    if prefix.is_empty() {
        return None;
    }
    let base = Version::from_str(prefix).ok()?;
    // A prefix match never carries metadata: PEP 440 forbids a local label
    // in `==X.*`, and Cargo and npm x-ranges put the wildcard in the release.
    // Accepting one let `1.2+build*` read as the wildcard `1.2.*`.
    if base.local.is_some() {
        return None;
    }
    Some(VersionSpec::Wildcard {
        prefix: prefix.to_string(),
        base,
    })
}

/// How many release segments the user actually wrote, 1 to 3.
///
/// `~=1.4` and `~=1.4.0` are different constraints in PEP 440, and `~1.2` and
/// `~1.2.3` are different constraints in Cargo, so the declared precision is
/// part of the spec's meaning and has to survive a rewrite. It is read from the
/// release core of `original` rather than by counting dots in the whole string,
/// which miscounts `1.2.post1` and `1.2+local`.
fn declared_precision(v: &Version) -> usize {
    let trimmed = v.original.trim();
    let body = split_epoch(trimmed).map_or(trimmed, |(_, rest)| rest);
    let (core, _) = split_release(body);
    if core.is_empty() {
        3
    } else {
        core.split('.').count().clamp(1, 3)
    }
}

fn matches_release_prefix(version: &Version, base: &Version, precision: usize) -> bool {
    version.epoch == base.epoch
        && (0..precision).all(|i| {
            version.release.get(i).copied().unwrap_or(0)
                == base.release.get(i).copied().unwrap_or(0)
        })
}

/// Re-render a long release tuple, optionally retaining the original suffix.
fn with_long_precision(v: &Version, precision: usize, keep_suffix: bool) -> Version {
    let mut release = v.release.clone();
    release.resize(precision, 0);
    let release_text = release
        .iter()
        .map(u64::to_string)
        .collect::<Vec<_>>()
        .join(".");
    let epoch = if v.epoch == 0 {
        String::new()
    } else {
        format!("{}!", v.epoch)
    };
    let mut rendered = if keep_suffix {
        v.clone()
    } else {
        Version {
            epoch: v.epoch,
            ..Version::new(v.major, v.minor, v.patch)
        }
    };
    let body = split_epoch(&v.original).map_or(v.original.as_str(), |(_, body)| body);
    let suffix = if keep_suffix {
        split_release(body).1
    } else {
        ""
    };
    rendered.original = format!("{epoch}{release_text}{suffix}");
    rendered.major = release.first().copied().unwrap_or_default();
    rendered.minor = release.get(1).copied().unwrap_or_default();
    rendered.patch = release.get(2).copied().unwrap_or_default();
    rendered.release = release;
    rendered
}

/// Re-render `v` at `precision` release segments.
///
/// Truncating drops any pre-release and local segment, since `1.2.3-rc1`
/// truncated to two segments is `1.2` and nothing else is meaningful. A
/// precision of 3 or more pads to a full triple - `1.26` rendered at three
/// segments is `1.26.0` - unless the version carries a pre-release or local
/// segment, in which case its own text is kept verbatim.
fn with_precision(v: &Version, precision: usize) -> Version {
    // An epoch is part of the version's identity, so a re-rendered version keeps
    // it: dropping the `1!` would write a spec naming a completely different
    // release line.
    let ep = if v.epoch == 0 {
        String::new()
    } else {
        format!("{}!", v.epoch)
    };
    match precision {
        1 => Version {
            epoch: v.epoch,
            major: v.major,
            minor: 0,
            patch: 0,
            release: vec![v.major],
            pre_release: None,
            post: None,
            dev: None,
            local: None,
            original: format!("{ep}{}", v.major),
        },
        2 => Version {
            epoch: v.epoch,
            major: v.major,
            minor: v.minor,
            patch: 0,
            release: vec![v.major, v.minor],
            pre_release: None,
            post: None,
            dev: None,
            local: None,
            original: format!("{ep}{}.{}", v.major, v.minor),
        },
        _ if v.pre_release.is_some()
            || v.local.is_some()
            || v.post.is_some()
            || v.dev.is_some()
            || v.release.len() > 3 =>
        {
            v.clone()
        }
        _ => Version {
            epoch: v.epoch,
            original: format!("{ep}{}.{}.{}", v.major, v.minor, v.patch),
            ..Version::new(v.major, v.minor, v.patch)
        },
    }
}

impl VersionSpec {
    /// Parse a version specifier string
    pub fn parse(s: &str) -> Result<Self, VersionError> {
        let s = s.trim();

        if s.is_empty() || s == "*" {
            return Ok(VersionSpec::Any);
        }

        // Handle caret notation (poetry/pdm style)
        if let Some(version_str) = s.strip_prefix('^') {
            let version = Version::from_str(version_str)?;
            return Ok(VersionSpec::Caret(version));
        }

        // Handle tilde notation
        if let Some(version_str) = s.strip_prefix("~=") {
            let version = Version::from_str(version_str)?;
            if version.release.len() < 2 {
                return Err(VersionError::InvalidVersion(s.to_string()));
            }
            return Ok(VersionSpec::Compatible(version));
        }
        if let Some(version_str) = s.strip_prefix('~') {
            let version = Version::from_str(version_str)?;
            return Ok(VersionSpec::Tilde(version));
        }

        // Handle range (>=X,<Y). This runs *before* the wildcard check: a
        // compound spec that happens to contain a `*` (`>=1.0,<2.*`) is a range
        // first and must not be swallowed whole as a single wildcard with the
        // nonsense prefix `">=1.0,<2"`. A clause that will not parse leaves the
        // whole thing `Complex` rather than raising - a multi-clause specifier
        // set is a constraint we cannot model, not malformed input.
        if s.contains(',') {
            let parts: Vec<&str> = s.split(',').collect();
            if parts.len() == 2 {
                let min_part = parts[0].trim();
                let max_part = parts[1].trim();

                if let (Some(min_str), Some(max_str)) =
                    (min_part.strip_prefix(">="), max_part.strip_prefix('<'))
                    && let (Ok(min), Ok(max)) =
                        (Version::from_str(min_str), Version::from_str(max_str))
                {
                    return Ok(VersionSpec::Range { min, max });
                }
            }
            // Complex constraint
            return Ok(VersionSpec::Complex(s.to_string()));
        }

        // Handle wildcard
        if s.contains('*') {
            return Ok(parse_wildcard(s).unwrap_or_else(|| VersionSpec::Complex(s.to_string())));
        }

        // Handle simple operators
        if let Some(version_str) = s.strip_prefix("==") {
            let version = Version::from_str(version_str)?;
            return Ok(VersionSpec::Pinned(version));
        }
        if let Some(version_str) = s.strip_prefix(">=") {
            let version = Version::from_str(version_str)?;
            return Ok(VersionSpec::Minimum(version));
        }
        if let Some(version_str) = s.strip_prefix("<=") {
            let version = Version::from_str(version_str)?;
            return Ok(VersionSpec::Maximum(version));
        }
        if let Some(version_str) = s.strip_prefix("!=") {
            let version = Version::from_str(version_str)?;
            return Ok(VersionSpec::NotEqual(version));
        }
        if let Some(version_str) = s.strip_prefix('>') {
            let version = Version::from_str(version_str)?;
            return Ok(VersionSpec::GreaterThan(version));
        }
        if let Some(version_str) = s.strip_prefix('<') {
            let version = Version::from_str(version_str)?;
            return Ok(VersionSpec::LessThan(version));
        }
        // Cargo and npm both spell an exact pin with a single `=` (`=1.2.3`).
        // This branch has to come last among the operators so that `==`, `>=`,
        // `<=`, `!=` and `~=` are all claimed by their own arms first. Without
        // it the spec fell through to `Complex`, which is not rewritable, so an
        // exactly pinned Cargo dependency was silently never updated - not even
        // under `-uf` - and never matched a lock entry either.
        if let Some(version_str) = s.strip_prefix('=') {
            let version = Version::from_str(version_str)?;
            return Ok(VersionSpec::Pinned(version));
        }

        // No operator - treat as pinned or complex
        if let Ok(version) = Version::from_str(s) {
            return Ok(VersionSpec::Pinned(version));
        }

        Ok(VersionSpec::Complex(s.to_string()))
    }

    /// Check a constraint using the shared matcher.
    ///
    /// Use [`Self::satisfies_with_syntax`] when the requirement's ecosystem is known.
    pub fn satisfies(&self, version: &Version) -> bool {
        match self {
            VersionSpec::Any => true,
            // A pin without a local label matches any local build under
            // Python version ordering. Use the syntax-aware API for SemVer.
            VersionSpec::Pinned(v) => matches_specifier_version(version, v),
            // These variants carry no ecosystem context. For example,
            // <=1.0.0 and >1.0.0 use the same representation for Python,
            // Cargo, and npm. Applying Python's local and post-release
            // matching rules here would also change the other callers.
            VersionSpec::Minimum(v) => version >= v,
            VersionSpec::Maximum(v) => version <= v,
            VersionSpec::GreaterThan(v) => version > v,
            VersionSpec::LessThan(v) => version < v,
            VersionSpec::Range { min, max } => version >= min && version < max,
            VersionSpec::Caret(v) => {
                // Caret: ^1.2.3 means >=1.2.3 <2.0.0
                // But for 0.x: ^0.1.2 means >=0.1.2 <0.2.0
                // And for 0.0.x: ^0.0.3 means =0.0.3
                if version.epoch != v.epoch || version < v {
                    return false;
                }
                if v.major == 0 {
                    if v.minor == 0 {
                        // ^0.0.z means =0.0.z
                        version.major == 0 && version.minor == 0 && version.patch == v.patch
                    } else {
                        // ^0.y.z means >=0.y.z <0.(y+1).0
                        version.major == 0 && version.minor == v.minor
                    }
                } else {
                    // ^x.y.z means >=x.y.z <(x+1).0.0
                    version.major == v.major
                }
            }
            VersionSpec::Tilde(v) => {
                // Cargo: ~1 means >=1.0.0, <2.0.0 (lock major only)
                //        ~1.2 and ~1.2.3 mean <1.3.0 (lock major+minor)
                if version.epoch != v.epoch || version < v {
                    return false;
                }
                match declared_precision(v) {
                    1 => version.major == v.major,
                    _ => version.major == v.major && version.minor == v.minor,
                }
            }
            VersionSpec::Compatible(v) => {
                // A compatible release combines a lower bound with a
                // prefix that omits the final declared release segment.
                let precision = v.release.len();
                precision >= 2 && version >= v && matches_release_prefix(version, v, precision - 1)
            }
            VersionSpec::Wildcard { prefix, base } => {
                matches_release_prefix(version, base, prefix.split('.').count())
            }
            VersionSpec::NotEqualWildcard { prefix, base } => {
                !matches_release_prefix(version, base, prefix.split('.').count())
            }
            VersionSpec::NotEqual(v) => !matches_specifier_version(version, v),
            VersionSpec::Complex(_) => false, // Can't evaluate complex constraints; don't claim in-range
        }
    }

    /// Check a requirement using its ecosystem's comparison rules.
    pub fn satisfies_with_syntax(&self, version: &Version, syntax: RequirementSyntax) -> bool {
        if syntax == RequirementSyntax::Python {
            let at_least =
                |base: &Version| base.local.is_none() && !cmp_ignoring_local(version, base).is_lt();
            return match self {
                Self::Minimum(base) => at_least(base),
                Self::Maximum(base) => {
                    base.local.is_none() && !cmp_ignoring_local(version, base).is_gt()
                }
                Self::GreaterThan(base) => python_above(version, base),
                Self::LessThan(base) => python_below(version, base),
                Self::Range { min, max } => at_least(min) && python_below(version, max),
                Self::Compatible(base) => {
                    let precision = base.release.len();
                    precision >= 2
                        && at_least(base)
                        && matches_release_prefix(version, base, precision - 1)
                }
                _ => self.satisfies(version),
            };
        }

        // A comparator opts in to prereleases only at its own release tuple.
        if syntax.is_prerelease(version)
            && !self
                .base_version()
                .is_some_and(|base| opts_into_prerelease(base, version))
            && !matches!(self, Self::Range { max, .. } if opts_into_prerelease(max, version))
        {
            return false;
        }

        match self {
            Self::Pinned(base) => compare_semver_comparator(version, base).is_eq(),
            Self::NotEqual(base) => !compare_semver_comparator(version, base).is_eq(),
            Self::NotEqualWildcard { .. } => false,
            Self::Minimum(base) => !compare_semver_comparator(version, base).is_lt(),
            Self::Maximum(base) => !compare_semver_comparator(version, base).is_gt(),
            Self::GreaterThan(base) => compare_semver_comparator(version, base).is_gt(),
            Self::LessThan(base) => compare_semver_comparator(version, base).is_lt(),
            Self::Range { min, max } => {
                !compare_semver_comparator(version, min).is_lt()
                    && compare_semver_comparator(version, max).is_lt()
            }
            Self::Caret(base) => {
                let precision = declared_precision(base);
                let compatible = if base.major != 0 || precision == 1 {
                    version.major == base.major
                } else if base.minor != 0 || precision == 2 {
                    version.major == 0 && version.minor == base.minor
                } else {
                    version.major == 0 && version.minor == 0 && version.patch == base.patch
                };
                compatible && !compare_semver_comparator(version, base).is_lt()
            }
            Self::Tilde(base) => {
                matches_release_prefix(version, base, declared_precision(base).min(2))
                    && !compare_semver_comparator(version, base).is_lt()
            }
            _ => self.satisfies(version),
        }
    }

    /// The lowest version this spec can be said to sit at, for use as a
    /// current version when nothing was locked.
    ///
    /// Like [`VersionSpec::base_version`] except for specs whose named version
    /// is a ceiling or an exclusion (`<`, `<=`, `!=`): the version they name is
    /// not one the dependency is on, and treating it as current made every
    /// release below it look like a downgrade, hiding real updates.
    pub fn floor_version(&self) -> Option<&Version> {
        match self {
            VersionSpec::Maximum(_)
            | VersionSpec::LessThan(_)
            | VersionSpec::NotEqual(_)
            | VersionSpec::NotEqualWildcard { .. } => None,
            _ => self.base_version(),
        }
    }

    /// Get the base version from the spec (for comparison)
    pub fn base_version(&self) -> Option<&Version> {
        match self {
            VersionSpec::Pinned(v)
            | VersionSpec::Minimum(v)
            | VersionSpec::Maximum(v)
            | VersionSpec::GreaterThan(v)
            | VersionSpec::LessThan(v)
            | VersionSpec::Caret(v)
            | VersionSpec::Tilde(v)
            | VersionSpec::Compatible(v)
            | VersionSpec::NotEqual(v)
            | VersionSpec::NotEqualWildcard { base: v, .. } => Some(v),
            VersionSpec::Range { min, .. } => Some(min),
            // With no lock, the zero-filled prefix gives the resolver a
            // baseline for severity and candidate selection (including Conda).
            VersionSpec::Wildcard { base, .. } => Some(base),
            VersionSpec::Complex(_) | VersionSpec::Any => None,
        }
    }

    // `max_major()` was removed because it mixed an exclusive bound for
    // `Range`/`LessThan` with an inclusive one for `Caret`/`Minimum` under a
    // single name and had no caller in or outside this crate. Reintroduce it
    // only with the inclusivity of the bound stated in the name.

    // Parser tests in other crates use this rendering through the public API.
    /// Get the version string without operators (for Cargo.toml format)
    ///
    /// Returns just `"1.0.0"` instead of `"==1.0.0"`. Variants that have no
    /// bare-version rendering return `None`: `Any`, and `Complex`, whose raw
    /// string still carries its operators. `Wildcard`
    /// and `NotEqualWildcard` render as `"1.2.*"`, since the wildcard is
    /// part of the version, not an operator prefix.
    pub fn version_string(&self) -> Option<String> {
        match self {
            VersionSpec::Pinned(v)
            | VersionSpec::Minimum(v)
            | VersionSpec::Maximum(v)
            | VersionSpec::GreaterThan(v)
            | VersionSpec::LessThan(v)
            | VersionSpec::Caret(v)
            | VersionSpec::Tilde(v)
            | VersionSpec::Compatible(v)
            | VersionSpec::NotEqual(v) => Some(v.to_string()),
            VersionSpec::Range { min, .. } => Some(min.to_string()),
            VersionSpec::Wildcard { prefix, .. } | VersionSpec::NotEqualWildcard { prefix, .. } => {
                Some(format!("{prefix}.*"))
            }
            VersionSpec::Complex(_) | VersionSpec::Any => None,
        }
    }

    // Parser tests in other crates use this predicate through the public API.
    /// Returns true if this constraint has a form that can carry a new floor.
    pub fn is_rewritable(&self) -> bool {
        matches!(
            self,
            Self::Pinned(_)
                | Self::Minimum(_)
                | Self::Range { .. }
                | Self::Caret(_)
                | Self::Tilde(_)
                | Self::Compatible(_)
                | Self::Wildcard { .. }
        )
    }

    /// Spell this constraint in one ecosystem's requirement syntax.
    ///
    /// `Display` is the Python spelling (`==1.2.3`, `>=1,<2`, `==1.2.*`), which
    /// npm and Cargo reject or read differently. This is a rendering of the
    /// parsed model, not the text the user wrote: equivalent spellings collapse
    /// (npm `=1.2.3` renders `1.2.3`), and a declaration the parser misread
    /// renders as what it was read as.
    pub fn render(&self, syntax: RequirementSyntax) -> String {
        match (self, syntax) {
            (Self::Pinned(v), RequirementSyntax::Cargo) => format!("={v}"),
            (Self::Pinned(v), RequirementSyntax::Npm) => v.to_string(),
            (Self::Range { min, max }, RequirementSyntax::Cargo) => format!(">={min}, <{max}"),
            (Self::Range { min, max }, RequirementSyntax::Npm) => format!(">={min} <{max}"),
            (Self::Wildcard { prefix, .. }, RequirementSyntax::Cargo | RequirementSyntax::Npm) => {
                format!("{prefix}.*")
            }
            _ => self.to_string(),
        }
    }

    // The shared parser also accepts spellings from other ecosystems.
    // Check both ends of a range before a rewrite can discard either one.
    fn writable_operands(&self, syntax: RequirementSyntax) -> bool {
        let Some(base) = self.base_version() else {
            return false;
        };
        let valid = |v: &Version| match syntax {
            RequirementSyntax::Python => {
                let public = v.original.split('+').next().unwrap_or_default();
                let Some((_, body)) = split_epoch(public) else {
                    return false;
                };
                let (_, suffix) = split_release(body);
                parse_python_suffix(suffix).is_some()
                    && v.local.as_ref().is_none_or(|local| {
                        matches!(self, Self::Pinned(_))
                            && local.split(['.', '-', '_']).all(|part| {
                                !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric())
                            })
                    })
            }
            RequirementSyntax::Cargo | RequirementSyntax::Npm => is_semver_literal(v),
        };
        valid(base)
            && match self {
                Self::Range { max, .. } => valid(max),
                Self::Compatible(_) => {
                    syntax == RequirementSyntax::Python && base.release.len() >= 2
                }
                Self::Wildcard { .. } => {
                    (syntax == RequirementSyntax::Python || base.release.len() <= 2)
                        && !base.is_prerelease()
                        && base.post.is_none()
                        && base.local.is_none()
                }
                _ => true,
            }
    }

    /// Construct a replacement that admits the requested target in the writer's syntax.
    pub fn rewrite(
        &self,
        target: &Version,
        mode: UpdateMode,
        syntax: RequirementSyntax,
    ) -> Option<WritableSpec> {
        if !self.writable_operands(syntax) {
            return None;
        }
        let cargo = syntax == RequirementSyntax::Cargo;
        let normalized_target;
        let candidate_target = if cargo {
            normalized_target = without_build(target);
            &normalized_target
        } else {
            target
        };
        let spec = self.rewrite_candidate(candidate_target, mode, syntax)?;
        if !spec.satisfies_with_syntax(candidate_target, syntax) {
            return None;
        }

        if !spec.writable_operands(syntax)
            || (syntax == RequirementSyntax::Python
                && matches!(spec, Self::Wildcard { .. })
                && target.is_prerelease())
        {
            return None;
        }

        let requirement = match (&spec, syntax) {
            // Cargo's bare requirement is a caret; the rewrite writes it bare.
            (Self::Caret(v), RequirementSyntax::Cargo) => v.to_string(),
            _ => spec.render(syntax),
        };
        Some(WritableSpec {
            spec,
            target: target.original.clone(),
            requirement,
            syntax,
        })
    }

    fn rewrite_candidate(
        &self,
        new_version: &Version,
        mode: UpdateMode,
        syntax: RequirementSyntax,
    ) -> Option<VersionSpec> {
        let at_declared_precision = |old: &Version| {
            if syntax == RequirementSyntax::Python {
                new_version.clone()
            } else {
                with_precision(new_version, declared_precision(old))
            }
        };
        Some(match self {
            VersionSpec::Pinned(old) => VersionSpec::Pinned(at_declared_precision(old)),
            VersionSpec::Minimum(old) => VersionSpec::Minimum(at_declared_precision(old)),
            VersionSpec::Range { max, .. } => {
                let mut max = if syntax == RequirementSyntax::Cargo {
                    without_build(max)
                } else {
                    max.clone()
                };
                let reaches_ceiling = match syntax {
                    RequirementSyntax::Python => !cmp_ignoring_local(new_version, &max).is_lt(),
                    RequirementSyntax::Cargo | RequirementSyntax::Npm => {
                        !compare_semver_comparator(new_version, &max).is_lt()
                    }
                };
                if reaches_ceiling {
                    if mode != UpdateMode::Latest {
                        return None;
                    }
                    max = Version::new(new_version.major.checked_add(1)?, 0, 0);
                    max.epoch = new_version.epoch;
                    if max.epoch != 0 {
                        max.original = format!("{}!{}", max.epoch, max.original);
                    }
                }
                VersionSpec::Range {
                    min: new_version.clone(),
                    max,
                }
            }
            VersionSpec::Caret(old) => VersionSpec::Caret(at_declared_precision(old)),
            // `Tilde` and `Compatible` mean different things at different
            // precisions, so the rewrite has to be rendered at the precision the
            // user declared. Writing the full triple turned `~=1.4` (lock major)
            // into `~=2.0.0` (lock major and minor), silently narrowing the
            // declared range.
            VersionSpec::Tilde(old) => {
                VersionSpec::Tilde(with_precision(new_version, declared_precision(old)))
            }
            VersionSpec::Compatible(old) => {
                let precision = old.release.len();
                let version = if precision > 3 {
                    with_long_precision(new_version, precision, true)
                } else {
                    with_precision(new_version, declared_precision(old))
                };
                VersionSpec::Compatible(version)
            }
            VersionSpec::Wildcard { prefix, .. } => {
                // Preserve the original wildcard precision exactly:
                // "1.*" -> "2.*", "1.2.*" -> "1.3.*", "1.24.0.*" -> "1.26.0.*".
                // Capping at two segments widened the user's declared precision.
                let precision = prefix.split('.').count();
                let base = with_long_precision(new_version, precision, false);
                VersionSpec::Wildcard {
                    prefix: base.original.clone(),
                    base,
                }
            }
            // Moving an exclusion or an upper bound changes what is
            // forbidden. Moving a strict lower bound excludes the target.
            _ => return None,
        })
    }
}

fn same_python_release(left: &Version, right: &Version) -> bool {
    left.epoch == right.epoch && compare_release(&left.release, &right.release).is_eq()
}

fn same_python_prerelease(left: &Version, right: &Version) -> bool {
    match (&left.pre_release, &right.pre_release) {
        (Some(left), Some(right)) => compare_prerelease(left, right).is_eq(),
        (left, right) => left.is_none() && right.is_none(),
    }
}

fn python_below(version: &Version, base: &Version) -> bool {
    if base.local.is_some() || !cmp_ignoring_local(version, base).is_lt() {
        return false;
    }

    // A final upper bound starts at its earliest dev release. For a post
    // bound this excludes dev builds of that post, while earlier posts fit.
    base.is_prerelease()
        || !version.is_prerelease()
        || (base.post.is_some()
            && (base.post != version.post || !same_python_prerelease(version, base)))
        || !same_python_release(version, base)
}

fn python_above(version: &Version, base: &Version) -> bool {
    if base.local.is_some() || !cmp_ignoring_local(version, base).is_gt() {
        return false;
    }

    // A final or prerelease lower bound excludes posts of that exact base.
    base.dev.is_some()
        || base.post.is_some()
        || version.post.is_none()
        || !same_python_release(version, base)
        || !same_python_prerelease(version, base)
}

// An omitted field ends the comparison. For example, 1.2.9 compares equal
// to 1.2 here, so it matches <=1.2 and fails >1.2.
fn compare_semver_comparator(version: &Version, base: &Version) -> Ordering {
    let precision = declared_precision(base);
    let release_order = version.major.cmp(&base.major);
    if !release_order.is_eq() || precision == 1 {
        return release_order;
    }

    let release_order = version.minor.cmp(&base.minor);
    if !release_order.is_eq() || precision == 2 {
        return release_order;
    }

    compare_semver(version, base)
}

fn opts_into_prerelease(base: &Version, version: &Version) -> bool {
    declared_precision(base) == 3
        && semver_prerelease(base).is_some()
        && matches_release_prefix(version, base, 3)
}

fn without_build(version: &Version) -> Version {
    let mut version = version.clone();
    if let Some(index) = version.original.find('+') {
        version.original.truncate(index);
        version.local = None;
    }
    version
}

fn semver_prerelease(version: &Version) -> Option<&str> {
    let public = version.original.split('+').next().unwrap_or_default();
    split_release(public).1.strip_prefix('-')
}

fn compare_semver(left: &Version, right: &Version) -> Ordering {
    left.epoch
        .cmp(&right.epoch)
        .then_with(|| compare_release(&left.release, &right.release))
        .then_with(
            || match (semver_prerelease(left), semver_prerelease(right)) {
                (Some(a), Some(b)) => {
                    let mut left = a.split('.');
                    let mut right = b.split('.');
                    loop {
                        match (left.next(), right.next()) {
                            (Some(a), Some(b)) => {
                                let order = compare_semver_identifier(a, b);
                                if !order.is_eq() {
                                    return order;
                                }
                            }
                            (a, b) => return a.is_some().cmp(&b.is_some()),
                        }
                    }
                }
                (a, b) => b.is_some().cmp(&a.is_some()),
            },
        )
}

fn compare_semver_identifier(left: &str, right: &str) -> Ordering {
    let numeric = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    match (numeric(left), numeric(right)) {
        // Valid numeric identifiers have no leading zeroes. Length comparison
        // avoids a fixed integer limit for prerelease identifiers.
        (true, true) => left.len().cmp(&right.len()).then_with(|| left.cmp(right)),
        (a, b) => b.cmp(&a).then_with(|| left.cmp(right)),
    }
}

fn is_semver_literal(version: &Version) -> bool {
    if version.epoch != 0 || version.release.len() > 3 {
        return false;
    }
    let (public, build) = version
        .original
        .split_once('+')
        .map_or((version.original.as_str(), None), |(public, build)| {
            (public, Some(build))
        });
    let valid_identifiers = |text: &str, prerelease: bool| {
        text.split('.').all(|part| {
            !part.is_empty()
                && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                && !(prerelease
                    && part.len() > 1
                    && part.starts_with('0')
                    && part.bytes().all(|b| b.is_ascii_digit()))
        })
    };
    let (release, suffix) = split_release(public);
    release
        .split('.')
        .all(|part| part.len() == 1 || !part.starts_with('0'))
        && (suffix.is_empty()
            || (version.release.len() == 3
                && suffix
                    .strip_prefix('-')
                    .is_some_and(|pre| valid_identifiers(pre, true))))
        && build.is_none_or(|build| valid_identifiers(build, false))
}

impl fmt::Display for VersionSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            VersionSpec::Any => write!(f, "*"),
            VersionSpec::Pinned(v) => write!(f, "=={v}"),
            VersionSpec::Minimum(v) => write!(f, ">={v}"),
            VersionSpec::Maximum(v) => write!(f, "<={v}"),
            VersionSpec::GreaterThan(v) => write!(f, ">{v}"),
            VersionSpec::LessThan(v) => write!(f, "<{v}"),
            VersionSpec::Range { min, max } => write!(f, ">={min},<{max}"),
            VersionSpec::Caret(v) => write!(f, "^{v}"),
            VersionSpec::Tilde(v) => write!(f, "~{v}"),
            VersionSpec::Compatible(v) => write!(f, "~={v}"),
            VersionSpec::Wildcard { prefix, .. } => write!(f, "=={prefix}.*"),
            VersionSpec::NotEqual(v) => write!(f, "!={v}"),
            VersionSpec::NotEqualWildcard { prefix, .. } => write!(f, "!={prefix}.*"),
            VersionSpec::Complex(s) => write!(f, "{s}"),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn validates_original_and_replacement_operands_in_the_manifest_syntax() {
        for (declared, target, syntax) in [
            (">=1.2.3-alpha..", "1.3.0", RequirementSyntax::Npm),
            ("==1.0+foo__bar", "1.1", RequirementSyntax::Python),
            ("==1.0+_", "1.1", RequirementSyntax::Python),
            ("==1.0", "1.1+_", RequirementSyntax::Python),
            ("==1.0-devx", "1.1", RequirementSyntax::Python),
            (">=1.0,<2.0+cpu", "3.0", RequirementSyntax::Python),
        ] {
            let spec = VersionSpec::parse(declared).unwrap();
            assert!(
                spec.rewrite(&target.parse().unwrap(), UpdateMode::Latest, syntax)
                    .is_none(),
                "{declared}"
            );
        }
    }

    #[test]
    fn rewrites_leave_one_sided_ceilings_exclusions_and_strict_floors_alone() {
        let cases = [
            ("!=8.0.0", "8.1.3"),
            ("<3.0", "2.1.4"),
            (">1.0", "1.0.5"),
            ("<=2.0", "1.9.3"),
        ];
        for (declared, target) in cases {
            let spec = VersionSpec::parse(declared).unwrap();
            let target = target.parse().unwrap();
            for syntax in [
                RequirementSyntax::Cargo,
                RequirementSyntax::Npm,
                RequirementSyntax::Python,
            ] {
                for mode in [UpdateMode::Patch, UpdateMode::Minor, UpdateMode::Latest] {
                    assert!(spec.rewrite(&target, mode, syntax).is_none(), "{declared}");
                }
            }
        }
    }

    #[test]
    fn patch_and_minor_keep_the_ceiling_and_forced_rewrites_keep_the_epoch() {
        let spec = VersionSpec::parse(">=1!2.0,<1!2.2").unwrap();
        let target = "1!2.3.0".parse().unwrap();
        for mode in [UpdateMode::Patch, UpdateMode::Minor] {
            assert!(
                spec.rewrite(&target, mode, RequirementSyntax::Python)
                    .is_none()
            );
        }
        let forced = spec
            .rewrite(&target, UpdateMode::Latest, RequirementSyntax::Python)
            .unwrap();
        assert_eq!(
            forced.requirement(RequirementSyntax::Python),
            Some(">=1!2.3.0,<1!3.0.0")
        );
        assert!(forced.spec.satisfies(&target));
    }

    #[test]
    fn unsuitable_prerelease_rewrites_are_refused() {
        let cases = [
            ("18", "19.0.1-rc.1", RequirementSyntax::Npm),
            ("=1.2", "1.3.0-rc.1", RequirementSyntax::Cargo),
            ("^0", "0.9.0-rc.1", RequirementSyntax::Cargo),
            ("~=1.4", "2.0rc1", RequirementSyntax::Python),
            (">=1.0,<1.5", "1.5.0rc1", RequirementSyntax::Python),
            ("~1.4", "2.0.1-rc.1", RequirementSyntax::Cargo),
            ("1.*", "2.0.1-rc.1", RequirementSyntax::Npm),
        ];
        for (declared, target, syntax) in cases {
            let spec = VersionSpec::parse(declared).unwrap();
            let target = target.parse().unwrap();
            assert!(
                spec.rewrite(&target, UpdateMode::Latest, syntax).is_none(),
                "{declared}"
            );
        }
    }

    #[test]
    fn cargo_strips_build_metadata_from_each_literal_and_keeps_the_cap() {
        let spec = VersionSpec::parse(">=0.16,<0.18").unwrap();
        let target = "0.17.0+1.8.1".parse().unwrap();
        let writable = spec
            .rewrite(&target, UpdateMode::Minor, RequirementSyntax::Cargo)
            .unwrap();
        assert_eq!(
            writable.requirement(RequirementSyntax::Cargo),
            Some(">=0.17.0, <0.18")
        );
        assert_eq!(writable.requirement(RequirementSyntax::Npm), None);
    }

    #[test]
    fn npm_partial_versions_match_prefixes_but_python_pins_stay_exact() {
        for (declared, accepted, rejected) in [
            ("18", "18.3.1", "19.0.0"),
            ("1.2", "1.2.9", "1.3.0"),
            ("1.2.0", "1.2.0", "1.2.9"),
            ("18", "18.3.1", "18.4.0-alpha.1"),
        ] {
            let spec = VersionSpec::parse(declared).unwrap();
            assert!(spec.satisfies_with_syntax(&accepted.parse().unwrap(), RequirementSyntax::Npm));
            assert!(
                !spec.satisfies_with_syntax(&rejected.parse().unwrap(), RequirementSyntax::Npm)
            );
        }

        let spec = VersionSpec::parse("1.2").unwrap();
        assert!(!spec.satisfies_with_syntax(&"1.2.9".parse().unwrap(), RequirementSyntax::Python));
    }

    #[test]
    fn cargo_short_comparators_follow_declared_precision() {
        // Cargo's manifest parser represents a bare requirement as a caret.
        for (declared, candidate, expected) in [
            ("^0", "0.9.0", true),
            ("^0", "1.2.0", false),
            ("^0.0", "0.0.9", true),
            ("^0.0", "0.1.0", false),
            ("^0.0.0", "0.0.9", false),
            ("=1.2", "1.2.9", true),
            ("=1.2", "1.3.0", false),
            ("=1.2.0", "1.2.9", false),
            ("<=1.2", "1.2.9", true),
            ("<=1.2", "1.3.0", false),
            (">1.2", "1.2.9", false),
            (">1.2", "1.3.0", true),
            ("^1.0", "1.1.0-alpha.1", false),
            ("^1.1.0-alpha.1", "1.1.0-alpha.2", true),
            ("^1.1.0-alpha.1", "1.2.0-alpha.1", false),
            ("=1.2", "1.2.9+build", true),
        ] {
            let spec = VersionSpec::parse(declared).unwrap();
            assert_eq!(
                spec.satisfies_with_syntax(&candidate.parse().unwrap(), RequirementSyntax::Cargo),
                expected,
                "{declared} against {candidate}"
            );
        }
    }

    #[test]
    fn partial_rewrites_preserve_precision_and_admit_the_target() {
        for (syntax, declared, target, expected) in [
            (RequirementSyntax::Npm, "18", "18.3.1", "18"),
            (RequirementSyntax::Npm, "18", "19.0.1", "19"),
            (RequirementSyntax::Npm, "1.2", "1.3.4", "1.3"),
            (RequirementSyntax::Cargo, "^0", "0.9.0", "0"),
            (RequirementSyntax::Cargo, "^0.0", "0.0.9", "0.0"),
            (RequirementSyntax::Cargo, "=1.2", "1.3.4", "=1.3"),
            (RequirementSyntax::Cargo, ">=1.2", "1.3.4", ">=1.3"),
        ] {
            let spec = VersionSpec::parse(declared).unwrap();
            let target = target.parse().unwrap();
            let writable = spec.rewrite(&target, UpdateMode::Latest, syntax).unwrap();
            assert_eq!(writable.requirement(syntax), Some(expected));
            assert!(writable.spec.satisfies_with_syntax(&target, syntax));
        }
    }

    #[test]
    fn npm_uses_npm_spelling_for_pins_ranges_and_wildcards() {
        let cases = [
            ("4.18.0", "4.18.2", "4.18.2"),
            (">=1.0.0,<2.0.0", "1.1.0", ">=1.1.0 <2.0.0"),
            ("1.2.*", "1.3.0", "1.3.*"),
            ("^1.2.2", "1.2.3", "^1.2.3"),
            ("~1.2.2", "1.2.3", "~1.2.3"),
        ];
        for (declared, target, expected) in cases {
            let spec = VersionSpec::parse(declared).unwrap();
            let target = target.parse().unwrap();
            let writable = spec
                .rewrite(&target, UpdateMode::Patch, RequirementSyntax::Npm)
                .unwrap();
            assert_eq!(writable.requirement(RequirementSyntax::Npm), Some(expected));
        }
        let target = Version::new(1, 3, 0);
        for declared in ["~=1.2.3", "*", "^1 || ^2"] {
            let spec = VersionSpec::parse(declared)
                .unwrap_or_else(|_| VersionSpec::Complex(declared.into()));
            assert!(
                spec.rewrite(&target, UpdateMode::Latest, RequirementSyntax::Npm)
                    .is_none()
            );
        }
    }

    #[test]
    fn test_parse_version() {
        let v = Version::from_str("1.2.3").unwrap();
        assert_eq!(v.major, 1);
        assert_eq!(v.minor, 2);
        assert_eq!(v.patch, 3);

        let v = Version::from_str("2.0").unwrap();
        assert_eq!(v.major, 2);
        assert_eq!(v.minor, 0);
        assert_eq!(v.patch, 0);
    }

    #[test]
    fn test_version_comparison() {
        let v1 = Version::from_str("1.2.3").unwrap();
        let v2 = Version::from_str("1.2.4").unwrap();
        let v3 = Version::from_str("2.0.0").unwrap();

        assert!(v1 < v2);
        assert!(v2 < v3);
        assert!(v1 < v3);
    }

    #[test]
    fn test_parse_version_spec() {
        assert!(matches!(
            VersionSpec::parse("==1.2.3").unwrap(),
            VersionSpec::Pinned(_)
        ));
        assert!(matches!(
            VersionSpec::parse(">=1.2.3").unwrap(),
            VersionSpec::Minimum(_)
        ));
        assert!(matches!(
            VersionSpec::parse("^1.2.3").unwrap(),
            VersionSpec::Caret(_)
        ));
        assert!(matches!(
            VersionSpec::parse(">=1.0.0,<2.0.0").unwrap(),
            VersionSpec::Range { .. }
        ));
    }

    // Cargo's exact pin is a single `=`. It used to fall through to `Complex`,
    // which is not rewritable, so the dependency was never updated.
    #[test]
    fn single_equals_is_an_exact_pin() {
        let spec = VersionSpec::parse("=1.2.3").unwrap();
        assert_eq!(
            spec,
            VersionSpec::Pinned(Version::from_str("1.2.3").unwrap())
        );
        assert!(spec.satisfies(&Version::from_str("1.2.3").unwrap()));
        assert!(!spec.satisfies(&Version::from_str("1.2.4").unwrap()));
        assert!(spec.is_rewritable());
        // The two-character operators keep their own meaning.
        assert!(matches!(
            VersionSpec::parse(">=1.2.3").unwrap(),
            VersionSpec::Minimum(_)
        ));
        assert!(matches!(
            VersionSpec::parse("<=1.2.3").unwrap(),
            VersionSpec::Maximum(_)
        ));
        assert!(matches!(
            VersionSpec::parse("!=1.2.3").unwrap(),
            VersionSpec::NotEqual(_)
        ));
        assert!(matches!(
            VersionSpec::parse("~=1.2.3").unwrap(),
            VersionSpec::Compatible(_)
        ));
        assert!(matches!(
            VersionSpec::parse("=1.2.*").unwrap(),
            VersionSpec::Wildcard { .. }
        ));
    }

    // PEP 440: a specifier with no local segment matches any local version.
    // Ordering still separates them - only matching ignores the segment.
    #[test]
    fn pin_without_a_local_segment_matches_a_local_version() {
        let spec = VersionSpec::parse("==1.0.0").unwrap();
        assert!(spec.satisfies(&Version::from_str("1.0.0+cu118").unwrap()));
        assert!(!spec.satisfies(&Version::from_str("1.0.1+cu118").unwrap()));

        // A specifier that names a local segment requires that exact one.
        let exact = VersionSpec::parse("==1.0.0+cu118").unwrap();
        assert!(exact.satisfies(&Version::from_str("1.0.0+cu118").unwrap()));
        assert!(!exact.satisfies(&Version::from_str("1.0.0+cpu").unwrap()));
        assert!(!exact.satisfies(&Version::from_str("1.0.0").unwrap()));

        // `!=` is the inverse of `==` and follows the same rule.
        let excluded = VersionSpec::parse("!=1.0.0").unwrap();
        assert!(!excluded.satisfies(&Version::from_str("1.0.0+cu118").unwrap()));

        // Ordering is unchanged: the local segment still participates.
        assert!(Version::from_str("1.0.0").unwrap() < Version::from_str("1.0.0+cu118").unwrap());
    }

    // The patch number of a named pre-release must survive parsing: an earlier
    // parser dropped it and read `1.2.3-rc1` as `1.2.0`.
    #[test]
    fn named_prerelease_keeps_its_patch_number() {
        for s in [
            "1.2.3-rc1",
            "1.2.3-beta2",
            "1.2.3-alpha.1",
            "1.2.3-dev",
            "1.2.3rc1",
            "1.2.3-a1",
            "1.2.3-pre",
        ] {
            let v = Version::from_str(s).unwrap();
            assert_eq!((v.major, v.minor, v.patch), (1, 2, 3), "parsing {s}");
            assert!(v.is_prerelease(), "{s} should be flagged pre-release");
        }

        // A PEP 440 post-release keeps its patch number too, and is not a
        // pre-release: see `post_releases_sort_above_their_base`.
        let v = Version::from_str("1.2.3.post1").unwrap();
        assert_eq!((v.major, v.minor, v.patch), (1, 2, 3));
        assert!(!v.is_prerelease());

        assert_ne!(
            Version::from_str("1.2.3-rc1").unwrap(),
            Version::from_str("1.2.0-rc1").unwrap()
        );
    }

    #[test]
    fn prerelease_separator_is_normalized_away() {
        assert_eq!(
            Version::from_str("1.2.3-rc1").unwrap().pre_release,
            Some("rc1".to_string())
        );
        assert_eq!(
            Version::from_str("1.2.3rc1").unwrap().pre_release,
            Some("rc1".to_string())
        );
    }

    // Pre-release ordering is by identifier, not by raw string: `beta.10` must
    // sort above `beta.2`, which lexicographic comparison gets backwards.
    #[test]
    fn prerelease_ordering_is_semantic() {
        let lt = |a: &str, b: &str| {
            let va = Version::from_str(a).unwrap();
            let vb = Version::from_str(b).unwrap();
            assert!(va < vb, "expected {a} < {b}");
        };

        lt("1.0.0-beta.2", "1.0.0-beta.10");
        lt("1.0.0-rc.2", "1.0.0-rc.10");
        lt("1.0.0-alpha9", "1.0.0-alpha10");
        lt("1.0.0-dev", "1.0.0-alpha1");
        lt("1.0.0-alpha1", "1.0.0-beta1");
        lt("1.0.0-beta1", "1.0.0-rc1");
        lt("1.0.0-rc1", "1.0.0");
        lt("1.0.0-rc", "1.0.0-rc.1");
        lt("1.0.0-alpha", "1.0.0-1");
    }

    #[test]
    fn max_picks_the_highest_prerelease() {
        let mut versions = ["1.0.0-rc.2", "1.0.0-rc.10", "1.0.0-beta.3"]
            .iter()
            .map(|s| Version::from_str(s).unwrap())
            .collect::<Vec<_>>();
        versions.sort();
        assert_eq!(versions.last().unwrap().original, "1.0.0-rc.10");
    }

    // A malformed numeric segment is a parse error, never a silently
    // substituted zero - `1.x` must not read as `1.0.0`.
    #[test]
    fn malformed_versions_are_rejected() {
        for s in [
            "1.x",
            "1.2.x",
            "1.2.3 - 2.3.4",
            "x",
            "",
            "latest",
            "1.2.3-",
            "^1.2.3",
        ] {
            assert!(
                Version::from_str(s).is_err(),
                "{s:?} should not parse as a version"
            );
        }
    }

    #[test]
    fn metadata_is_validated_and_never_swallows_a_clause() {
        for s in ["1.2.3+", "1.2.3+a..b", "1.2.3+.a", "1.2.3+a+b", "1.2.3+a b"] {
            assert!(Version::from_str(s).is_err(), "{s:?} should not parse");
        }
        for s in ["1.2.3+-", "1.2.3+foo--bar", "1.2.3+001", "1.0+GPU_01-CUDA"] {
            assert!(Version::from_str(s).is_ok(), "{s:?} should parse");
        }
        // The next clause of a compound requirement is not metadata: these
        // stay unmodelled rather than becoming a floor or a wildcard.
        for spec in [
            ">=1.2.3+build <2.0.0",
            "1.2.3+build || *",
            "1.2+build*",
            "1.2.3+foo.*",
        ] {
            assert!(
                matches!(
                    VersionSpec::parse(spec),
                    Ok(VersionSpec::Complex(_)) | Err(_)
                ),
                "{spec:?} must not be modelled"
            );
        }
        assert!(matches!(
            VersionSpec::parse(">=1.2.3+build"),
            Ok(VersionSpec::Minimum(_))
        ));
    }

    #[test]
    fn wildcard_spec_does_not_degrade_to_a_pin() {
        assert!(matches!(
            VersionSpec::parse("1.x").unwrap(),
            VersionSpec::Complex(_)
        ));
        assert!(matches!(
            VersionSpec::parse("1.2.3 - 2.3.4").unwrap(),
            VersionSpec::Complex(_)
        ));
    }

    #[test]
    fn missing_components_still_default_to_zero() {
        let v = Version::from_str("2").unwrap();
        assert_eq!((v.major, v.minor, v.patch), (2, 0, 0));
        let v = Version::from_str("2.7").unwrap();
        assert_eq!((v.major, v.minor, v.patch), (2, 7, 0));
    }

    // No byte index taken from a lowercased copy is ever used to slice the
    // original: for non-ASCII input the two differ in length and slicing panics.
    #[test]
    fn non_ascii_version_strings_do_not_panic() {
        for s in ["1.2.3-RC1", "1.2.3-ÄLPHA", "İ1.2.3", "1.2.3İ", "1.2.3-ßeta"] {
            let _ = Version::from_str(s);
        }
        assert_eq!(
            Version::from_str("1.2.3-RC1").unwrap().pre_release,
            Some("RC1".to_string())
        );
        assert_eq!(
            Version::from_str("1.2.3-RC1").unwrap(),
            Version::from_str("1.2.3-rc1").unwrap()
        );
    }

    #[test]
    fn local_segment_is_split_off() {
        let v = Version::from_str("1.2.3+cu118").unwrap();
        assert_eq!((v.major, v.minor, v.patch), (1, 2, 3));
        assert_eq!(v.local, Some("cu118".to_string()));
        assert!(!v.is_prerelease());
    }

    // `version_string` renders a bare version and never leaks the operator,
    // since callers write the result straight into a manifest.
    #[test]
    fn version_string_has_no_operators() {
        for s in ["==1.2.3", ">=1.2.3", "^1.2.3", "~1.2.3", "!=1.2.3"] {
            let rendered = VersionSpec::parse(s)
                .unwrap()
                .version_string()
                .expect("bare version");
            assert_eq!(rendered, "1.2.3", "for spec {s}");
        }
        assert_eq!(
            VersionSpec::parse(">1.0,<2.0,!=1.5")
                .unwrap()
                .version_string(),
            None
        );
        assert_eq!(VersionSpec::parse("*").unwrap().version_string(), None);
    }

    // A wildcard has a base version, so a wildcard dependency with no lock
    // entry still has a `current` to compare against.
    #[test]
    fn wildcard_has_a_base_version() {
        let spec = VersionSpec::parse("==1.24.*").unwrap();
        let base = spec.base_version().expect("wildcard base");
        assert_eq!((base.major, base.minor, base.patch), (1, 24, 0));

        let spec = VersionSpec::parse("3.9.*").unwrap();
        let base = spec.base_version().expect("wildcard base");
        assert_eq!((base.major, base.minor, base.patch), (3, 9, 0));
    }

    // Prefix matching is on parsed fields, not on registry text.
    #[test]
    fn wildcard_matches_numeric_fields() {
        let spec = VersionSpec::parse("==1.2.*").unwrap();
        assert!(spec.satisfies(&Version::from_str("1.2").unwrap()));
        assert!(spec.satisfies(&Version::from_str("1.2.9").unwrap()));
        assert!(!spec.satisfies(&Version::from_str("1.20.0").unwrap()));
        assert!(!spec.satisfies(&Version::from_str("1.3.0").unwrap()));

        let spec = VersionSpec::parse("==1.*").unwrap();
        assert!(spec.satisfies(&Version::from_str("1.9.9").unwrap()));
        assert!(!spec.satisfies(&Version::from_str("2.0.0").unwrap()));
    }

    #[test]
    fn python_wildcard_pins_and_exclusions_compare_epoch_and_release() {
        for (prefix, candidate, matches) in [
            ("1", "1!1.2.3", false),
            ("1.2", "1!1.2.3", false),
            ("1.2.3", "1!1.2.3", false),
            ("1!1.2", "1.2.3", false),
            ("1!1.02", "1!1.2.3", true),
            ("1.2.0", "1.2", true),
            ("1.2.3.4", "1.2.3.5", false),
            ("1.2.3.4", "1.2.3.4.5", true),
        ] {
            let version = Version::from_str(candidate).unwrap();
            let pin = VersionSpec::parse(&format!("=={prefix}.*")).unwrap();
            let exclusion_text = format!("!={prefix}.*");
            let exclusion = VersionSpec::parse(&exclusion_text).unwrap();
            assert_eq!(
                pin.satisfies_with_syntax(&version, RequirementSyntax::Python),
                matches
            );
            assert_eq!(
                exclusion.satisfies_with_syntax(&version, RequirementSyntax::Python),
                !matches
            );
            assert_eq!(exclusion.to_string(), exclusion_text);
            assert!(exclusion.floor_version().is_none());
            assert!(!exclusion.is_rewritable());
            assert!(
                exclusion
                    .rewrite(&version, UpdateMode::Latest, RequirementSyntax::Python)
                    .is_none()
            );
        }

        let exclusion = VersionSpec::parse("!=V1!1.2.*").unwrap();
        assert!(!exclusion.satisfies(&Version::from_str("1!1.2.3").unwrap()));
        for malformed in ["!=1*", "!=1.2rc1.*", "!=1.2+cpu.*", "!=1.2 .*"] {
            assert!(matches!(
                VersionSpec::parse(malformed).unwrap(),
                VersionSpec::Complex(_)
            ));
        }
    }

    #[test]
    fn compatible_release_requires_two_release_segments() {
        for invalid in ["~=1", "~=1!1", "~=1.post1", "~=1+local.label"] {
            assert!(matches!(
                VersionSpec::parse(invalid),
                Err(VersionError::InvalidVersion(_))
            ));
        }

        let invalid = VersionSpec::Compatible(Version::from_str("1").unwrap());
        let candidate = Version::from_str("1.2").unwrap();
        assert!(!invalid.satisfies(&candidate));
        assert!(!invalid.satisfies_with_syntax(&candidate, RequirementSyntax::Python));
    }

    // A rewrite must not widen or narrow the precision the user declared.
    #[test]
    fn rewrites_preserve_declared_precision() {
        let bump = |spec: &str, to: &str| {
            VersionSpec::parse(spec)
                .unwrap()
                .rewrite_candidate(
                    &Version::from_str(to).unwrap(),
                    UpdateMode::Latest,
                    RequirementSyntax::Python,
                )
                .unwrap()
                .to_string()
        };

        assert_eq!(bump("==1.24.0.*", "1.26.3"), "==1.26.3.*");
        assert_eq!(bump("==1.24.*", "1.26.3"), "==1.26.*");
        assert_eq!(bump("==1.*", "2.6.3"), "==2.*");
        assert_eq!(bump("~=1.4", "2.0.0"), "~=2.0");
        assert_eq!(bump("~=1.4.2", "2.0.0"), "~=2.0.0");
        assert_eq!(bump("~1.2", "2.3.4"), "~2.3");
        assert_eq!(bump("~1.2.3", "2.3.4"), "~2.3.4");
    }

    // `~=X.Y` locks the major only; `~=X.Y.Z` locks major and minor. The rule
    // is chosen by declared precision, and must survive a rewrite.
    #[test]
    fn compatible_precision_survives_a_rewrite() {
        let spec = VersionSpec::parse("~=1.4").unwrap();
        assert!(spec.satisfies(&Version::from_str("1.9.0").unwrap()));

        let rewritten = spec
            .rewrite_candidate(
                &Version::from_str("2.0.0").unwrap(),
                UpdateMode::Latest,
                RequirementSyntax::Python,
            )
            .unwrap();
        assert!(
            rewritten.satisfies(&Version::from_str("2.9.0").unwrap()),
            "rewriting ~=1.4 must not start locking the minor"
        );

        let narrow = VersionSpec::parse("~=1.4.2").unwrap();
        assert!(!narrow.satisfies(&Version::from_str("1.9.0").unwrap()));
    }

    #[test]
    fn long_release_prefixes_match_at_declared_precision() {
        let cases = [
            ("~=1.4.5.0", "1.4.5.1", true),
            ("~=1.4.5.0", "1.4.6", false),
            ("~=1.4.5.2", "1.4.5.1", false),
            ("~=1.4.5.0.0", "1.4.5.1", false),
            ("==1.2.3.4.*", "1.2.3.4.5", true),
            ("==1.2.3.4.*", "1.2.3.5", false),
            ("==1.2.3.0.*", "1.2.3", true),
            ("==1!1.2.3.4.*", "2!1.2.3.4", false),
        ];
        for (spec, candidate, matches) in cases {
            assert_eq!(
                VersionSpec::parse(spec)
                    .unwrap()
                    .satisfies(&Version::from_str(candidate).unwrap()),
                matches,
                "{spec} against {candidate}"
            );
        }
    }

    #[test]
    fn rewrites_preserve_long_release_precision() {
        let candidate = Version::from_str("2!3.4.5rc1").unwrap();
        let cases = [
            ("~=1.2.3.4", "~=2!3.4.5.0rc1"),
            ("==1.2.3.4.5.*", "==2!3.4.5.0.0.*"),
        ];
        for (spec, expected) in cases {
            let rewritten = VersionSpec::parse(spec)
                .unwrap()
                .rewrite_candidate(&candidate, UpdateMode::Latest, RequirementSyntax::Python)
                .unwrap();
            assert_eq!(rewritten.to_string(), expected);
            assert_eq!(VersionSpec::parse(expected).unwrap(), rewritten);
        }
    }

    // A compound spec that happens to contain a `*` is a range first.
    #[test]
    fn a_wildcard_inside_a_compound_spec_is_not_one_wildcard() {
        let spec = VersionSpec::parse(">=1.0,<2.*").unwrap();
        assert!(
            matches!(spec, VersionSpec::Complex(_)),
            "got {spec:?}, expected Complex"
        );
        assert!(matches!(
            VersionSpec::parse(">=1.0,<2.0").unwrap(),
            VersionSpec::Range { .. }
        ));
    }

    // A post-release is strictly newer than the release it patches. Ranking it
    // as a pre-release made pcu report a package one release behind, and made
    // its global mode print `1.4.0.post1 -> 1.4.0` with an upgrade command that
    // was a downgrade.
    #[test]
    fn post_releases_sort_above_their_base() {
        let lt = |a: &str, b: &str| {
            let (va, vb) = (Version::from_str(a).unwrap(), Version::from_str(b).unwrap());
            assert!(va < vb, "expected {a} < {b}");
        };

        lt("1.4.0", "1.4.0.post1");
        lt("1.4.0.post1", "1.4.0.post2");
        lt("1.4.0.post2", "1.4.1");
        lt("1.4.0rc1", "1.4.0.post1");
        lt("1.0.0-post1", "1.0.0.post2");
        lt("1.0.0", "1.0.0-1");

        for s in ["1.4.0.post1", "1.4.0post1", "1.4.0.post", "1.4.0-post1"] {
            let v = Version::from_str(s).unwrap();
            assert!(!v.is_prerelease(), "{s} is not a pre-release");
            assert!(v.post.is_some(), "{s} is a post-release");
        }

        assert_eq!(Version::from_str("1.4.0.post1").unwrap().post, Some(1));
        assert_eq!(Version::from_str("1.4.0.post").unwrap().post, Some(0));
        assert_eq!(Version::from_str("1.4.0.post.3").unwrap().post, Some(3));
    }

    // Dev releases sit below everything at the same release, including
    // pre-releases, and a dev release attached to a pre or post sorts within it.
    #[test]
    fn dev_releases_sort_below_everything_at_the_same_release() {
        let lt = |a: &str, b: &str| {
            let (va, vb) = (Version::from_str(a).unwrap(), Version::from_str(b).unwrap());
            assert!(va < vb, "expected {a} < {b}");
        };

        lt("1.0.dev1", "1.0a1");
        lt("1.0a1.dev1", "1.0a1");
        lt("1.0.dev1", "1.0.dev2");
        lt("1.0a1", "1.0");
        lt("1.0", "1.0.post1.dev1");
        lt("1.0.post1.dev1", "1.0.post1");

        assert!(Version::from_str("1.0.dev1").unwrap().is_prerelease());
    }

    // An epoch reset is how a project starts its version numbering over. Before
    // it parsed, every release published after the reset was dropped and the
    // tool named an older version as latest.
    #[test]
    fn epoch_parses_and_dominates_the_release() {
        let v = Version::from_str("1!2.0.0").unwrap();
        assert_eq!(v.epoch, 1);
        assert_eq!((v.major, v.minor, v.patch), (2, 0, 0));
        assert_eq!(v.to_string(), "1!2.0.0");

        let low = Version::from_str("99.0.0").unwrap();
        assert!(low < v, "an epoch outranks any release tuple");
        assert!(Version::from_str("1!0.1").unwrap() > low);

        let mut versions = ["2023.1", "1!1.0", "2024.2"]
            .iter()
            .map(|s| Version::from_str(s).unwrap())
            .collect::<Vec<_>>();
        versions.sort();
        assert_eq!(versions.last().unwrap().original, "1!1.0");

        // A `!` that is not an epoch is malformed, not something to absorb.
        assert!(Version::from_str("a!1.0").is_err());
        assert!(Version::from_str("!1.0").is_err());
    }

    // The release tuple is not three fields. Truncating at the patch made
    // `1.2.3.4` and `1.2.3.5` compare equal, so a four-segment release could
    // never be reported as an update over its predecessor.
    #[test]
    fn release_tuple_keeps_every_segment() {
        let v = Version::from_str("1.2.3.4").unwrap();
        assert_eq!(v.release, vec![1, 2, 3, 4]);
        assert!(Version::from_str("1.2.3.4").unwrap() < Version::from_str("1.2.3.5").unwrap());
        assert!(Version::from_str("1.2.3").unwrap() < Version::from_str("1.2.3.1").unwrap());
        assert_eq!(
            Version::from_str("1.2").unwrap(),
            Version::from_str("1.2.0").unwrap()
        );
    }

    #[test]
    fn semver_prerelease_tags_use_the_original_identifiers() {
        let parse = |s: &str| s.parse::<Version>().unwrap();
        let stable = parse("1.0.0");
        for syntax in [RequirementSyntax::Cargo, RequirementSyntax::Npm] {
            for tag in ["1.0.0-r1", "1.0.0-rev2", "1.0.0-post1", "1.0.0-1"] {
                let candidate = parse(tag);
                assert!(syntax.is_prerelease(&candidate));
                assert!(syntax.compare(&candidate, &stable).is_lt(), "{tag}");
                assert!(!VersionSpec::Any.satisfies_with_syntax(&candidate, syntax));
                let writable = VersionSpec::parse("=1.0.0")
                    .unwrap()
                    .rewrite(&candidate, UpdateMode::Latest, syntax)
                    .unwrap();
                assert!(writable.requirement(syntax).unwrap().ends_with(tag));
            }
            for (low, high) in [
                ("1.0.0-canary", "1.0.0-rc"),
                ("1.0.0-pre1", "1.0.0-rc1"),
                ("1.0.0-rc10", "1.0.0-rc2"),
                ("1.0.0-rc.2", "1.0.0-rc.10"),
                ("1.0.0-rc.1", "1.0.0-rc1"),
                ("1.0.0-RC1", "1.0.0-rc1"),
                ("1.0.0-18446744073709551616", "1.0.0-18446744073709551617"),
                ("1.0.0-10", "1.0.0-a"),
                ("1.0.0-a", "1.0.0-a.1"),
                ("1.0.0-a.b", "1.0.0-a-b"),
            ] {
                assert!(syntax.compare(&parse(low), &parse(high)).is_lt(), "{low}");
                let spec = VersionSpec::parse(&format!(">{low}")).unwrap();
                assert!(spec.satisfies_with_syntax(&parse(high), syntax), "{high}");
            }
            assert!(syntax.compare(&parse("1.0.0+build"), &stable).is_eq());
        }
    }

    #[test]
    fn python_prerelease_aliases_share_ordering_and_matching() {
        let syntax = RequirementSyntax::Python;
        let rc1 = "1.0rc1".parse::<Version>().unwrap();
        let rc2 = "1.0rc2".parse::<Version>().unwrap();
        let spec = VersionSpec::parse("==1.0rc2").unwrap();
        for spelling in ["1.0pre2", "1.0-c.2", "1.0_preview_2", "1.0RC02"] {
            let candidate = spelling.parse().unwrap();
            assert!(syntax.compare(&candidate, &rc1).is_gt(), "{spelling}");
            assert!(syntax.compare(&candidate, &rc2).is_eq(), "{spelling}");
            assert!(spec.satisfies_with_syntax(&candidate, syntax), "{spelling}");
        }
        assert_eq!(
            "1.0rc".parse::<Version>().unwrap(),
            "1.0pre0".parse::<Version>().unwrap()
        );
        assert_eq!(
            "1.0-1".parse::<Version>().unwrap(),
            "1.0.post1".parse::<Version>().unwrap()
        );
    }

    #[test]
    fn python_ordered_specifiers_use_public_versions_and_exclusive_bounds() {
        for (requirement, candidate, expected) in [
            ("<=1.0", "1.0+cpu", true),
            (">=1.0", "1.0+cpu", true),
            (">1.0", "1.0+cpu", false),
            (">1.0", "1.0.0.post1", false),
            (">1.0", "1.0-1", false),
            (">1.0", "1.0.1.post1+cpu", true),
            (">1.0.post1", "1.0.post2", true),
            (">1.0", "1!1.0.post1", true),
            (">1.0rc1", "1.0pre1.post1", false),
            (">1.0rc1", "1.0rc2.post1", true),
            ("<2.0", "2.0rc1", false),
            ("<2.0", "2.0rc1.post1", false),
            ("<2.0.post2", "2.0.post2.dev1", false),
            ("<2.0.post2", "2.0.post1.dev1", true),
            ("<2.0.post2", "2.0rc1.post2.dev1", true),
            ("<2.0rc2", "2.0pre1", true),
            (">=1.0,<2.0", "2.0rc1", false),
            (">=1.0,<2.0", "1.0+cpu", true),
            ("~=1.0", "1.0+cpu", true),
        ] {
            let spec = VersionSpec::parse(requirement).unwrap();
            let version = candidate.parse().unwrap();
            assert_eq!(
                spec.satisfies_with_syntax(&version, RequirementSyntax::Python),
                expected,
                "{requirement} against {candidate}"
            );
        }
    }

    // PEP 440 orders local versions, so two builds of the same release are two
    // different releases. Semver excludes build metadata from precedence; the
    // deviation is deliberate and documented on `Version`.
    #[test]
    fn local_numbers_have_no_machine_word_limit() {
        let big = Version::from_str("1+18446744073709551616").unwrap();
        assert!(big > Version::from_str("1+18446744073709551615").unwrap());
        assert_eq!(big, Version::from_str("1+018446744073709551616").unwrap());
    }

    #[test]
    fn local_segments_are_ordered_not_ignored() {
        let cpu = Version::from_str("1.0.0+cpu").unwrap();
        let cu = Version::from_str("1.0.0+cu118").unwrap();
        assert_ne!(cpu, cu);
        assert!(cpu < cu);
        assert!(Version::from_str("1.0.0").unwrap() < cpu);
        assert!(Version::from_str("1.0.0+1").unwrap() > Version::from_str("1.0.0+abc").unwrap());
        assert!(
            Version::from_str("1.0.0+build.2").unwrap()
                > Version::from_str("1.0.0+build.1").unwrap()
        );
    }

    #[test]
    fn test_satisfies() {
        let spec = VersionSpec::parse(">=1.0.0,<2.0.0").unwrap();
        assert!(spec.satisfies(&Version::from_str("1.5.0").unwrap()));
        assert!(!spec.satisfies(&Version::from_str("2.0.0").unwrap()));
        assert!(!spec.satisfies(&Version::from_str("0.9.0").unwrap()));
    }
}
