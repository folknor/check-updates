# Write-back: what is in the wrong shape or the wrong place

Scope: `ccu/src/updater.rs`, `ncu/src/updater.rs`, `pcu/src/updater.rs`, `core/src/fs.rs`, and what they border.

Everything below was traced by reading. Nothing was built or run. Claims about `toml_edit` come from the source of the locked version (0.25.19).

## The short version

Write-back should be rewritten, not tidied. Two facts are missing from the types, and nearly everything else follows from that.

1. **Where a requirement is written is never recorded.** Parsers hand over clues: a name, a section string, maybe a line number. Each updater then searches the file again with its own second parser. Those second parsers disagree with the first ones.
2. **What will be written is never recorded.** The check carries a `VersionSpec`, and each updater re-renders it into text. `VersionSpec` does not keep what the user wrote, so re-rendering loses spacing, operators, precision and sometimes a bound. The table, the skip counts, the blocker and the updater each work out "will this be written" separately.

The replacement: parsers record the byte span of the version text. One function in `core` decides what to write. One writer in `core` splices and reports a typed outcome per declaration. The three `FileUpdater`s go away.

This is not only a tidiness argument. `-u` currently writes wrong requirements in ordinary projects (B1 to B3).

## Bugs found on the way

Ordered by damage. The "shape" column names the finding below that removes the cause.

| # | Tool | What happens | Shape |
|---|---|---|---|
| B1 | all | `-u` turns `numpy<2` into `numpy<1.26.4`, which excludes the version it reports installing | 1.2 |
| B2 | pcu | `-u` writes `django>=4.2.20.20` when one requirements file includes another | 1.1, 2.3 |
| B3 | pcu | `-u` bumps a hash-pinned requirement and leaves the old hashes | 2.2 |
| B4 | ccu | an upper bound is deleted when the new version has build metadata | 1.2 |
| B5 | pcu | an identical string in an unrelated table is rewritten instead of the dependency | 1.1 |
| B6 | ccu | a missing key counts as written, and can add an empty table | 1.1 |
| B7 | ccu | a CRLF `Cargo.toml` is converted to LF throughout | 3.1 |
| B8 | pcu | `requests >= 2.28` and Poetry `"1.24.0"` are never written, but are listed as updated | 1.2, 2.1 |
| B9 | ncu | `"react": "18"` can become the exact pin `"18.3.1"` | 1.2 |
| B10 | all | rows are listed under "Dependencies updated:" though nothing was written | 2.1, 1.4 |
| B11 | ccu, ncu | a requirement edited while the registry is being queried is overwritten unchecked | 1.1 |
| B12 | all | a failure on a later file hides the files already written | 1.4 |

**B1. One-sided bounds are moved as if they were floors.** `VersionSpec::with_version` puts the target version into every variant:

- `LessThan(2)` becomes `<1.26.4`: excludes the target.
- `GreaterThan(1.0)` becomes `>1.26.4`: when the target is the newest release, nothing satisfies it.
- `NotEqual(8.0.0)` becomes `!=8.1.8`: drops the user's exclusion and excludes the target.
- `Maximum(2.0)` becomes `<=1.9.3`: lowers the ceiling.

The route is ordinary. With a locked version, `calculate_in_range` finds a newer satisfying release, `calculate_target` calls `with_version`, and a patch move is written by plain `-u`. `is_rewritable` excludes only `Complex` and `Any`. Without a lock, `floor_version` returns `None` for `<`, `<=` and `!=`, so those are spared; `>` is not. ncu and ccu take the same path.

**B2. The same declaration is written twice.**

- `requirements.txt` contains `-r requirements-base.txt`. `detect` also finds `requirements-base.txt` by name. `pcu/src/main.rs` parses both and never dedupes.
- So `django>=4.2` yields two checks for one line.
- The first write gives `django>=4.2.20`. The second looks for `>=4.2`, and `replace_spec_after_name` tests `starts_with`, so it matches the new text. The result is `django>=4.2.20.20`.
- No lock file is needed, and plain `-u` is enough because 4.2 is the last 4.x minor.
- When the old spec is not a prefix of the new one, the user gets a false "was not updated" warning instead.

Two requirements for one package in a single-line array reach the same corruption: `["foo>=1.5; python_version < '3.9'", "foo>=1; python_version >= '3.9'"]`. The name search always anchors on the first `foo`.

**B3. Hashes.** The parser joins `requests==2.28.0 \` with its `--hash=` lines and then discards the hashes. The updater rewrites the first physical line. pip will reject the new version against the old hash. This is the standard output shape of `pip-compile --generate-hashes`.

**B4. Build metadata.** The ccu updater renders the whole requirement and cuts it at the first `+`. `libgit2-sys = ">=0.16, <0.18"` with target `0.17.0+1.8.1` renders as `>=0.17.0+1.8.1, <0.18` and is written as `>=0.17.0`.

**B5. Wrong declaration.** `SourceIndex::locate_array_item` scans the whole file for a quoted literal. Put `[tool.uv] constraint-dependencies = ["requests>=2.28"]` above `[project] dependencies = ["requests>=2.28"]`. The constraint's line is recorded for the dependency, so `-u` rewrites the constraint and leaves the dependency. Poetry keys have a similar hole: a header with a trailing comment is not recognised as a header, and `locate_key` then takes the first matching key in the file.

**B6. `Item::get_mut` inserts.** In `toml_edit`, `Item::get_mut("missing")` on an existing table inserts `Item::None` and returns `Some`. `update_dependency` therefore returns `true`, and `update_dep_value` falls through its `_ => {}` arm. The miss that `NotApplied` exists to report is reported as success. If `[workspace]` exists without `dependencies`, the chained lookup also creates `dependencies = {}`. The existing test passes because it removes the whole table, and that lookup goes through `Table::get_mut`, which does return `None`. `update_dep_value` returns nothing, so an entry with no string `version` is also counted as applied.

**B7. CRLF.** `toml_edit` drops every `\r` on output and ends lines with `\n`. The `new_content == content` guard then always sees a difference, so even a run that changes no version rewrites the file and reports it modified. pcu takes care to preserve CRLF; ncu does so by splicing.

**B8. Text that does not survive re-rendering.** pcu looks for `version_spec.to_string()` in the file. That is never the user's text when they wrote a space (`requests >= 2.28`, `>=1.0, <2.0`) or a bare Poetry pin (`"1.24.0"` displays as `==1.24.0`). A test calls the spaced form a deliberate non-match. The user sees the row under "Dependencies updated:" and then a warning that it was not.

**B9. npm partial versions.** `"18"` means `18.x` to npm. Core parses it as `Pinned(18)`. Once any newer version is the target, the updater writes a full triple, which npm reads as an exact pin. Cargo's `=1.2` has the same problem.

## 1. Axes that should be types

### 1.1 The place a requirement is written

Today the address is assembled from independent primitives on `Dependency`:

| Field | ccu | ncu | pcu |
|---|---|---|---|
| `section: Option<String>` | address, parsed back out of a formatted string | address | ignored by the updater; `main.rs` reads it to tell conda from pip |
| `line_number: Option<usize>` | display, plus identity in `main.rs` | display | the address |
| `manifest_key: Option<String>` | address, falling back to `name` | same | unused |
| `original_line: String` | unused | unused | unused, though documented as "for updating" |

Consequences:

- `section: None` has three meanings: a flat file (requirements.txt), an unknown table, and "rewrite every table". The last contradicts the promise that `-u` changes only what it checked. No production parser in ccu or ncu produces `None`; only tests reach the sweep.
- `format!("target.{name}.{kind}")` in the Cargo parser is reversed by suffix matching in `resolve_section`. The parser had the path as a list of segments on the same line and discarded it.
- `name` and `manifest_key` are sibling strings. `manifest_key.as_deref().unwrap_or(&name)` is repeated in both updaters and in ncu's `LockSource`. Forgetting it compiles and addresses the wrong entry.
- Nothing ties an address to the text it was taken from. ccu and ncu overwrite whatever is there now (B11). pcu compares, but against a re-rendering (B8).

Proposed, in `core`:

```rust
/// One manifest as it was read. Parsers borrow from it; the writer splices into it.
pub struct ManifestSource { path: PathBuf, text: Arc<str> }

/// Where one version literal is written. Only ManifestSource can mint one.
pub struct VersionSite { source: Arc<ManifestSource>, span: Range<usize> }

pub enum Location { At(VersionSite), Unlocatable(UnlocatableReason) }
```

- The fields are private, so a site cannot exist without the text it points into.
- The writer refuses a file whose bytes no longer equal `text`. That one comparison makes every span in it valid.
- Equality of sites is the identity of a declaration (2.3).
- `Unlocatable` is known at parse time. It becomes a blocker shown in the table, not a warning after the table has claimed success.

The spans are available. `toml_edit::Document` gives them, and the Cargo parser already uses them for line numbers. pcu would gain that dependency for `pyproject.toml`, which deletes `SourceIndex`. `pep508::parse` works on slices of its input. ncu already has a span-finding JSON scanner; it belongs in the parser. Requirements files and the conda `pip:` list are line-based already. A TOML string with escapes is `Unlocatable`.

### 1.2 The text that gets written

`VersionSpec` states what a constraint means. All three updaters use it as if it also held what was written. The three renderers are `to_cargo_string` in `core`, `to_npm_string` in ncu, and `Display` for pcu. Their dialects and refusal rules differ, and two return types are strings that can be swapped freely with a name or an old spec (`replace_version_in_line` takes four adjacent `&str`).

**Do not fix the renderers. Stop rendering requirements.** Replace only the version literal. The operator, spacing, quotes, alias prefix, extras, marker and upper bound then survive because nothing touches them. The question "how does npm spell an exact pin" disappears from write-back.

What remains is a rule for which literal may move:

| Constraint | What moves |
|---|---|
| pin, `>=`, `^`, `~`, `~=`, wildcard | its one version, at the precision the user declared where precision carries meaning |
| `>=a,<b` | `a`; also `b`, only when a forced target is past it |
| `<b`, `<=b` | nothing while the target is inside; `b` only when a forced target is past it |
| `>a` | nothing; a move would have to change the operator |
| `!=a`, unmodelled, unconstrained | nothing |

Make the result a type whose constructor checks its own law: the rewritten constraint must admit the target version. A `Rewrite::new(spec, target) -> Result<Rewrite, UpdateBlocker>` that enforces this makes every case in B1 impossible to construct. Today `target_spec` and `force_spec` are bare `Option<VersionSpec>` values with no such guarantee.

Cargo still needs build metadata stripped. Apply that to the version literal, not to the requirement (B4).

### 1.3 How far `-u` may go

`include_minor: bool, force: bool` travels through `will_update(bool, bool)` and three `apply_updates(.., bool, bool)`. Swapping them compiles and turns `-um` into `-uf`. Four combinations encode three policies.

```rust
pub enum UpdateReach { Patch, Minor, Latest }
```

Build it once from the CLI flags.

### 1.4 What happened

Write outcomes reach callers almost only as prose.

- ccu's `NotApplied` has no reason. pcu's has `reason: String`, and its own doc comment says there are three distinct reasons. Its tests match on fragments of the sentence.
- ncu has no such record. `replace_spec` returns `None` for "not found", "malformed alias" and "already current", and the caller maps all of them to "keep the old text".
- `--json -u` writes files and says nothing about it on stdout. ccu and pcu print English on stderr. ncu discards the result with `let _ =`. A machine caller cannot learn which files changed.
- `AtomicWriteError` is typed, then flattened into `anyhow` at each call site.
- Misses exit 0.
- `apply_updates` uses `?` per file. If the second file fails, the modified-files list is dropped and the user sees only an error (B12). ncu also iterates a `HashMap`, so which files were written first varies.

```rust
pub enum WriteOutcome {
    Written { from: String, to: String },
    AlreadyCurrent,
    Refused(Refusal),
}
pub enum Refusal { ManifestChanged, ConflictingEdits, Io(AtomicWriteError) }
```

Return one per planned declaration, for every file, even after a failure. Serialize the list as a `writes` array in the JSON report, and derive the exit status from it.

## 2. Decisions made in more than one place

### 2.1 "Will this run write this declaration, and at which version?"

This is the central one. Sites:

1. `DependencyCheck::will_update` in `core`. Its comment says it "mirrors the filtering in each crate's `FileUpdater`".
2. to 4. The same `if force { .. } else { match severity .. }` in each updater.
5. ncu's `to_npm_string`, which refuses specs that `will_update` accepted.
6. `retarget_forced`, three copies in the three `main.rs` files, which recompute target and severity so the table matches what force will write.
7. `update_blocker`, defined through `will_update(true, true)`.
8. The row filter and the `skipped` and `blocked` counts in each `main.rs`.

They already disagree:

- ncu accepts `~=1.2.3` as a registry range. `will_update` says yes, the table lists it, the updater drops it silently, and `UpdateBlocker::NoWritableTarget`, which exists for this, is not raised.
- `==1.24.*` moving from 1.24.0 to 1.24.4 yields the identical spec. `will_update` is true, and the row is listed as updated with nothing written. A resolver test asserts that `true`.
- pcu cannot write the B8 cases, yet `updatable: true` is reported in JSON.
- pcu and ncu print "Dependencies updated:" before writing. ccu writes first, but still prints the plan rather than the outcome.

**Owner:** one function in `core`, next to the resolver.

```rust
pub enum Decision {
    Write(PlannedWrite),         // site, new literal, target version, severity
    AlreadyAdmitted,             // the requirement already allows the target
    Withheld(UpdateSeverity),    // a wider reach would write it
    Blocked(UpdateBlocker),
    UpToDate,
    NotChecked,
}
fn decide(check: &DependencyCheck, reach: UpdateReach) -> Decision
```

The table renders `PlannedWrite`, the counts match on the variants, and the writer accepts only `PlannedWrite`. `retarget_forced`, `will_update`, `is_actionable`, `target_spec` and `force_spec` all go.

### 2.2 "Can this declaration be rewritten at all?"

Answered by:

- `VersionSpec::is_rewritable`, called in the resolver, `will_update` and all three updaters. On its own that is a re-check of one answer, and harmless.
- `to_npm_string` returning `None`.
- `line_number.is_none()` in pcu.
- `Installed::Unknown`, through the resolver returning no spec.
- The `_ => {}` arm in ccu's `update_dep_value`.

Nobody asks whether hashes pin the line (B3).

**Owner:** `UpdateBlocker`, filled from parse-time facts. Add `Unlocatable` and `HashPinned`. The parser must carry the hash fact instead of stripping it.

### 2.3 "Are these two the same declaration?"

- ccu `main.rs`: name, file and line, or section and spec when the line is missing.
- ncu `main.rs`: file, section, name and manifest key.
- pcu `pyproject.rs`: name, section and spec, within one file.
- pcu across files: no answer. That is B2.
- The updaters: no answer. ccu and ncu survive duplicates only because their writes are idempotent.

**Owner:** equality of `VersionSite`, over the canonical path and the span. Identical edits collapse; differing edits to one site are `ConflictingEdits`. Canonical matters: a file included as `-r ../proj/base.txt` has a second spelling today, forms a second group, and gets a second pass.

### 2.4 "Where does this requirement's name end and its specifier begin?"

`5c64d3e` replaced three splitters with `pep508::parse`. A fourth is still in `pcu/src/updater.rs`: `name_anchor_end` and `replace_spec_after_name`. It already disagrees with the grammar:

- The grammar allows `requests [security]>=2`; the updater needs the bracket to touch the name.
- The grammar allows `pkg (>=1.0)`; the updater does not.
- The grammar's names are ASCII; the updater's are Unicode alphanumeric.

**Owner:** `pep508::parse`, returning the specifier's span.

The same pattern appears twice more:

- Where a comment starts: `requirements::strip_comment`, `conda::strip_yaml_comment` and `updater::split_comment`. The updater applies its pip-style rule to TOML too, where `#` needs no preceding space and may sit inside a string.
- Where an `npm:` alias ends: `classify_specifier`, `explain_unchecked` and `replace_spec`. The first trims the value and the last does not. With a leading space, `replace_spec` misses the prefix and overwrites the alias.

### 2.5 "What kind of Python manifest is this, and who installs it?"

By file name, in: the detector, three `can_parse` methods, `replace_version_in_line`, `detect_package_manager`, `is_conda_channel_dependency`, and the lock-file search's manifest list.

- The updater accepts any `environment.*.yml`. The detector and parser accept exactly two names.
- `detect_package_manager` needs the prefix `requirements`. An included `base.txt` is rewritten and the user gets no sync advice.
- `DetectedFile.package_manager` already holds the answer, and production code never reads it.
- The manager-to-command table exists twice. `get_sync_command` is called only by its test.
- The advice always says `pip install -r requirements.txt`, whichever file changed.

**Owner:** the detector. Give `ManifestSource` a manifest kind and manager when it is opened, with includes inheriting from the including file. ncu's `LockfileType::install_command` is the shape to copy.

### 2.6 "Which Cargo tables hold dependencies?"

The three kinds are listed in `parse_declarations` twice, in `TARGET_KINDS`, in the updater's sweep and in `resolve_section`. They agree today. With sites, only the parser needs the list. ncu already shares one `SECTIONS`.

## 3. Structure

### 3.1 The seam is wrong

The code is split per tool, then by parse and update. The real seam is between **syntax**, which differs by file format, and **policy and file handling**, which do not. Each updater currently mixes five jobs: selecting, grouping by file, finding, rendering, and reporting. Only finding depends on the format, and the parser has already done it.

Target layout:

```text
core/src/decide.rs       Decision, UpdateReach, UpdateBlocker, Rewrite
core/src/manifest.rs     ManifestSource, VersionSite
core/src/writeback.rs    plan -> outcomes; absorbs fs.rs
<tool>/src/parsers/*     syntax; each declaration leaves with a Location
<tool>/src/main.rs       renders decisions and outcomes
```

Deleted: the three `updater.rs` files, `SourceIndex`, `to_cargo_string`, `to_npm_string`, the three `retarget_forced` copies, `original_line`, and the all-sections sweeps. `FileUpdater` is a stateless unit struct in all three tools, so nothing is lost with it.

Splicing also fixes B7, because untouched bytes are never re-encoded.

### 3.2 Things in the wrong place

- `to_cargo_string` is Cargo syntax in `core`, while npm's renderer is in ncu and Python's is `Display`. `Display` is also the JSON format, so a display change would change what pcu writes.
- `UpdateResult` in pcu chooses package managers and prints advice. That is reporting. ncu has already moved the command choice to `main.rs`.
- `core::Dependency` mixes what was declared, where it is written, and display text. Split it into the requirement, its `Location`, and a label for people. Per-tool facts such as "conda channel or pip" and the npm table become enums in that tool.
- `replace_in_conda`'s single-`=` branch is unreachable. `main.rs` removes conda-channel entries before any check exists. Only its own test calls it.

### 3.3 Tests follow the split, so they miss the bugs

Updater tests build `DependencyCheck` by hand, in shapes the parsers never produce:

- ccu's helper parses `"1.0.0"` with `VersionSpec::parse`, giving `Pinned`. The real parser gives `Caret`. The tests write `=1.0.200` and pass, because they assert `contains("1.0.200")`.
- ccu's helper uses `section: None`, so several tests exercise the sweep no real run reaches.
- pcu's tests call `replace_in_*` directly with matching strings.

No test goes from manifest text through parser, resolver and writer to manifest text. Replace these with one table-driven test per format: manifest in, registry versions, reach, manifest out. Then check three laws on every case:

1. Reparsing the output gives a constraint that admits the target.
2. Bytes outside the planned spans are identical.
3. Running again writes nothing.

Those laws catch B1 to B7.

### 3.4 `core/src/fs.rs`

One shared writer is right. As it stands:

- It calls itself crash-safe but never syncs the temporary file before the rename. After a power loss the new name can point at missing data.
- A symlinked manifest is replaced by a regular file. Resolve the link first and write beside the real file.
- The temporary file exists with default permissions before the original's are copied, and a failure to copy them is ignored.
- For several files, stage every temporary file before renaming any. Most failures, such as a full disk or a read-only directory, then happen before anything changes.

## Order of work

1. Stop the damage inside the current shape: make `<`, `<=`, `>` and `!=` non-rewritable (B1), dedupe pcu declarations across files (B2), and refuse hashed lines (B3).
2. Add the round-trip test table from 3.3. It will fail in useful ways.
3. Add `UpdateReach` and `decide`, and move the three `main.rs` files onto it.
4. Add `ManifestSource` and `VersionSite`. Convert pcu first; it has the weakest locator.
5. Add the core writer and typed outcomes, then delete the updaters.

## Other observations

- **Running ccu on one member can rewrite the workspace root.** `ccu member/ -u` writes the shared `[workspace.dependencies]` line. `installed_versions` says a shared line is `Locked` only if every consumer proves the same version, but only that member's declarations were parsed. The other consumers were never asked.
- **pcu follows `-r` and `-c` out of the project**, and `-u` then writes there. That may be intended, but nothing says so.
- **Duplicate JSON keys:** `serde_json` keeps the last, ncu's scanner finds the first. The check describes one entry and the write hits the other.
- **ccu changes quote style.** A single-quoted version is rewritten with double quotes.
- **pcu's sync advice is printed from a `HashSet`**, so its order varies between runs.
- **Raising a range past its ceiling drops the epoch.** `with_version` builds the new maximum with `Version::new`, so `>=1!2.0,<3.0.0` is possible and admits nothing.
- **`examples/test_conda_parser.rs` cannot compile.** It imports `python_check_updates`, but the library is named `pcu`, and it formats an `Option` with `{}`. The root manifest is a virtual workspace, so nothing builds it.
