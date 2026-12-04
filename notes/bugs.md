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

## BUG-011 - pcu blocks some requirements it could write

Parsers now record byte spans, so spaced, parenthesised and bare Poetry forms are written. A PEP 508
specifier embedded in a TOML string with escapes, or a specifier split across physical lines, is still
blocked as `unlocatable`.

Reported by: version-model, manifests, write-back, orchestration.

## BUG-023 - `ccu` run on one member rewrites the shared workspace line on that member's evidence

`ccu member/ -u` writes the root's `[workspace.dependencies]` entry. `installed_versions`
promises a shared line is `Locked` only if every consumer proves the same version, but only
that member's declarations were parsed. Consumers should be collected from the whole
workspace even when the report covers one member.

Reported by: installed, manifests, write-back, orchestration.

# Finding projects and declarations

## BUG-032 - The default project path `.` disables ccu's path filters and parent config lookup

ccu defaults to `"."` and uses that relative path as an identity. Globbing yields
`crates/a/Cargo.toml` without the `./`, `strip_prefix(".")` fails, and filters written as
"not under the root, return false" let everything through. With no path argument:

- ccu `is_excluded` never excludes a glob-matched member. `members = ["crates/*"]` with
  `exclude = ["crates/old"]` checks and edits `crates/old`.
- ccu `config_files` walks `Path::new(".").ancestors()`, which never leaves the directory. A
  registry in a parent `.cargo/config.toml` is "not configured", and a `[patch]` there is
  missed, so an unproven version can be certified.

Every test uses an absolute temporary directory. The hunters want a `ProjectRoot` type in
`core` that is made absolute in its constructor and keeps the user's spelling for display.

Reported by: installed, manifests, registries.

## BUG-175 - ncu's ownership search is one generic walk, not each manager's root lookup

The governor walks every ancestor and stops at the first claiming one with lock evidence.
**[external]** The managers differ: Yarn Classic's `findWorkspaceRoot` stops at the first
ancestor that declares workspaces at all and treats a rejection there as "no root"; Yarn
Berry finds its project at the nearest `yarn.lock` and discovers workspaces recursively
(a member's own `workspaces` adds children), which ncu's one-level root discovery misses;
pnpm walks up from the real cwd to the nearest `pnpm-workspace.yaml`, so a nested pnpm
root claimed by an outer workspace governs itself, while ncu never asks the project itself
before accepting an outer claim. A Berry target reached only through an alias the root
globbed is rejected by Berry as outside the project but treated by ncu as standalone.

Reported by: manifests (detector manager-rules review).

## BUG-176 - ncu combines pnpm lock settings without their precedence

`lockfile`, `sharedWorkspaceLockfile` and `lockfile-dir` from `pnpm-workspace.yaml` and
`.npmrc` are combined so that `false` wins wherever it is set. **[external]** pnpm 10 gives
one source precedence and falls back from an unset `lockfile` to `package-lock`; neither is
modelled, so an explicit `true` in the winning source can still read as locking off.

Reported by: manifests (detector manager-rules review).

## BUG-177 - Rows whose membership is unknown lose every registry selector

A manifest whose workspace membership is unknown (an unsupported pattern, a Yarn Classic `!`
pattern, managers that disagree) gets `RegistryConfig::uncertain()`, so every dependency's
registry is ambiguous and no release is checked, even when the selectors that could apply
agree. Likewise a lock file conflicting with `packageManager` reads every manager's selectors
with a private one winning, rather than reconciling the two candidates per selector as
manifests found under several paths do.

Reported by: manifests (detector manager-rules review).

## BUG-178 - ncu does not model some managers' workspace and lock layouts

- **[external]** bun can write `bun.lock` and `yarn.lock` in one install
  (`install.lockfile.print = "yarn"`); ncu reads the pair as two competing managers.
- **[external]** bun and Yarn Classic skip a matched `package.json` without `name` (Classic
  also without `version`); ncu checks it as a member.
- pnpm importers outside the lock directory (`../shared`) have no key, since `importer_key`
  refuses `..`.
- Discovery prunes every dot directory and `bower_components`/`jspm_packages` for all
  managers; Berry's fast-glob selects a literal `packages/.internal` and ignores only
  `node_modules`, `.git` and `.yarn`.

Reported by: manifests (detector manager-rules review).

# Establishing installed versions

## BUG-042 - pcu lock evidence still has gaps

The pooled lock map and its highest-version fallbacks are gone; `lookup_dependency` resolves uv members,
sections and constraints and reports ambiguity, staleness and unreadable pins as typed unknowns. Remaining:

- The detector can assign one `requirements.lock` to every discovered `requirements*.txt` without proving
  which file generated it. A pip-compile or `uv pip compile` header can name candidate inputs, but it is
  customizable or absent, its paths are relative to an unrecorded working directory, and `-c` inputs differ
  from positional ones. Blocked on main.rs: the `mixed_manifests_use_their_own_locks_and_managers` test
  expects a headerless lock to attach, and the first-wins declaration dedup can keep a standalone include's
  baseline over the root that owns the lock.
- The source prefilter is name-based, so a non-PyPI uv variant can suppress a public variant of the same name,
  and a workspace lock can suppress a public dependency of one member because another member locked the same
  name from a private index. The fix needs main.rs to take source and version from the same selected edge.
- Poetry and PDM lookups do not establish that the lock covered the declaration's group or markers. A PDM lock
  of the default group can hold a transitive `foo` whose version satisfies a `dev` declaration the lock never
  resolved.
- Standalone multi-clause sets are evaluated only when every clause is plain PEP 440; `===` and Poetry forms
  stay unsupported, and competing uv fork edges stay ambiguous.

Reported by: installed, version-model, manifests, orchestration.

## BUG-045 - One malformed lock record aborts a pcu run

`find_and_parse(...)?` fails the whole run. ccu and ncu report every installed version as unknown
and continue.

Possibly stale: project mode in `pcu/src/main.rs` now reads each lock with `LockfileParser::read` and maps a
failure to an `UnreadableLock` unknown for that lock's declarations, continuing the run; `find_and_parse` has only
test callers. Confirm and close, or narrow to whatever path still aborts.

Reported by: installed, orchestration.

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

## BUG-053 - pcu cannot honor a specified installer's index configuration

Ambient settings (`pip.conf`, user `uv.toml`, `PIP_*`, `UV_*`) are deliberately not read as historical
provenance: pcu's environment does not identify the installer, and seeding sources from it would skip locks
that record PyPI. What remains is the next resolution of an unlocked uv project: run under
`UV_DEFAULT_INDEX` pointing at a private index, `uv lock` can pick a private project sharing a PyPI name, and
pcu compares it with PyPI. Fixing it needs an explicit installer context whose effective configuration
(precedence, `UV_NO_CONFIG`, explicit and default indexes) is applied after recorded evidence.

Reported by: installed, manifests, registries.

## BUG-160 - A project `uv.toml` index setting does not stop an unlocked PyPI comparison

`check_unlocked_redirection` reads the project's `pyproject.toml` and `uv.toml` for `sources`,
`override-dependencies` and `constraint-dependencies` only. The pyproject parser marks declarations ambiguous
when `[[tool.uv.index]]` or the pip-style index keys are set in `pyproject.toml`, but nothing reads `index`,
`index-url`, `extra-index-url`, `find-links` or `no-index` from a project-local `uv.toml`. An unlocked uv project
whose `uv.toml` points at a private index keeps its declared floors and is compared with PyPI. This is project
configuration, not the ambient settings deliberately left unread.

Possibly stale: the pyproject parser's `UvContext` now reads the governing project's `uv.toml` (or, without one, its
`tool.uv` table) through `governing_settings` and `routes_off_pypi`, so an index setting there makes the declarations
ambiguous and unchecked rather than compared with PyPI. `check_unlocked_redirection` in `pcu/src/detector.rs` still
reads only `sources`, `override-dependencies` and `constraint-dependencies`. Confirm the unlocked path ends unchecked
and close, or narrow to what still reaches PyPI.

Reported by: BUG-042 scout (accountant).

## BUG-054 - ncu cannot see registry choices made outside the project

Project `.npmrc`, yarn, bun and pnpm selectors gate npm lookups, unverified tarballs are not public proof, and
pnpm package records are joined for their tarball, registry and source resolution. User-level settings
(`~/.npmrc`, environment) and historical install flags are still unseen (the selector reads are in
`ncu/src/detector/registry.rs`), so a lock entry carrying only an integrity hash - pnpm, yarn berry, a bun
tuple with an empty URL - is taken as the registry the project's own selectors name. Global installs with no
recorded origin still go to npmjs.org.

Reported by: installed, manifests, registries.

## BUG-180 - yarn berry's built-in compat patches are read through the plain descriptor

Berry's compat plugin rewrites every `typescript`, `fsevents` and `resolve` descriptor to a
`patch:...#optional!builtin<compat/...>` descriptor, and the lock keeps both that entry and the plain
`<name>@npm:<range>` one. ncu looks up the plain descriptor and reports its release. A plain descriptor whose
resolution was changed (for example `yarn set resolution`) while the persisted patch locator still wraps the
older release reports a version that is not installed. Deciding it needs a policy: either read the base
release from the effective patch locator, after checking that the built-in patch is its only patch, as a
named exception to "a patched copy is not a release", or leave these packages unknown under berry. Either way
the reader must build the exact descriptor the hook emits for that range, not scan the lock for patch
entries, which may belong to another workspace.

Reported by: BUG-142 spar.

## BUG-181 - yarn berry lock reader is a line scanner, not a SYML parser

`YarnLock::parse` reads entries by indentation, takes quoted values without decoding escapes, and splits
combined keys only on `", "`. Yarn writes keys over 1,024 characters in the explicit `? <key>` form with the
`:` on the next line, and its reader accepts other spacing around the comma. A missed package key gives
`unreadable_entry`, a missed workspace key `consumer_missing`, and an undecoded range `stale`. None of these
returns a wrong version, but each loses an answer the lock holds.

Reported by: BUG-142 spar.

## BUG-066 - `errors` order changes between runs

ccu sorts crates.io names for this reason, then iterates a `HashMap` for other registries. ncu global mode and both
pcu modes query in `HashSet` order. ccu and pcu also print modified files, and pcu its sync commands, in `HashSet`
order.

Reported by: registries, global, write-back, orchestration.

# Version rules

## BUG-068 - "Same major" ignores the epoch

Only `calculate_severity` includes it. `==1.*` matches `1!1.5`, and `pcu -g -m` can offer `1!1.0` from `1.9` as
in-major and label it MAJOR. `Version::same_major` and `same_minor` have no callers.

Reported by: version-model, global, orchestration.

## BUG-190 - A declaration operand is not validated in its own syntax before a write

`Version::from_str` and `VersionSpec::parse` accept one union of the Python and SemVer grammars, and a rewrite only
checks the target it emits, never the operand it replaces. So an operand invalid in the declaration's ecosystem becomes a
writable spec and is silently discarded: npm `>=1.2.3-alpha..` (both node-semver modes reject it) parses as a `Minimum`
and can be rewritten to `>=1.3.0`; Python `==1.0+foo__bar` or `==1.0+_` (invalid PEP 440 local labels, admitted by the
shared metadata grammar) becomes a writable pin. The reverse direction too: a registry release spelled `1.1+_` survives
the shared release parse and can be written as a Python pin target. pcu's lock reader (`pep440_operand` in
pcu/src/parsers/lockfiles.rs) already has the stricter Python operand check; the declaration parser does not use it.
Belongs with the per-ecosystem requirement types in STR-002.

Reported by: BUG-145 work.

## BUG-191 - An overlong numeric local segment sorts as a string

`compare_local` in core/src/version.rs compares an all-digit local identifier numerically only when it fits `u64`; one
above `u64::MAX` falls back to a string and sorts below every numeric identifier, though PEP 440 orders it as the larger
number.

Reported by: BUG-145 work.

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

## BUG-075 - A missing baseline is blamed on the declaration's syntax

A lock-less `<3.0` targets absolute latest, ignoring the `in_range` beside it, and says "no target could be expressed in
this declaration's own syntax".

Reported by: version-model.

## BUG-187 - A comment in core's version tests names the removed `will_update`

A test comment in `core/src/version.rs` still explains a case through `will_update`, which the single write decision
(`DependencyCheck::selected`) replaced. `WritableSpec::targets` there is now reached only through the resolver's candidate
building; check whether that is its intended owner.

Reported by: the implementer of the single write decision, while staying out of `core/src/version.rs`.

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

## BUG-135 - pcu's Python header does not follow uv's project environment

The header describes `<project>/.venv` if it exists, else the shell's `VIRTUAL_ENV`, else the first Python on PATH, and
labels each as found rather than as the project's. uv syncs a workspace member into the workspace root's `.venv`, and
`UV_PROJECT_ENVIRONMENT` (relative paths resolved against the workspace root) moves it anywhere, so a member with a stale
`.venv` of its own is described from that stale environment, and an override is ignored. The pcu detector already finds
the uv workspace root for lock files; the header could take its environment from the same discovery.

Reported by: an implementer, while giving the header its context.

# Global mode

## BUG-094 - `ccu -g` can give one install another's status

Git and path results are joined back by crate name. **[external]** Cargo can hold two installs of one name from different
sources if their binaries differ. `check_git_updates` also skips a package with no URL or hash, though its doc says every git
package gets an entry.

Reported by: global.

## BUG-098 - `pcu -g --json` emits the installed version as `latest` when the lookup failed

ccu and ncu emit `latest_version: null`. pcu's rows also lack `severity`.

Reported by: version-model, registries, global, orchestration.

## BUG-107 - `-g -m` invents an answer when the installed major has no releases

The ncu and pcu blocks fall back to the installed version, reporting a registry answer nobody gave.

Reported by: global.

## BUG-161 - `-m` and `-f` help describes a global-mode filter that no longer exists

`pcu/src/cli.rs` and `ncu/src/cli.rs` say `-m` "in global mode ... hides major updates from the report" and `-f`
"lifts the -m filter". Global mode retargets instead: `Verdict::registry_with_syntax` in `core/src/global.rs` picks
the newest candidate in the installed major and reports it, so major updates are not hidden, only replaced.

Reported by: pcu-python scout (accountant).

## BUG-162 - `ncu -g` takes any public-host tarball as a release of the installed package

`Origin::from_resolved` in `ncu/src/global.rs` classifies a global install as public npm from the `resolved` host
alone. Project mode proves a release only from a `/<name>/-/<file>` tarball path on a public host
(`check_registry_tarball`). An aliased global install whose tarball belongs to another package is still compared
with the npm release of its install name.

Reported by: CON-016 scout (accountant).

## BUG-118 - `pcu -g` treats every uv tool as a PyPI install when `uv tool dir` fails

If `uv tool dir` fails, pcu skips receipt-based source classification without reporting it, so git, path and URL tool
installs are compared with PyPI.

Reported by: a wave fixer, while surfacing uv stderr.

## BUG-185 - The manifest writer does not re-check the project boundary at write time

pcu's parsers refuse write syntax for a manifest whose canonical target is outside the directory it was found in,
but `replace_file` in `core/src/fs.rs` follows whatever the recorded canonical path is at write time. If that file
is replaced by a symlink to an outside file between parse and write (even well before the writer starts), and the
target's bytes match the snapshot, the write lands outside the project. The boundary the parser decided is not
carried into the write. The parse itself has a narrower window: `ManifestFile::read` in `pcu/src/parsers/mod.rs`
decides containment on one canonicalization and `ManifestSource::new` in `core/src/manifest.rs` canonicalizes again,
so a swap between the two records a writable location for the outside file. A `ManifestSource` constructor that takes
an already-resolved path (or carries write eligibility) closes that half. Separately, an outside-project declaration surfaces only the generic `unlocatable` blocker;
the row does not say the file lies outside the project.

Reported by: symlinked-manifest containment work.

## BUG-186 - pcu lock discovery follows symlinked directories and files out of the project

`ProjectDetector::locate_below` in `pcu/src/detector.rs` tests `path.is_dir()` and `lock_at` tests `path.is_file()`,
both of which follow symlinks, so a symlinked directory below the project is searched and a symlinked lock outside
the project can govern a manifest. Requirements files reached through symlinks are bounded; lock discovery is not.

Reported by: symlinked-manifest containment work.

## BUG-130 - `ccu -g` progress finishes short when a git check task panics

`check_git_updates_with_failures` in `ccu/src/global.rs` reports progress from inside each worker. A worker that panics
before reporting still yields a `TaskFailed` verdict when joined, but never advances the bar. The crates.io and sparse
clients count outcomes in their collectors instead, so their bars always finish exactly.

Reported by: the sparse-registry progress fix.

