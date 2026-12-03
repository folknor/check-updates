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

## BUG-026 - `ncu -u` narrows peer ranges

`peerDependencies` rows are planned like any other, so `^18.0.0` becomes `^18.3.1` for every
consumer of the package.

Reported by: version-model.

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

# Establishing installed versions

## BUG-042 - pcu lock evidence still has gaps

The pooled lock map and its highest-version fallbacks are gone; `lookup_dependency` resolves uv members,
sections and constraints and reports ambiguity, staleness and unreadable pins as typed unknowns. Remaining:

- Run from inside a uv workspace member, pcu does not find the ancestor workspace lock.
- Arbitrary multi-clause PEP 440 specifiers need a full evaluator; competing edges stay unknown.
- The detector can assign one `requirements.lock` to every discovered `requirements*.txt` without proving
  which file generated it.
- The source prefilter is name-based, so a non-PyPI uv variant can suppress a public variant of the same name.
- Marker-aware selection in Poetry and PDM locks is not modelled.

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

## BUG-053 - pcu cannot see index choices made outside the parsed files

Project files now gate PyPI lookups (uv sources, Poetry sources, pip index options, lock record sources), but
pip settings outside the parsed files (`pip.conf`, `PIP_INDEX_URL`) and historical index choices that left no
trace in metadata are still unseen, so such packages are compared with PyPI.

Reported by: installed, manifests, registries.

## BUG-054 - ncu cannot see registry choices made outside the project

Project `.npmrc`, yarn, bun and pnpm selectors now gate npm lookups, and unverified tarballs are not public
proof. User-level settings (`~/.npmrc`, environment), historical install flags, and package-level tarball
metadata in pnpm and bun locks are still unseen. Global installs with no recorded origin still go to npmjs.org.

Reported by: installed, manifests, registries.

## BUG-064 - Alternative Cargo registries are queried one crate at a time with no progress

The sparse client runs after the progress bar is cleared, so a project with many private crates looks frozen.

Reported by: registries, orchestration.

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

## BUG-094 - `ccu -g` can give one install another's status

Git and path results are joined back by crate name. **[external]** Cargo can hold two installs of one name from different
sources if their binaries differ. `check_git_updates` also skips a package with no URL or hash, though its doc says every git
package gets an entry.

Reported by: global.

## BUG-098 - `pcu -g --json` emits the installed version as `latest` when the lookup failed

ccu and ncu emit `latest_version: null`. pcu's rows also lack `severity`.

Reported by: version-model, registries, global, orchestration.

## BUG-099 - `pcu -g` hides uv Python updates when no packages are installed

The human path returns early; the JSON path on the same branch includes them.

Reported by: global, orchestration.

## BUG-105 - pcu's Python release check ignores `--pre-release` **[external]**

The toolchain code never receives the flag, so the header can advertise an alpha of the next Python if uv lists one.

Reported by: global.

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

