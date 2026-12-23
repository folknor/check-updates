# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/),
and this project adheres to [Semantic Versioning](https://semver.org/).

## [Unreleased]

### Added
- `ccu` checks `registry = "name"` dependencies against that registry's sparse index, found through Cargo configuration (`CARGO_REGISTRIES_<NAME>_INDEX`, `.cargo/config.toml` in the workspace root and its ancestors, then Cargo home). They used to be checked against the crates.io crate of the same name. Registries that require authentication, git-protocol indexes, unconfigured names, `registry-index` and unreadable configuration are listed as not checked, with the reason. Rows from a non-default registry show it after the crate name, and `--json` carries `registry` on the dependency and its errors.
- `ncu` reads `npm-shrinkwrap.json`, preferring it over `package-lock.json` as npm does.
- **JSON:** every check carries `installed_status` (`locked`, `declared` or `unknown`) and, when unknown, `installed_unknown_reason`. `ncu --json` adds a top-level `warnings` array.
- **JSON:** project reports from `ccu`, `ncu`, and `pcu` carry a top-level `writes` array with one entry per declaration submitted under `-u`: its `declaration` (`file`, `start`, `end`) and a `status` of `written`, `unchanged`, `failed` (with `reason`), or `skipped`. It is emitted even when a write fails, and the process still exits nonzero.

### Changed
- HTTP and TLS use the pure-Rust `straumr` crates instead of `reqwest` and OpenSSL, so building and running the tools no longer needs an OpenSSL library. Certificates are still checked against the system's trusted roots, and `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY` and `NO_PROXY` still apply. Responses are now requested compressed. A redirect from HTTPS to plain HTTP is no longer followed, a proxy variable that cannot be parsed fails the requests it covers instead of being ignored, and loopback addresses bypass the proxy.
- Network failures say what went wrong (a refused connection, a certificate problem) instead of only that the request could not be sent.
- The minimum supported Rust version is 1.95.
- `ccu -g` GitHub requests use the shared HTTP client, current tool version, and 30-second timeout.
- Registry requests from `ccu`, `pcu`, and `ncu` identify the tool and its current version in the user agent.
- `ncu` uses the same progress bar as `ccu` and `pcu`, so it now shows elapsed time and ETA.
- `ccu` queries alternative sparse registries at the same time as crates.io, up to four requests at once across all of them, and its progress bar counts those lookups too. A project with many private crates no longer appears frozen after the crates.io bar clears.
- `ncu` reads each dependency's installed version from its own workspace member's entry in the lock file, never from a copy installed for another member or range. When the lock file cannot prove a dependency's installed version, the row shows `?`, is compared against latest, is marked `[not updatable: installed unknown]`, and a warning says why.
- `ncu` warns when no lock file governs the project, and when a lock file could not be read, instead of silently using the declared ranges.
- `ncu` lists every declaration it does not check against the registry, with the reason, instead of dropping it: `catalog:`, git and GitHub sources, URLs, `patch:`, dist-tags, unrecognized protocols and invalid values each on their own line, and local `workspace:`, `link:`, `file:` and `portal:` packages grouped on one. In `--json` they are `errors` entries with `kind: "registry_unsupported"`, a `reason` class, and the file, section, key and raw value.
- `ccu` reads each crate's installed version from the Cargo.lock edges of the package that declares it, instead of the highest locked version anywhere in the lock. A stale, ambiguous, `[patch]`/`[replace]`-redirected or non-crates.io lock entry makes the installed version unknown, with a warning.
- `pcu` reads Python release data from `uv python list --only-downloads --all-versions --output-format json`, and installed Pythons from `uv python list --only-installed --output-format json` and `uv python dir`, instead of guessing at the columns of the text listing. An installed interpreter no longer counts as a release uv can download. A uv too old for `--output-format json` is reported as a failed check.
- The `pcu` Python header says where its interpreter was found (`in <project>/.venv`, `in active environment <path>`, or `at <path>` on PATH). It says when the interpreter is newer than uv's newest build in its series, and when uv lists no eligible build for the series. Interpreters that were skipped are listed under it with the reason.
- The `pcu -g` uv Python table prefers the newest uv-managed build in each series over a newer system interpreter, and decides "uv-managed" by resolving symlinks against `uv python dir`. A series with no eligible build is reported in the errors instead of being dropped.
- **JSON:** `updatable` is true only when some update policy (`-u`, `-um` or `-uf`) would select an edit for the row's `target`. Up-to-date rows, failed lookups, and a shown version that no policy picks (a major bump inside a wide range, where `-uf` writes a newer release instead) now say `false`. `blocked_reason` is unchanged.
- The hint after a report names only the update flags that would act on a listed row, and is not printed when none would. A table of only blocked rows no longer suggests `-u`.

### Fixed
- `ncu` can check packages such as `react` whose npm metadata has a boolean `deprecated` on some versions. One such version used to fail the whole package as "could not check".
- `ncu` reads Yarn and bun `workspaces` patterns by each tool's own rules. Braces expand. `!` exclusions apply wherever they stand for Yarn Berry and bun, and bun keeps a directory listed by its exact path. A Yarn Classic `!` pattern makes the members it could exclude uncertain, because Classic honours it only when a member looks for its root. Yarn Classic and Berry are told apart by the lock file's content. Without a lock file, `packageManager` picks the rules. A lock file of a different manager than `packageManager` names leaves installed versions unknown, and members are found only where both managers' rules agree.
- `ncu` keeps searching past a workspace whose lock file is merely absent, but stops at one whose configuration settles the lock: `package-lock=false` or pnpm `lockfile: false` (no lock records the project), or pnpm `sharedWorkspaceLockfile: false` (the member's own lock does, even when it is missing). A lock file that cannot be inspected makes ownership unknown instead of letting an outer workspace take over.
- `ncu` reads `.npmrc` by npm's own `ini` rules, once, for both lock settings and registries. `package-lock=false # off` is now false, quoted values may contain `#` and `;`, keys inside `[sections]` are ignored, and a list, section or `${VAR}` reference in a setting makes that setting unknown rather than unset. An unresolvable registry selector makes only the packages it selects for ambiguous.
- A workspace member found under more than one path (through a symlink) no longer takes its installed versions from whichever path was found first. Where a lock file or redirection makes the path matter, its installed versions are unknown, and a registry the paths would choose differently is ambiguous. A member whose workspace membership is uncertain is still listed, with its installed versions unknown, instead of being dropped from a root run.
- `ccu` and `pcu` no longer merge table rows before they reach the shared table: two declarations of a package with the same target but a different installed version, an unknown installed version, or different blockers each keep their row. Every tool now collapses only rows that print identically.
- After `-uf`, the withdrawn-installs table names the version `-uf` targets, and it also lists withdrawn installs whose planned write did not change the file.
- `ccu` reports a crates.io lookup that returned no answer in `errors` and the failure list, instead of only marking the row "could not check".
- `pcu -u` no longer updates a `pyproject.toml` or `environment.yml` that is a symlink to a file outside the project directory. Its dependencies are still checked, but are marked not updatable.
- `pcu` takes a uv workspace member's sources and indexes from the files uv reads them from. The root's `tool.uv.sources` entry applies unless the member has its own entry for that name, and the root's index settings (or a `uv.toml` beside the root) decide whether a plain requirement may come from somewhere other than PyPI. A member's own index settings no longer mark its plain requirements as ambiguous. `default-index` is recognised, `no-index = false` and an `index-url` pointing at PyPI no longer count as private, an explicit default index does, and sources selected by `extra` or `group` are treated as conditional. When the workspace configuration cannot be read, or a source or index setting has the wrong shape, the affected requirements are listed as not checked with the reason, instead of being compared with PyPI.
- Build metadata or a local label after `+` must be dot-separated identifiers of letters, digits, `-` and `_`. It no longer swallows the rest of a requirement: `>=1.2.3+build <2.0.0` was read as a bare floor, so `-u` could drop the ceiling, and `1.2.3+build || *` was read as a wildcard. Such requirements, and wildcards whose prefix carries metadata (`1.2+build*`), are now reported as unwritable rows.
- `ncu` reports an npm range with commas (`>=1.2.3, <2.0.0`) as an invalid declaration instead of checking it as `>=1.2.3 <2.0.0`. npm's own parser drops or keeps comparators depending on where the comma sits, so the range it installs is not the one written.
- `ncu` decides workspace membership with one rule whether it is run at the workspace root or inside a member. Run with a relative project path such as the default `.`, it now honours workspace exclusions (`!packages/skip`) and skips `node_modules` and hidden directories under `**` patterns, so `-u` no longer rewrites installed copies. A workspace pattern it cannot evaluate (an invalid glob, a `..` or absolute path) is reported once; members it might name are not checked from the root, and a member run under it reports the installed version as unknown instead of using its own lock file or declared range. A `workspaces` or pnpm `packages` value that is not a list of strings is treated the same way instead of as "no workspace". A `packages/**` pattern also names `packages` itself from the root, as it already did from the member.
- `ncu` no longer reads a lock entry as the registry release of the package being checked when the evidence does not say so. A tarball URL must be the public registry's tarball of exactly that package and the recorded version (a scoped `@s/foo` tarball no longer passes for `foo`, and a file name naming another release is reported). The URL in a `bun.lock` registry tuple is checked the same way. A pnpm copy with a `patch_hash` is a patched source, not a release. An npm or pnpm entry without a recorded package name is the package of its install key, so it no longer answers an `npm:` alias to another package. Lock versions must be exact SemVer releases.
- `ncu` compares a pnpm lock's recorded specifier with the manifest value exactly, as pnpm does, so a value edited only in its whitespace is stale.
- `ncu` reads a lock's installed version only for the declaration that takes effect. A package named in more than one of `dependencies`, `optionalDependencies` and `devDependencies` is answered only for the group the package manager uses (npm and yarn: dev over optional over production; pnpm: optional over production over dev; bun: not modelled, so unknown), and a lock that recorded the name in another group than the manifest now uses is stale.
- `ncu` no longer answers from an npm `lockfileVersion` 1 lock or a yarn classic lock: neither records which project declared each range, so a changed declaration could be answered with another one's resolution. Every installed version they govern is unknown, with advice to rewrite an npm lock with `npm install --lockfile-version=3`.
- `ncu` proves a yarn berry dependency from its own workspace entry, so a member whose range changed to one another member uses is stale instead of answered with that member's resolution.
- `ncu` reads a pnpm package record for where an installed release came from: a tarball outside the public registry, a recorded private registry, a git or directory resolution, or a patched record is no longer reported as a public release. A reference with no matching snapshot or package record is reported as unreadable.
- `ncu` reports a package listed in a `bun.lock`'s `patchedDependencies` as a patched copy, not a registry release.
- `ncu` reports an unreadable or unsupported lock file on `peerDependencies` rows too, instead of the peer-range note.
- `pcu` matches Python wildcard pins and exclusions within their declared epoch, uses standalone `!=X.*` exclusions when selecting in-range versions, and rejects compatible-release constraints such as `~=1` that have only one release segment.
- `pcu PATH` describes the Python of `PATH/.venv`, not of a `.venv` in the working directory, and `pcu -g` never heads its report with a virtual environment's Python.
- `pcu` project mode queries PyPI while it looks up the Python header instead of after, and `--json` (both modes) no longer runs `python` and `uv` for a header it does not print.
- `pcu -g` shows the uv Python table and its upgrade commands when no packages are installed.
- `pcu` honours `--pre-release` for Python itself: without it, the header and the uv Python table no longer offer an alpha or release candidate of the next Python. A prerelease interpreter is still compared with later prereleases of its own release.
- `--json` reports constraints in the declaration's own syntax: `spec` for a `package.json` pin of `4.18.2` is `4.18.2`, not `==4.18.2`, and a Cargo `=1.2.3` stays `=1.2.3`. `target_spec` and `force_spec` are the exact text `-u` would write, including Poetry's and conda's spellings.
- `pcu` run in a uv workspace member reads installed versions from the workspace root's `uv.lock`, following uv's own discovery (nearest ancestor `pyproject.toml`, `members` and `exclude` globs), ignores a stray lock inside the member, and rejects a lock entry at the member's path that carries a different project name.
- `pcu` checks lock pins against multi-clause constraints written with PEP 440 comparison operators, such as `>=1.20,<2,!=1.24.*`, instead of reporting them as unsupported. Arbitrary equality (`===`) and Poetry-only forms stay unsupported.
- Cargo and npm version comparisons use SemVer prerelease precedence for tags such as `-r1`, `-post1`, and `-canary`.
- Python release ordering and matching treat `c`, `pre`, and `preview` as aliases of `rc`.
- Python ordered requirements ignore candidate local labels and apply PEP 440 exclusions at strict bounds, so `<=1.0` accepts `1.0+cpu` and `>1.0` excludes `1.0.post1`.
- Manifest updates now recheck the parsed file contents after syncing the replacement, immediately before renaming it, and write a symlinked manifest through its target.
- `pcu` reports requirements and constraints includes that resolve outside the project directory as unchecked and leaves their files untouched.
- `pcu` reports unreadable `pyproject.toml` files as errors, in `--json` too, instead of silently skipping them, and still checks the project's other manifests.
- `-u` lists under "Dependencies updated" only declarations whose bytes were written, so byte-identical rewrites and failed writes are no longer claimed. On a partial failure the files already written, the `cargo update` hint, and install or sync advice are still printed before the error.
- `pcu` no longer discovers or parses `Pipfile.lock`. Its governing `Pipfile` manifest is unsupported.
- `ncu` checks explicit `npm:` aliases even without a lock file when Yarn sets a non-npm `defaultProtocol` and the aliases use the public npm registry.
- `pcu` reports conflicting lock pins as unknown, uses a proven uv project edge for installed versions, and excludes native conda records from Python installed-version checks.
- `ccu` reports missing or invalid dependency versions and unresolved workspace dependencies. `pcu` reports malformed requirements, unnamed direct references, editable installs, skipped requirements includes, and Poetry constraint lists. Project JSON uses shared unchecked declaration fields across all three tools and retains the `registry_unsupported` kind.
- `ncu` preserves the meaning and precision of partial npm versions such as `18` and `1.2` when matching and rewriting requirements, so an in-range release such as `18.3.1` is no longer skipped.
- `ccu` preserves the precision of short Cargo requirements such as `0` and `=1.2` when matching and rewriting them, so an in-range release such as `0.5.2` for `^0` is no longer skipped.
- `ccu -g` reports path installs whose Git worktree cannot be found.
- `ccu -g` reports a missing or invalid install table in an existing `.crates.toml`.
- `ccu`, `ncu`, and `pcu` find newer prereleases of an installed prerelease in the same release series without requiring `--pre-release`.
- Project and global checks flag yanked installed releases and deprecated npm installs, even when there is no newer eligible target.
- Registry fetch errors in `--json` include the complete `unreadable_versions` list when available.
- `pcu -g` reports malformed uv tool listings.
- `pcu -g` reports diagnostics from successful `uv tool list` runs while still checking the tools uv lists.
- `pcu -g` reports unreadable versions in recognized uv Python listings.
- `pcu -g` keeps identifiable Python package installs with unreadable dist-info versions.
- `ccu` follows Cargo config includes for project registries, patches, and global install roots.
- With no lock file, `ncu` skips declared version floors and public npm lookups when Yarn's non-npm `defaultProtocol` can redirect resolution.
- `ccu -g` registry comparisons ignore build metadata when deciding whether an update is available.
- Global JSON reports `check_failed: false` for verdicts with status `not_checked`.
- `pcu` reports named direct references and Python dependencies with alternate or ambiguous index provenance as not checked. It leaves their requirements intact.
- `pcu -g` skips PyPI lookup when available uv or pipx metadata records an alternate index or ambiguous index options.
- `ncu` skips the public lookup when project registry settings select an alternate registry or a lockfile tarball cannot be attributed to the public registry.
- `ccu` recognizes the built-in `crates-io` alias and treats the crates.io sparse and git index spellings as the same registry.
- `ccu` attributes a shared sparse-index fetch failure to every affected registry alias.
- `ccu` reports git and path declarations as not checked in project mode.
- `ccu -g` retains alternate registry and sparse installs and skips the public lookup and upgrade commands for alternate registries.
- `pcu` uses each manifest's package manager to select its lock file and give sync advice. A leftover `uv.lock` no longer supplies installed versions for a Poetry project, and a standalone `pylock.toml` with unclear ownership yields unknown installed versions.
- `pcu` skips auto-discovered requirements files reached only through constraints includes and still checks files explicitly included as requirements.
- `pcu -g` reports broken uv and pipx launchers when their interpreter is missing.
- `pcu -g` detects direct installs from uv tool receipts, pipx metadata, and pip user installation metadata.
- `ncu -g` skips public registry checks for npm links and other global installs whose recorded source is outside the public npm registry.
- `ccu` ignores Cargo build metadata when deciding whether a project dependency has an update.
- `ccu` sends `Cargo-Protocol: version=1` on sparse index requests.
- Registry publication dates match equivalent parsed version spellings, such as `1.0` and `1.0.0`.
- Registry checks with only unreadable release versions include examples in their error messages.
- `ccu`, `pcu`, and `ncu` attempt to sync the parent directory after replacing a manifest on Unix, improving resilience to power loss.
- `pcu` checks and updates each requirements declaration once when several discovered files include it.
- `pcu` updates same-line Python dependencies independently, including when a dependency group and a package share a name.
- `pcu` uses the exact TOML section and array position, leaving identical literals in comments and unrelated sections intact.
- `pcu` updates spaced and parenthesized specifiers and bare Poetry pins and wildcards when it can locate their source bytes.
- `ccu` no longer reports a removed dependency as updated or creates a table for it.
- `ccu` preserves manifest line endings during updates.
- `ccu` preserves version quote style during updates.
- `ccu`, `pcu`, and `ncu` verify the parsed snapshot before replacing a manifest and reject conflicting edits.
- Update failures identify files the tools already replaced before the failure.
- `ncu` preserves npm alias prefixes and surrounding whitespace.
- `ncu` updates the same occurrence of a duplicate JSON key that it checks.
- `ccu -g` checks GitHub installs against their recorded branch, tag or revision and preserves that selector in reinstall commands.
- `ccu -g` finds path installs in workspace members and percent-encoded paths, and fetches once per worktree.
- `ccu -g` reports path installs as unknown when the checkout has no upstream commits to pull, since Cargo does not record the commit used to build the installed binary. Global JSON reports these with error kind `installed_commit_unknown`, keeping `git_check_failed` for failed Git checks.
- `ccu -g` preserves the user's SSH command when fetching path install worktrees.
- `ccu -g` reports GitHub and local worktree worker failures for each affected package.
- `ccu -g` honors `CARGO_INSTALL_ROOT`, `install.root` and `CARGO_HOME`, and reports unreadable install tracking files.
- `pcu -g` looks up pipx packages by distribution name for suffixed environments and checks the configured or default pipx home when listing fails.
- `pcu -g` skips the uv-managed Python check when uv is absent and still reports failures from uv.
- `ncu` reports installed versions as unknown when an unreadable workspace root `package.json` prevents it from checking for overrides before using declared floors or a Yarn lock. Unreadable `.npmrc` files also prevent npm or pnpm lock selection.
- `pcu` reports hash-pinned requirements as blocked and leaves their versions and hashes intact, including with `-uf`.
- `pcu` reports declarations with no known write location as blocked before attempting any edits.
- The `pcu` Conda library updater preserves single-equals prefix spelling such as `numpy=1.24`.
- `ccu` reports when a dependency key has no writable version value at write-back time.
- `pcu` preserves Conda MatchSpec spelling in unchecked rows when it can locate the declaration and shows the package name alone when it cannot.
- `ncu -g` exits with an error when npm discovery fails fatally.
- `ncu` reports peer dependency versions as unknown when no lock file governs them.
- `ncu` uses a neutral npm lookup-failure heading for unauthenticated 404s and unpublished packages.
- `ccu -g --json` includes failed GitHub and local path checks in the top-level `errors` array.
- `ncu` treats peer declarations as consumer constraints when reading locks, so a separate dev install cannot make the peer range look stale.
- `ncu` reads registry aliases and peer suffixes in older pnpm lock files.
- `ncu` reports malformed npm and Bun lock records and unsupported lock format versions as unreadable.
- Project updates preserve ceiling-only constraints, exclusions and strict lower bounds.
- Only `-uf` can raise a range's upper bound. Forced Python range rewrites retain the target's epoch.
- Project updates report a blocker when a replacement would exclude its target, including prereleases. With `-uf`, project JSON reports the forced target and its blocker when one applies.
- `ccu` strips build metadata from individual version literals when writing a requirement, preserving the rest of the constraint.
- `ccu` treats sparse index responses 410 and 451 as absent crate entries.
- `ccu` reports HTTP 403 from a sparse registry as a forbidden request without assuming authentication is required.
- `ncu` reports unpublished npm packages and describes 404s as responses to unauthenticated lookups.
- `ncu` excludes deprecated npm releases from update targets.
- `ncu` selects update targets from published npm releases regardless of the `latest` dist-tag.
- `ncu -g` keeps usable package listings from failed npm commands and reports npm discovery errors on stderr.
- `ccu -g` reports upstream commits when an installed GitHub revision and the remote have diverged.
- `ccu -g` reports specific reasons for failed GitHub comparisons and marks path checks unknown when `git fetch` fails.
- The `pcu` pipx fallback matches the exact normalized distribution name, so a similarly named dependency cannot supply the installed version.
- `pcu` keeps each Python series' copy of pip user packages and sorts Python series numerically in global discovery and tables.
- `pcu` reports missing pins and unreadable Python locks as unknown installed versions and blocks writes for those dependencies. Project-local uv resolution settings also block the declared floor when no lock is found.
- `pcu` ignores unrecognized uv Python listing rows and requires an explicit download row before reporting the latest release.
- `pcu` reports Python releases as unknown for PyPy and other interpreters that cannot be verified as CPython.
- Project JSON from all three tools includes `installed_unknown_kind` alongside the human-readable reason when an installed version is unknown.
- `ncu` reports dependency lines from the correct top-level section, including inline entries in `package.json`.
- `pcu` locates Conda environment dependencies inside the dependency list, even when a channel has the same name.
- `ccu` discovers workspace members from member declarations and transitive path dependencies, applies Cargo's literal exclusion rules, and finds the workspace root from implicit members.
- Global upgrade suggestions use the reported versions and Git revisions. `pcu -g` suggests individual uv and pip upgrades and gives version-specific advice for pipx environments.
- `ccu -g` quotes checkout paths in upgrade commands and gives commit or stash advice for dirty checkouts with upstream changes. Dirty checkouts that are already current have no upgrade command.
- `pcu` skips declarations reached through pip constraint includes (`-c` and `--constraint`) when checking for updates.
- `pcu` keeps separate `pyproject.toml` declarations with the same package and version spec, including declarations that differ only by extras or environment markers.
- `ncu` reports numeric npm dist-tags such as `next-14` as unsupported declarations, including when used in aliases.
- `ncu` honors npm workspace exclusions and expands brace patterns in npm and pnpm workspace declarations.
- Global package checks show unavailable installed versions and failed lookups as unchecked. Global JSON includes the verdict and reason, and uses null for unavailable versions or source data.
- `ccu -g` reports a failed `git status` as unknown and suppresses upgrade commands for that install.
- Registry response timeouts are reported as timeouts, including while reading the body.
- Registry HTTP client initialization failures are reported per package instead of retrying with an unconfigured client.
- `ccu` classifies sparse registry rate limits, server errors, and invalid configuration responses consistently with API failures.
- Registry checks report when unreadable release metadata prevents determining the latest version or the response identifies a different package.
- `ccu` explains how to enable prereleases when a sparse index has only prereleases.
- `ncu` shows publish dates for installed prereleases even when prerelease updates are disabled.
- `pcu` reads installed versions from `requirements.lock` entries with hash options and line continuations.
- `pcu` discovers `conda-lock.yaml` as well as `conda-lock.yml`.
- Python compatible release and wildcard constraints with four or more release segments preserve their full precision when matching and rewriting versions.
- `ncu` rejects file paths with a nonzero exit status when a project directory is required.
- `ncu` uses a 30-second timeout for npm registry requests.
- `ncu` reads pnpm workspace members from `pnpm-workspace.yaml` (with `!` exclusions), so a pnpm workspace root checks its members instead of only the root manifest.
- `ncu` run inside a workspace member uses the workspace root's lock file, so it reports real installed versions instead of the declared range floors.
- A `<`, `<=` or `!=` declaration with no lock file no longer treats its upper bound as the installed version, which hid every release below it (all three tools).
- `ncu` no longer warns twice about the same unreadable pnpm tarball entry.
- `ccu -u` writes a `.workspace = true` dependency's update to its `[workspace.dependencies]` entry; it used to target the root manifest's table of the same name as the member's, which could rewrite an unrelated root dependency.
- `ccu` and `ncu` keep declarations whose requirement core cannot model (`^1, <2`, `^17 || ^18`) as reported, unwritable rows instead of dropping them.
- `ncu -u` tells you to run the install command of the package manager whose lock file governs the updated manifests (`pnpm install`, `yarn install`, `bun install`), instead of always `npm install`.
- `ccu -u`, `pcu -u` and `ncu -u` preserve manifest symlinks, sync replacement contents before renaming, and preserve existing file permissions. On Unix, temporary files start with owner-only access.

## [0.5.0] - 2026-10-18

### Added
- `pcu` reads `pylock.toml`, `Pipfile.lock`, `requirements.lock` and `conda-lock.yml`; `ncu` reads `bun.lock`.
- A dependency whose registry lookup failed is shown as `could not check` instead of disappearing. In `--json` it stays in `checks` with `check_failed: true`.
- Rows `-u` cannot write are marked with a reason; `--json` adds `updatable` and `blocked_reason`.
- `--json` errors carry `package` and a `kind` that separates `not_found` from network failures.

### Changed
- **JSON:** `ccu --json` no longer has an `unchecked` array; those dependencies are in `checks` with `check_failed: true`.
- **JSON:** `ncu -g --json` matches `ccu -g`: `latest` is renamed `latest_version`, and checks gain `check_failed` and `severity`.
- `ccu` and `pcu` no longer abort when every registry lookup fails.

### Fixed
- Version parsing and ordering: pre-releases, post-releases, epochs and four-part versions.
- `-u` only writes the manifest section a dependency was declared in, and preserves formatting.
- Discovery: running `ccu` inside a workspace member, `pcu` requirements with extras or reversed ranges, and `ncu` no longer scanning `node_modules`.
- Registry failures are no longer reported as "not found" or as "up to date".

## [0.4.0] - 2026-07-17

### Added
- `--json` flag on `ccu`, `pcu`, and `ncu` for machine-readable output. Emits a versioned envelope on stdout (`schema_version`, `tool`, `mode`, `checks`, `errors`; `pcu -g` also includes `python_versions`). Status messages and the upgrade hint are suppressed; progress bars stay on stderr. Works alongside `-u` (file edits still happen). Versions and version specs serialize as their canonical string form (e.g. `"1.0.150"`, `"^0.22"`).
- Every JSON check now carries `installed_released_at`, `target_released_at`, and `latest_released_at` (ISO-8601, omitted when the registry didn't return a date or the corresponding version isn't applicable). Dates come straight from crates.io's `created_at`, PyPI's `upload_time_iso_8601` (earliest file per release), and npm's `time` map.
- `ccu -g` flag to check globally installed cargo binaries for updates
  - **crates.io** packages: checks for newer versions on crates.io
  - **git** installs (e.g. `cargo install --git`): queries GitHub API to show how many commits behind
  - **local path** installs: detects dirty working trees and commits behind upstream via `git fetch`

### Fixed
- `ccu` workspace auto-discovery (bare `[workspace]` with no `members` field) now honors `.gitignore`, so gitignored directories - vendored checkouts, scratch dirs - are no longer walked and their unrelated `Cargo.toml` files no longer pollute the dependency set. `target/` and hidden dirs are still skipped as before.
- `ccu` now handles renamed cargo dependencies - `local_alias = { package = "upstream", ... }` - by querying crates.io with the upstream name. Previously the four renamed deps in lettre (e.g. `tokio1_crate` -> `tokio`) reported as "not found on crates.io"; they now resolve and update normally. Multiple aliases for the same crate dedupe to one row.
- `pcu -g` no longer suggests Python versions that uv hasn't built yet (e.g. recommending `uv python install 3.14.4` when uv only has 3.14.3). Both the header and uv-managed Python sections now use `uv python list` as the source of truth instead of endoflife.date API.

## [0.3.0] - 2026-04-07

### Added
- `ncu -g` flag to check globally installed npm packages
- Crate READMEs for crates.io landing pages
- Cargo-specific version spec serializer (`to_cargo_string()`) preserving operator semantics

### Changed
- Renamed crates for publishing: `cargo-check-updates`, `python-check-updates`, `node-check-updates` (binaries remain `ccu`, `pcu`, `ncu`)
- Switched TLS backend from rustls to native-tls, significantly reducing dependency count
- Trimmed tokio features to only what's needed (rt-multi-thread, macros, sync)
- ncu npm registry queries now rate-limited (semaphore of 10) with working progress bar
- Complex constraints (e.g. `>=2,<3,!=2.31.0`) are no longer falsely reported as in-range or auto-rewritten; the tool shows latest available without offering a rewrite

### Fixed
- ccu now correctly identifies outdated dependencies when multiple versions of the same crate exist in `Cargo.lock` (e.g. a direct dep at 0.28.x and a transitive dep at 0.29.x)
- ccu `--update` no longer drops operators from version specs (e.g. `>=1.0, <2.0` was rewritten as bare `1.x.y`)
- Wildcard version specs (`==1.2.*`) no longer incorrectly match `1.20.x`
- Wildcard precision preserved on update (`1.*` stays `2.*`, not narrowed to `2.3.*`)
- Compatible release (`~=X.Y`) now correctly allows any same-major version per PEP 440
- `pcu -gm` and `ncu -gm` no longer fall back to latest when no same-major version exists
- Dependencies with complex constraints and no lockfile are no longer silently hidden from review

## [0.2.0] - 2025-12-30

### Added
- `ccu` - Cargo/Rust dependency checker
- `ncu` - Node.js dependency checker (npm, pnpm, yarn, bun)
- Workspace support for all ecosystems
- Strict workspace-wide clippy lints

### Changed
- Restructured from single `python-check-updates` into multi-ecosystem workspace
- Edition 2024, MSRV 1.92
- Severity-based update filtering (`-u` patch only, `-um` minor, `-uf` all)

## [0.1.0] - 2025-12-29

Initial release of `python-check-updates` (`pcu`).

### Added
- Check outdated Python dependencies against PyPI
- Support for `requirements.txt`, `pyproject.toml` (Poetry, PDM, uv), `environment.yml`
- Global mode (`-g`) for uv tools, pipx, and pip --user packages
- Python version checking for uv
- In-place update support (`-u`, `-um`, `-uf`)
