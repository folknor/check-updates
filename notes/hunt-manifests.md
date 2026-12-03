# Hunt: manifests

Scope: finding a project and reading what it declares, in `ccu`, `ncu` and `pcu`.

Nothing here was run. Every bug is traced through the code by hand. Where a claim depends on somebody else's rules I read the source: Cargo 0.86.0 `core/workspace.rs`, the `glob` crate 0.3.3 plus its diff to the locked 0.3.4, and `@npmcli/map-workspaces`. Claims about Poetry, uv, pip and npm range semantics are from general knowledge.

## Summary

**The scope has no type for "a declaration at a place in a file".** It has a `Dependency` with a lossy `VersionSpec`, an optional line number, an optional section string and an optional alternative key. Each updater then searches for the declaration again, by its own method. Most of the wrong writes below come from that.

The recommended move is a rewrite, not a patch:

1. **Parsers return the exact byte span of the requirement text they read**, together with that text. That span is the declaration's identity.
2. **One updater in `core` splices spans.** The three file-searching updaters go away.
3. **Parsing becomes total.** Every entry comes back as either checkable (with the registry that owns it) or unchecked (with a typed reason).
4. **The project root is absolute from the moment it is constructed.**

| Finding | Kind | Present consequence |
|---|---|---|
| F1 Declaration site | type, scattered decision, structure | `pcu -u` corrupts versions and edits the wrong line |
| F2 Requirement and its dialect | type, scattered decision | `ncu -u` turns `"4"` into an exact pin; `pcu -u` can never write a bare Poetry pin |
| F3 Which registry owns it | type, scattered decision | `pcu` and `ncu` compare private packages with public ones of the same name |
| F4 Checked or not checked | scattered decision | `ccu` and `pcu` drop declarations silently |
| F5 Project root path | type | With no path argument, `ncu` sweeps `node_modules` and `ccu` ignores excludes |
| F6 Workspace membership | scattered decision | `ccu` checks and edits manifests Cargo does not consider members |
| F7 Which lock file governs | scattered decision, structure | `pcu` says "declared" when a lock file exists above it |
| F8 What kind of Python file this is | scattered decision | Wrong or missing sync advice; Pipfile projects half supported |

### Bugs to fix first, whatever happens to the structure

1. **`pcu -u` writes nonsense versions** when one requirements file includes another that is also detected (F1.1).
2. **`ncu` with no arguments** reads and rewrites `package.json` files inside `node_modules` for a `packages/**` workspace (F5).
3. **`pcu -u` edits uv constraints** instead of the dependency it checked (F1.2).
4. **`pcu -u` leaves stale hashes** beside a bumped version, so pip refuses the file (F1.3).
5. **`ncu -u` narrows `"4"` or `"1.2"`** to an exact version (F2.1).
6. **`ccu` with no arguments** ignores `exclude` for glob members, and misses Cargo config in parent directories (F5).

---

## F1. A declaration has no identity, so everyone finds it again

### The question, and everyone answering it

"Where in this file is this declaration written?"

| Site | Method |
|---|---|
| `ccu` `CargoTomlParser::find_line_number` | `toml_edit` span, reparsing the whole document per dependency |
| `ccu` `FileUpdater::resolve_section` | parses the section string back into a table path |
| `ncu` `PackageJsonParser::find_line_number` | text scan from the section header |
| `ncu` `updater::find_value_span` | hand-written JSON scanner |
| `pcu` `SourceIndex::locate_array_item` | nth line containing the quoted literal, anywhere in the file |
| `pcu` `SourceIndex::locate_key` | header text match, then a whole-file fallback |
| `pcu` `YamlCursor` | forward text scan |
| `pcu` `updater::name_anchor_end`, `replace_spec_after_name` | first matching name token on the recorded line, then a string prefix test |

"Are these two the same declaration?" is also answered separately:

| Site | Key |
|---|---|
| `ccu/main.rs` `dependency_identity` | name, file, line; else name, file, section, spec, joined with a pipe character |
| `ncu/main.rs` `all_deps.retain` | file, section, name, local key |
| `pcu` `PyProjectParser::parse` | name, section, spec |
| `pcu` requirements | nothing |

They already disagree, with the results below.

### F1.1 Duplicate declarations corrupt the version

`requirements-dev.txt` containing `-r requirements.txt` is the standard layout. `ProjectDetector::detect` finds both files. `RequirementsParser::parse` starts a fresh `visited` set per call, so `requirements.txt` is parsed twice. Nothing removes the duplicates before `apply_updates`, and both carry the same `source_file`.

`update_file` applies both to the same line. The second pass looks for the old spec by `starts_with`:

```
requests>=2        original
requests>=2.32.3   first pass under -um
requests>=2.32.3.32.3   second pass: ">=2" still matches as a prefix
```

Likewise `==1.2.1` to `1.2.10` becomes `==1.2.100` under plain `-u`. When the old text is not a prefix of the new text, the file is right but the user is warned that the package "was not updated".

### F1.2 The wrong declaration is edited

`locate_array_item` searches every line for the quoted literal, not only dependency arrays:

```toml
[tool.uv]
constraint-dependencies = ["urllib3==2.0.0"]

[project]
dependencies = ["urllib3==2.0.0"]
```

The project dependency is located on the constraint's line. `-u` bumps the constraint, leaves the dependency alone, and the project no longer resolves. A commented-out copy above the real one captures the location too; the updater then finds nothing and reports a miss.

`locate_key` has the same weakness. A header with a trailing comment (`[tool.poetry.dependencies] # runtime`) is not recognised as a header, because the trimmed line does not end in `]`. The lookup then falls back to the first `name =` in the whole file, which may belong to another tool's table.

### F1.3 Facts that matter to a write are parsed and discarded

- **Hashes.** `strip_hashes` deletes `--hash=...` before parsing. The specifier is on the first physical line, so `-u` rewrites it and leaves hashes for the old release. pip then rejects the install. The row should carry a typed blocker, next to the existing `UpdateBlocker` variants.
- **Markers and extras.** `pep508::Requirement` keeps both; no production code reads either. `PyProjectParser::parse` therefore treats `"coverage>=7"` and `"coverage[toml]>=7"`, or two marker variants with one spec, as identical and drops the second. `-u` updates one line and leaves the other. The comment says identical entries can only come from two formats describing one entry. Two formats have different sections, so the filter never matches its intended case and only ever does harm.
- **The raw requirement.** The updater searches for `VersionSpec::to_string()`. Anything not written in canonical form is never found: `numpy >= 1.0`, `"flask>=2.0, <3.0"`, `pkg (>=1.0)`. The table offers the update, JSON says `updatable: true`, and `-u` declines. `test_unanchored_spec_is_reported_not_silently_dropped` enshrines this.
- **A group named after its package**, `redis = ["redis>=4.0"]`, is never writable: the anchor stops at the first `redis`, the key.

### F1.4 Reported lines are wrong even when nothing is written

`ncu`'s line scan skips the header line. Given a one-line `"dependencies": { "react": "^18" }` followed by a multi-line `peerDependencies` with `react`, the runtime entry reports the peer entry's line in JSON.

`YamlCursor` starts at the top of the file, so a conda dependency `- pytorch` is located on the `channels:` entry `- pytorch`. The conda line is not surfaced today, which is the only reason this is harmless.

### Axes hiding in `Dependency`

- `section: Option<String>` is a path in disguise. `ccu` formats `target.cfg(unix).dependencies`, then recovers the table path by stripping prefixes and suffixes. The parser also passes the same path separately as a slice.
- `section: None` means two things: "this format has no sections" for requirements files, and "unknown, so rewrite every section" for the `ccu` and `ncu` updaters. No `ccu` or `ncu` parser produces `None`, so the dangerous fallback exists only for tests and future mistakes. Delete it.
- `name` plus `manifest_key: Option<String>` encodes upstream name and local key. Every consumer repeats `manifest_key.unwrap_or(name)`.
- `name` is a bare string that is sometimes PEP 503 normalized, sometimes a lowercased conda name, sometimes verbatim.
- `original_line` is computed by every parser and read by no production code.

### Where the owner should live

```rust
// core
pub struct Site {
    file: ManifestPath,
    /// Exactly the requirement text: inside the quotes, after any npm alias.
    span: Range<usize>,
}

pub enum Location {
    Writable(Site),
    /// Real, but not safely editable: escaped string, hash-pinned, and so on.
    ReadOnly { label: DeclarationLabel, why: ReadOnlyReason },
}
```

`core` gets one `apply(edits)`. It groups by file, deduplicates by `Site`, checks that the span still holds the text that was parsed, splices from the end backwards, and writes atomically. It returns a typed outcome per edit: applied, already current, file changed since parsing.

What this buys:

- A repeated declaration is the same `Site`, so it cannot be edited twice.
- Workspace inheritance stops being special. Several consumers point at one `Site`.
- `ncu` gets a miss report. Today `replace_spec` returns `None` for "key not found" and the row is still listed under "Dependencies updated:".
- Formatting survives everywhere, because only the requirement text changes.
- Line numbers are derived from the span and cannot disagree with the edit.

Spans are available in every format. TOML has them through `toml_edit`, which `ccu` already uses for this; `pcu` should adopt it. `ncu`'s `find_value_span` already yields a JSON span, so it should run at parse time. Requirements files need byte offsets on `LogicalLine`. For conda only the `pip:` items are ever written, and a span-aware YAML reader is the clean answer.

---

## F2. A requirement is text in a dialect, not a universal `VersionSpec`

`VersionSpec::parse` is one grammar for PEP 440, Poetry, Cargo and npm. The same characters mean different things in each, and each tool corrects for that in a different place, or does not.

| Dialect | Reading | Writing |
|---|---|---|
| Cargo | `CargoTomlParser::parse_cargo_version`, plus `semver::VersionReq` in the lock lookup | `VersionSpec::to_cargo_string` in `core`, plus `+` stripping in `ccu`'s updater |
| npm | `parse_npm_version`, no correction | `to_npm_string` in `ncu`'s updater |
| PEP 440 | `Requirement::version_spec` | `Display` |
| Poetry | inline in `parse_poetry_dependency` | `Display` |
| conda | `parse_conda_dependency` | `Display`, then replacing `==` with `=` |

### F2.1 Already wrong

- **npm partial versions.** `"lodash": "4"` means any 4.x. `ncu` parses it as `Pinned(4)`. With 4.17.20 installed and 4.17.21 latest, `-u` writes `"4.17.21"`: an exact pin replaces a range. If 5.0.0 is latest, the in-range 4.x update is not offered at all. The same holds for `"1.2"`.
- **Bare Poetry pins.** `numpy = "1.24.0"` parses to `Pinned`, which displays as `==1.24.0`. `replace_in_pyproject` looks for `"==1.24.0"` in quotes and never finds it. The same applies to `"2.*"`. These rows are offered and never written. The updater tests only cover the caret form.
- **Dist-tags with a digit.** `is_registry_range` rejects `latest` but accepts `latest-9`, `v17-lts` and `next-14`, because they contain a digit and only permitted characters. They become checked rows with an "unmodellable constraint" instead of "dist-tag; there is no range to compare".
- **Cargo short forms.** `=1.2` accepts any 1.2.x, but is modelled as exactly 1.2.0 and rewritten to a full pin. `^0` accepts all of 0.x, but `VersionSpec::satisfies` reads it as exactly 0.0.0. `Tilde` and `Compatible` honour declared precision; `Caret` and `Pinned` do not.

### F2.2 Scattered: "what if the constraint cannot be modelled?"

`VersionSpec::parse` returns `Err` for some unmodellable text and `Ok(Complex)` for other such text. Every caller therefore repeats the fallback to `Complex`: `cargo_toml.rs`, `package_json.rs`, `pep508.rs`, `pyproject.rs` and `conda.rs`. `pcu`'s `Candidates::add_root_spec` does not, and silently forgets the root's range in the `Err` case. Make the function infallible and there is nothing left to repeat.

### F2.3 Two classifiers for one npm specifier

`classify_specifier` decides whether a specifier addresses the registry. `explain_unchecked` then classifies the rejected text again from scratch, with its own idea of a dist-tag. `updater::replace_spec` splits the alias a third time. This should be one total function:

```rust
enum Specifier<'a> {
    Registry { alias_of: Option<&'a str>, range: &'a str },
    DistTag(&'a str),
    Local(LocalKind),
    Catalog(&'a str),
    Remote(RemoteKind),
    Invalid(InvalidWhy),
}
```

### Recommendation

Make a requirement `{ raw, parsed }`, with one module per dialect owning both `parse` and `render`, and a round-trip test for each. Move `to_cargo_string` out of `core`. `ccu`'s `Declaration.requirement` is already the right idea. `ncu` lacks it, so `main.rs` rereads and reparses every `package.json` to recover the raw text, substituting an empty string on failure; the lock lookup then says the lock file is stale, which is untrue.

**Delete most of the conda grammar.** `parse_conda_dependency` models MatchSpec in detail, but `main.rs` removes every conda-channel dependency before resolving or writing. The modelled spec is only printed, and printed wrongly: `numpy=1.24` is shown as `==1.24.*`. Keep the name and the raw text.

---

## F3. Which registry owns this declaration?

| Site | Answer |
|---|---|
| `ccu` `DeclaredSource` | typed, inherited through the workspace, never falls back to crates.io |
| `ccu` `Dependency.registry` | the same fact again as `Option<String>`, with `<unsupported registry>` as a sentinel |
| `pcu/main.rs` `is_conda_channel_dependency` | file name plus the string `dependencies.pip` |
| `pcu` requirements, pyproject and conda parsers | three copies of "no name, or a direct reference, means not PyPI" |
| `pcu` Poetry | anything with a `version` key is PyPI |
| `ncu` | always npmjs.org |

`ccu` is right. The others guess the default registry, the exact mistake `DeclaredSource` was made to prevent:

- **uv sources.** The comment on `parse_uv_dependencies` says `[tool.uv.sources]` is not read because such packages do not come from PyPI and there is nothing to compare. Ignoring the table has the opposite effect: the dependency is still read from `project.dependencies` and compared with whatever PyPI has under that name. Workspace members and private packages are affected.
- **Poetry sources.** `{ version = "^1", source = "private" }` is compared with PyPI.
- **pip indexes.** `--index-url` and `--extra-index-url` are skipped as configuration that names no dependency. They decide where every dependency in the file comes from.
- **npm scopes.** `.npmrc` is already read by `ncu/src/detector.rs` for lock settings, but `@corp:registry=` and `registry=` are ignored. A private `@corp/ui` is looked up on npmjs.org.

**Owner:** a `core` type that every declaration must carry and that has no default:

```rust
enum PackageSource { Default, Named(RegistryName), Unsupported(SourceIssue) }
```

Each tool's project loader resolves the configuration and hands it to the parser, so a parser cannot produce a declaration without saying where it resolves. Conda channels become `Unsupported(CondaChannel)`, and `is_conda_channel_dependency` disappears. Where an index is only supplementary (`--extra-index-url`), the honest answer is "cannot tell".

---

## F4. Was this declaration checked, and if not, why?

`ncu` is total: `parse_all` returns checked and unchecked entries, with a class and reason. The other two drop entries on the floor.

| Tool | Reported as not checked | Silently dropped |
|---|---|---|
| `ncu` | everything it does not check | nothing |
| `ccu` | alternative registries it cannot read | path and git dependencies, entries with no version, non-string versions, `workspace = true` entries that do not resolve |
| `pcu` | conda-channel packages | direct references, `-e` lines, Poetry git, path, URL and multi-constraint entries, unparsable requirement strings, missing `-r` files, includes past the depth limit |

A typo in a requirement string makes the dependency vanish from `pcu`'s report. That breaks the promise that anything the tool could not establish is reported as unknown.

The representation is triplicated as well: `ncu::Unchecked`, `ccu/main.rs` `NotChecked`, and `&Dependency` plus a formatted sentence in `pcu/main.rs`. The constant `UNCHECKED_KIND` is copied into all three binaries, kept equal by a comment. The JSON shapes differ, and only `ncu` gives a machine-readable class. Even there an `InvalidDeclaration` is emitted under kind `registry_unsupported`, which is untrue.

**Owner:** `core::UncheckedDeclaration`, with a label, the raw text and one typed reason enum covering all three tools, serialized once. Parsers return:

```rust
enum Entry { Declared(Declaration), Unchecked(UncheckedDeclaration) }
```

Poetry's multi-constraint form then stops being unrepresentable. Each element is its own declaration with its own span and marker.

### What happens when a manifest cannot be read?

| Site | Policy |
|---|---|
| `pcu` detector | stderr warning, file skipped |
| `pcu` parsers | abort the run |
| `ccu` | abort the run, including for a broken file found by auto-discovery |
| `ccu` `declares_workspace`, `workspace_claims` | treat as "no workspace" |
| `ncu` membership | ownership unknown |
| `ncu` manifest parse | abort the run |
| `ncu` `resolution_altered`, `lock_context` | treat as "declares nothing" |

The `pcu` detector documents its policy as "a warning, not an abort", and the parser a moment later does the opposite. An unreadable `pyproject.toml` on its own yields `--json` output with empty `checks` and empty `errors`, so a machine caller sees a clean project.

This should be a per-manifest outcome, so one unreadable file is an entry in the report and not the end of it.

---

## F5. The project root is whatever spelling the user typed

All three CLIs default the path to `"."`, and that relative `PathBuf` is then used as an identity. The tests always pass absolute temporary directories, so the default invocation is the untested one.

The mechanism: globbing `./packages/**/package.json` yields `packages/a/package.json`. The `glob` crate drops the leading `./`. `strip_prefix(".")` on that path fails, and every filter written as "if it is not under the root, return false" lets it through.

Consequences when run with no path argument:

- **`ncu` `is_excluded` never excludes.** With `"workspaces": ["packages/**"]` it accepts every `package.json` under `packages/*/node_modules`, queries the registry for their dependencies, and `-u` rewrites installed packages. This is the failure that `expand_workspace_pattern`'s doc comment says the filter prevents.
- **`ncu` `is_negated` never negates.** pnpm `!packages/skip` is ignored.
- **`ccu` `is_excluded` never excludes a glob-matched member.** `members = ["crates/*"], exclude = ["crates/old"]` checks and edits `crates/old`.
- **`ccu` misses parent Cargo config.** `config_files` walks `context_dir.ancestors()`. For `"."` that is the current directory and nothing above it. A registry configured in a parent `.cargo/config.toml` is reported as not configured. A `[patch]` there goes unnoticed, so an unproven version can be certified.

**Owner:** a `ProjectRoot` type in `core`, made absolute in its constructor, keeping the user's spelling only for display. Members are then `{ root, relative }`, so "is this path under the root" cannot fail, and filters cannot fail open. `ncu`'s `workspace()` already computes an absolute `project` and then uses the relative path for member expansion anyway.

Do this before the larger work. It is small and stops wrong writes.

---

## F6. Is this directory a workspace member?

The ecosystems have different rules and should. The problem is that single tools answer the question more than once, and that `ccu`'s rule is not Cargo's.

### `ccu` invents membership

| Case | Cargo | `ccu` |
|---|---|---|
| `[workspace]` with no `members` | root package plus its path dependencies, transitively | every `Cargo.toml` in the tree |
| Path dependency under the root, not listed | a member | not a member |
| Listed explicitly and also under `exclude` | a member | excluded |
| `exclude` with glob characters | literal path prefix | glob |
| Overlapping `members` patterns | each package once | duplicates |

- **Too many.** With a bare `[workspace]`, test fixtures, `fuzz/` crates and nested workspaces are all checked and `-u` edits them. A nested workspace's `serde.workspace = true` is resolved against the *outer* workspace's `[workspace.dependencies]`, which is a false statement about that crate. One deliberately broken fixture aborts the run. The gitignore filtering in `auto_discover_members` limits the damage from a rule that should not exist.
- **Too few.** Members that exist only as path dependencies are missed from the root. Run inside one, `workspace_root` returns the crate itself: no lock file is found, inherited dependencies vanish, and the rest are reported as `declared`.

`test_detect_workspace_exclude`, `test_exclude_covers_subtree` and `test_auto_discover_members` assert behaviour that differs from Cargo's.

**Recommendation:** replace discovery with Cargo's algorithm. Expand `members`, then follow path dependencies from each member and the root, applying `exclude` as Cargo does. It is short, needs no directory walk, and lets `ccu` drop its `ignore` dependency. `cargo metadata` would also answer, at the price of needing a working Cargo and a resolvable project.

### `ncu` answers twice

`manifests()` expands patterns from the root. `claims()` matches a path from the member's side. They share patterns but not evaluation:

- The relative-root failure in F5 affects only the first, so the two disagree in every default run that has an exclusion.
- An invalid pattern is a diagnostic in one and silently "not claimed" in the other, so a member run from its own directory is treated as its own root.

Both also miss rules npm applies:

- `!pattern` in `package.json` workspaces is honoured by npm. `ncu` only treats it as negation for pnpm, and otherwise searches for a directory whose name starts with `!`. Excluded packages are still checked.
- `packages/{a,b}` is valid for npm. The `glob` crate has no braces, so it matches nothing, silently.

**Owner:** one `Membership::contains(relative_path)`, with root expansion defined as walking candidate directories and asking it. Patterns compile once, when the membership is read, so an invalid one is a single typed failure. Use a matcher with brace support, such as `globset`.

---

## F7. Which lock file governs, and can the declared floor be trusted?

| Tool | Where decided | Rule |
|---|---|---|
| `ncu` | detector | per manifest, searching upward |
| `ccu` | `workspace_root()`, then `main.rs` joins `Cargo.lock` itself | one per run, searching upward |
| `pcu` | `LockfileParser::locate` | one per run, searching *downward* |

**`pcu` looks the wrong way.** A uv workspace member's lock file is in a parent directory. `pcu` searches the directory and its children, finds nothing, and `Installed::from(None)` mints `Declared`: "nothing was ever locked". The same conversion turns "there is a lock file, but this package is not in it" into `Declared`. That is the conflation `Installed` was introduced to end, preserved by a `From<Option<Version>>` impl only `pcu` uses. Delete the impl, so the state has to be chosen.

One lock map also answers for every manifest in the directory. A conda `pip:` entry takes its installed version from `uv.lock`, which does not describe that environment.

**"Can resolution have been redirected?"** is decided repeatedly inside each tool:

- `ccu/main.rs` `installed_versions` reads the root manifest for `[patch]` twice, in two branches. An unreadable manifest means "not patched" in one and "patched" in the other.
- `ncu` reads root `resolutions` in both `resolution_altered` and `lock_context`. An unreadable `package.json` means "no overrides" in both, while an unreadable `pnpm-workspace.yaml` or `.yarnrc.yml` means "might have overrides". A pnpm root with no lock file and a broken `package.json` therefore certifies declared floors.
- `ncu` decides "is this a pnpm root" with the same expression in `membership_at` and `select_lockfile`, and "several managers' lock files" in both as well.

**`ccu`'s answer depends on where it is run.** A shared `[workspace.dependencies]` line counts as locked only if every consumer agrees. Run from one member, only that member is consulted, yet `-u` still edits the shared line for everyone. Consumers should be collected from the whole workspace even when the report covers one member.

**Typed shape:** `ncu`'s `ManifestContext.resolution_altered` is only meaningful when `lockfile` is `None`, and `main.rs` has to know to combine them. Fold it in:

```rust
enum Baseline {
    Locked(LockRef),
    /// Nothing locked, and nothing can have redirected resolution.
    DeclaredFloor,
    Unknown(UnknownReason),
}
```

All three tools should produce one `Baseline` per manifest from their project loader. `PnpmConfig { value: Option, error: Option }` has the same flaw: it should be absent, parsed or unreadable.

`UnknownReason` should be an enum. `ncu`'s lock lookup already distinguishes a missing importer, a missing edge, a non-registry source and an unreadable version, then flattens them to a sentence at `Installed::Unknown(String)`. A JSON consumer cannot tell "run an install" from "not supported" without parsing prose.

---

## F8. What kind of Python dependency file is this?

Decided by file name in eight places: the detector, `can_parse` on three parsers, the dispatch chain in `main.rs`, `is_conda_channel_dependency`, `updater::replace_version_in_line`, `updater::detect_package_manager`, and `LockfileParser::MANIFESTS` with `has_manifest`. The last carries a comment saying it must recognise at least everything the detector does.

They disagree:

- A file reached by `-r base.txt` is written as a requirements file but has no package manager, so updating only that file prints no sync advice.
- A directory with a `Pipfile` counts as a project for the lock-file gate, and `Pipfile.lock` has a parser, but the detector does not know `Pipfile`. A Pipenv project gets "No dependency files found".
- `DetectedFile.package_manager` is computed and never read outside tests. The updater works it out again after the write. `get_sync_command` duplicates the table in `UpdateResult::print_summary` and is called only by its own test.

**Owner:** an enum set once at detection, or by the including file, and carried with the manifest:

```rust
enum ManifestKind { PyProject(PackageManager), Requirements(IncludeRole), CondaEnvironment }
```

`IncludeRole` matters. `include_target` treats `-c constraints.txt` exactly like `-r`, so constraints are reported as dependencies and `-u` edits them. A constraint installs nothing. The two flags should not collapse into one path string.

---

## Structure

### Boundaries that do not follow the seams

The present split is detect, parse, look up, update, with each stage in its own file and `main.rs` gluing them. The real seams are different:

1. **Project**: root, members, governing configuration, lock baseline per manifest.
2. **Manifest format**: how one format spells declarations. Reading and editing are the same knowledge and belong together.
3. **Dialect**: what a requirement means, and how to write one.

Suggested layout, the same in each tool:

```
core/src/
  declaration.rs   Declaration, Site, PackageSource, UncheckedDeclaration
  edit.rs          the one span-splicing updater
  project.rs       ProjectRoot, Baseline, UnknownReason
<tool>/src/
  project/         membership, governance, tool configuration
  manifest/        one file per format
  dialect.rs       requirement parse and render
  lock/
  run.rs           the project-mode pipeline
  main.rs          arguments and exit code
```

### Specific misplacements

- **`ncu/src/detector.rs` does several jobs**: membership, ownership, lock selection, pnpm, npm and yarn configuration readers, override detection, and `importer_key`, which is lock-file addressing. The header comment separates the first three questions well; the file should too. It also rereads the same files constantly: `governor` walks to the filesystem root for every member, parsing each ancestor's manifest again. A per-run cache of "what does this directory declare" removes that and guarantees one answer per directory.
- **Domain logic sits in `ccu/src/main.rs`**: lock aggregation by shared declaration, patch detection, declaration identity, registry grouping. It is in the binary, so it is out of reach of library tests.
- **`[workspace.dependencies]` is parsed twice** in `cargo_toml.rs`, once by `load_workspace_deps` and once by `parse_declarations`, each extracting name, rename, version and source. The second should produce the declarations and inheritance should refer to them.
- **The dependency kinds are listed repeatedly** across `ccu`'s parser and updater. With spans the updater needs no list.

### Dead or test-only surface to delete

| Item | Why |
|---|---|
| `DependencyParser` trait, in both `ccu` and `pcu` | never used polymorphically; `ccu` production code bypasses its `parse` |
| `ccu` `has_lockfile`, `lockfile_path` | only tests call them; `main.rs` builds the path itself |
| `ncu` `ProjectDetector::detect` | only tests call it, and it swallows membership errors that production reports, so those tests cover a path nobody runs |
| `ncu` `PackageJsonParser::parse` | only tests |
| `Dependency.original_line` | never read in production |
| `examples/test_conda_parser.rs` | belongs to no package, imports a crate name that is not the library's, and formats an `Option` with `{}` |
| `pcu/tests/fixtures/*.toml` | nothing refers to them |

### Tests

- `pcu/tests/integration.rs` queries live PyPI and mostly asserts only that the process exits successfully. None of the `pcu` bugs above would fail it.
- Parser and updater tests are separate, and updater tests build `DependencyCheck` values by hand. That is how the Poetry pin, the spaced specifier and the duplicate include went unnoticed. The test that matters is parse, edit, compare bytes, per format, with no hand-built values. Co-locating read and edit makes it the natural one to write.
- Run discovery tests with a relative root too. Better, make a relative root unrepresentable.

---

## Suggested order

1. **`ProjectRoot`** (F5). Small, and stops `ncu` writing into `node_modules`.
2. **`Site` and the single updater** (F1), `pcu` first. Fixes the corruption and wrong-line edits together.
3. **Dialect modules with raw requirements** (F2).
4. **Total parsing with `PackageSource` and `UncheckedDeclaration`** (F3, F4).
5. **Cargo's real membership rule, and one membership predicate in `ncu`** (F6).
6. **Per-manifest `Baseline` in all three tools** (F7, F8).

If step 2 is not imminent, deduplicate `pcu` dependencies by file, line and name before `apply_updates` now. That stops F1.1.

## Looked at and left alone

- **Different lock rules per package manager** in `ncu`, and different membership sources for pnpm and npm. Those are real ecosystem differences.
- **`semver::VersionReq` in `ccu`'s lock lookup** beside `VersionSpec`. It is the authoritative evaluator for Cargo text, and should become the dialect module's parser instead of being removed.
- **`pep508::normalize_name`.** One owner, used by manifests, lock files and the updater. This is the pattern to copy.
- **Duplicated `escape_glob_prefix`.** Identical helpers, no decision in them.
- **pnpm catalogs.** Reported as unchecked, which is honest. Once several consumers can share a `Site`, catalogs become the same case as `[workspace.dependencies]` and could be checked cheaply.
