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

## BUG-150 - ncu reads yarn and bun workspace patterns by neither tool's rules

Next to a `yarn.lock` or bun lock, ncu takes `workspaces` patterns literally: no brace
expansion and no `!` exclusions. **[external]** Yarn Berry passes the list to fast-glob
(braces, order-independent negatives); Yarn Classic uses micromatch for root lookup and globs
each pattern for discovery; bun documents braces and negatives with an exception for an
explicitly listed directory. `yarn.lock` alone does not tell Berry from Classic. With no lock,
npm's rules apply even when `packageManager` names yarn or bun, while registry selection
honours `packageManager`.

Reported by: manifests (detector split review).

## BUG-151 - ncu's governor stops at a claiming ancestor whose lock is present but ineligible

The ownership search returns the nearest claiming ancestor holding any lock file. With
`package-lock=false` there, lock selection then ignores that file and can fall back to the
declared floor, even when a farther claiming ancestor has an eligible lock. Conversely, a pnpm
root with `sharedWorkspaceLockfile: false` has no root lock while the member holds the
applicable one. Lock presence and lock eligibility should be decided together.

Reported by: manifests (detector split review).

## BUG-152 - ncu reads `.npmrc` values two ways

Registry selectors cut a value at an inline `#` or `;`; the lock-selection flags
(`package-lock`, `lockfile`, `shared-workspace-lockfile`, `lockfile-dir`) compare the whole
value, so `package-lock=false # off` is not false. **[external]** Which grammar npm's `ini`
reader applies, and whether quoted values may hold those characters, decides the fix.

Reported by: manifests (detector split review).

## BUG-153 - ncu importer keys through symlinks

`importer_key` compares the canonical forms of `lock_dir.join(relative)` and the manifest
directory, but both are built from the same lexical path, so the check only catches `..`
components. `root/link/core` with `link` pointing outside the root yields `link/core`. When
a symlinked alias and its target both match workspace patterns, root discovery keeps the first
spelling in pattern order, which decides the importer key, while a run inside the target uses
the target's. A shared policy for symlinked members is needed for both entry points.

Reported by: manifests (detector split review).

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

## BUG-122 - A uv workspace member's source ignores the root's sources and indexes

pcu now governs a member with the workspace root's lock, but the pyproject parser classifies the member's
declarations from the member's own file alone. A root `tool.uv.sources` entry (members inherit it unless they
shadow the name) or a root `[[tool.uv.index]]` can route a member's plain `foo` to Git or a private index. With
a root lock whose record carries a usable source, the name-keyed lock exception catches it (with the
over-reach described under the lock-evidence entry); without one, the declaration is marked `redirected` at
most and is still compared with PyPI.

Reported by: BUG-042 work.

## BUG-054 - ncu cannot see registry choices made outside the project

Project `.npmrc`, yarn, bun and pnpm selectors now gate npm lookups, and unverified tarballs are not public
proof. User-level settings (`~/.npmrc`, environment), historical install flags, and pnpm's package records are
still unseen: the pnpm reader judges the importer's version locator alone and never joins it to the
`packages` entry whose `resolution` (tarball, registry, integrity) says where that release came from. Global
installs with no recorded origin still go to npmjs.org.

Reported by: installed, manifests, registries.

## BUG-140 - ncu accepts a lock edge recorded in another dependency group

npm v2/v3 and bun `DeclaredEdges::check` search `dependencies`, `devDependencies` and `optionalDependencies` for a
matching key and range, and pnpm flattens its importer groups. A lock that records `foo` only under
`devDependencies` answers a manifest that has since moved `foo`, same range, to `dependencies`. The package managers
apply a precedence between the groups; ncu should prove the edge in the group the declaration is in, or in the group
that group's precedence makes effective.

Reported by: CON-016 work.

## BUG-141 - npm v1 locks cannot prove the root declaration is unchanged

`lockfileVersion: 1` has no root record of declared specifiers, so the reader cannot tell a lock made for `foo: ^1`
from one made for today's `foo: ^2`. It answers with the recorded copy either way. At least a recorded version
outside the declared range should be stale; with overlapping ranges even that proves nothing.

Reported by: CON-016 work.

## BUG-142 - yarn descriptor matches prove less than the other formats' edges

Yarn records no importer edges. A berry `<name>@workspace:<path>` entry proves only that the workspace exists, and a
descriptor match proves some importer asked for that range, not that this one did. Two members declaring the same
range share one entry legitimately, but a stale member whose range happens to match another member's is answered
too.

Reported by: CON-016 work.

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

## BUG-145 - Build metadata swallows the rest of a requirement

`Version::from_str` takes everything after the first `+` as local or build metadata without validating it. A compound
npm range with a `+` in its first operand collapses into one bound: `>=1.2.3+build <2.0.0` parses as a bare floor whose
metadata is `build <2.0.0`, so a rewrite can drop the ceiling. `1.2.3+build || *` parses as a wildcard with prefix
`1.2.3+build || `. npm resolves the original to `*`; core reports and plans against something else.

Reported by: BUG-077 work.

## BUG-146 - ncu accepts the comma range form npm rejects

ncu's classifier admits `>=1.2.3, <2.0.0`. npm's range grammar has no comma, so npm rejects the declaration, but core
parses it as a `Range` and `--json` reports it as the valid `>=1.2.3 <2.0.0`. It should be an unchecked invalid
declaration.

Reported by: BUG-077 work.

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

## BUG-118 - `pcu -g` treats every uv tool as a PyPI install when `uv tool dir` fails

If `uv tool dir` fails, pcu skips receipt-based source classification without reporting it, so git, path and URL tool
installs are compared with PyPI.

Reported by: a wave fixer, while surfacing uv stderr.

## BUG-119 - A symlinked `pyproject.toml` or conda manifest can write outside the project

Requirements includes are now bounded by the project directory, but a symlinked `pyproject.toml` or `environment.yml`
discovered at the root still yields writable declarations in a file outside it.

Reported by: a wave fixer, while bounding requirements includes.

## BUG-130 - `ccu -g` progress finishes short when a git check task panics

`check_git_updates_with_failures` in `ccu/src/global.rs` reports progress from inside each worker. A worker that panics
before reporting still yields a `TaskFailed` verdict when joined, but never advances the bar. The crates.io and sparse
clients count outcomes in their collectors instead, so their bars always finish exactly.

Reported by: the sparse-registry progress fix.

