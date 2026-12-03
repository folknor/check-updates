# Hunt: registries

Scope: `ccu/src/cratesio.rs`, `ccu/src/registry.rs`, `ncu/src/npm.rs`,
`pcu/src/pypi.rs`, and the code that calls them.

Everything here was found by reading the code; nothing was run. Claims that rest
on how an outside registry or package manager behaves, and not on this repo's
code, are marked **[external]** and should be confirmed before being relied on.

## The short version

The scope needs a rewrite, not a tidy-up. Four things are missing a home, and
most findings below follow from one of them:

1. **Which registry owns this package** is a type only in ccu. ncu and pcu send
   every name to the public registry, whatever the project configured. They can
   report, and write, a version of an unrelated package.
2. **What a registry answer says** (which releases count, which is latest,
   whether prereleases are admitted) is decided in four constructors that
   already disagree, and is decided before the declaration is known.
3. **What a failed request means** is decided in three copied classifiers plus
   one improvised one, which disagree.
4. **What happened to this dependency** is a `bool` next to a placeholder
   version. The reason travels in a separate list, which has to be joined back
   by name.

Proposed structure is at the end. Bugs that need no redesign are collected in
"Defects to fix regardless".

---

## 1. Which registry answers for a package?

### 1.1 ncu and pcu do not ask the question (decision, axis; highest value)

ccu learned that a private crate and a public crate of one name are different
packages. The other two tools still assume there is one registry.

**pcu** queries PyPI for every parsed name except conda-channel entries:

- `[tool.uv.sources]` is "deliberately not read" by `parse_uv_dependencies`,
  because a redirected dependency has "nothing for pcu to compare against". But
  ignoring the table does not skip the dependency. It is still listed in
  `[project].dependencies`, `parse_pep621_dependencies` still emits it, and it
  is queried on PyPI. A uv workspace member (`mylib = { workspace = true }`) is
  looked up as the public package `mylib`.
- `--index-url` and `--extra-index-url` lines are skipped in `requirements.rs`,
  and the requirements below them are queried on PyPI.
- A Poetry entry `{ version = "^1", source = "private" }` is read for its
  `version` only. So is `{ version = "^1", path = "../x" }` or one with `git`.
- `PyPiClient::with_index_url` exists and only a test calls it.
- `pcu/src/parsers/lockfiles.rs` accepts a locked version without regard to the
  package's recorded `source`. A version locked from a private index or git is
  therefore `Installed::Locked` and compared against PyPI.

**ncu** queries the constant `NPM_REGISTRY`:

- `registry=` and `@scope:registry=` in `.npmrc` are ignored. `ncu/src/detector.rs`
  already has an `Npmrc` reader, used only for lock-file settings.
- The yarn and bun equivalents are ignored too.
- `is_registry_tarball` in `ncu/src/parsers/lockfiles.rs` accepts any host, so
  a version installed from a private registry counts as proof about the public
  package. The lock file had the evidence and it was discarded.

Where the name exists publicly, the row is false and `-u` can write it. Where it
does not, the user is told the package was "not found on npm".

**Shape.** Every declaration carries its origin, set by the parser that read it:

```rust
pub enum Origin {
    /// Identity plus the label the manifest used.
    Registry(RegistryRef),
    /// Read, but not comparable: git, path, workspace, conda, unmodelled index.
    NotComparable(NotCheckedReason),
}
```

A registry client accepts a `(RegistryRef, name)` pair, never a bare `&str`.
ncu and pcu need not support private registries to benefit. Detecting one and
reporting "not checked" is already correct, and public npm or PyPI becomes
something proven, not something assumed.

### 1.2 Inside ccu, the question still has several owners (decision)

Question: is this source crates.io, another registry, or neither?

| Site | Answer |
|---|---|
| `DeclaredSource::of` | crates.io unless `registry` or `registry-index` is present |
| `CargoTomlParser::extract_version` | git/path: return `None`, so the dependency vanishes |
| `CRATES_IO` in `cargo_lock.rs` | two exact source strings |
| `RegistryId::matches_lock_source` | canonical sparse URL |
| `GlobalPackageDiscovery::parse_crate_key` | anything starting with `registry+` |
| `CratesIoClient::base_url` | a third spelling |

They already disagree:

- **`ccu -g` sends private crates to crates.io.** `registry+<any url>` becomes
  `GlobalSource::Registry`, displayed as "crates.io" and queried there. If a
  public crate shares the name, ccu prints `cargo install <name>`, which would
  install the unrelated crate. This is exactly the fallback that `registry.rs`
  says never happens.
- **`ccu -g` drops `sparse+<url>` installs.** They match no branch and leave no
  row and no error.
- **`registry = "crates-io"` is not recognised.** It becomes
  `DeclaredSource::Registry("crates-io")`, and `resolve_registry` reports
  "registry crates-io is not configured". Cargo treats that name as crates.io
  **[external]**.
- **A named registry pointing at `sparse+https://index.crates.io/`** is a
  different identity from crates.io. `matches_lock_source` rejects the
  `registry+https://github.com/...` spelling, so the installed version is
  unknown.
- **Git and path dependencies disappear from ccu**, while ncu lists every
  declaration it did not check. pcu drops direct references silently as well.

**Owner:** one `CargoSource` in a `ccu/src/registry/` module, with constructors
from a manifest value, a Cargo.lock source and a `.crates.toml` source. Variants:
`CratesIo`, `Sparse(RegistryId)`, `GitIndex`, `Git`, `Path`, `Unsupported`.
`Expected`, `DeclaredSource` and `GlobalSource` collapse into it.

### 1.3 Registry identity travels as strings (axis)

- `Dependency.registry: Option<String>` documents `None` as "the default
  registry". Conda dependencies also carry `None`, which claims PyPI. The truth
  is reconstructed later in `pcu/src/main.rs::is_conda_channel_dependency` from
  a file name plus the magic section `"dependencies.pip"`. The conda parser knew
  the answer when it built the value.
- `DeclaredSource::identity` returns the string `"<unsupported registry>"` for
  unsupported selections. That sentinel reaches JSON as if it were a name.
- The field holds an **alias**, not an identity, although its documentation
  calls it part of identity. Two aliases of one index are two packages to
  `crate_identity` and one package to the query grouping.
- `RegistryId` implements `Eq` and `Hash` on its canonical form, but
  `run_project_mode` calls `.canonical().to_string()` and keys maps by `String`
  and `(String, String)`. The type exists and is unwrapped at its main use.
- Grouping keeps only the first alias. If `a` and `b` name one index and a
  lookup fails, the error says `registry: a` while the row says `registry: b`.
  A JSON consumer cannot join them.

### 1.4 Cargo configuration has two readers and a lost parent directory (structure, bug)

`config_declares_patch` and `configured_index` each read and parse every config
file, per question and per registry name. Each has its own rule for unreadable
files and for `include`. The second returns
`Result<Option<Result<String, String>>, String>` with the type-complexity lint
silenced: four meaningful states with no names.

Replace both with `CargoConfig::load(dir) -> Result<CargoConfig, ConfigProblem>`,
read once, exposing `registry(name) -> RegistrySetting` and `declares_patch()`.

**Bug underneath.** `config_files` walks `context_dir.ancestors()`, which is
lexical. `ProjectDetector::workspace_root` returns `self.project_path` unchanged
when the directory is a workspace root or standalone package. The default is
`"."`, whose ancestors are `"."` and `""`. So plain `ccu` in a project never
reads `.cargo/config.toml` from a parent directory. Consequences:

- A registry configured above the project is "not configured".
- A `[patch]` configured above the project is missed, so `installed_versions`
  can certify a version it should call unknown.

The tests use absolute temporary directories and cannot see it. Make the root
absolute in one place, ideally as a type that can only hold an absolute path.

**Related disagreement: where is Cargo home?** `config_files` honours
`CARGO_HOME`. `GlobalPackageDiscovery::discover` uses `$HOME/.cargo` only, so
`ccu -g` reports nothing installed when `CARGO_HOME` is set elsewhere.

---

## 2. What does a registry answer say?

### 2.1 Four constructors of `PackageInfo`, and they disagree (decision)

`CratesIoClient::build_package_info`, `parse_index_file`,
`NpmClient::build_package_info` and `PyPiClient::build_package_info` each decide
all of the following.

| Question | crates.io | sparse index | npm | PyPI |
|---|---|---|---|---|
| Unreadable version | drop, warn on stderr | fail the lookup | drop, warn | drop, warn |
| Only prereleases exist | `NoStableVersions`, hints at `--pre-release` | `NoUsableVersions`, no hint | `NoStableVersions` | `NoStableVersions` |
| Withdrawn release | yanked, excluded | yanked, excluded | `deprecated` discarded, included | excluded if every file is yanked |
| Date of an installed prerelease (no `-p`) | kept | none | **lost** | kept |
| Does the answer name the package asked for? | unchecked | verified | unchecked | unchecked |
| What is `latest`? | last of list | last of list | max of list and tag | last of list |

The first row matters most. `parse_index_file` states the principle: "an
unreadable newest release must not leave an older one reported as latest". The
crates.io reader, in the same crate, does exactly what that forbids.

The rule can be shared while the ecosystems still differ. The ecosystem says
whether a string is a legal release at all. PyPI's pre-PEP 440 relics are not
installable and may be ignored **[external]**. A string that is legal but that
our `Version` cannot read must make `latest` unproven. Today both cases are one
`Err(_)`.

The npm deprecation row is a probable false recommendation. Since ncu ignores
the `latest` tag as a cap, a mistaken high version that was then deprecated is
the reported target, and `-uf` writes it. Deprecation is a real ecosystem
difference, but ignoring it was never decided: the field is thrown away in
`versions: HashMap<String, serde_json::Value>`.

### 2.2 npm's `dist-tags` logic cannot help, and can do harm (defect)

`tag.max(newest)` can exceed `newest` only if the tag names a version that is
not in the published list. So the tag either does nothing or reports a release
that was not published. The comment that it "still decides `latest` whenever it
is the highest admissible version" describes a no-op. Remove it.
`dist_tags` is also a required field, so a response without it fails to parse
for the sake of unused data.

### 2.3 Prerelease admission is decided before the declaration is known (decision in the wrong place)

Each client takes `include_prerelease: bool` and deletes prereleases from the
answer. Whether one is admissible depends on the dependency, which the client
cannot see. The resolver can see it, but the data is gone.

Worked through the code, without `-p`:

- Declared `^2.0.0-rc.1`, locked `2.0.0-rc.1`, published `1.9.0`, `2.0.0-rc.1`,
  `2.0.0-rc.5`. The client returns `[1.9.0]`, the resolver finds nothing newer,
  and the run says "All dependencies are up to date!". The declared range admits
  rc.5.
- Same project, but `1.9.0` was never published. The client returns
  `NoStableVersions` and the row says "could not check".

So the presence of an irrelevant old release turns "could not check" into "up to
date", and neither is true. The registry did answer in the second case, but
`check_failed` is documented as "the registry never answered".

**Owner:** the resolver. Clients return everything published, with facts
attached. The resolver applies a `PrereleasePolicy` (`StableOnly`,
`FollowDeclaration`, `All`) with the spec and the installed version in hand. The
policy type replaces a bare `bool` passed through four constructors. Global mode
asks the same function with the installed version as context.

The same deletion prevents a useful fact from ever being reported: that the
**installed** version was yanked. That release is dropped before anyone compares.

### 2.4 `PackageInfo` cannot hold its own invariants (axis)

- `versions` is documented as sorted and is in practice non-empty and filtered.
  Nothing enforces any of it, and every field is public.
- `latest` is a second copy of `versions.last()`, free to disagree (see 2.2).
- `latest_stable` and `name` are never read outside tests. They are computed in
  four places.
- `published_at: HashMap<String, String>` is keyed by `Version::original`, the
  raw spelling. A lock file that writes `1.0` and a registry that writes `1.0.0`
  are equal versions and miss each other in the map. The value is an unparsed
  string described as ISO-8601.

Replace it with:

```rust
pub struct Release {
    pub version: Version,
    pub published: Option<PublishedAt>,
    pub withdrawn: Option<Withdrawn>, // Yanked | Deprecated
}

/// Non-empty, sorted, unique. Fields private.
pub struct Releases { /* ... */ }
```

`latest` becomes a query on `Releases` that requires a policy. Dates sit on the
release they describe. Skipped strings become part of the value, so they reach
JSON. Today `warn_unparsed` prints them from inside the client, over a running
progress bar, and a `--json` consumer never learns the list was incomplete.

### 2.5 Which grammar a version string is in (axis, border with the version model)

`parse_index_file` parses with `semver`, then throws that away and reparses with
core's mixed PEP 440 and semver parser. Core reads a `-r1`, `-rev1` or `-post1`
suffix as a post-release. So npm or Cargo `1.0.0-r1`, a semver prerelease, is a
stable release newer than `1.0.0`: offered without `-p`, and writable by `-u`.
With `-p`, core also sorts unknown words such as `canary` above `rc`, where
semver compares them alphabetically.

The registry client is the one place that always knows the ecosystem, so a
`Version` should be minted with its grammar there. `Version` has no way to
carry that today.

---

## 3. What does a failed request mean?

### 3.1 One vocabulary, three copies, and an improvised fourth (decision)

`FetchErrorKind` is written out three times, with three `classify_status`, three
`classify_transport`, three `is_missing` and three `as_str` tables. The `as_str`
tags are a shared machine contract held together by copying. `registry.rs`
imports the crates.io copy of the type but does not use its classifiers.

| Event | API clients | `registry.rs` |
|---|---|---|
| 429 | `RateLimited` | `HttpStatus`, for crates and `config.json` |
| 401 / 403 | `HttpStatus`, a failure | "not checked: requires authentication" |
| 5xx on `config.json` | n/a | `HttpStatus`, though `ServerError` for a crate |
| Timeout on `config.json` | n/a | `Network` |
| Timeout while reading the body | `Parse` | `Network`, or `HttpStatus` on `config.json` |
| `config.json` is not valid JSON | n/a | `HttpStatus`, with status 200 |

More detail:

- The three API clients hard-code `Parse` for any `response.json()` error. The
  `is_decode` branch in `classify_transport` was written for that case but is
  only called on `send()` errors. A stall mid-body is reported as malformed data
  and as not worth retrying.
- ccu documents `RateLimited` as "429, or 403 with a rate-limit body". No code
  inspects a 403.
- `NotFound` is documented as "the package genuinely is not there". npm answers
  404 for private packages to anonymous callers **[external]**, so the type
  overclaims. Cargo's sparse protocol also uses 410 and 451 for an absent crate
  **[external]**, and `registry.rs` files those under `HttpStatus`.
- npm returns a 200 with `time.unpublished` as an object for fully unpublished
  packages **[external]**. `time: HashMap<String, String>` cannot deserialize
  that, so "unpublished" becomes "unparseable response".

**Owner:** one fetch layer with one classifier. The client supplies only the
real ecosystem difference: which statuses mean "absent" and whether absence is
distinguishable from "not visible to you".

### 3.2 How long to wait, and as whom (decision)

| | Timeout | User agent | Parallel requests |
|---|---|---|---|
| crates.io | 30s | hard-coded `0.1.0`, different repo URL | 5 |
| sparse | 30s | no version | 1, sequential |
| npm | **none** | **none** | 10 |
| PyPI | 30s | hard-coded `0.1.0` | 10 |
| GitHub (`ccu -g`) | 10s | hard-coded `0.1.0` | 5 |

`NpmClient::new` uses `reqwest::Client::new()`. A stalled npm connection can
hang ncu forever, and ncu's `Timeout` kind is close to unreachable. The others
fall back to the same bare client if the builder fails, dropping the timeout
silently. The sparse client also runs after the progress bar has been cleared,
so a project with many private crates looks frozen.

### 3.3 "Not checked" reaches callers as prose (axis)

`RegistryCheck::NotChecked(String)`, `resolve_registry -> Result<_, String>` and
`DeclaredSource::Unsupported(String)` carry at least these causes: registry not
configured, git index, unusable URL, authentication required, config unreadable,
config uses `include`, unstable key, name that cannot be placed. The user's next
step differs for each.

In JSON they all become `kind: "registry_unsupported"`. That literal is copied
as `UNCHECKED_KIND` in three `main.rs` files with comments saying it is shared.
It lives in the same `kind` namespace as `FetchErrorKind::as_str` but is in no
enum. "Your config.toml is broken" is not "registry unsupported". ncu adds a
typed `reason` class, ccu and pcu do not, and pcu's tool errors carry only
`message`.

`is_transient` is the one method that lets a caller branch on retryability. Only
tests call it. There are no retries, and JSON does not expose it.

### 3.4 The outcome is split in two and joined back by name (axis, structure)

`GetPackagesResult` returns successes in a map and failures in a list. The row
then records only `check_failed: bool`, plus a fabricated `latest` (the
installed version, else the spec's version, else `0.0.0`) that accessors must
remember to hide. Finding out why a row failed means searching `errors` by name.

Symptoms already in the code:

- `ccu/src/main.rs` invents `FetchError { kind: TaskFailed, "no answer from
  crates.io" }` when the map has no entry, only to match it as "not checked" and
  discard it. The real error is in the other list.
- `pcu/src/global.rs::GlobalCheck.latest` is a plain `Version`. On failure it
  holds the installed version, and that **is serialized** to JSON. ccu and ncu
  emit `latest_version: null`. One state, two answers, and pcu's is an invented
  registry answer.
- "Not checked" dependencies are absent from `checks`, although
  `emit_json_project` in ccu says `checks` carries every dependency the run was
  asked about.

**Shape:** one outcome per dependency, carried by the row.

```rust
pub enum Lookup<T> {
    Answered(T),
    Failed(LookupFailure),       // typed kind, retryable or not
    NotChecked(NotCheckedReason),
}
```

`DependencyCheck` holds `Lookup<Resolved>`, where `Resolved` owns `latest`,
`target`, specs and severity. `DependencyCheck::unchecked`, the placeholder,
`reported_latest` and every `if check_failed` guard go away, because there is no
`latest` to misread. Global mode uses the same type.

### 3.5 May we say "up to date"? (decision, user-visible bug)

Each renderer decides whether a failed lookup blocks that claim.

- `core::TableRenderer::render` and ccu's `render_commits_group` keep failed
  rows, and both comment on why.
- ccu's `render_registry_group`, and `render_group_or_uptodate` in ncu and pcu,
  filter on `has_update` only.

So an offline `ccu -g`, `ncu -g` or `pcu -g` prints "All packages up to date."
and afterwards lists the packages it could not check. The correct rule is stated
twice in this repo and broken three times. With `Lookup`, the claim is one
function: every entry is `Answered` and none has an update.

---

## 4. Structure

### 4.1 Types in the wrong place

- `FetchError` and `FetchErrorKind` describe any registry, but ccu's copy lives
  in `cratesio.rs`, so `registry.rs` depends on the crates.io client for its
  vocabulary.
- `cargo_lock.rs` depends on `registry.rs` for `RegistryId`. The dependency is
  fine, but the module it points to also contains an HTTP client.
- `registry.rs` does four jobs: Cargo config discovery (including `[patch]`,
  which is about installed versions), registry identity, index-file parsing, and
  HTTP.

### 4.2 Routing lives in `main.rs`

`run_project_mode` in ccu groups declarations by index, queries two clients,
re-keys the answers, merges failures and selects an answer per declaration.
This is the code that decides which registry answers, the one thing that must
never be wrong, and it is in a binary and has no tests. Its natural form is
`registries.lookup(&[PackageId]) -> HashMap<PackageId, Lookup<Releases>>`.

### 4.3 Tests follow the live internet

- Unit tests in all three clients call the real crates.io, npm and PyPI, as do
  most of pcu's integration tests. `brokkr check` needs the network, and an
  outage fails it.
- `test_prerelease_filtering` in `pypi.rs` asserts nothing when the network is
  down.
- The HTTP half is otherwise untested. No test covers `SparseClient::check_all`,
  its authentication handling or its status mapping, which is where section 3.1
  found the disagreements.
- `wiremock` and `tokio-test` are dev-dependencies of pcu that no code uses, and
  neither is its `url` dependency or ccu's `thiserror`. The mock server was planned but never had a seam
  to plug into: `NPM_REGISTRY` is a constant and crates.io's `base_url` is
  private with no setter.

### 4.4 Proposed layout

```
core/            no network, as now
  release.rs     Release, Releases, PrereleasePolicy, Withdrawn
  lookup.rs      Lookup, LookupFailure, NotCheckedReason, the JSON tags
  origin.rs      RegistryRef, Origin, PackageId
registry/        NEW workspace crate, sole owner of reqwest
  fetch.rs       client, timeout, user agent, concurrency, classifier, progress
  testing.rs     canned responses for the clients' tests
ccu/src/registry/
  source.rs      CargoSource and RegistryId, every spelling of "which registry"
  config.rs      CargoConfig, read once
  sparse.rs      index path and index file -> Releases
  cratesio.rs    API response -> Releases
ncu/src/registry/  npmrc scopes -> RegistryRef; packument -> Releases
pcu/src/registry/  index and source tables -> RegistryRef; PyPI JSON -> Releases
```

Each client shrinks to "URL for this package" and "this body into releases". A
new crate is better than adding HTTP to `core`, because the resolver and the
version model should stay buildable and testable without a TLS stack. The new
crate depends on `core`, never the reverse.

JSON error shapes and the failure printing in the three `main.rs` files then
move behind `LookupFailure` and `NotCheckedReason`.

**Worth investigating:** whether ccu needs the crates.io API at all. crates.io
is also a sparse index. If it were just another `RegistryId`, one client, one
parser and one failure path would remain, and the 2.1 split inside ccu could not
exist. The comment on `CratesIoClient::get_package` rejects this because the
index has no publish dates. Newer Cargo index records may carry a publication
time **[external]**, so check that claim before keeping two clients for it. The
API also has a stricter published request rate than five in parallel
**[external]**.

### 4.5 Order of work

1. `Lookup`, `LookupFailure`, `NotCheckedReason` in `core`, and the fetch crate.
   This removes three copies and fixes section 3.
2. `Releases` and `PrereleasePolicy`, with the policy moved into the resolver.
3. `CargoSource` and `CargoConfig` in ccu.
4. `Origin` in ncu and pcu, at first only to report "not checked" for anything
   not provably from the public registry.

Step 4 fixes the worst user-facing errors and can come first if the redesign is
not taken as a whole.

---

## Defects to fix regardless

In scope, ordered by harm:

1. pcu looks up uv workspace, git, path and private-index dependencies on PyPI (1.1).
2. ncu ignores `.npmrc` registries, scoped ones included (1.1).
3. `ccu -g` compares private crates with crates.io and can print an install
   command for an unrelated crate; sparse installs vanish (1.2).
4. Plain `ccu` ignores `.cargo/config.toml` in parent directories, including a
   `[patch]` that should make versions unknown (1.4).
5. All three `-g` modes print "All packages up to date." when lookups failed (3.5).
6. ncu has no request timeout (3.2).
7. A newer prerelease of an installed prerelease is reported as up to date (2.3).
8. `pcu -g --json` emits the installed version as `latest` on failure (3.4).
9. `registry = "crates-io"` is reported as not configured (1.2).
10. `errors` order is unstable between runs. ccu sorts crates.io names for this
    reason, then iterates the `HashMap` from `check_all` for other registries.
    ncu global mode and both pcu modes query in `HashSet` order.

Noticed along the way, in `global.rs` and nearby:

- **Upgrade commands do not install what the table reports.** ncu prints
  `npm install -g <name>`, which installs the `latest` tag **[external]**, while
  the row shows the highest version, the `-m` target or a `-p` prerelease. After
  a backport the row never clears, and the command may downgrade. ccu has the
  same problem with `-p` and `cargo install <name>`. Emit the exact version.
- **`ccu -g` calls a diverged git install current.** `check_github_repo` accepts
  only `status == "ahead"`. After a force-push GitHub answers `diverged` with a
  positive `ahead_by` **[external]**, which falls into the "0 commits behind,
  known" branch.
- **`ccu -g` trusts stale refs when `git fetch` fails.** `check_local_git_repo`
  discards the fetch result, then counts commits against old remote refs. The
  comment there says this case is unknown; the code reports it as known.
- **Git and path failures in `ccu -g` have no reason.** `check_github_repo`
  returns `None` for a 404, a rate limit and a timeout alike, and nothing
  reaches `errors`.
- **`-g -m` means different things.** ncu and pcu retarget to the installed
  major, each with its own copy of the rule. ccu ignores the flag.
- **`ncu -g` treats a failed `npm list` as no packages installed.** pcu
  separates absent from broken with `SourceOutcome`; ncu should too.
- **`ccu` has two rules for "is resolution redirected".** Without a lock file,
  `installed_versions` looks for `patch` and `replace` in the root manifest;
  with one, only for `patch`, with opposite defaults for an unreadable manifest.
- **`ncu --json -u` discards the update result.** ccu and pcu print the updates
  that could not be applied.

## Considered and left alone

- **The copied concurrency loop in `get_packages`.** Harmless as duplication. It
  moves only because the fetch layer needs to own concurrency.
- **Git indexes unsupported in ccu.** A clear, reported limit.
- **`parse_index_file` refusing unknown schema versions, and duplicate releases
  with conflicting yank flags.** Strict, and errs toward unknown.
- **PyPI treating a release as yanked only when every file is.** A true ecosystem
  difference.
- **npm not being capped by the `latest` tag.** A reasoned product decision. Only
  the leftover tag arithmetic is wrong.
