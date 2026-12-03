# Bugs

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

Defects the design hunt turned up. The hunters read code and ran no builds or
tests. **[external]** marks a claim that rests on how an outside tool or registry
behaves and that the hunter did not confirm. "Reported by" names the scopes a
finding arrived from.

# Writing manifests

## BUG-001 - `-u` moves one-sided bounds as if they were floors

All three tools. `VersionSpec::with_version` keeps the operator and swaps the
number for every variant:

- `click!=8.0.0`, locked 8.1.0, latest 8.1.3: writes `click!=8.1.3`, dropping the
  user's exclusion and excluding the target.
- `django<3.0`, locked 2.1.0, newest 2.1.4: writes `django<2.1.4`, which excludes
  the version it reports.
- `foo>1.0`, latest 1.0.5: writes `foo>1.0.5`, which nothing published satisfies.
- `<=2.0` becomes `<=1.9.3`, lowering the user's ceiling.

Plain `-u` is enough. `is_rewritable` excludes only `Complex` and `Any`. With no
lock file, `floor_version` is `None` for `<`, `<=` and `!=`, so those are spared;
`>` is not.

Suggested immediate fix: make the four operators non-rewritable. Both hunters want
a bound the user wrote left alone while the target is already admitted, with a
distinct "already allowed" outcome, and an explicit cap moved only under `-f`.

Reported by: version-model, write-back.

## BUG-002 - `-um` removes a range's upper cap without `-f`

`pandas>=2.0,<2.2`, locked 2.1.4, latest 2.3.0, `-um` writes `>=2.3.0,<3.0.0`.
`with_version` invents a new ceiling at the next major when the target is past
`max`. The write policy filters by severity only and never looks at `in_range`, so
a minor move inside the constraint and one that breaks it are treated alike.

Reported by: version-model.

## BUG-003 - Raising a range past its ceiling drops the epoch

`with_version` builds the new maximum with `Version::new`, so `>=1!2.0,<1!3.0`
gains an upper bound with no epoch and admits nothing.

Reported by: version-model, write-back.

## BUG-004 - Rewriting to a pre-release can write a constraint that excludes it

- `~=1.4` to `2.0rc1` gives `~=2.0`, which `2.0rc1` does not satisfy. `Tilde`,
  `Compatible` and `Wildcard` truncate the pre-release.
- `pcu -p -um` with `foo>=1.0,<1.5` and newest `1.5.0rc1` writes
  `>=1.5.0rc1,<1.5`, which is empty under PEP 440.

Reported by: version-model.

## BUG-005 - ccu deletes an upper bound when the target has build metadata

ccu's updater renders the whole requirement and cuts it at the first `+`.
`libgit2-sys = ">=0.16, <0.18"` with target `0.17.0+1.8.1` renders as
`>=0.17.0+1.8.1, <0.18` and is written as `>=0.17.0`. Strip metadata from the
version literal, not from the rendered requirement.

Reported by: version-model, write-back.

## BUG-006 - ccu reports a permanent phantom update for build metadata

`Version::cmp` orders by build metadata for every ecosystem, while
`ccu/src/registry.rs` says it is not release identity for Cargo. With no
`Cargo.lock`, `"0.17.0"` against a published `0.17.0+1.8.1` (or
`serde_yaml = "0.9.34"` against `0.9.34+deprecated`) is an update. The updater
strips the `+...` and writes identical bytes, so `-u` lists it as applied on every
run.

Reported by: version-model, orchestration.

## BUG-007 - `pcu -u` applies one edit twice and corrupts the version

`requirements-dev.txt` containing `-r requirements.txt` is the usual layout. The
detector finds both files and `RequirementsParser::parse` starts a fresh `visited`
set per file, so every line of `requirements.txt` becomes two dependencies with the
same path and line. Nothing in `pcu/src/main.rs` removes the repeat.

`update_file` then edits the line twice. The second pass finds the old spec with
`starts_with`, so it matches the new text: `requests>=2` becomes `>=2.32.3`, then
`>=2.32.3.32.3`; `==1.2.1` to `1.2.10` becomes `==1.2.100`. When the old text is not
a prefix of the new, the file is right but the user is warned that the dependency
"was not updated". `--json` also emits the repeats in `checks`.

A file included as `-r ../proj/base.txt` has a second spelling and gets a second
pass, so identity needs the canonical path. Stopgap: deduplicate by file, line and
name before `apply_updates`.

Reported by: manifests, write-back, orchestration.

## BUG-008 - `pcu -u` anchors on the first matching name in a line

`["foo>=1.5; python_version < '3.9'", "foo>=1; python_version >= '3.9'"]` on one
line reaches the same version corruption as a repeated edit, because the name search
always anchors on the first `foo`.

A group named after its package, `redis = ["redis>=4.0"]`, is never writable: the
anchor stops at the key.

Reported by: write-back, manifests.

## BUG-009 - `pcu -u` bumps a hash-pinned requirement and leaves the old hashes

The parser joins `requests==2.28.0 \` with its `--hash=` lines and discards the
hashes. The updater rewrites the first physical line, and pip rejects the new version
against the old hash. This is the standard output of
`pip-compile --generate-hashes`. The parser should carry the hash fact, and the row
should have a typed `HashPinned` blocker.

Reported by: manifests, write-back.

## BUG-010 - `pcu -u` edits a different declaration from the one it checked

`SourceIndex::locate_array_item` searches the whole file for the quoted literal:

```toml
[tool.uv]
constraint-dependencies = ["urllib3==2.0.0"]

[project]
dependencies = ["urllib3==2.0.0"]
```

The constraint's line is recorded for the dependency, so `-u` bumps the constraint,
leaves the dependency, and the project no longer resolves. A commented-out copy above
the real entry captures the location too.

`locate_key` has the same weakness. A header with a trailing comment
(`[tool.poetry.dependencies] # runtime`) is not recognised as a header, and the lookup
falls back to the first matching key in the whole file.

Reported by: manifests, write-back.

## BUG-011 - pcu cannot write requirements whose text is not in canonical form

pcu searches the file for `VersionSpec::to_string()`, which is not what the user
wrote:

- Spaces: `requests >= 2.28`, `"flask>=2.0, <3.0"`.
- Parentheses: `pkg (>=1.0)`.
- Bare Poetry pins: `"1.24.0"` is looked up as `"==1.24.0"`. `"1.24.*"` and `"2.*"`
  miss the same way.

The row is offered, JSON says `updatable: true`, the table lists it under
"Dependencies updated:", and nothing is written. One test pins the spaced miss as
expected (`test_unanchored_spec_is_reported_not_silently_dropped`).

Reported by: version-model, manifests, write-back, orchestration.

## BUG-012 - pcu drops a second declaration that differs only by marker or extras

`PyProjectParser::parse` identifies entries by name, section and spec. `uvicorn>=0.20`
and `uvicorn[standard]>=0.20`, or one requirement under two `python_version` markers,
collapse to one. `-u` updates one line and leaves the other stale. The comment says
identical entries can only come from two formats describing one entry, but two formats
have different sections, so the filter never matches its intended case.

Reported by: version-model, manifests, orchestration.

## BUG-013 - `ncu -u` turns an npm partial version into an exact pin

`"18"` means `18.x` to npm. Core parses it as `Pinned(18)`.

- Locked 18.3.0, latest 18.3.1: `-u` writes `"18.3.1"`, an exact pin.
- Locked 18.3.0, with 18.3.1 and 19.0.0 published: 18.3.1 is never mentioned and the
  row is a major update to 19.0.0.

`"1.2"` behaves the same way.

Reported by: version-model, manifests, write-back.

## BUG-014 - Cargo short forms are evaluated and rewritten as full versions

`Caret` and `Pinned` ignore declared precision:

- `^0` and `"0"` accept all of 0.x in Cargo; `VersionSpec::satisfies` reads exactly
  0.0.0. `foo = "0"`, locked 0.8.5, with 0.9.0 and 1.2.0 published: 0.9.0 is judged out
  of range and the row is a major update to 1.2.0. The lock reader, through the
  `semver` crate, gives the opposite answer about the same requirement in the same run.
- `=1.2` accepts any 1.2.x in Cargo, is modelled as exactly 1.2.0, and is rewritten to a
  full pin.
- `<=1.2` and `>1.2` split the same way.
- A ccu test pins that `1.0` does not admit `1.1.0-alpha.1`; `satisfies` says it does.

Reported by: version-model, manifests, write-back.

## BUG-015 - ccu counts a missing key as written, and can add an empty table

In `toml_edit`, `Item::get_mut("missing")` on an existing table inserts `Item::None` and
returns `Some`. `update_dependency` therefore returns `true` and the miss that
`NotApplied` exists to report becomes a success. If `[workspace]` exists without
`dependencies`, the chained lookup also creates `dependencies = {}`. `update_dep_value`
returns nothing, so an entry with no string `version` counts as applied too. The existing
test passes because it removes the whole table, which goes through `Table::get_mut`.

Reported by: write-back.

## BUG-016 - `ccu -u` converts a CRLF `Cargo.toml` to LF

`toml_edit` drops every `\r` on output. The `new_content == content` guard then always
sees a difference, so a run that changes no version still rewrites the file and reports
it modified. pcu and ncu preserve CRLF.

Reported by: write-back.

## BUG-017 - `ccu -u` changes quote style

A single-quoted version is rewritten with double quotes.

Reported by: write-back.

## BUG-018 - ccu and ncu overwrite a requirement edited while the registry was queried

Nothing ties the recorded location to the text it was taken from, so both tools replace
whatever is there at write time. The write should be refused when the file no longer
holds what was parsed.

Reported by: write-back.

## BUG-019 - A failure on a later file hides the files already written

`apply_updates` uses `?` per file in all three tools. If a later file fails, the
modified-files list is dropped and the user sees only an error; under `--json` stdout is
empty. ncu iterates a `HashMap`, so which files were written first varies. Staging every
temporary file before renaming any would also move most failures ahead of the first
change.

Reported by: write-back, orchestration.

## BUG-020 - Rows are listed under "Dependencies updated:" though nothing was written

The table is filtered by `will_update`, a prediction. Beyond the text-matching misses and
phantom updates above, it is wrong when:

- ncu: `~=1.2.3` passes the parser's range filter, `will_update` says yes, and
  `to_npm_string` refuses. `UpdateBlocker::NoWritableTarget`, which exists for this, is not
  raised.
- pcu: `line_number` is `None`, so the updater is certain to refuse, but `update_blocker`
  looks only at the spec.
- `==1.24.*` moving from 1.24.0 to 1.24.4 yields the identical spec. A resolver test
  asserts `true` here.

pcu and ncu print the table before writing. ccu writes first, with a comment saying why
order matters, but still prints the plan.

Reported by: version-model, write-back, orchestration.

## BUG-021 - ncu reports no missed writes

ncu's `UpdateResult` has no miss field. `replace_spec` returns `None` for "not found",
"malformed alias" and "already current", and the caller keeps the old text for all three.
Under `--json` the whole result is discarded with `let _ =`.

Reported by: version-model, registries, write-back, orchestration, manifests.

## BUG-022 - `-uf --json` names a different version from the one written

The human table is retargeted by `retarget_forced`; the JSON is not. It reports the
constraint-capped `target` and `severity` for a file that now holds `latest`.

Reported by: version-model, orchestration.

## BUG-023 - `ccu` run on one member rewrites the shared workspace line on that member's evidence

`ccu member/ -u` writes the root's `[workspace.dependencies]` entry. `installed_versions`
promises a shared line is `Locked` only if every consumer proves the same version, but only
that member's declarations were parsed. Consumers should be collected from the whole
workspace even when the report covers one member.

Reported by: installed, manifests, write-back, orchestration.

## BUG-024 - pcu treats `-c constraints.txt` as `-r`

`include_target` collapses the two flags into one path, so constraints are reported as
dependencies and `-u` edits them. A constraint installs nothing.

Reported by: manifests.

## BUG-025 - pcu follows includes out of the project and writes there

`-r` and `-c` targets outside the project are parsed, and `-u` edits them. The hunter notes
that this may be intended, but nothing says so.

Reported by: write-back.

## BUG-026 - `ncu -u` narrows peer ranges

`peerDependencies` rows are planned like any other, so `^18.0.0` becomes `^18.3.1` for every
consumer of the package.

Reported by: version-model.

## BUG-027 - ncu overwrites an alias that has a leading space

`classify_specifier` trims the value and the updater's `replace_spec` does not, so it misses
the `npm:` prefix and overwrites the alias.

Reported by: write-back.

## BUG-028 - ncu checks one duplicate JSON key and writes the other

`serde_json` keeps the last duplicate; ncu's span scanner finds the first.

Reported by: write-back.

## BUG-029 - The atomic writer never syncs its temporary file

`core/src/fs.rs` calls itself crash-safe but does not sync before the rename. After a power
loss the new name can point at missing data.

Reported by: write-back.

## BUG-030 - The atomic writer replaces a symlinked manifest with a regular file

Resolve the link first and write beside the real file.

Reported by: write-back.

## BUG-031 - The atomic writer's temporary file briefly has default permissions

The original's permissions are copied after the file exists, and a failure to copy them is
ignored.

Reported by: write-back.

# Finding projects and declarations

## BUG-032 - The default project path `.` disables path filters and parent config lookup

All three CLIs default to `"."` and use that relative path as an identity. Globbing yields
`packages/a/package.json` without the `./`, `strip_prefix(".")` fails, and filters written as
"not under the root, return false" let everything through. With no path argument:

- ncu `is_excluded` never excludes. With `"workspaces": ["packages/**"]` it accepts every
  `package.json` under `packages/*/node_modules`, and `-u` rewrites installed packages.
- ncu `is_negated` never negates, so pnpm `!packages/skip` is ignored.
- ccu `is_excluded` never excludes a glob-matched member. `members = ["crates/*"]` with
  `exclude = ["crates/old"]` checks and edits `crates/old`.
- ccu `config_files` walks `Path::new(".").ancestors()`, which never leaves the directory. A
  registry in a parent `.cargo/config.toml` is "not configured", and a `[patch]` there is
  missed, so an unproven version can be certified.

Every test uses an absolute temporary directory. The hunters want a `ProjectRoot` type in
`core` that is made absolute in its constructor and keeps the user's spelling for display.

Reported by: installed, manifests, registries.

## BUG-033 - ccu's workspace membership is not Cargo's

Checked by the hunter against Cargo 0.86.0 `core/workspace.rs`.

| Case | Cargo | ccu |
|---|---|---|
| `[workspace]` with no `members` | root plus path dependencies, transitively | every `Cargo.toml` in the tree |
| Path dependency under the root, not listed | a member | not a member |
| Listed explicitly and under `exclude` | a member | excluded |
| `exclude` with glob characters | literal path prefix | glob |
| Overlapping `members` patterns | each package once | duplicates |

With a bare `[workspace]`, fixtures, `fuzz/` crates and nested workspaces are checked and
edited, a nested `serde.workspace = true` is resolved against the outer workspace, and one
broken fixture aborts the run. Run inside a path-dependency member, ccu finds no lock file,
loses inherited dependencies and reports the rest as `declared`.
`test_detect_workspace_exclude`, `test_exclude_covers_subtree` and
`test_auto_discover_members` assert the differing behaviour.

Suggested: Cargo's own algorithm, expanding `members` and then following path dependencies.
That also removes the `ignore` dependency.

Reported by: manifests, installed.

## BUG-034 - ncu misses npm's workspace negation and brace patterns

`!pattern` in `package.json` workspaces is honoured by npm; ncu treats it as negation only for
pnpm and otherwise looks for a directory starting with `!`. `packages/{a,b}` is valid for npm,
but the `glob` crate has no braces, so it silently matches nothing.

Reported by: manifests.

## BUG-035 - `ncu package.json` exits 0 with "No package.json files found"

ccu and pcu reject a project path that is a file. ncu skips that check.

Reported by: orchestration.

## BUG-036 - Pipenv projects are half supported

`Pipfile.lock` has a parser and a directory with a `Pipfile` counts as a project for the lock
search, but the detector does not know `Pipfile`, so the user gets "No dependency files found".
`Pipfile.lock` can only answer for a manifest it does not govern. Add a Pipfile parser or stop
reading the lock.

Reported by: manifests, installed.

## BUG-037 - ccu and pcu silently drop declarations they cannot check

ncu returns every declaration it did not check, with a class and reason. The others omit:

- ccu: path and git dependencies, entries with no version, non-string versions, and
  `workspace = true` entries that do not resolve.
- pcu: direct references, `-e` lines, Poetry git, path, URL and multi-constraint entries,
  unparsable requirement strings, missing `-r` files, and includes past the depth limit. A
  typo makes a dependency vanish from the report.

The `DependencyParser` trait returns `Vec<Dependency>`, so those parsers cannot say "seen, not
checked".

Reported by: manifests, registries, orchestration.

## BUG-038 - An unreadable `pyproject.toml` looks like a clean project in JSON

The pcu detector warns on stderr and skips the file, so `--json` emits empty `checks` and empty
`errors`. The parser's policy a moment later is to abort the run.

Reported by: manifests.

## BUG-039 - ncu accepts some dist-tags as ranges

`is_registry_range` rejects `latest` but accepts `latest-9`, `v17-lts` and `next-14`, because
they contain a digit and only permitted characters. They become checked rows with an
"unmodellable constraint".

Reported by: manifests.

## BUG-040 - Reported line numbers can belong to another entry

ncu's scan skips the header line, so for a one-line `"dependencies": { "react": "^18" }`
followed by a multi-line `peerDependencies` with `react`, the runtime entry reports the peer's
line. pcu's `YamlCursor` starts at the top of the file, so a conda dependency `- pytorch` is
located on the `channels:` entry; that line is not surfaced today.

Reported by: manifests.

## BUG-041 - pcu displays conda constraints wrongly

`numpy=1.24` is shown as `==1.24.*`.

Reported by: manifests.

# Establishing installed versions

## BUG-042 - pcu guesses installed versions from a pooled lock map

`LockfileParser` returns `HashMap<String, Version>`: one version per name, for every manifest.
`main.rs` converts it with `Installed::from(installed.cloned())`, which turns every absence into
`Declared`, "nothing was ever locked". pcu never produces `Unknown`. `Declared` rows are writable.

| Situation | What pcu reports |
|---|---|
| `requirements.txt` pins `requests==2.28.0` beside a `poetry.lock` holding the latest | no update |
| uv resolution fork: the root has two edges to `numpy` | whichever edge comes last |
| uv workspace with several members | one member's edge, for all |
| uv package locked from git | locked, compared with PyPI |
| Declaration added after the last lock | declared, writable |
| Lock record with an unreadable version | stderr note, then declared |
| Nothing locked satisfies the range | the highest copy anyway |
| `numpy>=1.20,<2,!=1.24` with a uv fork | the out-of-range 2.x fork, because `satisfies` is false for `Complex` |
| Run inside a uv workspace member | declared for everything: pcu searches down, never up |
| `pip:` entry beside `conda-lock.yml` | possibly the conda package's version, or another platform's |

`duplicates_without_a_root_range_resolve_to_the_highest` and
`conda_lock_keeps_the_highest_platform_copy` assert the guess. The comment on `Candidates` says it
mirrors ncu, but it mirrors the rule ncu deleted.

Suggested: ask each format what this declaration resolved to.

- `uv.lock`: find the member, follow its edge in the right table, require the PyPI source; several
  edges are unknown unless markers tie them to the declaration.
- `poetry.lock`, `pdm.lock`, `pylock.toml`, `requirements.lock`: one PyPI record satisfying the
  specifier is proof; several are unknown.
- `conda-lock.yml`: only `manager: pip` records, only for the `pip:` list; disagreeing platforms
  are unknown.
- `requirements.txt` and `build-system.requires` are locked by none of these.

This needs a PEP 440 evaluator for multi-clause specifiers. Stopgap: report a name missing from an
existing lock as unknown.

Reported by: installed, version-model, manifests, orchestration.

## BUG-043 - In a Poetry project with a leftover `uv.lock`, pcu reads one lock and advises about the other

`classify_pyproject` prefers the tool table, then `poetry.lock`. `LOCK_FILES` in
`pcu/src/parsers/lockfiles.rs` prefers `uv.lock`. Installed versions come from `uv.lock` and the
user is told to run `poetry lock`. `test_priority_poetry_over_others` checks only the detector's
half. Owner: the detector, returning the governing lock with each manifest.

Reported by: installed.

## BUG-044 - pcu cannot read a hashed `requirements.lock`

`parse_pinned_requirements` has its own line loop that does not join continuations or strip
hashes, unlike `RequirementsParser`. `requests==2.31.0 \` yields the version `2.31.0 \`, which does
not parse, so every entry becomes declared. Owner: one logical-line reader next to `pep508`.

Reported by: installed.

## BUG-045 - One malformed lock record aborts a pcu run

`find_and_parse(...)?` fails the whole run. ccu and ncu report every installed version as unknown
and continue.

Reported by: installed, orchestration.

## BUG-046 - pcu accepts `conda-lock.yaml` but never finds it

`parse` and `can_parse` accept the name; `LOCK_FILES` lists only `.yml`.

Reported by: installed.

## BUG-047 - ncu calls a pnpm peer declaration stale when a dev dependency names the same package

A library declaring `react` in `devDependencies` (`^18.2.0`) and `peerDependencies` (`>=17`) gets
"the lock file was written for a different range; run an install" for the peer row. No install
fixes it. **[external]** This relies on pnpm recording only the dev specifier.

yarn returns unknown for peers explicitly; npm and bun return the installed copy. "This row is a
peer constraint" is a fact about the declaration, so the policy belongs before format dispatch.

Reported by: installed.

## BUG-048 - ncu misreads aliases and peer suffixes in old pnpm locks

**[external]** v5 and v6 locks record an alias as `/foo@1.2.0` or `/foo/1.2.0`, which `is_source`
treats as a local path. A v5 peer suffix `1.4.0_react@17.0.2` is reported as "alias of
1.4.0_react". Both end as unknown.

Reported by: installed.

## BUG-049 - ncu reads a malformed lock as empty

`NpmLock` and `BunLock` keep raw `serde_json` maps and interpret them on each lookup. A lock with
the wrong shape reports "run an install" instead of "unreadable". Only bun checks a format version,
and only `configVersion`. Parse typed records at load time.

Reported by: installed.

## BUG-050 - ncu certifies declared floors when `package.json` is unreadable

`resolution_altered` and `lock_context` treat an unreadable `package.json` as declaring no
overrides, and an unreadable `.npmrc` as empty, while an unreadable `pnpm-workspace.yaml` or
`.yarnrc.yml` means "might have overrides". A pnpm root with no lock and a broken `package.json`
certifies floors. One hunter notes earlier checks mostly mask the `package.json` case.

Reported by: manifests, installed.

## BUG-051 - ccu reports a false disagreement between workspace members, in unstable text

`installed_versions` compares `Installed` values with `==`, and `Unknown` holds a sentence naming the
consuming package. Two members both missing from `Cargo.lock` compare unequal, and the user is told
"workspace members disagree about this declaration". The reasons are joined from a `HashSet`, so the
message, including in `--json`, changes between runs.

Reported by: installed, version-model, orchestration.

## BUG-052 - The unknown-installed advice is wrong for most causes

`UpdateBlocker::UnknownInstalled` always says the version could not be read from the lock file and to
reinstall. That cannot help with yarn `resolutions` or peers, several edges to one crate, `[patch]` or
`[replace]`, a bundled copy, a binary `bun.lockb`, or no lock file at all.

Reported by: installed, version-model.

# Asking registries

## BUG-053 - pcu looks up packages on PyPI that do not come from PyPI

- `[tool.uv.sources]` is deliberately not read, on the grounds that there is nothing to compare. The
  dependency is still read from `project.dependencies` and compared with PyPI's package of that name,
  at the declared floor, writable by `-u`. The `editable` lock record is skipped as the root project,
  so a workspace member looks never locked.
- Poetry entries with `source`, `path` or `git` beside `version` are read for the version only.
- `--index-url` and `--extra-index-url` are skipped, though they decide where every requirement in the
  file comes from. Where an index is only supplementary, the hunter's answer is "cannot tell".

Reporting "not checked" is already correct. `PyPiClient::with_index_url` exists and only a test calls
it.

Reported by: installed, manifests, registries.

## BUG-054 - ncu looks up private packages on npmjs.org

`registry=` and `@scope:registry=` in `.npmrc`, and the yarn and bun equivalents, are ignored, though
the detector already reads `.npmrc`. `is_registry_tarball` accepts any host, so a version installed
from a private registry is proof about the public package. Plain host equality would be wrong because
mirrors are normal. **[external]** GitHub Packages does not use the `/-/` URL shape the comment says
every registry uses.

Reported by: installed, manifests, registries.

## BUG-055 - ccu does not recognise crates.io under other spellings

`registry = "crates-io"` is reported as "not configured"; **[external]** Cargo accepts it for crates.io.
A named registry pointing at `sparse+https://index.crates.io/` is a different identity, and
`matches_lock_source` rejects the `registry+https://github.com/...` spelling, so the installed version is
unknown.

Reported by: installed, registries.

## BUG-056 - ccu's crates.io client hides an unreadable newest release

It warns on stderr, skips the version and reports an older one as latest. The sparse client, in the same
crate, fails the lookup because "an unreadable newest release must not leave an older one reported as
latest". npm and PyPI also skip; **[external]** PyPI has legacy versions for which that may be right.

Reported by: version-model, registries, orchestration.

## BUG-057 - ncu can recommend a deprecated release

`deprecated` is discarded with `HashMap<String, serde_json::Value>`. Since the `latest` tag is no longer a
cap, a mistaken high version that was then deprecated is the reported target, and `-uf` writes it.

Reported by: registries.

## BUG-058 - npm's `dist-tags.latest` does nothing useful and can do harm

`tag.max(newest)` exceeds `newest` only if the tag names an unpublished version. `dist_tags` is also a
required field, so a response without it fails to parse for unused data.

Reported by: version-model, registries.

## BUG-059 - A newer pre-release of an installed pre-release is reported as up to date

Registry clients delete pre-releases before the declaration is known. Declared `^2.0.0-rc.1`, locked rc.1,
with 1.9.0 and rc.5 published, says "up to date". Without 1.9.0 the client returns `NoStableVersions` and the
row says "could not check", though the registry answered. Owner: the resolver, applying a
`PrereleasePolicy` with the spec and installed version in hand.

The same early filtering means a yanked **installed** version can never be reported.

Reported by: registries.

## BUG-060 - Semver pre-releases are read with PEP 440 rules

Core reads `-r1`, `-rev2` and `-post1` as post-releases, so npm or Cargo `1.0.0-r1` is a stable release newer
than `1.0.0`, offered without `-p` and writable. With `-p`, unknown words such as `canary` sort above `rc`,
where semver compares alphabetically. `1.0.0-1` is the reverse: a post-release in PEP 440, a pre-release to
core.

Reported by: version-model, registries.

## BUG-061 - ncu has no HTTP timeout

`NpmClient::new` uses `reqwest::Client::new()`, so one stalled connection hangs the run. The other clients set
a timeout but fall back to the same bare client if the builder fails.

Reported by: registries, global.

## BUG-062 - A timeout while reading a response body is reported as malformed data

The three API clients hard-code `Parse` for any `response.json()` error. The `is_decode` branch in
`classify_transport` was written for this but only runs on `send()` errors.

Reported by: registries.

## BUG-063 - Some registry statuses are misdescribed

- ccu documents `RateLimited` as covering a 403 with a rate-limit body; no code inspects a 403.
- `NotFound` claims the package is not there. **[external]** npm answers 404 for private packages to anonymous
  callers.
- **[external]** Cargo's sparse protocol also uses 410 and 451 for absence; `registry.rs` files them under
  `HttpStatus`.
- **[external]** npm returns `time.unpublished` as an object for unpublished packages, which
  `HashMap<String, String>` cannot deserialize, so "unpublished" becomes "unparseable response".

Reported by: registries.

## BUG-064 - Alternative Cargo registries are queried one crate at a time with no progress

The sparse client runs after the progress bar is cleared, so a project with many private crates looks frozen.

Reported by: registries, orchestration.

## BUG-065 - A ccu lookup failure can be attributed to the wrong registry alias

Two aliases of one index share one lookup and the error carries whichever alias came first. A row under the other
alias has `check_failed: true` and no matching error.

Reported by: registries, orchestration.

## BUG-066 - `errors` order changes between runs

ccu sorts crates.io names for this reason, then iterates a `HashMap` for other registries. ncu global mode and both
pcu modes query in `HashSet` order. ccu and pcu also print modified files, and pcu its sync commands, in `HashSet`
order.

Reported by: registries, global, write-back, orchestration.

## BUG-067 - User agents hard-code version 0.1.0

crates.io, PyPI and GitHub requests; the crates.io one also names a different repository URL.

Reported by: registries, global.

# Version rules

## BUG-068 - "Same major" ignores the epoch

Only `calculate_severity` includes it. `==1.*` matches `1!1.5`, and `pcu -g -m` can offer `1!1.0` from `1.9` as
in-major and label it MAJOR. `Version::same_major` and `same_minor` have no callers.

Reported by: version-model, global, orchestration.

## BUG-069 - PEP 440 pre-release spellings sort wrongly

`c`, `pre` and `preview` are spellings of `rc`, but `marker_rank` puts them below it, so `1.0pre2 < 1.0rc1`.

Reported by: version-model.

## BUG-070 - PEP 440 ordered comparisons consider local and post segments

`<=` and `>` should ignore a candidate's local segment, as `==` already does, and `>1.0` should not match
`1.0.post1`.

Reported by: version-model.

## BUG-071 - Precision is clamped at three segments

`~=1.4.5.0` and `==1.2.3.4.*` match too widely.

Reported by: version-model.

# Reporting

## BUG-072 - The tools say "up to date" when something was not checked

- **Global mode.** With the registry unreachable, ccu's `render_registry_group` and `render_group_or_uptodate` in ncu
  and pcu filter on `has_update` alone, print "All packages up to date.", and then list the failures. ccu's git and path
  groups keep failed rows, with a comment explaining why.
- **Project mode.** `render_deduped` prints "All dependencies are up to date!" whenever it gets no rows. A ccu project
  whose only dependencies need an authenticated registry prints "Not checked (N)" and then that line. ncu and pcu do the
  same when the checkable remainder is current.

Owner: a summary computed once in `core`; the claim is reachable only when nothing is unproven, unchecked or failed.

Reported by: registries, global, orchestration.

## BUG-073 - ccu and pcu hide rows before core's deduplication sees them

`TableRenderer::render_deduped` keys on name, registry, from-cell, target and blocker so that an unknown installed
version cannot vanish into a known one. ccu and pcu filter first on name and target.

- ccu: member A unknown and member B locked, same target, print one row. The unknown state can be hidden.
- pcu: `flask==2.0.0` in one file and `flask==2.3.0` in another print one row.

The doc comment says a caller that still deduplicates is "correct too, just redundant". Delete the pre-filters; ncu has
none and is right.

Reported by: version-model, orchestration.

## BUG-074 - The `-u` hint appears when `-u` would write nothing

It appears whenever any row did not fail its lookup, including a table of only blocked rows.

Reported by: orchestration.

## BUG-075 - A missing baseline is blamed on the declaration's syntax

A lock-less `<3.0` targets absolute latest, ignoring the `in_range` beside it, and says "no target could be expressed in
this declaration's own syntax".

Reported by: version-model.

## BUG-076 - JSON says `updatable: true` for rows with nothing to update

Up-to-date rows and failed lookups both carry it, so a consumer cannot filter on it.

Reported by: version-model.

## BUG-077 - ncu's JSON shows constraints npm would reject

`"spec": "==4.18.2"` for a `package.json` that says `4.18.2`; `target_spec` has the same problem.

Reported by: version-model.

## BUG-078 - ccu's unknown-version warning omits the registry, and `--json` omits the warning

The warning prints only the crate name, though private and public crates of one name are kept apart elsewhere. It is
suppressed under `--json`, although the flag's help says warnings go to stderr. The hunter counted two ccu messages that
drop the registry and named this one.

Reported by: orchestration.

## BUG-079 - Flags and arguments are silently ignored

- `-m` or `-f` without `-u` in project mode.
- `-m` in `ccu -g`; ncu and pcu honour it.
- `-u` in `-g -u --json`.
- The path in `ccu -g PATH`; ncu and pcu reject it.

Owner: one shared `Args` converted once into a `Command` enum.

Reported by: version-model, registries, global, orchestration.

## BUG-080 - pcu's sync advice is missing or names the wrong file

Updating only an included `base.txt` prints no advice, because `detect_package_manager` needs the prefix `requirements`.
The advice always says `pip install -r requirements.txt`, whichever file changed.

Reported by: manifests, write-back, orchestration.

## BUG-081 - pcu describes the Python of the current directory, not the project

`detect_python_version` takes no arguments and looks for `.venv` relative to the working directory. `pcu /some/project`
prints the wrong interpreter above that project's table, and `pcu -g` heads a global report with a project virtualenv's
Python.

Reported by: global, orchestration.

## BUG-082 - pcu project mode waits for `uv python list` before querying PyPI

`get_python_info` runs synchronously under a comment saying the two run in parallel. Under `--json` its result is
discarded.

Reported by: global, orchestration.

# Global mode

## BUG-083 - Suggested upgrade commands do not install the version shown

`generate_upgrade_commands` ignores the target in all three tools.

| Case | Row says | Command does |
|---|---|---|
| `ncu -g -m` | newest in the installed major | `npm install -g NAME` installs the `latest` tag, crossing the major |
| `ncu -g`, tag behind the highest release | the highest release | installs the tag; the row never clears, and it may downgrade |
| `ccu -g -p` | a pre-release | `cargo install NAME` picks stable |
| `pcu -g -m` | newest in the major | `uv tool upgrade --all`, `pipx upgrade-all` and `pip --upgrade` have no cap |
| `pcu -g`, any uv or pipx row | the listed packages | upgrades every tool, including ones whose check failed |

**[external]** `cargo install --git URL` without a crate name fails for a repository with several binary packages, and
reinstalling by name loses the recorded feature selection.

Commands should name the package and version from the report, with advice in place of a command where a manager cannot
reach the target.

Reported by: version-model, registries, global, orchestration.

## BUG-084 - Some printed upgrade commands do not run correctly

A dirty-and-behind ccu path install prints `$ cd /p  # 3 commit(s) behind ...`, a bare `cd`. Paths are not quoted, so one
with a space breaks the command. A dirty install with no update gets a command while its JSON says there is no update.

Reported by: global.

## BUG-085 - `ccu -g` compares private crates with crates.io and drops sparse installs

`parse_crate_key` treats any `registry+` source as crates.io. If a public crate shares the name, ccu prints
`cargo install NAME`, which installs the unrelated crate. `sparse+` installs match no branch and leave no row and no error.

Reported by: version-model, registries, global, orchestration.

## BUG-086 - `ncu -g` and `pcu -g` compare git, local and linked installs with the public registry

Affects `uv tool install` from git or a path, `pipx install` from a URL, `pip install --user` from git, and `npm link`. The
records say where each came from: PEP 610 `direct_url.json`, and **[external]** pipx's `package_or_url`, uv's tool receipt
and npm's `resolved`.

Reported by: global.

## BUG-087 - `ccu -g` omits path installs that are workspace members

`parse_crate_key` requires `path.join(".git")`, but Cargo records the member directory and `.git` is at the workspace root.
This includes `ccu`, `pcu` and `ncu` installed from this repo. Paths are URLs that are never percent-decoded, so one with an
encoded character is missed too. Ask `git rev-parse --show-toplevel`. Once fixed, several crates share a checkout, so fetch
once per repository.

Reported by: global.

## BUG-088 - `ccu -g` trusts stale refs when `git fetch` fails

`check_local_git_repo` discards the fetch result and counts against the old remote ref, so an offline path install reads as
current. Its comment says the row becomes unknown. Setting `GIT_SSH_COMMAND` also replaces the user's own SSH command, which
makes a silent failure more likely.

Reported by: registries, global.

## BUG-089 - `ccu -g` calls a diverged git install current

`check_github_repo` accepts only `"ahead"`. **[external]** After a force-push GitHub answers `"diverged"` with a positive
`ahead_by`.

Reported by: registries, global.

## BUG-090 - `ccu -g` calls a path install current when it was never rebuilt

The check compares the checkout with its upstream, not the installed binary with the checkout. After `git pull` with no
reinstall the row says up to date. Cargo records no commit for path installs, so this is unknown.

Reported by: global.

## BUG-091 - `ccu -g` reads a failed `git status` as a clean tree

Reported by: global.

## BUG-092 - `ccu -g` cannot check git installs made with a branch, tag or rev

The recorded query string stays in the repository name, so the GitHub request is malformed and any suggested command has a
wrong URL. Stripping the query would be worse: a tag-pinned install would be compared with `HEAD` and moved off its tag. The
reference has to be its own field. **[external]** for how Cargo records it.

Reported by: global, orchestration.

## BUG-093 - `ccu -g` gives no reason when a git or path check fails

`check_github_repo` returns `None` for a 404, a rate limit and a timeout alike, and nothing reaches `errors`. In JSON a failed
git check emits `commits_behind: 0` and `latest_hash` set to the installed hash, while one that never ran emits `null` for both.
`latest_hash` can also be the string `"unknown"`.

Reported by: registries, global.

## BUG-094 - `ccu -g` can give one install another's status

Git and path results are joined back by crate name. **[external]** Cargo can hold two installs of one name from different
sources if their binaries differ. `check_git_updates` also skips a package with no URL or hash, though its doc says every git
package gets an entry.

Reported by: global.

## BUG-095 - `ccu -g` ignores `CARGO_HOME`

`ccu/src/global.rs` uses `$HOME/.cargo`; `registry.rs` honours `CARGO_HOME`. With it set elsewhere, ccu reports nothing
installed. The install root can also come from `CARGO_INSTALL_ROOT` or `install.root`, and `.filter(|p| p.exists())` turns a
permission error into an empty machine. Owner: one `cargo_home.rs`.

Reported by: version-model, registries, global.

## BUG-096 - `ncu -g` reads a failed `npm list` as nothing installed

Any non-zero exit drops the output, and `unwrap_or_default()` drops parse errors. **[external]** npm exits non-zero for problems
such as an invalid peer while still printing the full list.

Reported by: registries, global, orchestration.

## BUG-097 - Global discovery drops packages whose version does not parse

ncu, pcu and ccu skip the record, so the package is absent instead of unknown. A missing `[v1]` table or `venvs` key is dropped the
same way. `parse_uv_tool_list` and `parse_uv_python_list` return `Result` but never fail, so a changed output format reads as a clean
machine.

Reported by: installed, global.

## BUG-098 - `pcu -g --json` emits the installed version as `latest` when the lookup failed

ccu and ncu emit `latest_version: null`. pcu's rows also lack `severity`.

Reported by: version-model, registries, global, orchestration.

## BUG-099 - `pcu -g` hides uv Python updates when no packages are installed

The human path returns early; the JSON path on the same branch includes them.

Reported by: global, orchestration.

## BUG-100 - pcu reports a missing `uv` as a failure

`UvPythonError::NotInstalled` is documented as benign. `discover_and_check` converts it to `anyhow::Error`, so pcu prints "Some sources
could not be checked: uv python list: `uv` is not installed".

Reported by: global, orchestration.

## BUG-101 - pcu's pipx fallback can report another distribution's version

`get_pipx_package_version` matches dist-info directories by `starts_with(name)`, so `poetry` can get `poetry_core`'s version, depending on
directory order. `pcu/src/global.rs` also has its own name normalization, which disagrees with `pep508::normalize_name` on dotted names.
Owner: `normalize_name` with an exact comparison, or a `PackageName` type built only through it.

Reported by: version-model, global.

## BUG-102 - pcu misreads some pipx installs **[external]**

`parse_pipx_json` uses the virtualenv name as the package name, which differs under `--suffix`. The fallback looks only in
`~/.local/pipx/venvs`; newer versions use another default and honour `PIPX_HOME`. It can also print `pipx upgrade-all` when pipx is not
installed.

Reported by: global.

## BUG-103 - pcu sorts Python versions as text and merges separate installs

`python3.9` sorts above `python3.12` in `--user` discovery. Packages are then deduplicated across Pythons, so the older interpreter's copy is
reported and the newer one's hidden. Each interpreter has its own site-packages, so the key should be series and name. The uv Python table also
sorts series as text.

Reported by: version-model, global.

## BUG-104 - One unrecognised row counts as proof that uv listed Python downloads

`UvPythonDiscovery::checks_from_versions` and `latest_from_listing` in `python.rs` each guard with `!is_installed`, which is true for a download
row and for an unrecognised one. They are two copies kept in step by a comment and separate tests, and both compute the series maximum. Owner: one
`PythonReleases` value whose rows are `Installed`, `Downloadable` or `Unrecognised`.

Reported by: global.

## BUG-105 - pcu's Python release check ignores `--pre-release` **[external]**

The toolchain code never receives the flag, so the header can advertise an alpha of the next Python if uv lists one.

Reported by: global.

## BUG-106 - pcu compares PyPy with CPython releases

The interpreter's implementation is not recorded.

Reported by: global.

## BUG-107 - `-g -m` invents an answer when the installed major has no releases

The ncu and pcu blocks fall back to the installed version, reporting a registry answer nobody gave.

Reported by: global.
