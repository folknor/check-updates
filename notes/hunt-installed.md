# Installed versions: what is in the wrong shape or the wrong place

Everything here comes from reading the code. I ran nothing: no builds, no tests, no reproductions. Where a claim depends on how a package manager behaves rather than on this repo's code, it says so.

## Summary

Three moves, in order of payoff.

1. **Rewrite how pcu establishes installed versions.** It still uses the rule that `06263dc` deleted from ncu: pool every version in the lock file, pick one per name, and treat a missing name as "never locked". It gives wrong answers today, some of which `-u` writes to disk.
2. **Give core ownership of the proof, not just the result.** `Installed` is a good type, but anyone can mint `Declared`, and `Unknown` carries only prose. The question "may the declared floor stand in for the installed version?" is therefore answered separately in each tool, and pcu answers it wrongly.
3. **Give the question a home in each tool.** Today it is split between a detector, a "parser" and `main.rs`. In ccu and ncu the policy in `main.rs` has no tests.

ccu's `CargoLock::installed` and ncu's per-format lookups are mostly sound. Their problems are in the code around them.

## 1. pcu guesses installed versions

**Where:** `pcu/src/parsers/lockfiles.rs` (`Candidates`, `LockfileParser`), the lookup in `run_project_mode` in `pcu/src/main.rs`, and `impl From<Option<Version>> for Installed` in `core/src/types.rs`.

`LockfileParser` returns `HashMap<String, Version>`. That shape cannot say which project, dependency group or manifest an answer belongs to, what source the package came from, or why there is no answer. `main.rs` then converts it with `Installed::from(installed.cloned())`, which turns every absence into `Declared`. pcu never produces `Installed::Unknown`, and it is the only caller of that `From` impl.

The doc comment on `Candidates` says its rule "mirrors `ncu/src/parsers/lockfiles.rs`". It mirrors the version that `06263dc` removed. ncu's current module doc argues against exactly this design.

### Wrong answers it produces

| Situation | What pcu reports | Why |
|---|---|---|
| `requirements.txt` pins `requests==2.28.0`, next to a `poetry.lock` holding 2.32.3, which is also the latest | No update | One map answers for every manifest. The stale pin is hidden. |
| uv workspace dependency `lib>=0.1`, redirected by `[tool.uv.sources]` to a workspace member | PyPI's unrelated `lib`, at the declared floor, **writable by `-u`** | The `editable` lock record is skipped as "the root project", so `lib` looks never-locked. `[tool.uv.sources]` is not read. |
| uv package locked from git | `Locked`, compared with PyPI | `source` is only used to spot the root, never to check where the package came from. |
| uv resolution fork, where the root has two edges to `numpy` | Whichever edge comes last | `add_direct` inserts over the earlier one. The comment claims last-insert-wins is gone. |
| uv workspace with several members | One member's edge, reported for all | Every member has an `editable` or `virtual` source, so `is_root_project` accepts all of them. |
| Declaration added after the last lock | `Declared`, writable | An absent name is taken as "nothing was locked". |
| Lock record with an unreadable version | A stderr warning, then `Declared` | Same conversion. |
| Nothing locked satisfies the declared range | The highest copy anyway | The `or_else(candidates.last())` fallback. |
| pcu run inside a uv workspace member | `Declared` for everything | pcu searches down from the project, never up. ccu and ncu search up. |
| `pip:` entry in `environment.yml`, with a `conda-lock.yml` | May get the conda package's version, or the highest across platforms | `manager` and `platform` are ignored. |
| `requirements.lock` generated with hashes | Every entry "unreadable", then `Declared` | See "requirements lines" below. |

The uv workspace case breaks the promise that `-u` changes only declarations it checked. The comment on `parse_uv_dependencies` says redirected dependencies have "nothing for pcu to compare against". But the declaration in `[project.dependencies]` is still parsed and sent to PyPI.

The tests lock some of this in: `duplicates_without_a_root_range_resolve_to_the_highest` and `conda_lock_keeps_the_highest_platform_copy` assert the guess. The uv fixture, `pcu/tests/fixtures/uv.lock`, has no root package record, so it does not look like real uv output.

### What should replace it

Ask each format the question ccu and ncu already ask: what did *this declaration* resolve to? The evidence differs by format, so the rules should too.

- **uv.lock** is as strong as Cargo.lock. It records each member with its edges, sources and declared requirements. Find the member, follow its edge in the right table (normal, optional or dev group), and check the source is the PyPI registry. Several edges to one name are unknown unless the markers can be tied to the declaration.
- **poetry.lock, pdm.lock, pylock.toml** do not record root edges. One record for the name, from PyPI, satisfying the declared specifier, is reasonable proof. Several records are unknown.
- **requirements.lock**: the same rule, read through the shared requirement reader.
- **conda-lock.yml** can only answer for the `pip:` list in `environment.yml`, using `manager: pip` records. Platforms that disagree are unknown.
- **Pipfile.lock** governs a `Pipfile`, which pcu does not read. Today it can only answer on behalf of a manifest it does not govern. Either add a Pipfile parser or stop reading it.
- **requirements.txt** and `build-system.requires` are locked by none of the project lock files above. Their floor is the honest baseline.

"Satisfies the declared specifier" needs a real PEP 440 evaluator. `VersionSpec::satisfies` returns false for anything `Complex`, which includes most multi-clause specifiers. ccu avoids this by using the `semver` crate on the raw requirement; pcu needs an equivalent.

This is a rewrite of the file. The only parts worth keeping are the list of formats and the name normalization, which already lives in `pep508`.

## 2. Decisions made in more than one place

### May the declared floor stand in for the installed version?

This is the most important one, because `Declared` rows are writable. The correct answer is "only if nothing was locked *and* nothing could have redirected resolution".

| Site | Answer |
|---|---|
| `installed_versions` in ccu's `main.rs` | No lock, and no `[patch]` or `[replace]` in the manifest or Cargo config |
| `resolution_altered` in ncu's detector, combined with `LockfileState::None` in ncu's `main.rs` | No lock, and no overrides, resolutions or pnpm hooks |
| `From<Option<Version>>` in core, via pcu | Any missing name |

**They disagree.** pcu considers neither condition.

**Owner:** core. `Declared` should require a value that can only be built by answering the redirection question (sketch in section 3). The ecosystem-specific part, *which* mechanisms redirect, stays in each tool.

### Which lock file and package manager govern a Python project?

- `classify_pyproject` in pcu's detector: tool table first, then `poetry.lock`, `pdm.lock`, `uv.lock`.
- `LOCK_FILES` in `lockfiles.rs`: `uv.lock`, then `poetry.lock`, then `pdm.lock`.

**They disagree.** In a Poetry project with a leftover `uv.lock`, pcu reads installed versions from `uv.lock` and then tells the user to run `poetry lock`. The detector even has a test for this layout, `test_priority_poetry_over_others`, which only checks its own half.

ncu treats several managers' lock files in one directory as unknown.

**Owner:** pcu's detector, returning the governing lock with each manifest, as ncu's `ManifestContext` does. The sync advice should come from the same value. That also removes `detect_package_manager` in the updater and one of the two sync-command tables; `get_sync_command` is only called by tests.

### What counts as a Python manifest?

`MANIFESTS` and `has_manifest` in `lockfiles.rs` re-state the detector's file rules so the downward search can avoid sibling projects. The comment says the list "must recognise at least everything `detector.rs` does", and a test holds the two in step. They agree today.

**Owner:** none is needed. Once the detector decides ownership, the downward search and this copy both go away.

### How is a requirements line read?

- `RequirementsParser` joins continuation lines, strips `--hash` tokens and handles comments.
- `parse_pinned_requirements` has its own loop that does none of that.

**They disagree.** `requests==2.31.0 \` followed by `--hash=...` gives the second reader the version `2.31.0 \`, which does not parse. This is the problem `5c64d3e` fixed for the requirement text, one level up.

**Owner:** a shared logical-line reader next to `pep508`.

### What does a peer declaration resolve to in ncu?

A library often declares `react` in both `devDependencies` (`^18.2.0`) and `peerDependencies` (`>=17`).

| Format | Answer for the peer row |
|---|---|
| yarn | Unknown, by an explicit early return |
| npm, bun | Locked at the installed copy |
| pnpm | "The lock file was written for a different range; run an install" |

**They disagree, and pnpm's answer is wrong.** `PnpmLock` finds the dev edge under the same key, sees a different specifier and calls it stale. No install will ever fix it. This relies on pnpm recording only the dev specifier when both tables name a package, which I have not tested.

Some of the difference is real, since the formats record peers differently. But "this row is a peer constraint, not an install request" is a fact about the declaration, and only yarn's reader considers it.

**Owner:** one policy applied before format dispatch. It needs the section as a type, not as a string compared inside `YarnLock`.

### Is this lock entry a registry release of the package being checked?

In ncu this is decided in `PnpmLock::lookup`, `NpmLock::classify_entry`, `NpmLock::lookup_legacy`, `BunLock::classify_descriptor`, and both halves of `YarnLock::lookup`. Each one has its own order of source, tarball, alias and version checks.

Reading the recorded reference does need to be per format. Judging it does not. Each format should produce the same small value:

```rust
enum Origin { Registry { name: PackageName, version: Version }, Source(String), Bundled }
```

and one function should compare it with the declaration.

Two defects here that a single reader would fix:

- **Old pnpm aliases and peers are misread.** The file says it reads v5 and v6 locks. As I understand those formats, an alias is recorded as `/foo@1.2.0` or `/foo/1.2.0`, which `is_source` treats as a local path. A v5 peer suffix like `1.4.0_react@17.0.2` is reported as "alias of 1.4.0_react". Both end up unknown, so the version is never wrong, but it is never found either.
- **The registry host is never considered.** `is_registry_tarball` accepts any host with `/<name>/-/`. A package from a private registry is therefore proven as a release and compared with registry.npmjs.org. ccu treats that exact case as a different package. Mirrors are normal in npm, so plain host equality would be wrong, but a scoped registry in `.npmrc` is knowable. The comment's claim that "every npm registry" uses this URL shape is also too strong; GitHub Packages, as far as I know, does not.

### What happens when the lock file cannot be read?

- ccu and ncu: every installed version is unknown and the run continues.
- pcu: `find_and_parse(...)?` aborts the whole run. One malformed `[[package]]` record is enough.

**Owner:** the core type in section 3, which has a state for this.

### Does the workspace use `[patch]`? (ccu)

`installed_versions` reads and parses the root manifest twice. Without a lock, an unreadable manifest means "not patched". With one, it means "patched". An earlier parse of the same file fails first, so the difference does not show today.

**Owner:** one `Redirection` value computed once for the workspace.

### Where is Cargo.lock?

`ProjectDetector::lockfile_path` and `has_lockfile` answer this, and only tests call them. `installed_versions` joins the path itself. They agree. The detector should hand the path over.

### Which registry does a crate come from? (ccu)

`DeclaredSource`, `Expected`, `RegistryId`, `CRATES_IO`, `is_registry_source` and `Dependency.registry` all describe this. `main.rs` matches on `DeclaredSource` separately to choose what the lock must prove, what to query and what to report. A registry that failed to resolve becomes `Installed::Unknown` in one place and `NotChecked` in another.

**Owner:** `registry.rs`. Resolve each declaration once into `Result<Registry, NotCheckable>`, where `Registry` is `CratesIo` or `Sparse(RegistryId)`. Parse Cargo.lock sources into the same type. Declarations that cannot be checked then leave the pipeline before installed versions are considered.

This would also give `registry = "crates-io"` somewhere to be recognized. I believe Cargo accepts that spelling for crates.io; ccu looks it up as an alternative registry and reports it as not configured.

### Where does an `npm:` alias split into name and range?

`classify_specifier`, `explain_unchecked`, `replace_spec` in the updater and `split_name` in the lock reader each do it. Three split at the last `@`, one at the first after the scope. They agree for every name the parser accepts. A parsed `Specifier` carried on the declaration would settle it. Low priority on its own.

## 3. Facts that should be types

### Why an installed version is unknown

`Installed::Unknown(String)` is prose only. ncu *has* a typed answer, `Resolution`, with separate states for a missing importer, a missing edge, another source and an unreadable version. `LockSource::installed` in `main.rs` flattens it to a string straight away. A JSON consumer gets `installed_unknown_reason` text and nothing to branch on.

This already causes wrong behaviour:

- **False disagreement in ccu.** `installed_versions` compares members' results with `==`, so two unknowns are equal only if their sentences match. Two members both missing from Cargo.lock produce sentences naming different packages, and the user is told "workspace members disagree about this declaration".
- **Unstable output in ccu.** That message joins its reasons from a `HashSet`, so its order varies between runs, including in `--json`.
- **Wrong advice everywhere.** `UpdateBlocker::UnknownInstalled` always says "reinstall to refresh the lock file". That cannot help with yarn `resolutions`, several edges to one crate, `[replace]`, a bundled copy or a binary `bun.lockb`.

### Proof that nothing was locked

Proposed core module, `core/src/installed.rs`:

```rust
pub enum Installed {
    Locked(Version),
    Declared(NeverLocked),
    Unknown(Unproven),
}

/// Private field: the only way to get one is to answer the redirection question.
pub struct NeverLocked(());
impl NeverLocked {
    pub fn unless_redirected(by: Option<Redirection>) -> Result<Self, Unproven>;
}

pub struct Unproven { pub kind: UnprovenKind, pub detail: String }

pub enum UnprovenKind {
    LockUnreadable,     // exists, cannot be read or is an unsupported version
    OwnershipUnclear,   // which lock file governs is not decidable
    ConsumerMissing,    // this package is not in the lock
    EdgeMissing,        // the package is there, this dependency is not
    Stale,              // locked for a different requirement
    Ambiguous,          // several candidates, none proven
    OtherSource,        // path, git, another registry, another package
    Redirected,         // patch, overrides, hooks
    MembersDisagree,    // consumers proved different versions
}

/// What governs one manifest.
pub enum Baseline<L> { Lock(L), NeverLocked(NeverLocked), Unknown(Unproven) }
```

Lock readers then return `Result<Version, Unproven>`. They can no longer return `Declared`, which is never a valid answer from a lock that exists; `CargoLock::installed` could today. `Baseline` does the one conversion to `Installed`.

Advice such as "run an install" becomes a function of `kind`. JSON gains a stable `installed_unknown_kind`. The `From<Option<Version>>` impl is deleted.

It also replaces the many ways ncu currently says "this lock cannot answer": `LockfileState::Unknown`, `LockSource::Unknown`, `LockIndex::Opaque`, `BunLock::unsupported`, `Resolution::Unknown`, a `String` error from `YarnLock::parse` and an `anyhow` error from `load`.

### The declaration as written (ncu)

`PackageJsonParser` discards the raw specifier. `main.rs` then reads and parses every `package.json` a second time, looks the text up by section and key, and falls back to `""` on any failure. `""` is also a legal specifier.

ccu's `Declaration` carries the raw requirement and the consumer. ncu needs the same, holding the section, local key, upstream name and raw specifier. `Request`, five sibling `&str` fields, then becomes a declaration plus an importer.

### The importer key (ncu)

It is a `String` in which `"."` means the root, and npm and bun each translate that to `""`. It is also recomputed for every dependency, with two `canonicalize` calls each time, although it belongs to the manifest.

Make it `enum Importer { Root, Member(String) }`, compute it once in the detector, and let each format spell it.

### Dependency section (ncu)

`SECTIONS`, `PnpmLock::FIELDS`, two identical `EDGE_FIELDS` and the `"peerDependencies"` comparison in yarn all list the same strings. An enum makes the peer policy expressible and the lists checkable.

### `LockfileType` is three things (ncu)

It is the package manager (membership rule, install command), the lock format, and, for bun, two formats told apart by re-checking the file extension in `load`. Split it into `PackageManager` and `LockFormat { Npm, Pnpm, Yarn, BunText, BunBinary }`.

## 4. Structure

### No module owns the question

| Part | ccu | ncu | pcu |
|---|---|---|---|
| Which lock governs | `main.rs` and detector | detector | `lockfiles.rs` |
| Could something redirect resolution | `main.rs` and `registry.rs` | detector | nowhere |
| Read the format | `parsers/cargo_lock.rs` | `parsers/lockfiles.rs` | `parsers/lockfiles.rs` |
| Turn it into `Installed` | `cargo_lock.rs` and `main.rs` | `main.rs` | core `From` impl |
| Combine several consumers | `main.rs` | not needed | missing |

The policy in ccu's `installed_versions` and ncu's `LockSource` lives in the binary crates, with no tests. That includes ccu's aggregation, where the false disagreement above sits. Most of the thorough lock tests stop one layer below it.

### Proposed layout

```
core/src/installed.rs       Installed, Baseline, NeverLocked, Unproven

ccu/src/installed/mod.rs    workspace baseline, aggregation over consumers
ccu/src/installed/cargo_lock.rs

ncu/src/installed/mod.rs    baseline per manifest, peer policy, registry identity
ncu/src/installed/{npm,pnpm,yarn,bun}.rs
ncu/src/jsonc.rs

pcu/src/installed/mod.rs    which lock answers for which manifest and section
pcu/src/installed/{uv,poetry,pdm,pylock,requirements,conda}.rs
```

- **Detectors** answer "which manifests, and what governs each".
- **`installed`** answers "what did this declaration resolve to".
- **`main.rs`** calls one function: declarations in, `Vec<Installed>` out.

I would *not* add a shared lock-reader trait in core. The evidence genuinely differs: Cargo.lock has edges but no requirements, npm has requirements and install paths, yarn has only descriptors. Core should own the outcome and the proof of `Declared`, nothing about formats.

### Smaller structural points

- `ncu/src/parsers/lockfiles.rs` holds four formats, a package manager table and a JSONC stripper. The split above follows the real seams.
- `NpmLock` and `BunLock` keep raw `serde_json` maps and interpret them on every lookup. A lock with the wrong shape parses as empty and reports "run an install". Typed records at load time would report it as unreadable. Only bun checks a format version, and only `configVersion`.
- ncu's `ProjectDetector::detect` is called only by tests; production uses `workspace()`. The membership tests therefore check a path that ignores workspace ownership.
- ncu's detector handles an unreadable config three ways: `pnpm-workspace.yaml` and `.yarnrc.yml` make things unknown, `.npmrc` counts as empty, and `package.json` counts as declaring no overrides. The last is mostly masked by earlier checks.

## 5. Other bugs noticed

- **ccu misses Cargo config in parent directories when run with no path.** The default project path is `"."`, and `workspace_root` returns it unchanged. `config_files` then walks `Path::new(".").ancestors()`, which never leaves the current directory. A registry or `[patch]` in a parent `.cargo/config.toml` is not seen, so a registry is reported as not configured and a redirected declaration can be trusted. The tests use absolute paths. Make the path absolute once, at the start of the run.
- **ccu aggregates over detected consumers only.** Run on a single member, it calls an inherited `[workspace.dependencies]` entry `Locked` from that member's edge alone, while `-u` rewrites the line for every member. The doc comment promises "every actual consumer".
- **ccu's auto-discovery is wider than Cargo's, as I understand it.** With no `members` key it adopts every nested `Cargo.toml`. A nested project with its own workspace would have its `.workspace = true` entries resolved against the outer root.
- **pcu's lock diagnostics are stderr only.** "Using a lock file from a subdirectory" and "entries were skipped" never reach `--json`. ncu has a `warnings` array for this.
- **`conda-lock.yaml` is accepted by `parse` and `can_parse` but never located.** `LOCK_FILES` lists only `.yml`. `LockfileParser::can_parse` itself has no production caller.
- **Global mode drops packages with unreadable versions.** In ncu and pcu, discovery skips an entry whose version does not parse, so it is absent rather than unknown.

## 6. Differences that are correct

- **Staleness.** ccu evaluates the requirement against the locked version because Cargo.lock does not record requirements. ncu compares specifier text because its locks do. Both are right.
- **Several edges to one crate are unknown in ccu.** The lock does not say which table each belongs to.
- **yarn classic has no importer check.** Identical descriptors resolve identically, so the descriptor is enough.

## Order of work

1. Add `core/src/installed.rs` and delete the `From` impl. The compiler then lists every place that mints `Declared` or a prose-only `Unknown`.
2. Rewrite pcu on top of it, with lock ownership moved to the detector. If this has to wait, two stopgaps remove the worst results: report a name missing from an existing lock as unknown, and stop sending `[tool.uv.sources]` redirects to PyPI.
3. Move ccu's `installed_versions` into the library, resolve registries once, and test the aggregation.
4. Give ncu a `Declaration`, an `Importer` and one peer policy, then split the formats.
