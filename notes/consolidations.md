# Consolidations

1. An entry is removed entirely when completely resolved. No historical record
   stays here.
2. Stable IDs never change and are never reused; removal leaves a gap.
3. An entry adjudicated against, verified incorrect, or whose outcome is that no
   action is taken owes comments at the code sites it names - and, where the
   claim touches a documented contract, the relevant `reference/` or `docs/`
   page - before the entry is removed, so the finding is not hunted again.
4. Once all findings are resolved, the file gets deleted.
5. Finding IDs are never written into the code or other documents. They are
   stable only until this document is drained; the next hunt writes new ones,
   and they are never deduplicated through git history. Carry the context
   inline instead.

One decision answered in more than one place. Where a disagreement already gives a
user a wrong result, the account of that result is in `notes/bugs.md`; the entry here
is the question, its sites and its owner.

The hunters judged these differences correct, and they are not to be merged:

- **Lock proof.** ccu evaluates the requirement against the locked version because
  `Cargo.lock` records no requirements; ncu compares specifier text because its locks
  do. Yarn classic needs no importer check. Several edges to one crate are unknown in
  ccu.
- **Workspaces and locks.** ncu's lock rules per package manager, and its different
  membership sources for pnpm and npm.
- **Registries.** PyPI counts a release as yanked only when every file is. npm's `latest`
  tag does not cap ncu.
- **Global mode.** Discovery and upgrade syntax per package manager. Git and path installs
  are measured in commits.

## CON-001 - Will this run write this declaration, and at which version?

| Site | Answer |
|---|---|
| `DependencyCheck::will_update` in core | severity policy plus `is_rewritable`; its comment says it "mirrors the filtering in each crate's `FileUpdater`" |
| `apply_updates` in each updater | the same match, written out again |
| `to_npm_string` in ncu | a further refusal |
| pcu's updater | requires a line number and a text match |
| `retarget_forced`, three copies in `main.rs` | which version `-uf` lands on |
| `update_blocker`, `is_actionable` | whether any flag could write it |
| the row filter and the skipped and blocked counts in each `main.rs` | which rows are shown |

They disagree today. The counts are keyed by registry and name in ccu, and by name in the
others.

**Owner:** one planning function in `core` that returns a decision per declaration: write,
already admitted, needs a wider reach, blocked, up to date, not checked. The table and counts
render decisions, and the writer accepts only planned writes. `will_update`, `is_actionable`
and `retarget_forced` go.

The ecosystem-specific step is where the hunters differ. Orchestration has each ecosystem
render the new spec text while the plan is built. Write-back would replace only the version
literal and render no requirement. Version-model would mint a writable requirement that must
admit its target.

Reported by: version-model, write-back, orchestration.

## CON-002 - Can this declaration be rewritten at all?

Answered by `VersionSpec::is_rewritable`, `to_npm_string` returning `None`, `line_number` being
`None` in pcu, the resolver returning no spec for `Installed::Unknown`, and the `_ => {}` arm in
ccu's `update_dep_value`. Nobody asks whether hashes pin the line. The repeated `is_rewritable`
calls alone are a harmless re-check.

**Owner:** `UpdateBlocker`, filled from parse-time facts, with `Unlocatable` and `HashPinned` added.

Reported by: write-back.

## CON-003 - Are these two the same declaration, or the same package?

| Question | ccu | pcu | ncu |
|---|---|---|---|
| Same declaration | `dependency_identity`: a joined string of name, file and line, else section and spec | name, section and spec, within `pyproject.toml` only | file, section, name and key |
| Same package | `crate_identity`, a joined string, and `(String, String)` for answers | name | name |

They disagree; pcu has no identity across files. ccu's and ncu's updaters survive duplicates only
because their writes are idempotent.

**Owner:** an id minted by the parser. Manifests and write-back want equality of the declaration's
location in the file, over the canonical path. Orchestration wants `DeclarationId` and
`PackageId { registry, name }` in core. Identical edits collapse; differing edits to one location are a
conflict.

Reported by: version-model, manifests, write-back, orchestration.

## CON-004 - May the declared floor stand in for the installed version?

Right only if nothing was locked and nothing could have redirected resolution. `Declared` rows are
writable.

| Site | Answer |
|---|---|
| `installed_versions` in ccu's `main.rs` | no lock, and no `[patch]` or `[replace]` |
| `resolution_altered` in ncu's detector, combined with `LockfileState::None` in `main.rs` | no lock, and no overrides, resolutions or hooks |
| `From<Option<Version>> for Installed` in core, used only by pcu | any missing name |

pcu disagrees. **Owner:** core. `Declared` should need a value that can only be built by answering the
redirection question; which mechanisms redirect stays in each tool. The `From` impl goes.

Reported by: installed, version-model, manifests, orchestration.

## CON-005 - Does something redirect resolution in this Cargo workspace?

`installed_versions` in ccu reads and parses the root manifest twice. With no lock it looks for `patch` and
`replace`, and an unreadable manifest means "not redirected". With a lock it looks only for `patch`, and an
unreadable manifest means "redirected". An earlier parse of the same file normally fails first, so the
difference is hard to reach.

**Owner:** one `Redirection` value computed once per workspace.

Reported by: installed, manifests, registries, orchestration.

## CON-006 - Which lock file governs this manifest?

| Tool | Where decided | Rule |
|---|---|---|
| ncu | detector | per manifest, searching upward |
| ccu | `workspace_root`, then `main.rs` joins `Cargo.lock` itself | one per run, searching upward |
| pcu | `LockfileParser::locate` | one per run, searching downward |

ccu's detector also has `lockfile_path` and `has_lockfile`, which only tests call. In ncu, "is this a pnpm root"
and "are there several managers' lock files" are each decided in both `membership_at` and `select_lockfile`.

**Owner:** each tool's detector, returning one baseline per manifest (locked, declared floor, or unknown with a
reason). ncu's `ManifestContext` is the nearest to it, but its `resolution_altered` only means anything when
`lockfile` is `None`, which callers have to know.

Reported by: installed, manifests.

## CON-007 - Which registry owns this package?

| Site | Answer |
|---|---|
| ccu `DeclaredSource` | typed, no fallback to crates.io |
| ccu `Dependency.registry` | the same fact as `Option<String>`, with the sentinel `"<unsupported registry>"` |
| pcu `is_conda_channel_dependency` in `main.rs` | file name plus the string `dependencies.pip` |
| pcu requirements, pyproject and conda parsers | three copies of "no name, or a direct reference, means not PyPI" |
| pcu Poetry parser | anything with a `version` key is PyPI |
| ncu project mode, ncu and pcu global mode | always the public registry |
| ccu `parse_crate_key` | any `registry+` source is crates.io |

They disagree. `Dependency.registry` holds an alias, not an identity, so two aliases of one index are two packages
in one place and one in another. `None` is documented as the default registry, which conda dependencies also carry.

**Owner:** a source type in `core` with no default, carried by every declaration and set by the parser that read it.
Registry clients accept a registry and name, never a bare name. Detecting a private source and reporting "not checked"
is enough for ncu and pcu at first.

Reported by: version-model, manifests, registries, global, orchestration.

## CON-008 - Which registry does this Cargo source string mean?

| Site | Answer |
|---|---|
| `DeclaredSource::of` | crates.io unless `registry` or `registry-index` is present |
| `CargoTomlParser::extract_version` | git and path: the dependency vanishes |
| `CRATES_IO` and `is_registry_source` in `cargo_lock.rs` | two exact source strings |
| `RegistryId::matches_lock_source` | canonical sparse URL |
| `parse_crate_key` in `global.rs` | anything starting with `registry+` |
| `CratesIoClient::base_url` | a third spelling |

They disagree. A registry that fails to resolve becomes `Installed::Unknown` in one place and `NotChecked` in another.
`run_project_mode` unwraps `RegistryId` to a `String` for its map keys.

**Owner:** one Cargo source type in ccu, built from a manifest value, a `Cargo.lock` source or a `.crates.toml` source.
`Expected`, `DeclaredSource` and `GlobalSource` collapse into it. Declarations that cannot be checked leave the pipeline
before installed versions are considered.

Reported by: installed, registries, global.

## CON-009 - Was this declaration checked, and if not, why?

Three representations: `NotChecked` in ccu, `Unchecked` in ncu, and `&Dependency` plus a sentence in pcu. The tag
`registry_unsupported` (`UNCHECKED_KIND`) is copied into three `main.rs` files, kept equal by comments, and means
different things: conda channels in pcu, also authentication and unreadable config in ccu, also local packages and
malformed manifests in ncu. It shares a namespace with `FetchErrorKind::as_str` but is in no enum. The JSON shapes
differ, and only ncu gives a machine-readable class.

**Owner:** one unchecked type in `core` with the label, the raw text and a typed reason covering all three tools. Parsers
return checked and unchecked entries together. ncu's `UncheckedClass` is the suggested start.

Reported by: version-model, manifests, registries, orchestration.

## CON-010 - What happens when a manifest cannot be read?

| Site | Policy |
|---|---|
| pcu detector | stderr warning, file skipped |
| pcu parsers, ccu, ncu manifest parse | abort the run |
| ccu `declares_workspace`, `workspace_claims` | treat as "no workspace" |
| ncu membership | ownership unknown |
| ncu `resolution_altered`, `lock_context` | treat as "declares nothing" |

**Owner:** a per-manifest outcome, so one unreadable file is an entry in the report.

Reported by: manifests.

## CON-011 - What kind of Python manifest is this, and who installs it?

Decided by file name in the detector, three `can_parse` methods, the dispatch in `main.rs`, `is_conda_channel_dependency`,
`replace_version_in_line`, `detect_package_manager`, and `MANIFESTS` with `has_manifest` in the lock reader (kept in step
with the detector by a comment and a test).

They disagree: the updater accepts any `environment.*.yml`, while the detector and parser accept two names.
`DetectedFile.package_manager` holds the answer and production code never reads it. The manager-to-command table exists
twice; `get_sync_command` is called only by its test.

**Owner:** a manifest kind and manager fixed at detection, inherited by includes, and carried with the manifest. ncu's
`LockfileType::install_command` is the shape to copy.

Reported by: installed, manifests, write-back, global, orchestration.

## CON-012 - Is this directory an ncu workspace member?

`manifests()` expands patterns from the root; `claims()` matches a path from the member's side. An invalid pattern is a
diagnostic in one and silently "not claimed" in the other, so a member run from its own directory becomes its own root.
Exclusions also disagree when the project path is relative.

**Owner:** one membership predicate. Root expansion walks candidate directories and asks it. Patterns compile once, with a
matcher that supports braces.

Reported by: manifests.

## CON-013 - What does a registry answer say?

`CratesIoClient::build_package_info`, `parse_index_file`, `NpmClient::build_package_info` and
`PyPiClient::build_package_info` each decide it:

| Question | crates.io | sparse index | npm | PyPI |
|---|---|---|---|---|
| Unreadable version | drop, warn | fail the lookup | drop, warn | drop, warn |
| Only pre-releases exist | `NoStableVersions` | `NoUsableVersions`, no hint | `NoStableVersions` | `NoStableVersions` |
| Withdrawn release | excluded | excluded | deprecated, included | excluded if every file is yanked |
| Date of an installed pre-release, no `-p` | kept | none | lost | kept |
| Answer names the package asked for | unchecked | verified | unchecked | unchecked |
| `latest` | last of list | last of list | max of list and tag | last of list |

**Owner:** one constructor in `core` that clients feed releases with facts attached. The ecosystem says whether a string is
a legal release; a legal one that `Version` cannot read must make `latest` unproven.

Reported by: version-model, registries, orchestration.

## CON-014 - Why did this request fail?

`FetchErrorKind`, `FetchError`, `classify_status`, `classify_transport`, `is_missing` and `as_str` exist in three copies; the
JSON tags are a machine contract held together by copying. A fourth classifier in ccu's `registry.rs` disagrees:

| Event | API clients | `registry.rs` |
|---|---|---|
| 429 | `RateLimited` | `HttpStatus` |
| 401 / 403 | `HttpStatus`, a failure | not checked: requires authentication |
| 5xx on `config.json` | n/a | `HttpStatus`, though `ServerError` for a crate |
| Timeout on `config.json` | n/a | `Network` |
| Timeout reading the body | `Parse` | `Network`, or `HttpStatus` on `config.json` |
| `config.json` is not valid JSON | n/a | `HttpStatus`, with status 200 |

GitHub checks in `ccu -g` keep no reason at all. `is_transient` is called only by tests, and JSON does not expose it.

**Owner:** one `FetchError` and classifier. Clients supply only which statuses mean "absent". Version-model, global and
orchestration put it in `core`; registries puts the failure types in `core` and the classifier in a new fetch crate.

Reported by: version-model, registries, global, orchestration.

## CON-015 - How long do we wait, as whom, and how many at once?

| | Timeout | User agent | Parallel |
|---|---|---|---|
| crates.io | 30s | hard-coded `0.1.0` | 5 |
| sparse | 30s | no version | 1 |
| npm | none | none | 10 |
| PyPI | 30s | hard-coded `0.1.0` | 10 |
| GitHub (`ccu -g`) | 10s | hard-coded `0.1.0` | 5 |

**Owner:** one fetch layer.

Reported by: registries.

## CON-016 - Is this lock entry a registry release of the package being checked? (ncu)

Decided in `PnpmLock::lookup`, `NpmLock::classify_entry`, `NpmLock::lookup_legacy`, `BunLock::classify_descriptor` and both halves of
`YarnLock::lookup`, each with its own order of source, tarball, alias and version checks.

**Owner:** each format reads its record into one small origin value (registry name and version, other source, bundled), and one function
compares that with the declaration.

Reported by: installed.

## CON-017 - What does this npm specifier mean, and where does its alias split?

`classify_specifier` decides whether it addresses the registry; `explain_unchecked` classifies the rejected text again with its own idea of
a dist-tag; the updater's `replace_spec` and the lock reader's `split_name` split the alias again. Three split at the last `@`, one at the
first after the scope. The splits agree for every name the parser accepts; the trimming does not.

**Owner:** one total function returning a parsed `Specifier`, carried on the declaration.

Reported by: installed, manifests, write-back.

## CON-018 - Where does a Python requirement's name end, and where does a comment start?

`pep508::parse` is the grammar, but `name_anchor_end` and `replace_spec_after_name` in pcu's updater are a second splitter. It rejects
`requests [security]>=2` and `pkg (>=1.0)`, and accepts Unicode names.

Comments are found by `requirements::strip_comment`, `conda::strip_yaml_comment` and `updater::split_comment`. The last applies its pip-style
rule to TOML, where `#` needs no preceding space and may sit inside a string.

**Owner:** `pep508::parse`, returning the specifier's span.

Reported by: write-back, manifests.

## CON-019 - Which tables hold dependencies?

ccu lists the three kinds in `parse_declarations` twice, in `TARGET_KINDS`, in the updater's sweep and in `resolve_section`. ncu shares
`SECTIONS` between parser and updater, but its lock reader repeats the strings in `PnpmLock::FIELDS`, two identical `EDGE_FIELDS` and yarn's
`"peerDependencies"` comparison. They agree today.

**Owner:** the parser in ccu; a dependency-section enum in ncu.

Reported by: installed, manifests, write-back.

## CON-020 - Are two versions in the same release series?

Answered separately in the `Caret`, `Tilde`, `Compatible` and `Wildcard` arms, `calculate_in_range`, the `-g -m` filters in ncu's and pcu's
`main.rs`, `uv_python.rs` and `python.rs` (as strings). Only `calculate_severity` includes the epoch.

**Owner:** core, with the global cap as an enum and the candidate filter using `calculate_severity`; a `PythonSeries` type in pcu.

Reported by: version-model, global, orchestration.

## CON-021 - Is this move compatible?

`Caret` says `0.8` to `0.9` and `0.0.3` to `0.0.4` leave the range. `calculate_severity` calls them minor and patch, so plain `ccu -u` writes
the second. Size and compatibility may deliberately be separate, but then the write policy should take both, in one place.

Reported by: version-model.

## CON-022 - Is this global source absent, broken or empty?

| Site | Not installed | Installed but failing |
|---|---|---|
| pcu `SourceOutcome` | silent | reported |
| pcu `UvPythonError`, as used by global mode | reported as an error | reported |
| pcu `python.rs` header | "latest unknown" | "latest unknown" |
| ncu `discover_npm_packages` | silent | silent |
| ccu `discover` | silent | aborts the run |

**Owner:** pcu's private `SourceOutcome` (found, absent, failed), promoted to `core`.

Reported by: global, orchestration, registries.

## CON-023 - What does a machine caller get?

Six `json!` literals in three files all claim `schema_version: 1`.

| Aspect | ccu | pcu | ncu |
|---|---|---|---|
| `warnings` | absent | absent | project mode only |
| failed lookup | `package`, `kind`, `message`, sometimes `registry` | `package`, `kind`, `message` | the same plus a duplicate `name` |
| not checked | `registry`, `file`, `section` | `file` | `file`, `section`, `key`, `raw`, `reason` |
| tool failure | none | `message`, no `kind` | none |
| global latest field | `latest_version` | `latest` | `latest_version` |

Under `-g -m`, `latest_version` and `latest` hold the capped target.

**Owner:** one serialized report in `core` with one schema version. Change all three tools in one release and raise the version once.

Reported by: version-model, registries, global, orchestration.

## CON-024 - How is a severity labelled?

`TableRenderer::format_severity` is public, but all three `GlobalTableRenderer`s map severities again. The uv Python table labels anything that
is not a patch "minor", which cannot occur within one series.

**Owner:** `core`, with one global table renderer and group headings supplied by each tool.

Reported by: version-model, global.
