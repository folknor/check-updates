# Structural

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

Shape and placement: facts that should be types, and the moves, splits and
rewrites, each with what it buys. Wrong results these shapes already cause are in
`notes/bugs.md`; decisions with several owners are in `notes/consolidations.md`.

# Types

## STR-001 - Record where each requirement is written, and splice there

`Dependency` carries clues: a name, a section string, maybe a line number, maybe an
alternative key. Each updater then searches the file again with its own second parser,
and those disagree with the first ones. Today "where is this written?" is answered by:

- ccu: `find_line_number` (which reparses the document per dependency) and
  `resolve_section`
- ncu: `find_line_number` and `find_value_span`
- pcu: `locate_array_item`, `locate_key`, `YamlCursor`, `name_anchor_end` and
  `replace_spec_after_name`

Primitives hiding in `Dependency`:

- `section: Option<String>` is a path in disguise. ccu formats
  `target.cfg(unix).dependencies` and parses it back by prefix and suffix. `None` also means
  "rewrite every section" in the ccu and ncu updaters; only tests reach that.
- `name` plus `manifest_key` encodes upstream name and local key, and consumers repeat
  `manifest_key.unwrap_or(name)`.
- `line_number` is one-based and converted with `saturating_sub(1)`.
- `original_line` is documented as "for updating" and read by no production code.

**Move:** parsers return the byte span of the requirement text. One writer in `core` groups by
file, deduplicates by location, refuses a file whose text changed since parsing, splices from the
end backwards and writes atomically. The three `updater.rs` files go. Declarations that cannot be
located become a blocker at parse time.

**Buys:** one edit per declaration, no wrong-line edits, formatting and CRLF kept, and workspace
inheritance as several consumers of one location. pnpm catalogs become the same case.

Spans are available from `toml_edit`, which pcu would gain, from ncu's `find_value_span` run at parse
time, and from `pep508::parse` slices. Requirements files need byte offsets on `LogicalLine`. For the
conda `pip:` list, manifests wants a span-aware YAML reader; write-back says it is already line-based.

Version-model proposes a typed location per tool in place of a byte span.

Reported by: version-model, manifests, write-back, orchestration.

## STR-002 - Give each ecosystem its own version and requirement types

`Version` and `VersionSpec` are one type each for ecosystems that order, match, parse and print
differently. Core answers with a blend and each tool patches it at its edge:

| Text | Cargo | npm | PEP 440 / Poetry | core |
|---|---|---|---|---|
| `1.2` | `^1.2` | `1.2.x` | Poetry `==1.2` | `==1.2` |
| `>1.2` | `>=1.3.0` | `>=1.3.0` | `>1.2` | `>1.2` |
| `a, b` or `a b` | comma | space | comma | comma only |
| `1.0.0+x` and `1.0.0` | same release | same release | different | different |

"Does this version satisfy this requirement?" is answered by `VersionSpec::satisfies`, by the `semver` crate in
ccu's lock reader, and by the series filter in `calculate_in_range`. Rendering is split between `Display`,
`to_cargo_string` in core, `to_npm_string` in ncu and a `==` to `=` replacement for conda.

Also caused by this shape:

- `parse` fails two ways for one fact, `Err` or `Ok(Complex)`. Five callers repeat the same fallback; a sixth,
  `add_root_spec`, drops the constraint. Parsing should be infallible.
- `satisfies` returns false for "cannot evaluate". It needs a third answer.
- `<2,>=1` is `Complex` while `>=1,<2` is a range. npm's normal `>=1.0.0 <2.0.0` is never a range, and
  x-ranges, hyphens and `||` have no in-range answer.
- `~=1.4 == ~=1.4.0` under `PartialEq`, though they are different constraints. No production code compares
  specs today.
- A `Version` is both a published release and a partial bound.

**Move:** version-model wants an `Ecosystem` trait with its own version and requirement types, not a dialect flag:
`semver` for ccu, proper PEP 440 for pcu (evaluating `pep440_rs` first) with Poetry as a second requirement dialect,
and node-semver ranges for ncu. `version.rs` leaves core. Manifests wants one module per dialect owning parse and
render, with a round-trip test. Write-back wants no requirement rendering at all.

Reported by: version-model, manifests, registries, write-back.

## STR-003 - Keep the requirement text the user wrote

`Dependency` has the parsed spec but not its source text, so each tool recovers it. ccu wraps it in `Declaration`.
pcu re-renders it. ncu rereads and reparses every `package.json` in `main.rs`, falling back to `""` on failure; `""` is
also a legal specifier, and the lock lookup then says the lock file is stale.

**Move:** the requirement owns its raw text. ccu's `Declaration.requirement` is the model. ncu's `Request`, five sibling
`&str` fields, becomes a declaration plus an importer.

Reported by: installed, version-model, manifests, orchestration.

## STR-004 - A rewrite must admit its target by construction

`with_version` returns a spec for every input and cannot say no, and the updaters accept any `VersionSpec`.
`target_spec` and `force_spec` carry no guarantee.

**Move:** a fallible constructor that returns a distinct writable type only if the rewritten constraint admits the target
version; updaters accept nothing else. `NoWritableTarget` then has a source.

Reported by: version-model, write-back.

## STR-005 - Replace `(include_minor, force)` with an enum

Two adjacent bools travel through `will_update` and three `apply_updates`. Swapping them compiles and turns `-um` into
`-uf`. Four combinations encode three policies. `-g` mode re-derives the precedence as `args.minor && !args.force`.

**Move:** one enum (patch, minor, latest) built once from the flags.

Reported by: version-model, write-back, orchestration.

## STR-006 - Type what happened to each write

ccu's `NotApplied` has no reason, pcu's has a sentence its tests match fragments of, and ncu has none. `AtomicWriteError`
is typed and then flattened into `anyhow`. `--json -u` writes files and reports nothing about them. Misses exit 0.

**Move:** one outcome per planned declaration, for every file, even after a failure. Serialize them in the JSON report, derive
the exit status from them, and render "Dependencies updated:" from them.

Reported by: version-model, write-back, orchestration.

## STR-007 - Replace `DependencyCheck` with an outcome enum

Twelve public fields, most combinations meaningless. The states are: lookup failed, current, behind, and baseline unknown.

- `latest` holds a placeholder on failure (installed, else declared, else `0.0.0`) that every reader must guard against.
- `has_update()` is true for an unknown baseline, and for every row after `retarget_forced`.
- The failure reason is in a separate `errors` list joined by name. ccu constructs a `FetchError` ("no answer from crates.io")
  in the resolve loop and discards it.
- "The registry never answered" also covers a 404 and `NoStableVersions`.
- Unchecked dependencies are missing from `checks`, though `emit_json_project` in ccu says it carries every one.
- More than twenty test sites write the struct literally, in states the resolver cannot produce.

**Move:** one outcome per declaration, carrying the comparison, the typed lookup failure or the not-checked reason.

Reported by: version-model, registries, orchestration.

## STR-008 - Type the proof behind an installed version

`Installed` is a good type, but anyone can mint `Declared` and `Unknown` holds only prose. ncu's typed `Resolution` is flattened
to a sentence in `LockSource::installed`, so a JSON consumer has nothing to branch on.

**Move:** `core/src/installed.rs`, with `Declared` requiring a private-field proof that nothing was locked or redirected, and an
unknown-reason enum (unreadable lock, unclear ownership, consumer missing, edge missing, stale, ambiguous, other source, redirected,
members disagree). Lock readers return a version or a reason, never `Declared`. Advice follows from the reason, and JSON gains a
stable kind. This also replaces ncu's seven ways of saying "this lock cannot answer".

Reported by: installed, version-model, manifests.

## STR-009 - Types for ncu's importer, section and package manager

- The importer key is a `String` where `"."` means the root and npm and bun translate it to `""`. It is recomputed per dependency with
  two `canonicalize` calls. Make it an enum, computed once in the detector.
- `LockfileType` is the package manager, the lock format and, for bun, two formats told apart by re-checking the extension. Split it.
- `PnpmConfig { value: Option, error: Option }` should be absent, parsed or unreadable.
- `source_of: HashMap<PathBuf, usize>` indexes a `Vec<LockSource>`. Parsing each manifest under its own context removes both.
- Warning kinds are `&'static str`, and `print_warnings` picks the wording by whether a package name is present.

Reported by: installed, manifests, orchestration.

## STR-010 - Make a registry answer a type that holds its own invariants

`PackageInfo.versions` is documented as sorted and is in practice filtered and non-empty; nothing enforces it. `latest` is a second copy of
the last element. `latest_stable` and `name` are unused outside tests. `published_at` is keyed by raw spelling, so `1.0` in a lock and `1.0.0`
at the registry miss each other.

**Move:** a non-empty, sorted `Releases` with private fields, each release carrying its version, date and withdrawal. `latest` becomes a query
that needs a pre-release policy. Skipped version strings become part of the value, so they reach JSON.

Reported by: version-model, registries.

## STR-011 - Read Cargo configuration once, into named states

`config_declares_patch` and `configured_index` each read every config file, per question and per registry, with their own rules for unreadable
files and `include`. The second returns `Result<Option<Result<String, String>>, String>` with the lint silenced.

**Move:** `CargoConfig::load(dir)`, exposing a registry setting by name and whether a patch is declared.

Reported by: registries.

## STR-012 - Type the reasons a registry was not queried

`RegistryCheck::NotChecked(String)`, `resolve_registry -> Result<_, String>` and `DeclaredSource::Unsupported(String)` cover at least: not configured,
git index, unusable URL, authentication required, unreadable config, config using `include`, unstable key, and a name that cannot be placed. The user's
next step differs for each.

Reported by: registries.

## STR-013 - Replace the three `GlobalCheck` structs with one verdict

`has_update`, `check_failed` and an optional or placeholder latest allow impossible states; a ccu test builds a failed check that has an update. Source
installs represent "not determined" four ways, translated in six arms in `main.rs`. `installed_version: Version` cannot say "installed, version unreadable".

**Move:** a `core` verdict: current, outdated (target, latest and severity together), source drift, not checked, unknown. One serializer, one answer to
"does this need attention", and one input for commands. `Installed` does not fit here, because `Declared` means nothing.

Reported by: version-model, registries, global.

## STR-014 - Give each globally installed package an origin that carries its data

- ccu has `source` with loose `git_url`, `git_hash` and `local_path`.
- pcu has `python_version: Option<String>`, set only for pip; two sites fall back to `"unknown"`, which could produce `pythonunknown -m pip`.

**Move:** an `Origin` enum per tool. Only a registry origin can reach a registry client.

Reported by: global.

## STR-015 - Type upgrade commands, and put them in JSON

ccu returns `Vec<String>`, including things that are not commands; pcu has `UpgradeCommand`. No tool includes commands in its JSON.

**Move:** a `core` type with program, arguments and working directory, plus an advice variant, quoted once when rendered.

Reported by: global.

## STR-016 - Make Python release data one value, and `PythonInfo` one answer

`latest`, `latest_overall` and `latest_unknown_reason` only make sense together. `fetch_latest_python_versions` returns a swappable
`(Option<Version>, Option<Version>)` and flattens `UvPythonError` to a string. The `major.minor` series is formatted by hand in five places.

**Move:** a `PythonReleases` value that cannot exist without a baseline, an ordered `PythonSeries`, and an answer that is not asked, unknown with a reason,
or known.

Reported by: global.

## STR-017 - Collect diagnostics; stop printing from library code

`warn_unparsed` in the registry clients and pcu's lock-file and detector modules print with `eprintln!`, often over a progress bar. They say that a version
or manifest was skipped, or which lock file was used, and never reach JSON. pcu's `DiscoveryOutcome::errors` is `Vec<String>`. Any `anyhow` error gives empty
stdout under `--json`. Every tool exits 0 whether all was current, nothing was reachable, or a requested write missed.

**Move:** one typed diagnostic collected by every stage, one report value that the table, JSON and exit status are functions of, and fatal setup errors as a
variant of that report.

Reported by: installed, registries, global, orchestration.

# Moves and splits

## STR-018 - Write the project flow once, outside the binaries

The flow from declarations to exit status is the same in all three tools and is copied into each `main.rs`, as about a dozen loose locals. Domain logic sits there
too, out of reach of library tests: ccu's `installed_versions`, declaration identity and registry routing, ncu's `LockSource`, and pcu's conda classification.

**Move:** one `run_project`: survey, look up, compare, plan, write, report, exit. Each `main.rs` becomes one call. A routing function from package ids to answers
replaces the code in ccu's `run_project_mode` that decides which registry answers.

Reported by: installed, version-model, manifests, registries, orchestration.

## STR-019 - Redraw the crate and module boundaries

`core` mixes a version grammar, update policy, CLI prose, JSON layout and terminal rendering, depends on `colored` and `indicatif`, and does not own `FetchError`, the JSON
envelope, the write policy or the arguments. The hunters proposed different layouts:

- **orchestration:** `core` for the model with no terminal; a new `app` crate for arguments, rendering and the runner; the tools implement an `Ecosystem` trait.
- **registries:** `core` with no network; a new `registry` crate as sole owner of `reqwest`, with canned responses for tests.
- **version-model:** `core` with ecosystem, declaration, installed, releases, check, plan and report modules; a `version.rs` per tool.
- **manifests:** per tool, `project/`, `manifest/` (one file per format, reading and editing together), `dialect.rs`, `lock/` and `run.rs`.
- **installed:** per tool, an `installed/` module with one file per lock format. No shared lock-reader trait, because the evidence differs.
- **write-back:** `core` gains decision, manifest and write-back modules; the updaters go.

Each report also gives an order of work. Most start with declaration identity or location in pcu, or with the installed and fetch-error types.

Reported by: every scope except global, whose splits are separate entries below.

## STR-020 - Give "what is installed" a module in each tool

The question is split between a detector, a parser and `main.rs`, and the policy half in ccu and ncu has no tests. `ncu/src/parsers/lockfiles.rs` holds four formats, a package
manager table and a JSONC stripper.

**Move:** detectors say which manifests exist and what governs each; `installed` says what a declaration resolved to; `main.rs` calls one function. Split the ncu file by format.

Reported by: installed.

## STR-021 - Split ncu's detector

`ncu/src/detector.rs` does membership, ownership, lock selection, three configuration readers, override detection and `importer_key`, which is lock-file addressing. `governor` walks to
the filesystem root for every member, parsing each ancestor's manifest again. A per-run cache of what each directory declares removes that and guarantees one answer per directory.

Reported by: manifests.

## STR-022 - Split ccu's `registry.rs`

It does Cargo config discovery (including `[patch]`, which concerns installed versions), registry identity, index parsing and HTTP. It also imports its failure types from the crates.io
client, and `cargo_lock.rs` depends on it for `RegistryId`.

Reported by: registries.

## STR-023 - Investigate dropping the crates.io API

crates.io is also a sparse index, so one client, parser and failure path could remain. The comment on `CratesIoClient::get_package` rejects this because the index has no publish dates.
**[external]** Newer index records may carry a publication time, and the API has a stricter published request rate than five in parallel.

Reported by: registries.

## STR-024 - Parse `[workspace.dependencies]` once

`load_workspace_deps` and `parse_declarations` each extract name, rename, version and source. The second should produce the declarations and inheritance should refer to them.

Reported by: manifests.

## STR-025 - Delete most of the conda grammar

`parse_conda_dependency` models MatchSpec in detail, but `main.rs` removes every conda-channel dependency before resolving or writing. Keep the name and raw text. `replace_in_conda`'s
single-`=` branch is unreachable for the same reason; only its test calls it.

Reported by: version-model, manifests, write-back.

## STR-026 - Move reporting out of the updaters

`print_not_applied` and `print_summary` print from the write stage, with a different signature per tool. pcu's `UpdateResult` also chooses package managers. ncu has already moved the command
choice to `main.rs`.

Reported by: write-back, orchestration.

## STR-027 - Move global mode into the libraries

`run_global_mode` in each `main.rs` does discovery, lookup, the `-m` policy, comparison, rendering and commands. The library files hold the two ends and nothing tests the middle.

**Move:** `check(..) -> GlobalReport`, with registry answers passed in. Orchestration adds that global mode should share less than project mode: the envelope, outcome states, summary rule and
severity painting.

Reported by: global, orchestration.

## STR-028 - Split ccu's `global.rs`

It reads Cargo's install record, talks to GitHub, drives git in checkouts and writes shell commands. Suggested: `cargo_home.rs`, `source.rs` (shared with `cargo_lock.rs`), and
`global/{installed,github,checkout,upgrade}.rs`.

Reported by: global.

## STR-029 - Divide pcu's Python code by subject

`python.rs` imports release data from `uv_python.rs`, which imports `UpgradeCommand` from `global.rs`. Suggested: `python/releases.rs`, `python/interpreter.rs` and `python/installed.rs`. "The current
Python" should take its context, a project path or global. **[external]** Newer uv may offer JSON output for `uv python list`, replacing the column guessing.

Reported by: global.

## STR-030 - Turn stateless structs and unused traits into functions

`DependencyResolver`, the three `FileUpdater`s, the three `GlobalPackageDiscovery`s and `UvPythonDiscovery` hold no state. `DependencyParser` is defined identically in ccu and pcu and never used
polymorphically; a file no parser accepts is silently ignored. `discover_and_check` is `async` with nothing to await. `show_colors` is `true` at every production call.

Reported by: version-model, manifests, write-back, global, orchestration.

# Tests and dead material

## STR-031 - Test from manifest text to manifest text

Parser and updater tests are separate, and updater tests build `DependencyCheck` by hand in shapes the parsers never produce. ccu's helper yields `Pinned` where the real parser yields `Caret`, so tests
write `=1.0.200` and pass on `contains("1.0.200")`. It also uses `section: None`, exercising a sweep no real run reaches.

**Move:** one table per format: manifest, registry versions and reach in; manifest out. Check on every case that the output admits the target, that bytes outside the planned edits are identical, and that a
second run writes nothing. Run discovery tests with a relative root too, or make one unrepresentable.

Reported by: version-model, manifests, write-back.

## STR-032 - Make the flow testable offline

- Unit tests in all three registry clients, and most of `pcu/tests/integration.rs`, query live registries, so `brokkr check` needs the network. `test_prerelease_filtering` in `pypi.rs` asserts nothing when it
  is down.
- The pcu integration tests mostly assert a zero exit, which the tool returns even when every lookup fails. `test_update_flag` says "dry-run for now", but the write is real and unchecked.
- ccu and ncu have no end-to-end tests, and no integration test covers global mode. Registry URLs are private or constant, so nothing can point at a stub. `SparseClient::check_all` is untested.
- `test_generate_upgrade_commands` in pcu runs `python3.11` and accepts either outcome, `test_detect_python_version` passes when nothing is found, and `test_parse_crate_key_path_with_git` needs a git checkout.
- ncu's membership tests call `ProjectDetector::detect`, which production does not use.
- The fixture `pcu/tests/fixtures/uv.lock` has no root package record, so it does not look like real uv output.

Reported by: installed, manifests, registries, global, orchestration.

## STR-033 - Delete dead code and files

- **Core:** `Dependency::original_line`, `PackageInfo::latest_stable`, `VersionSpec::version_string`, `Version::{same_major, same_minor, is_postrelease}`, `Wildcard::pattern`,
  `VersionError::InvalidSpecifier`, `TableRenderer::render`.
- **Test-only callers:** ccu `has_lockfile` and `lockfile_path`; ncu `ProjectDetector::detect` and `PackageJsonParser::parse`; pcu `get_sync_command` and `LockfileParser::can_parse`;
  `FetchErrorKind::is_transient`.
- **ccu global:** `PathStatus::head_hash` and `remote_url` are computed, one with its own git process, and never read.
- **Files:** `examples/test_conda_parser.rs` belongs to no package and cannot compile; `test_detector.sh` wraps one test filter; nothing refers to `pcu/tests/fixtures/`.
- **Dependencies:** `wiremock`, `tokio-test` and `url` in pcu; `thiserror` in ccu. Registries notes that the mock server was never given a seam to plug into.
- **Stale comment:** `UvPythonCheck::latest_version` says its data comes from endoflife.date; it comes from uv.

Some of these are wanted by other entries here, which would give them callers.

Reported by: installed, version-model, manifests, registries, write-back, global, orchestration.
