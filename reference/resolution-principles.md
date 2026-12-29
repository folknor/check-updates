# Resolution principles

What these tools are for, and the rules that follow from it. This page is
binding: code that contradicts it is wrong, and a finding that proposes
contradicting it should be refused with a pointer here.

## The purpose

`ccu`, `pcu` and `ncu` are **opportunistic**. They exist to report newer
versions that the ecosystem's own updater does not surface.

`cargo update`, `pnpm update`, `npm update`, `uv lock` and their kin all
resolve *within the declared constraint* and, where the registry has one, within
the maintainer's recommended tag. Anything they already tell you is not this
tool's job. The value is entirely in the gap: the release that exists, is
newer, and that your package manager will never mention because your manifest or
the registry's metadata keeps it out of view.

The consequence, stated as a rule:

> **When in doubt, inform.** If a higher version exists, say so. A tool that
> stays quiet about a newer release has failed at the only thing it does.

## Rules that follow

**1. Never cap the reported latest.** `latest` is the highest eligible release
in the registry answer. Yanked releases and deprecated npm releases are
ineligible. Stable releases are eligible by default. Without `--pre-release`,
prereleases are eligible when they share the release tuple of an installed
prerelease or a prerelease named by the declaration. Global checks have only
the installed version as context. With `--pre-release` all non-withdrawn
prereleases are eligible. The manifest constraint and same-major policy
select the preferred target separately from `latest`. A Python major series
includes the epoch. With no eligible release in the installed series,
a global same-major check reports an unknown or withdrawn verdict.
Global JSON keeps the highest eligible release in `latest` and
`latest_version`, even when `verdict.target` is lower or absent.

The npm case shows why, and the mechanism is worth stating precisely because it
is easy to get backwards. `dist-tags.latest` is set to whatever was published
most recently without an explicit `--tag`; it is not maintained as "the highest
version". A maintainer who backports 1.5.1 after shipping 2.0.0 moves the tag
down to 1.5.1, where it stays.

The two npm tools then disagree with each other and both miss 2.0.0, for
different reasons: `npm update` resolves inside the declared range and stops at
1.5.1, while `npm outdated` reports the tag in its Latest column and also says
1.5.1. Treating the tag as a ceiling here would reproduce that blind spot in the
one tool meant to cover it.

The residual risk is accepted knowingly: a 2.0.0 published on an abandoned line
and never promoted to `latest` is still semver-stable, so it will be reported.
Under rule 2 that is the right trade - the user is told it exists, and the
write policy keeps `-u` from writing it.

**2. Withholding an update and hiding it are different acts.** It is correct to
refuse to *write* a risky update without `--force`. It is not correct to stop
*mentioning* it. Every safety mechanism belongs on the write path - severity
classification and the write policy - never on the reporting path.

This is why `in_range` for an unbounded floor (`>=`, `>`) is the newest release
in the dependency's current major series rather than the absolute latest: it
keeps `in_range` distinct from `latest`, so `has_newer_available()` can fire and
the "(x.y.z available)" hint still names the major release. Collapsing the two
fields removes a safe intermediate target *and* silences the hint about the
version it was protecting the user from. See
`DependencyResolver::calculate_in_range`.

The patch and minor write policies preserve the upper bound of a modelled
range. Only the latest policy (`-uf`) can raise that bound. Every rewrite
must validate both the original operands and their replacements and
admit its target in the declaration's syntax. Ceiling-only constraints,
exclusions and strict lower bounds remain as written. When updating to latest,
JSON identifies that target and any blocker. Terminal summaries count blocked
targets. Without a lock or declared floor, a ceiling alone can identify
an in-range release but supplies no baseline for an edit.

Which edit a policy selects for a declaration - and so which version it
writes - is decided once (`DependencyCheck::selected` in core). The planned
row (`core::plan`) that the table, JSON, counts, writer and update hint
consume reads that decision; no CLI re-derives it. A selected edit is a
validated replacement for the declaration's interval; the writer may still
report it `unchanged` when the replacement text equals what is there.

A row's `updatable` says whether some policy selects an edit for the version
the row shows. It is false for an up-to-date row, a failed lookup, a blocked
target, and a shown version that no policy selects (a major bump the patch and
minor policies decline while `--force` selects a newer one). `blocked_reason`
is separate: it explains a shown version the declaration cannot be rewritten
to, and is absent when the version is expressible but withheld by policy. The
terminal hint after a report offers only the update flags that select an edit
for at least one listed row.

**3. A row that cannot be written must still be shown, and must say so.** An
unmodellable constraint, a registry that could not be reached, a dependency
whose declaration could not be located - each is a thing the user should know
about. Dropping it from the table or the JSON is the worst outcome; showing it
with an honest reason is the right one. "We could not check" and "up to date"
must never render the same way.

Every manifest write requires a parser-proven requirement span. An available
target without a writable span carries the `unlocatable` blocker. A located pcu
manifest outside its project carries the `outside-project` blocker. Before
replacing a manifest, the writer checks that its canonical path still
resolves to itself and its contents still match the snapshot. Requirements
with per-declaration pip hashes carry the `hash-pinned` blocker, including
when the hash options appear on continuation lines. These blockers apply to
every update policy.

A declaration is identified by its canonical file path and byte interval.
Registry lookup uses package identity, which includes the registry and the
upstream name. A declaration carries an explicit source from its parser.
Cargo resolves aliases to an index identity before lookup, and the crates.io
git and sparse indexes have one identity. Shared lookup failures are attributed
to each affected alias. Known direct, alternate or ambiguous sources that
cannot be queried are reported as not checked before version comparison and
write planning. Index settings outside the project's files - `pip.conf`,
user or system `uv.toml`, `PIP_*` and `UV_*` environment variables - are not
historical installed-source evidence: the environment pcu runs in does not say which installer,
or which configuration, produced a project's installed packages. Unlocked comparisons also follow
project-local evidence. They cannot predict a future installer invocation
with user settings or environment overrides.

A uv project's source settings are project-local, and pcu reads which files
govern them the way uv does, then classifies conservatively. A workspace member's `tool.uv.sources` entry for a name shadows
the root's whole entry, and otherwise the root's entry applies. Index
settings that decide where a plain requirement resolves come from the root
for a member and from the manifest itself otherwise, with a `uv.toml` beside
that `pyproject.toml` replacing its `tool.uv` settings; a member's own
indexes serve only its named sources. A setting that may route a plain
requirement off PyPI makes it ambiguous, and any pinned `index` source is an
alternate registry even when it names PyPI; `no-sources` is not modelled, so
a requirement with a source entry stays not checked. If that configuration
cannot be read, or holds a value of the wrong shape, each requirement whose
source depends on it is reported as not checked with the reason. A Poetry or
PDM manifest keeps its own file's settings.

pcu checks a symlinked pyproject or Conda manifest outside its directory
without planning edits to it. Escaped TOML strings and requirements split
across physical lines remain read-only when the parser cannot prove one
contiguous source interval for the version. Manifest writes recheck the
resolved path before preparing the replacement and before comparing bytes.
A concurrent edit or directory swap after the last check can still race
the rename.

Project JSON lists unchecked declarations in `errors`. These entries retain
the historical `kind: "registry_unsupported"` tag and carry a kebab-case
`reason` class, a human-readable `message`, and `file`, `section`, `key`
and `raw` fields. `package` identifies the upstream package when known
and otherwise repeats the declaration label. A flat requirements file has
an empty section and may use a line label. `raw` contains the available
manifest value or requirement text. Cargo entries include `registry` when
a registry alias is available. npm entries retain their `name` field and
preserve structured JSON values in `raw`. Fetch failures can use the same
historical kind and lack the declaration fields.

Shared declarations, including Cargo workspace requirements,
can have several consumers. The writer collapses identical edits to one
interval and rejects conflicts and overlaps. It compares each manifest with
the parser's snapshot, edits only the planned intervals, and replaces each
changed file atomically.

Project JSON carries a top-level `writes` array with one entry per distinct
declaration submitted to the writer: `declaration` (`file`, `start`, `end`)
and a `status` of `written`, `unchanged` (the rewrite was byte-identical),
`failed` (with a `reason`), or `skipped` (not attempted after an earlier
failure). The array is empty without `-u`, and it is emitted even when a
write fails; the process still exits nonzero afterwards. The terminal
"Dependencies updated" table lists only declarations whose status is
`written`, and the changed-file list and install or sync advice follow the
files actually written, including on partial success.

The installed version is the same kind of fact. A lock-file version is used
only when the lock file proves *this* declaration resolved to it: the right
importer, the right edge, a registry release of the right package. A copy
installed for another workspace member or another range is not evidence. When
no lock governs the declaration and the tool finds no known redirection, the
declared floor is the baseline. When a governing lock or a resolution mechanism
exists but cannot answer, the installed version is unknown
(`Installed::Unknown` in core). An unknown row has no current version at all -
an override can install below the declared floor, so the floor would hide a
release - and it is compared against latest, never written, and says why.

ncu uses project registry selectors when a lock contains only an integrity
hash. User configuration and past install flags are outside that evidence.
Global npm listings without a recorded origin retain the public npm default.
When a tarball URL is present it must identify the listed package and release.

For npm-ecosystem locks the edge is the declaration in its dependency group.
When a package.json names a package in more than one of `dependencies`,
`optionalDependencies` and `devDependencies`, only the declaration the
package manager uses resolved to anything, and it must be the one the
current manifest uses and the one the lock recorded: a shadowed declaration,
or one the lock recorded in another group, is unknown. A lock format that does
not record which project declared each range cannot prove an edge at all, so
npm `lockfileVersion` 1 and yarn classic locks leave every installed version
they govern unknown. Yarn berry proves the edge from the workspace's own
entry, which records the range that took effect but not its group, so berry
cannot see a declaration moved between groups with the same range; berry
resolves a descriptor without regard to its group, so the move does not
change the release. For TypeScript, fsevents and resolve, the effective
Berry descriptor includes its built-in compatibility patch. A patched
locator does not establish an unmodified registry release.

Project JSON reports unknown resolution with `installed_unknown_kind` for
programs and `installed_unknown_reason` for people. The kind is one of
`unreadable_lock`, `unreadable_entry`, `unclear_ownership`, `consumer_missing`,
`edge_missing`, `stale`, `ambiguous`, `other_source`, `redirected`,
`members_disagree`, `unverified_registry`, or `unsupported_resolution`. A selected Python lock with no
readable pin for a dependency yields `edge_missing` even when the lock is empty.

The Python CLI selects a lock for each detected manifest using its package
manager. For `pyproject.toml`, an explicit Poetry, PDM, or uv tool table
takes precedence over lock discovery. A `pyproject.toml` without a Poetry or
PDM table, that declares no workspace of its own and does not set
`tool.uv.managed = false`, is first checked for uv workspace membership the
way uv does it: the nearest ancestor directory with a `pyproject.toml`
decides, and if it declares a `[tool.uv.workspace]` whose `members` include
the directory and whose `exclude` does not, that root's `uv.lock` governs the
member, and its own or a descendant lock does not. If discovery cannot read
the configuration it needs, installed resolution is unknown. The lock entry
must sit at the member's path and, when the member declares `[project].name`,
carry that name. A multi-clause specifier set is checked against a pin clause
by clause when every clause uses a PEP 440 comparison operator other than
arbitrary equality (`===`); any other set leaves the pin unsupported.
A unique uv edge supplies both the source and the pin. Competing forks
remain ambiguous. Poetry and PDM group exclusions disqualify a pin. An
environment marker on either side leaves the pin unsupported when coverage
cannot be established.

A single requirements root uses `requirements.lock` by convention. Multiple
independent roots leave ownership unknown. Generated headers cannot reliably
establish the working directory or which inputs were constraints. Requirements
reached through includes inherit their root's lock and sync advice. Conda
environment manifests use `conda-lock.yml` or `conda-lock.yaml`. If a standalone `pylock.toml` is present and
the detector cannot tie it to the manifest, installed resolution is unknown.

**4. Silence is a defect, not a default.** A parse failure, a skipped release,
an unreadable lock entry or a subprocess that did not run are all reasons a
newer version might exist and go unreported. They get a diagnostic. The
recurring failure in this codebase has been the quiet `unwrap_or`, `ok()?`,
`_ => Ok(Vec::new())` and `if let Ok(..)` that turn "we do not know" into "there
is nothing".

An unreadable registry release that could supply a target leaves the highest
version unproven. The check fails with a diagnostic, even when other releases
are readable. JSON fetch errors include the complete `unreadable_versions`
list when the shared release parser records unreadable strings.

A readable registry answer can have zero eligible targets. Project reports
show `latest: null` with `check_failed: false` in that case. A verified installed
release can carry `installed_withdrawal` even when no eligible update exists.
Global JSON exposes this field on the verdict, whose status is `withdrawn`
when the installed release was withdrawn and there is no newer target under
the selected policy. The project and global tables identify yanked and
deprecated installs. The usual update policy still governs which replacements
are writable, and checks never recommend a downgrade to escape withdrawal.

Publication dates remain available for readable installed prereleases and
withdrawn releases. Date and withdrawal lookup use parsed release identity,
so equivalent spellings match. Release identity is equality under the same
ecosystem ordering that ranks releases: Cargo and npm ignore SemVer build
metadata, and Python local versions retain their own ordering and dates.

## What this does not license

Being opportunistic is about *reporting*, not about writing. These tools edit
manifests, and the bar there is the opposite: write only what was asked for,
only where it was read from, and never a value that was not understood. An
update that is reported enthusiastically and written conservatively is the
intended shape.

Nor does it license inventing information. Reporting a version that does not
exist, or comparing against an unrelated package, is worse than silence.

The case that settled this: pcu used to resolve conda-channel dependencies from
`environment.yml` against PyPI, because it had one registry client and used it
for everything. `python`, `mkl` and `cudatoolkit` came back as fetch errors, and
`pytorch` matched an abandoned PyPI stub with no relation to the conda package
of the same name - so the user was offered an update computed from a different
project's version history, and `-u` would have written it. Those dependencies
are now listed as deliberately unchecked, with the reason, which is the correct
shape: say what you do not know rather than guessing at it.
