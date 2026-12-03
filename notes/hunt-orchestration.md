# Hunt: orchestration

Everything here was traced by reading the code. Nothing was built or run. "Live" means the sites already give different answers for a reachable input. "Latent" means they agree today, or differ only on input I could not show is reachable.

## The short version

Do the big rewrite here. The three `main.rs` files are the only place where a run exists as a whole, and they hold it as about a dozen loose local variables (`checks`, `fetch_failures`, `not_checked`, `warnings`, `display_checks`, `deduplicated`, `skipped`, `blocked`, `update_result`). Every question about the run as a whole is answered by a closure over those locals, once per tool, and again for JSON. Such questions include what is a row, what was written, what could not be established, and whether it is fair to say "up to date".

Two types are missing:

1. **A report.** One value that says, for every declaration the run saw, what was established about it, plus run-level diagnostics. The table, the JSON and the exit status should all be functions of it.
2. **A write plan and its outcome.** One value that says which declarations a given mode will write and with what text, and afterwards what happened to each one.

Without the second, `-u` prints a *prediction* under the header "Dependencies updated:". There are several ordinary inputs where that prediction is false (finding 1).

## Urgent bugs found on the way

- **`pcu -u` can write a corrupt version.**
  - `requirements-dev.txt` containing `-r requirements.txt` is the usual layout. The detector lists both files, and `RequirementsParser::parse` starts a fresh `visited` set per file. Every line of `requirements.txt` therefore enters `all_dependencies` twice, with the same path and line, and nothing in `main.rs` removes the repeat.
  - `update_file` then applies the same edit twice. If the new spec does not start with the old text, the second application fails to match. The user is warned that a dependency "was not updated" when it was.
  - If it does start with the old text, the second application matches again. `foo>=1.4` becomes `foo>=1.4.2`, then `foo>=1.4.2.2`.
  - This is a symptom of finding 3.
- **`pcu -g` hides uv Python updates when no packages are installed.** The human path returns early with "No globally installed packages found.". The JSON path on the same branch includes `python_versions`.
- **`pcu /some/project` describes the wrong interpreter.** `venv_interpreter` looks for `.venv` relative to the current directory, not the project path, but the header is printed above that project's table.

---

## Part 1 and 2: decisions and the types that should own them

### 1. What did `-u` write? (live, all three tools)

**Sites that answer it:**

| Site | Answer |
|---|---|
| `DependencyCheck::will_update` in core | Severity policy plus `is_rewritable` |
| `apply_updates` in each of the three updaters | The same policy, written out again |
| `to_npm_string` in ncu's updater | A further refusal that `will_update` does not know about |
| The line and section lookups in each updater | Whether the text could be located |
| `retarget_forced`, three copies | Which version `-uf` lands on |
| `update_blocker` and `is_actionable` | Whether *any* flag could write it |
| The table filter in each `main.rs` | Which rows appear under "Dependencies updated:" |

The doc comment on `will_update` says it "mirrors the filtering in each crate's `FileUpdater`". That is four copies kept in step by a comment.

**They already disagree:**

- **pcu, Poetry bare pins.** `numpy = "1.24.0"` parses to `Pinned`, whose display form is `==1.24.0`. The updater looks for that text, does not find it, and writes nothing. The table still lists numpy as updated and JSON says `updatable: true`.
- **pcu, spaces in a requirement.** `requests >= 2.0` becomes `>=2.0` in the model and is not found in the line. Same result.
- **pcu, `line_number: None`.** The parser already knows the declaration cannot be located, so the updater is certain to refuse. `update_blocker` looks only at the spec, so the row is offered as updatable.
- **ccu, build metadata.** With no Cargo.lock and `serde_yaml = "0.9.34"`, latest is `0.9.34+deprecated`, which core orders above `0.9.34`. The updater strips the `+...` and writes identical bytes. The row is reported as updated on every run.
- **ncu, `~=1.2.3`.** This passes the parser's range filter and becomes `Compatible`. `will_update` says yes and `to_npm_string` says no.
- **JSON under `-uf`.** The human table is retargeted to the version that was written. The JSON is not, so it reports the constraint-capped `target` and `severity` for a file that now holds `latest`.

**The outcome is also lost afterwards:**

- The JSON report contains nothing about what was written: no files, no per-declaration result.
- ccu and pcu report misses as prose on stderr. ncu's `UpdateResult` has no miss field at all, a failed `replace_spec` is swallowed by `unwrap_or(content)`, and the JSON path discards the result with `let _ =`.
- All three updaters write file by file and return on the first error. If the third file fails, the first two are already changed and no report names them. In JSON mode stdout is empty.
- ccu writes before printing the table, with a comment explaining why printing first is wrong. pcu and ncu print first.

**Owner:** a write plan in core.

```rust
enum WriteMode { Patch, PatchAndMinor, Latest }        // replaces (include_minor: bool, force: bool)

enum Disposition {                                       // one per declaration
    Write(Edit),                                         // target version, severity, new spec text
    NothingToDo,
    OutsideMode { needs: WriteMode },                    // "run -uf"
    Blocked(UpdateBlocker),                              // no flag will help
}

enum WriteOutcome { Written, AlreadyThere, NotFound(MissReason), FileFailed(WriteError) }
```

- The ecosystem renders the spec text when the plan is built. "npm cannot spell this" and "the parser has no location" then become blockers before anything is displayed.
- The updater takes edits, not checks, and cannot re-decide policy.
- `retarget_forced` disappears, because a `Latest` plan already names `latest`.
- The table under `-u` renders outcomes. "Dependencies updated:" then lists only `Written` rows.

### 2. What was established about this declaration? (live)

There are three parallel representations of "no comparison happened", and none of them is a state of one type:

- `DependencyCheck { check_failed: true, latest: <placeholder> }`
- a `FetchError` in a separate list
- `NotChecked` (ccu), `Unchecked` (ncu), or a bare `&Dependency` (pcu, conda)

`DependencyCheck` is twelve public fields with many invalid combinations:

- `unchecked` must invent a `latest`, down to `0.0.0`, and every reader must remember to call `reported_latest` instead.
- `retarget_forced` gives every resolved row a `target`, including up-to-date ones, so `has_update()` is true for a row with no update. It is harmless only because a later filter drops it.
- `target` means "an update exists", except for an unknown installed version, where it means "latest, not compared".

**Consequences today:**

- **The row and its reason are joined by string.** A consumer who sees `check_failed: true` must search `errors` by package name.
  - In ccu that join can miss. Two aliases for one index share one lookup, and the error is attributed to whichever alias came first. A declaration under the other alias has no matching error.
  - ccu's resolve loop even builds a `FetchError` ("no answer from crates.io") for a missing package and then throws it away.
- **"Did the registry answer?" has two answers.** `FetchErrorKind::NotFound` is documented as the registry answering 404. The same event becomes a row with `check_failed`, documented as "the registry never answered", and printed "could not check". `NoStableVersions` gets the same treatment, although the remedy is simply `--pre-release`.
- **`registry_unsupported` is one constant copied into three `main.rs` files with three meanings.** pcu uses it for conda channels. ccu also uses it for a registry that requires authentication. ncu also uses it for local workspace packages and for malformed manifests, such as a `dependencies` value that is not an object.

**Owner:** core.

```rust
struct Row { declaration: Declaration, outcome: Outcome }

enum Outcome {
    Compared(Comparison),              // latest is always real here
    LookupFailed(FetchError),          // carried on the row, not beside it
    NotChecked(NotChecked),            // class + reason; ncu's UncheckedClass is the best start
}
```

`Comparison` should distinguish `Current`, `Outdated { .. }` and `Unproven { latest, reason }`. No `bool` and no placeholder remains.

### 3. Are these two the same declaration, the same package, the same row? (live)

Three identities are needed, and all of them are ad hoc keys:

| Question | ccu | pcu | ncu |
|---|---|---|---|
| Same declaration | `dependency_identity`, a `\|`-joined string of name, file and line | `(name, section, spec)` inside `pyproject.toml` only; nothing across files | `(file, section, name, key)` |
| Same package | `crate_identity`, a `registry\|name` string, and `(String, String)` for answers | `name` | `name` |
| Same table row | `registry\|name:target`, then core's key | `name:target`, then core's key | core's key only |

**Live disagreements:**

- **The pre-filter in ccu and pcu defeats the fix in core.** `render_deduped` keys on name, registry, from-cell, target and blocker, specifically so that "a declaration whose installed version is unknown must not collapse into a known one". ccu and pcu filter first on the coarser `name:target`.
  - In ccu, two members declare `foo`, one locked and one unknown, with the same latest. One row survives, and if the unknown one came second its `?` and its blocker are gone.
  - In pcu, `flask==2.0.0` in one file and `flask==2.3.0` in another collapse to one row. ncu shows both.
  - Core's comment says a caller that still dedups is "correct too, just redundant". That is not true.
- **pcu has no cross-file declaration identity**, which causes the corruption described above.
- **pcu's in-file key drops a real declaration.** `foo>=1; python_version<'3.9'` and `foo>=1; python_version>='3.9'` share name, section and spec, so the second is dropped and `-u` updates only one of the two lines.
- **JSON differs.** ccu dedups `checks` by declaration. pcu emits the repeats.
- **Two ccu messages drop the registry.** The "installed version unknown for foo" warning prints only the name, though the code around it takes care that private and public crates of one name never share a row.

**Owner:** core, as `PackageId { registry, name }` and `DeclarationId`, both created by the parser. The declaration list becomes a collection that cannot hold one id twice. Row grouping belongs only to the renderer, so the pre-filters in ccu and pcu should be deleted.

### 4. May the tool say "up to date"? (live)

**Sites:** `render_deduped` (empty slice), core's unused `TableRenderer::render`, three `GlobalTableRenderer`s, and the `No dependencies ...` branches.

- `render_deduped` prints "All dependencies are up to date!" whenever it is handed no rows. It cannot know whether anything was left unchecked. ccu pointed at a project whose only dependencies need an authenticated registry prints "Not checked (N)" followed by "All dependencies are up to date!". ncu and pcu do the same whenever the checkable remainder is current.
- In global mode, ccu's git and path groups include failed checks, with a comment saying that omitting them "would let 'All packages up to date.' cover a package we could not check". The registry group in the same file omits them, as do ncu and pcu. Offline, all three print "All packages up to date." and then list the failures. The comment in ccu's `main.rs` says failed registry crates no longer vanish from the table. They still do.
- The "Run `-u` to upgrade patch ..." hint appears whenever any row did not fail its lookup. A table containing only blocked rows still invites the user to run `-u`.

**Owner:** a summary computed from the report, for example `Summary { outdated, current, unproven, not_checked, failed }`. "All up to date" should be reachable only when the last three are zero. The hint should come from dispositions: offer exactly the modes that would write something.

### 5. What does a machine caller get? (live)

Six `json!` literals in three files all claim `schema_version: 1`:

| Aspect | ccu | pcu | ncu |
|---|---|---|---|
| `warnings` | absent | absent | project mode only |
| `errors` entry for a failed lookup | `package`, `kind`, `message`, sometimes `registry` | `package`, `kind`, `message` | the same plus a duplicate `name` |
| `errors` entry for "not checked" | `registry`, `file`, `section` | `file` | `file`, `section`, `key`, `raw`, `reason` as a class |
| Tool failures | none | `{"message"}` with no `kind` | none |
| Global `severity` | yes | **absent** | yes |
| Global latest field | `latest_version`, null on failure | `latest`, **the installed version** on failure | `latest_version`, null on failure |
| Order of `errors`, project mode | sorted, with a comment saying why | random, `HashSet` order | sorted |

pcu's global placeholder is precisely what core refuses to serialize in project mode.

**Failures that exist only as prose:**

- Any `anyhow` error (missing path, unparsable manifest, failed write) gives an empty stdout and text on stderr, even under `--json`.
- Every tool exits 0 whether everything was current, nothing could be reached, or a requested write did not land. A CI job cannot tell these apart.
- Library modules print directly with `eprintln!`: `warn_unparsed` in all three registry clients, pcu's lockfile and detector modules. These say that a version or manifest was skipped, which affects whether the answer is true, and they never reach JSON. They also print in the middle of the progress bar.
- ccu suppresses its "installed version unknown" warning under `--json`, although the flag's help says warnings go to stderr.
- `-g -u --json` ignores `-u` without saying so.

**A typed outcome that existed and was erased:** `UvPythonError::NotInstalled` is documented as benign, because showing it "would be noise". `discover_and_check` converts it to `anyhow::Error`, so `main.rs` cannot tell and reports it. On a machine without uv, pcu prints "Some sources could not be checked: uv python list: `uv` is not installed".

**Owner:** one serialized `Report` in core with one schema version, a `Diagnostic { kind: DiagnosticKind, subject, message }` collected by every stage, and one `ExitStatus` derived from the report. Fatal setup errors should be a variant of the report as well, so `--json` always emits a document. Library code should not print.

### 6. What do the flags mean? (live)

`update`, `minor`, `force`, `global` and `json` are independent booleans, passed on as adjacent `bool` arguments (`apply_updates(&checks, args.minor, args.force)`). Swapping the last two compiles.

- `-m` or `-f` without `-u` is silently ignored in project mode.
- `-m` in global mode limits the report to the installed major in pcu and ncu. ccu ignores it.
- `ccu -g some/path` silently ignores the path. pcu and ncu reject it.
- A project path that is a file is an error in ccu and pcu. ncu skips that check, so `ncu package.json` prints "No package.json files found" and exits 0.
- The "same major" rule for `-g -m` is written in both pcu's and ncu's `main.rs` with `v.major == installed.major`. It ignores the epoch, which core's `calculate_severity` treats as a major change.
- `-g -m` retargets the row but not the advice. ncu can show a move inside major 5 and then print `npm install -g typescript`, which installs major 6. pcu has the same problem with `pip install --upgrade`.

**Owner:** one shared `Args`, converted once into `enum Command { Project { path, action: Check | Write(WriteMode) }, Global { ceiling } }`. Only the help text and tool name differ between tools.

### 7. What does an unusable lock file mean? (live)

| Situation | ccu | ncu | pcu |
|---|---|---|---|
| Lock file cannot be parsed | every row unknown | every row unknown | **the run aborts** |
| Lock file has no entry for the dependency | unknown | unknown | **declared floor** |
| Lock entry has an unreadable version | unknown | unknown | skipped with a stderr note, then **declared floor** |

`Installed::Declared` is defined as "nothing was ever locked". pcu reaches it through `From<Option<Version>> for Installed`, which turns "I have no version" into a positive claim. That impl lets a state be minted without saying where it came from, and it should be deleted. pcu's lock parser should return `Installed` itself.

### 8. Where does this dependency come from? (live)

- **pcu** decides "conda channel or PyPI" in `main.rs`, by comparing the file name and the string `"dependencies.pip"`. `CondaParser` knew the answer when it produced the row.
- **ccu** has the right type, `DeclaredSource`, but then also flattens it to `Dependency.registry: Option<String>`, with `"<unsupported registry>"` as a magic value.
- **ccu global mode** files every `registry+` source as `GlobalSource::Registry` and asks crates.io by name. Project mode's rule is that there is no fallback from another registry to crates.io. A tool installed from a private git-index registry is compared with an unrelated crate.
- **Are uncompared declarations shown at all?** ncu returns every one with a class and reason. ccu drops git and path dependencies in `extract_version`. pcu drops URL, editable, git and multi-constraint entries. The `DependencyParser` trait returns `Vec<Dependency>`, so those parsers have no way to say "seen, not checked".

**Owner:** `source: Source` on a core `Declaration`, set by the parser, with ecosystem-specific variants. Parsers return declarations, and an uncheckable source is a value, not an absence.

### 9. How is a registry failure classified? (live)

`FetchErrorKind`, `FetchError`, `classify_status`, `classify_transport`, `is_missing` and `as_str` exist in three identical copies. The variants and the JSON tags agree because someone kept them so.

A fourth classifier inside ccu's `registry.rs` already differs:

- It has no rate-limit case, so a 429 from a private registry is `http_status` and from crates.io is `rate_limited`.
- A timeout reading `config.json` is `network`, while a timeout reading a crate is `timeout`.
- A malformed `config.json` is `http_status` rather than `parse`.

The two ccu clients also disagree about an unreadable version string. The sparse client fails the lookup, because "an unreadable newest release must not leave an older one reported as latest". The crates.io client skips it and reports the older one.

**Owner:** core, one `FetchError` and one classifier taking an HTTP status and a transport kind. Whether PyPI may skip odd historical versions is a real ecosystem difference. Two answers within Cargo are not.

### 10. What kind of manifest is this, and what command follows a write? (live in pcu)

pcu classifies a file in the detector, in three `can_parse` methods, in `is_conda_channel_dependency`, in `replace_version_in_line`, in `detect_package_manager` and in the lockfile module's `has_manifest`.

- `DetectedFile.package_manager` is computed at detection and read only by tests. The updater works it out again from the file name.
- An included `base.txt` is parsed as a requirements file, but `detect_package_manager` does not recognise it. Updating only that file prints no "Run ... to sync" line.
- The sync-command table exists twice (`get_sync_command` and `print_summary`). Only the second is used, and the test covers the first.

**Owner:** a `ManifestKind` fixed at detection or inclusion, and carried on the declaration. ncu's `LockfileType::install_command` is the right shape.

### 11. Does something redirect resolution in this Cargo workspace? (latent)

`installed_versions` in ccu reads the root manifest twice and answers separately for the lock and no-lock cases. An unreadable manifest counts as "not redirected" in one and "redirected" in the other. The earlier `load_workspace_deps` call normally aborts first, so this is hard to reach. It should be one `Redirection` value computed once.

### Smaller axes

- ncu's `source_of: HashMap<PathBuf, usize>` indexes into a `Vec<LockSource>`. Iterating manifests and parsing each one under its own context removes both maps.
- ncu's warning kinds are `&'static str`, and `print_warnings` chooses the wording by whether a package name is present, not by kind.
- ncu's `main.rs` re-reads every `package.json` to recover the raw specifier that the parser had in hand, with `unwrap_or("")` if it cannot. ccu's `Declaration.requirement` shows the fix.
- `show_colors: bool` is `true` at every production call and `false` only in tests.

---

## Part 3: structure

### What is wrong with the current shape

- **The real seam is not where the crates split.** The flow from declarations to exit status is the same in all three tools. What differs is how declarations are found, how installed versions are proven, which registry answers, and how text is edited. Today the shared half is copied into each `main.rs` and the ecosystem half leaks into it.
- **`main.rs` holds domain logic.** ccu's `installed_versions` (cross-member aggregation) and its registry grouping, ncu's `LockSource`, and pcu's conda classification all live in the binary. The library cannot run a check, so nothing outside the binary can either.
- **`core` mixes model and terminal.** It depends on `colored` and `indicatif`, and `UpdateBlocker` carries its own table marker and prose. At the same time it does not own `FetchError`, the JSON envelope, the write policy or the arguments, which are shared.
- **Updaters own presentation.** `UpdateResult::print_not_applied` and `print_summary` print from inside the write stage, with a different signature in each tool.
- **`DependencyParser` is defined identically in ccu and pcu** and buys nothing. Each call site names concrete parsers, and a file no parser accepts is silently ignored.

### The shape I would build

```
core    Version, VersionSpec, Declaration, PackageId, DeclarationId, Installed,
        FetchError, Comparison, Row, Report, Diagnostic, WriteMode, Plan, WriteOutcome
        (no terminal, no printing)

app     Args -> Command, progress, table renderer, JSON renderer, exit status,
        run_project(), run_global()
        depends on core

ccu, pcu, ncu
        detection, parsing, lock proof, registry client, text editing
        implement app's Ecosystem trait; main.rs is one call
```

```rust
trait Ecosystem {
    /// Everything declared, each with its source and installed state.
    fn survey(&self, project: &ProjectPath) -> Result<Survey, SetupError>;
    /// Answers keyed by PackageId. The runner owns dedup, order and progress.
    async fn lookup(&self, packages: &[PackageId], progress: &Progress) -> Answers;
    /// How this ecosystem spells a new spec, or why it cannot.
    fn edit(&self, declaration: &Declaration, spec: &VersionSpec) -> Result<Edit, UpdateBlocker>;
    /// Apply edits. Returns an outcome for every edit, even after a file fails.
    fn write(&self, edits: &[Edit]) -> Vec<WriteOutcome>;
    /// Follow-up advice for the files that changed.
    fn follow_up(&self, written: &[ManifestRef]) -> Vec<Advice>;
}
```

`run_project` is then written once: survey, look up, compare, plan, write, report, render, exit. Findings 1 to 6 each get one home, and a fourth ecosystem would not add a fourth answer.

**Global mode should share less.** ccu's git and path installs count commits and have no version to compare. Share the report envelope, the outcome states, the summary rule and the severity painting. Keep each tool's source types. Discovery should return packages plus diagnostics everywhere: pcu's `SourceOutcome` (found, absent, failed) is the model. ncu returns an empty list when `npm list -g` fails, which reads as "nothing installed".

### Tests

The layout mirrors the fact that the flow lives in binaries.

- **`pcu/tests/integration.rs` cannot detect a wrong report.** Most tests run the real binary against live PyPI and assert only a zero exit, which the tool returns even when every lookup fails. `test_update_flag` says "dry-run for now", but the write is real and its result is never checked.
- **ccu and ncu have no end-to-end tests.** Registry URLs are private or constant, so the flow cannot be pointed at a stub. `PyPiClient::with_index_url` exists but nothing in the binary uses it.
- **Dead material:**
  - No code refers to `pcu/tests/fixtures/`. `tests/common/mod.rs` holds equivalent content inline.
  - `wiremock`, `tokio-test` and `url` are declared by pcu, and I found no use of them. The same goes for `thiserror` in ccu.
  - `examples/test_conda_parser.rs` sits under a virtual workspace root, so it belongs to no package. It imports `python_check_updates`, but the library is named `pcu`, and it formats an `Option` with `{}`. It cannot compile.
  - `test_detector.sh` is a wrapper around one test filter.
  - Core's `TableRenderer::render` has no caller, and it holds one more copy of the row filter.
- **What to write instead:** once `run_project` takes an `Ecosystem`, test it with a fake one in `app`, asserting on `Report` values. Then give each tool a few offline runs over a real manifest directory with canned registry answers, checking the report and the bytes written. The duplicated-include corruption, the Poetry pin and the collapsed unknown row would each be one short test.

Delete the example, the script and the unused fixtures.

---

## Suggested order

1. Give declarations an identity and remove repeats in pcu. This stops the corruption and is needed for everything else.
2. Move `FetchError` and its classifier to core, and delete `From<Option<Version>> for Installed`.
3. Introduce `WriteMode`, the plan and the outcomes. Make the updaters take edits. Render `-u` from outcomes.
4. Introduce `Row`, `Outcome`, `Diagnostic` and `Report`. Replace the six JSON literals and the summary logic, and define exit statuses.
5. Create `app`, move arguments, rendering and the runner there, and reduce each `main.rs` to one call.

Steps 3 and 4 change the JSON, so do them together and raise the schema version once.

## Other things noticed

- pcu's project mode runs `get_python_info` synchronously before the PyPI request, although the comment says they run in parallel. Under `--json` the result is discarded, so the `uv` and `python` subprocesses are wasted.
- ccu's progress bar covers crates.io only. Alternative registries are then queried one crate at a time with no progress shown.
- `ccu member/ -u` rewrites the root's `[workspace.dependencies]` line on the evidence of that one member. From the root, every consumer must agree first. The doc comment on `installed_versions` promises the second behaviour.
- The "workspace members disagree" reason in ccu joins a `HashSet`, so its text, which is in the JSON, can change between runs.
- ccu and pcu print modified files in `HashSet` order, and pcu's sync commands too. ncu does not list modified files at all.
- For a git install with a branch, ccu keeps `?branch=...` in `git_url`. The GitHub request is then malformed (reported as "could not check"), and the URL would also be wrong in a suggested `cargo install --git` command.

## What I would leave alone

- `Installed` itself. Its three states are right, and only the conversion into it is loose.
- `progress_bar` in core. It is one answer already, and it would simply move to `app`.
- `calculate_severity`. All the global modes delegate to it, which is the pattern the rest should follow.
- The wording of "not found on crates.io / PyPI / npm". That is duplicated text, not a duplicated decision, and it goes away with the shared renderer.
- Different lock-proof rules per ecosystem. The formats really do record different evidence. Only the meaning of "could not prove it" must be shared.
