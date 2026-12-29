//! Is this directory a workspace member?
//!
//! One predicate, [`Membership::claim`], answers that for every caller. Root
//! discovery walks candidate directories below the root and asks it; a run
//! pointed at a member asks it of each ancestor. Patterns compile once, when
//! the declaration is read, so a pattern ncu cannot evaluate is the same
//! uncertainty from both sides rather than a diagnostic in one and a silent
//! "not claimed" in the other.

use std::path::{Path, PathBuf};

use super::files::DirFacts;
use super::manager::Manager;

/// Directory names that never contain a workspace member's own `package.json`,
/// only installed or vendored third-party copies of one.
const NEVER_A_MEMBER: &[&str] = &["node_modules", "bower_components", "jspm_packages"];

/// The membership declared at one directory, with what reading it reported.
pub(super) struct MembershipRead {
    /// `Ok(None)` when the directory declares no workspace. `Err` when an
    /// unreadable or malformed declaration, or competing managers, leave
    /// membership unclear.
    pub(super) result: Result<Option<Membership>, String>,
    /// Things worth telling the user even when the read succeeded.
    pub(super) notes: Vec<String>,
}

/// One workspace pattern as written, with its compiled brace arms.
#[derive(Debug)]
struct Rule {
    /// The normalized, unexpanded text. npm matches later rule text against
    /// earlier exclusions, so the text itself carries meaning.
    text: String,
    arms: Vec<Arm>,
    /// Why some part of this rule cannot be evaluated, if it cannot.
    unsupported: Option<String>,
    /// An include no exclusion removes: bun keeps a directory listed by its
    /// path. Judged on the pattern as written, before brace expansion, so
    /// `packages/{a,b}` is a glob an exclusion can still narrow.
    exempt: bool,
}

#[derive(Debug)]
struct Arm {
    pattern: glob::Pattern,
    /// The components before the first one holding a wildcard.
    literal_prefix: Vec<String>,
    /// The deepest relative path this arm can match, unless it holds `**`.
    depth: Option<usize>,
}

impl Rule {
    fn new(text: String, braces: bool) -> Self {
        let expanded = if braces {
            brace_expansion::expand(&text)
                .into_iter()
                .map(|arm| normalize_pattern(&arm))
                .collect()
        } else {
            vec![text.clone()]
        };
        let mut arms = Vec::new();
        let mut problems = Vec::new();
        for arm in expanded {
            let components: Vec<&str> = arm.split('/').filter(|c| !c.is_empty()).collect();
            if arm.starts_with('/') {
                problems.push(format!("{arm:?} is an absolute path"));
                continue;
            }
            if components.contains(&"..") {
                problems.push(format!("{arm:?} steps out with `..`"));
                continue;
            }
            match glob::Pattern::new(&arm) {
                Ok(pattern) => arms.push(Arm {
                    pattern,
                    literal_prefix: components
                        .iter()
                        .take_while(|c| !c.contains(['*', '?', '[']))
                        .map(|c| (*c).to_string())
                        .collect(),
                    // glob only accepts `**` as a whole component; `[**]`
                    // is a character class.
                    depth: (!components.contains(&"**")).then_some(components.len()),
                }),
                Err(error) => problems.push(format!("{arm:?} is not a valid glob ({error})")),
            }
        }
        let unsupported = (!problems.is_empty()).then(|| {
            format!(
                "workspace pattern {text:?} cannot be evaluated: {}",
                problems.join("; ")
            )
        });
        Self {
            text,
            arms,
            unsupported,
            exempt: false,
        }
    }

    /// A rule that names something no arm can evaluate, for `reason`.
    fn unsupported(text: String, reason: &str) -> Self {
        Self {
            unsupported: Some(format!(
                "workspace pattern {text:?} cannot be evaluated: {reason}"
            )),
            text,
            arms: Vec::new(),
            exempt: false,
        }
    }

    /// Whether a valid arm of this rule matches `subject`, a relative path or
    /// another rule's text.
    fn matches(&self, subject: &str) -> bool {
        self.arms
            .iter()
            .any(|arm| arm_matches(&arm.pattern, subject))
    }
}

/// Whether `pattern` matches `relative`, a slash-separated directory path.
fn arm_matches(pattern: &glob::Pattern, relative: &str) -> bool {
    let options = glob::MatchOptions {
        require_literal_separator: true,
        require_literal_leading_dot: true,
        ..glob::MatchOptions::new()
    };
    let text = pattern.as_str();
    let trailing_globstar = text == "**" || text.ends_with("/**");
    // glob's recursive wildcard consumes complete path components, including
    // their separators. Here the subject names a directory, and a trailing
    // `**` also names the directory it starts from, as npm's globbing does.
    pattern.matches_with(relative, options)
        || (trailing_globstar && pattern.matches_with(&format!("{relative}/"), options))
}

/// The answer to "does this declaration make that directory a member?".
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Claim {
    Member,
    NotMember,
    /// A pattern ncu cannot evaluate might decide it either way.
    Unknown(String),
}

/// One package manager's workspace member patterns, after the manager's own
/// rule processing (npm's cancellation). Empty when that manager reads no
/// declaration here, which claims nothing.
#[derive(Debug, Default)]
pub(super) struct RuleSet {
    includes: Vec<Rule>,
    excludes: Vec<Rule>,
    /// One diagnostic per declared pattern that cannot be evaluated, taken
    /// before rule processing: a rule npm cancels stops deciding anything,
    /// but its syntax is still reported.
    problems: Vec<String>,
    /// This manager's declaration could not be read: every answer it gives
    /// is unknown, for this reason.
    broken: Option<String>,
}

impl RuleSet {
    fn new(includes: Vec<Rule>, excludes: Vec<Rule>, problems: Vec<String>) -> Self {
        Self {
            includes,
            excludes,
            problems,
            broken: None,
        }
    }

    /// The one rule. An exempt inclusion settles it; then a definite
    /// exclusion; a definite inclusion stands unless an exclusion ncu cannot
    /// evaluate might remove it; with no definite inclusion, an inclusion ncu
    /// cannot evaluate might add it.
    fn claim_relative(&self, relative: &str) -> Claim {
        if let Some(reason) = &self.broken {
            return Claim::Unknown(reason.clone());
        }
        if self
            .includes
            .iter()
            .any(|rule| rule.exempt && rule.matches(relative))
        {
            return Claim::Member;
        }
        if self.excludes.iter().any(|rule| rule.matches(relative)) {
            return Claim::NotMember;
        }
        let unsupported = |rules: &[Rule]| rules.iter().find_map(|rule| rule.unsupported.clone());
        if self.includes.iter().any(|rule| rule.matches(relative)) {
            return unsupported(&self.excludes).map_or(Claim::Member, Claim::Unknown);
        }
        unsupported(&self.includes).map_or(Claim::NotMember, Claim::Unknown)
    }
}

/// Workspace membership declared at one directory: one rule set per package
/// manager that may have installed from it. Usually one; several when the
/// evidence leaves the manager open, and then only an answer every set
/// gives is an answer.
#[derive(Debug, Default)]
pub(super) struct Membership {
    sets: Vec<RuleSet>,
    berry: bool,
    /// Why there are several sets.
    ambiguity: Option<String>,
}

impl Membership {
    #[cfg(test)]
    fn single(set: RuleSet) -> Self {
        Self {
            sets: vec![set],
            berry: false,
            ambiguity: None,
        }
    }

    pub(super) fn problems(&self) -> Vec<String> {
        let mut problems: Vec<String> = Vec::new();
        for problem in self.sets.iter().flat_map(|set| &set.problems) {
            if !problems.contains(problem) {
                problems.push(problem.clone());
            }
        }
        problems
    }

    /// Whether this membership, declared at `root`, makes `project` a member.
    pub(super) fn claim(&self, root: &Path, project: &Path) -> Claim {
        let Ok(relative) = project.strip_prefix(root) else {
            return Claim::NotMember;
        };
        let path = slash_path(relative);
        if path.is_empty() || path.split('/').any(|name| self.pruned(name)) {
            return Claim::NotMember;
        }
        self.claim_relative(&path)
    }

    /// Berry's fast-glob ignores only these trees. Hidden directories
    /// additionally require a pattern naming the leading dot explicitly.
    fn pruned(&self, name: &str) -> bool {
        if self.berry {
            matches!(name, "node_modules" | ".git" | ".yarn")
                || (name.starts_with('.')
                    && !self
                        .sets
                        .iter()
                        .flat_map(|set| &set.includes)
                        .flat_map(|rule| &rule.arms)
                        .any(|arm| {
                            arm.pattern
                                .as_str()
                                .split('/')
                                .any(|part| part.starts_with('.'))
                        }))
        } else {
            NEVER_A_MEMBER.contains(&name) || name.starts_with('.')
        }
    }

    /// The answer every candidate manager gives, or unknown.
    fn claim_relative(&self, relative: &str) -> Claim {
        let mut answers = self.sets.iter().map(|set| set.claim_relative(relative));
        let Some(first) = answers.next() else {
            return Claim::NotMember;
        };
        if answers.all(|answer| answer == first) {
            return first;
        }
        Claim::Unknown(format!(
            "{}, and the candidate managers' workspace rules disagree about {relative}",
            self.ambiguity
                .as_deref()
                .unwrap_or("the package manager is unclear")
        ))
    }

    /// The members below `root`, in discovery order: by the first include
    /// arm that matches, then by manifest path, as a glob per arm returned
    /// them. Each is the relative directory. The order decides which of two
    /// spellings of one manifest survives the caller's deduplication.
    ///
    /// The walk only over-approximates where members can be; every candidate
    /// holding a `package.json` is judged by [`Self::claim_relative`], the
    /// same predicate a run inside the member uses. It follows directory
    /// symlinks, as a filesystem glob does. Descent admitted by an arm of
    /// bounded depth is finite and always proceeds; descent admitted only by a
    /// `**` arm refuses a symlink back into the current branch.
    pub(super) fn discover(&self, root: &Path, diagnostics: &mut Vec<String>) -> Vec<PathBuf> {
        let arms: Vec<&Arm> = self
            .sets
            .iter()
            .flat_map(|set| &set.includes)
            .flat_map(|rule| &rule.arms)
            .collect();
        let mut found: Vec<(usize, PathBuf)> = Vec::new();
        if !arms.is_empty() {
            let mut walk = Walk {
                membership: self,
                arms: &arms,
                found: &mut found,
                diagnostics,
            };
            let branch = vec![std::fs::canonicalize(root).ok()];
            walk.visit(root, &mut Vec::new(), &branch);
        }
        found.sort_by_cached_key(|(order, relative)| (*order, relative.join("package.json")));
        found.into_iter().map(|(_, relative)| relative).collect()
    }
}

struct Walk<'a> {
    membership: &'a Membership,
    arms: &'a [&'a Arm],
    found: &'a mut Vec<(usize, PathBuf)>,
    diagnostics: &'a mut Vec<String>,
}

impl Walk<'_> {
    fn visit(&mut self, dir: &Path, relative: &mut Vec<String>, branch: &[Option<PathBuf>]) {
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(error) => {
                self.diagnostics.push(format!(
                    "workspace members under {} could not be listed: {error}",
                    dir.display()
                ));
                return;
            }
        };
        let mut children: Vec<(String, PathBuf)> = Vec::new();
        for entry in entries {
            match entry {
                Ok(entry) => {
                    if let Some(name) = entry.file_name().to_str() {
                        children.push((name.to_string(), entry.path()));
                    }
                }
                Err(error) => self.diagnostics.push(format!(
                    "workspace members under {} could not be listed: {error}",
                    dir.display()
                )),
            }
        }
        children.retain(|(name, path)| {
            !self.membership.pruned(name)
                // Follows symlinks; a dangling one is no directory.
                && self.probe(path).is_some_and(|metadata| metadata.is_dir())
        });
        children.sort();

        for (name, path) in children {
            relative.push(name);
            if let Some(bounded) = self.admits(relative) {
                // The candidate itself is judged whatever happens below it;
                // the cycle check only stops recursion.
                self.judge(&path, relative);
                let canonical = std::fs::canonicalize(&path);
                let descend = match &canonical {
                    _ if bounded => true,
                    Ok(canonical) if branch.iter().flatten().any(|seen| seen == canonical) => {
                        self.diagnostics.push(format!(
                            "{} leads back into its own parent directories; not searched for workspace members",
                            path.display()
                        ));
                        false
                    }
                    Ok(_) => true,
                    Err(error) => {
                        self.diagnostics.push(format!(
                            "{} could not be resolved ({error}); not searched for workspace members",
                            path.display()
                        ));
                        false
                    }
                };
                if descend {
                    let mut branch = branch.to_vec();
                    branch.push(canonical.ok());
                    self.visit(&path, relative, &branch);
                }
            }
            relative.pop();
        }
    }

    /// Whether any arm could match `relative` or something below it: `None`
    /// when none can, `Some(true)` when an arm of bounded depth can.
    fn admits(&self, relative: &[String]) -> Option<bool> {
        let mut admitted = None;
        for arm in self.arms {
            let prefix_agrees = relative
                .iter()
                .zip(&arm.literal_prefix)
                .all(|(have, want)| have == want);
            if !prefix_agrees {
                continue;
            }
            match arm.depth {
                Some(depth) if relative.len() <= depth => return Some(true),
                Some(_) => {}
                None => admitted = Some(false),
            }
        }
        admitted
    }

    /// The metadata of `path`, following symlinks. Absent is `None`; a
    /// failed inspection is `None` with a diagnostic, since it can hide a
    /// member.
    fn probe(&mut self, path: &Path) -> Option<std::fs::Metadata> {
        match std::fs::metadata(path) {
            Ok(metadata) => Some(metadata),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                self.diagnostics.push(format!(
                    "{} could not be inspected ({error}); workspace members there may be missed",
                    path.display()
                ));
                None
            }
        }
    }

    fn judge(&mut self, dir: &Path, relative: &[String]) {
        if !self
            .probe(&dir.join("package.json"))
            .is_some_and(|metadata| metadata.is_file())
        {
            return;
        }
        let text = relative.join("/");
        let claim = self.membership.claim_relative(&text);
        if let Claim::Unknown(reason) = &claim {
            // Kept: the per-manifest ownership search answers it exactly as a
            // run inside the directory would, which may find a nearer
            // workspace that settles it, or make its lock state unknown.
            self.diagnostics.push(format!(
                "{} may or may not be a workspace member ({reason})",
                dir.display()
            ));
        }
        if claim != Claim::NotMember {
            let order = self
                .arms
                .iter()
                .position(|arm| arm_matches(&arm.pattern, &text))
                .unwrap_or(usize::MAX);
            self.found.push((order, relative.iter().collect()));
        }
    }
}

/// Read the membership declared at `facts`' directory.
pub(super) fn read(facts: &DirFacts) -> MembershipRead {
    let mut notes = Vec::new();
    let result = read_declaration(facts, &mut notes);
    if let Ok(Some(membership)) = &result {
        notes.extend(
            membership
                .problems()
                .iter()
                .map(|problem| format!("{problem}; workspace members it names may be missed")),
        );
    }
    MembershipRead { result, notes }
}

fn read_declaration(
    facts: &DirFacts,
    notes: &mut Vec<String>,
) -> Result<Option<Membership>, String> {
    match facts.root_lock() {
        Ok(_) => {}
        Err(message) => {
            // A manifest that exists but cannot be read may declare a workspace.
            let declares = facts.pnpm().present
                || match facts.package_json() {
                    Ok(manifest) => manifest
                        .as_ref()
                        .is_some_and(|manifest| manifest.get("workspaces").is_some()),
                    Err(_) => true,
                };
            if declares {
                return Err(message);
            }
            notes.push(message);
            return Ok(None);
        }
    };

    let managers = facts.managers();
    let mut reads = Vec::new();
    for manager in &managers.candidates {
        reads.push(match manager {
            Manager::Pnpm => pnpm_rules(facts),
            manager => workspaces_patterns(facts).map(|patterns| {
                patterns.map(|patterns| match manager {
                    Manager::Npm => npm_rules(patterns.iter().map(String::as_str)),
                    Manager::YarnBerry => negating_rules(&patterns, Negation::Exclude, false),
                    Manager::Bun => negating_rules(&patterns, Negation::Exclude, true),
                    // pnpm is answered by its own arm above.
                    Manager::YarnClassic | Manager::Pnpm => {
                        negating_rules(&patterns, Negation::Unsupported, false)
                    }
                })
            }),
        });
    }
    // One manager whose declaration cannot be read leaves membership
    // unclear. Among several candidates, it is that candidate's answer
    // everywhere, so the others' rules still drive discovery and the rows
    // they find are judged, not dropped.
    if !reads.iter().any(Result::is_ok) {
        // There is always a candidate, so always an error here.
        return Err(reads.into_iter().find_map(Result::err).unwrap_or_default());
    }
    let mut sets = Vec::new();
    let mut declared = false;
    for read in reads {
        let set = match read {
            Ok(set) => set,
            Err(reason) => Some(RuleSet {
                broken: Some(reason),
                ..RuleSet::default()
            }),
        };
        declared |= set.is_some();
        sets.push(set.unwrap_or_default());
    }
    if !declared {
        return Ok(None);
    }
    Ok(Some(Membership {
        sets,
        berry: managers.candidates == [Manager::YarnBerry],
        ambiguity: managers.ambiguity.clone(),
    }))
}

/// pnpm's members: `pnpm-workspace.yaml` `packages`, never package.json.
fn pnpm_rules(facts: &DirFacts) -> Result<Option<RuleSet>, String> {
    let config = facts.pnpm();
    if let Some(error) = &config.error {
        return Err(error.clone());
    }
    let Some(packages) = config.get("packages") else {
        return Ok(None);
    };
    let path = facts.dir().join("pnpm-workspace.yaml");
    let patterns: Vec<String> = packages
        .as_sequence()
        .and_then(|list| {
            list.iter()
                .map(|value| value.as_str().map(str::to_string))
                .collect::<Option<Vec<_>>>()
        })
        .ok_or_else(|| format!("{}: `packages` is not a list of strings", path.display()))?;
    Ok(Some(negating_rules(&patterns, Negation::Exclude, false)))
}

/// The package.json `workspaces` patterns: an array, or Yarn's and bun's
/// `{ "packages": [...] }`.
fn workspaces_patterns(facts: &DirFacts) -> Result<Option<Vec<String>>, String> {
    let Some(manifest) = facts.package_json().clone()? else {
        return Ok(None);
    };
    let Some(workspaces) = manifest.get("workspaces") else {
        return Ok(None);
    };
    let malformed = || {
        format!(
            "{}: `workspaces` is not a list of strings",
            facts.dir().join("package.json").display()
        )
    };
    let list = match workspaces {
        serde_json::Value::Array(list) => list,
        serde_json::Value::Object(object) => match object.get("packages") {
            Some(serde_json::Value::Array(list)) => list,
            _ => return Err(malformed()),
        },
        _ => return Err(malformed()),
    };
    list.iter()
        .map(|value| value.as_str().map(str::to_string))
        .collect::<Option<Vec<_>>>()
        .map(Some)
        .ok_or_else(malformed)
}

/// What a leading `!` does under one manager's rules.
#[derive(Clone, Copy)]
enum Negation {
    /// Removes what it matches, wherever it stands in the list: pnpm, Yarn
    /// Berry (fast-glob) and bun.
    Exclude,
    /// Yarn Classic applies it when finding the workspace root from a member
    /// (micromatch) but not when discovering members from the root (each
    /// pattern globbed alone), so the two entry points disagree on it.
    Unsupported,
}

/// Braces expanded; `!` patterns per `negation`; with `bun_exemption`, an
/// include written without wildcards is never excluded.
fn negating_rules(patterns: &[String], negation: Negation, bun_exemption: bool) -> RuleSet {
    let (mut includes, mut excludes) = (Vec::new(), Vec::new());
    for pattern in patterns {
        match pattern.strip_prefix('!') {
            Some(negated) => excludes.push(match negation {
                Negation::Exclude => Rule::new(normalize_pattern(negated), true),
                Negation::Unsupported => Rule::unsupported(
                    normalize_pattern(pattern),
                    "Yarn Classic applies `!` patterns when finding the workspace root, \
                     but not when discovering members",
                ),
            }),
            None => {
                let text = normalize_pattern(pattern);
                let literal = !text.contains(['*', '?', '[', '{']);
                let mut rule = Rule::new(text, true);
                rule.exempt = bun_exemption && literal;
                includes.push(rule);
            }
        }
    }
    let problems = includes
        .iter()
        .chain(&excludes)
        .filter_map(|rule| rule.unsupported.clone())
        .collect();
    RuleSet::new(includes, excludes, problems)
}

/// npm's rules as a whole membership, for callers that have only patterns.
#[cfg(test)]
pub(super) fn npm_membership<'a>(patterns: impl Iterator<Item = &'a str>) -> Membership {
    Membership::single(npm_rules(patterns))
}

/// npm's rule processing, after `@npmcli/map-workspaces`: rules apply in
/// source order, and a later positive pattern's text, matched against an
/// earlier exclusion, cancels that whole exclusion. An exclusion whose valid
/// arms do not match it stays, unsupported arms and all: nothing proves it
/// inapplicable. Then any include whose text a surviving exclusion matches is
/// dropped.
fn npm_rules<'a>(patterns: impl Iterator<Item = &'a str>) -> RuleSet {
    let (mut includes, mut excludes) = (Vec::new(), Vec::<Rule>::new());
    let mut problems = Vec::new();
    for raw in patterns {
        let pattern = raw.trim_start_matches('!');
        let negated = (raw.len() - pattern.len()) % 2 == 1;
        let pattern = pattern.strip_prefix("./").unwrap_or(pattern);
        let pattern = normalize_pattern(pattern.trim_start_matches('/'));
        let rule = Rule::new(pattern, true);
        problems.extend(rule.unsupported.clone());
        if negated {
            excludes.push(rule);
        } else {
            excludes.retain(|excluded| !excluded.matches(&rule.text));
            includes.push(rule);
        }
    }
    let includes = includes
        .into_iter()
        .filter(|include| {
            !excludes
                .iter()
                .any(|excluded| excluded.matches(&include.text))
        })
        .collect();
    RuleSet::new(includes, excludes, problems)
}

/// `./packages/*/` and `packages/*` are the same pattern.
fn normalize_pattern(pattern: &str) -> String {
    let trimmed = pattern.trim();
    let trimmed = trimmed.strip_prefix("./").unwrap_or(trimmed);
    trimmed.trim_end_matches('/').to_string()
}

/// A relative path in the forward-slash form lock files and patterns use.
pub(super) fn slash_path(relative: &Path) -> String {
    relative
        .components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}
