# Hunt: version-model

Scope: `core/src/version.rs`, `core/src/types.rs`, `core/src/resolver.rs`, followed into every parser, registry client, updater, renderer and `main.rs` that touches them.

Nothing was built or run. Every behaviour below was traced by reading the code path end to end. Where a claim rests on an ecosystem's rules rather than this repo's code, the rule is named so it can be checked.

## Verdict

The model is in the wrong shape, and the right move is a rewrite of it.

`Version` and `VersionSpec` are one type each for three ecosystems that order, match, parse and print versions differently. `core` has no idea which ecosystem it is serving, so it answers every question with a PEP 440 / Cargo / npm blend, and each tool patches the blend at its own edge. The patches have already drifted. The result is not only untidy: **`-u` currently writes constraints that exclude the version it claims to update to**, in all three tools.

Four root causes account for nearly everything here:

| | Root cause | Section |
|---|---|---|
| A | A constraint has no dialect, no source text, and an unchecked rewrite | 1, 2, 3 |
| B | A check result is a bag of correlated `Option`s, bools and a placeholder | 4 |
| C | "What will `-u` write?" has no owner; it is decided in `core`, three updaters and three `main.rs` | 5, 6 |
| D | "What is latest?" has no owner; it is decided in four registry clients | 7 |

## Wrong writes and wrong reports, most serious first

Each is a consequence of a structural finding below, not an isolated slip.

| # | Input | What happens | Cause |
|---|---|---|---|
| 1 | `click!=8.0.0`, locked 8.1.0, latest 8.1.3, `-u` | writes `click!=8.1.3` | 1 |
| 2 | `django<3.0`, locked 2.1.0, newest 2.1.4, `-u` | writes `django<2.1.4` | 1 |
| 3 | `foo>1.0`, latest 1.0.5, `-u` (no lock file needed) | writes `foo>1.0.5`, which nothing published satisfies | 1 |
| 4 | `pandas>=2.0,<2.2`, locked 2.1.4, latest 2.3.0, `-um` | writes `>=2.3.0,<3.0.0`: the user's cap is removed without `-f` | 1 |
| 5 | Cargo `libgit2-sys = ">=0.14, <0.19"`, target `0.18.0+1.9.0`, `-um` | writes `>=0.18.0`: the upper bound is deleted | 2 |
| 6 | npm `"react": "18"`, locked 18.3.0, latest 18.3.1, `-u` | rewrites a major range to the exact pin `18.3.1` | 2 |
| 7 | Same npm range, locked 18.3.0, 18.3.1 and 19.0.0 published | 18.3.1 is never mentioned; the row is a major to 19.0.0 | 2 |
| 8 | Poetry `numpy = "1.24.0"` or `"1.24.*"` | reported `updatable: true`, never written | 3 |
| 9 | Cargo `foo = "0"`, locked 0.8.5, 0.9.0 and 1.2.0 published | 0.9.0 is judged out of range; the row is a major to 1.2.0 | 2 |
| 10 | Cargo `"0.17.0"`, no lock, only `0.17.0+1.8.1` published | a permanent phantom "patch" update that `-u` lists as applied and never changes | 2 |
| 11 | `pcu -p -um`, `foo>=1.0,<1.5`, newest `1.5.0rc1` | writes `>=1.5.0rc1,<1.5`, empty under PEP 440 | 1, 2 |
| 12 | uv.lock fork plus `numpy>=1.20,<2,!=1.24` | the out-of-range 2.x fork is reported as installed | 2 |

1 to 4 affect ccu, pcu and ncu alike (1 is not expressible in Cargo or npm). They can be fixed ahead of any restructure; finding 1 says how.

---

## 1. Rewriting a constraint is total, and has no postcondition

**Kind: axis that should be a type.** `VersionSpec::with_version` returns a `VersionSpec` for every input by keeping the operator and swapping the number. That is right for `^`, `~`, `>=` and `==`. It is wrong by construction for:

- `LessThan` (`<V` excludes V), `GreaterThan` (`>V` excludes V), `NotEqual` (`!=V` is exactly "not V").
- `Maximum`: contains the target, but turns a ceiling the user set at 3.0 into one at 2.1.4.
- `Range`, when the target is past `max`: invents a new ceiling at the next major. The invented ceiling also drops the epoch, so `>=1!2.0,<1!3.0` gains an upper bound of `4.0.0` and becomes empty.
- `Tilde` / `Compatible` / `Wildcard` truncating a pre-release: `~=1.4` to `2.0rc1` gives `~=2.0`, which `2.0rc1` does not satisfy.

`is_rewritable` is the only guard, and it asks whether the *variant* is modelled, not whether the *rewrite* is sound. `UpdateBlocker::NoWritableTarget` exists for "could not express the target in the declaration's own form", but the resolver never produces it for that reason, because `with_version` cannot say no.

**Shape.** `retarget(&self, v) -> Result<Requirement, RetargetRefusal>`, with `retargeted.admits(v)` as an enforced postcondition inside the one constructor. Make the output a distinct type (`WritableRequirement`) that only `retarget` can mint, and have the updaters accept nothing else. Today they accept any `VersionSpec`, and their own tests hand them specs the resolver would never build.

A bound the user wrote is a decision, not a number to advance. `<`, `<=` and `!=` should leave the declaration alone when the target is already admitted, with a distinct "already allowed, nothing to write" outcome. When the target is outside an explicit cap, that should need `-f`.

Related: the write policy never looks at `in_range`. `will_update` filters only by severity, so a minor move *inside* the constraint and a minor move that *breaks* the constraint are treated identically. That is row 4.

## 2. The constraint has no dialect

**Kind: duplicated decision, missing type, wrong home.** The question is *"does this version satisfy this requirement?"* Sites answering it:

- `VersionSpec::satisfies` (`core`), used by the resolver and by pcu's lock-file `Candidates::resolve`.
- `semver::VersionReq::matches` in `ccu/src/parsers/cargo_lock.rs`.
- The series filter layered on top in `DependencyResolver::calculate_in_range`.

**They already disagree inside one ccu run.** The lock reader asks the `semver` crate whether 0.8.5 satisfies `"0"` and gets yes; the resolver then asks `core` about the same requirement and gets no, because `Caret` treats `^0` as `^0.0.0`. The same split exists for `=1.2` (Cargo: any 1.2.x; core: only 1.2.0), `<=1.2` and `>1.2`, and for pre-releases: a ccu test pins that `1.0` does not admit `1.1.0-alpha.1`, while `satisfies` says it does.

The same text means different things per ecosystem, and `core` picks one meaning:

| Text | Cargo | npm | PEP 440 / Poetry | `core` |
|---|---|---|---|---|
| `1.2` | `^1.2` | `1.2.x` | Poetry: `==1.2` | `==1.2` (ccu corrects it by prepending `^`; ncu does not) |
| `>1.2` | `>=1.3.0` | `>=1.3.0` | `>1.2` | `>1.2` |
| `a, b` vs `a b` | comma | space | comma | comma only |
| `1.0.0+x` vs `1.0.0` | same release | same release | different | different |
| `1.0.0-1` | pre-release | pre-release | post-release | pre-release |
| `1.0.0-r1`, `-rev2`, `-post1` | pre-release | pre-release | post-release | **post-release, so offered as stable** |

Points worth spelling out:

- **Two opposite rules on build metadata.** `ccu/src/registry.rs` says in so many words that build metadata is not release identity for Cargo. `Version::cmp` orders by it for everybody. The comment on `Version` argues this can only make a version *visible*; row 10 shows that it also reports releases that do not exist.
- **npm's parser and renderer do not round-trip.** ncu parses with core's comma grammar and renders with npm's space grammar. `>=1.0.0 <2.0.0`, the normal npm form, never becomes `Range`; only the comma form does.
- **Clause order is load-bearing.** `>=1,<2` is a `Range`; `<2,>=1` is `Complex`, shown to the user as "could not be modelled".
- **"Cannot evaluate" is returned as "does not satisfy".** `satisfies` gives `false` for `Complex`. `Candidates::resolve` reads that as "no candidate is in range" and falls back to the highest fork (row 12). It should be a three-way answer.
- **`parse` fails two ways for one fact.** An unmodelled spec is `Ok(Complex)` or `Err`, depending on whether it starts with a known operator. Five callers repair that with the same `unwrap_or_else(Complex)` (`cargo_toml`, `package_json`, `pep508`, `conda`, `pyproject`); the sixth, `add_root_spec`, drops the constraint. The comment on `classify_specifier` states that `parse` never fails, which is not true. Parsing should be infallible.

Rendering is likewise decided in four places: `Display` (PEP 440, presented as neutral), `to_cargo_string` in `core`, `to_npm_string` in ncu, and a `replace("==", "=")` for conda in pcu's updater. ccu then post-processes by cutting the *rendered string* at the first `+`, which is row 5: in a range the first `+` sits before the comma. Machine callers see the wrong dialect too. ncu's JSON says `"spec": "==4.18.2"` for a package.json that says `4.18.2`, and `target_spec` is a string npm would reject.

**Precision and series are stringly or scattered.**

- A `Version` is used both for a published release and for a partial bound (`1.2`). "How many segments were written" is recovered by re-parsing `original` in `declared_precision`, by `prefix.split('.').count()` in two `Wildcard` arms, and is also sitting in `release.len()`. All clamp at three, so `~=1.4.5.0` and `==1.2.3.4.*` are matched too widely.
- `VersionSpec` derives `PartialEq` over that, so `~=1.4 == ~=1.4.0` holds although they are different constraints. No production code compares specs today; it is a trap.
- "Same release series" is answered separately in the `Caret`, `Tilde`, `Compatible` and `Wildcard` arms, `calculate_in_range`, the `-g -m` filters in ncu's and pcu's `main.rs`, `uv_python.rs` (a `"3.11"` string) and `python.rs` (another). Only `calculate_severity` includes the epoch. So `==1.*` matches `1!1.5`, and `pcu -g -m` can offer an epoch jump, which severity calls major. `Version::same_major` and `same_minor` exist for this and have no callers.

**"Is this move compatible?" has two answers.** `Caret` says `0.8` to `0.9` and `0.0.3` to `0.0.4` leave the range. `calculate_severity` calls them minor and patch, so plain `ccu -u` writes the second. Size and compatibility may deliberately be separate, but the policy should then take both, in one place.

**Shape.** Do not add a `Dialect` flag to `VersionSpec`; that keeps the blend and adds a branch to each arm. Make the ecosystem a parameter:

```rust
trait Ecosystem {
    type Version: Ord + Clone + Display;
    type Requirement;                 // owns its source text; Display returns it
    fn parse(raw: &str) -> Self::Requirement;                       // infallible
    fn admits(r: &Self::Requirement, v: &Self::Version) -> Admits;  // Yes / No / CannotTell
    fn floor(r: &Self::Requirement) -> Option<Self::Version>;
    fn retarget(r: &Self::Requirement, v: &Self::Version) -> Result<Writable<Self>, Refusal>;
    fn jump(from: &Self::Version, to: &Self::Version) -> Option<Jump>; // size + compatibility
}
```

- ccu: `semver::Version` and `VersionReq`. The dependency is already there and already trusted for the harder question.
- pcu: PEP 440 proper. Evaluate `pep440_rs` before keeping the hand-written one; Poetry's `^`, `~` and bare forms are a second requirement dialect on the same version type.
- ncu: node-semver ranges, including x-ranges, spaces, hyphens and `||`. Those are currently `Complex`, so a large share of real package.json ranges has no in-range answer.

`core` keeps what is really shared: comparing installed to available, choosing a target, the write policy, the outcome type, rendering. The resolver shrinks to a generic function. `version.rs` leaves `core`.

## 3. The text the user wrote is thrown away, then rebuilt

**Kind: missing type, state split from behaviour.** `Dependency` carries the parsed spec but not its source text. Each tool needs that text and gets it its own way:

- ccu wraps `Dependency` in `Declaration { requirement, .. }`.
- ncu re-reads every package.json in `main.rs` into a `HashMap<PathBuf, Value>` and digs the string out again in `LockSource::installed`.
- pcu has it in `pep508::Requirement::specifier`, discards it in `version_spec()`, and then searches the file for `version_spec.to_string()`.

The last one is row 8. `Display` is not the source text: Poetry's `"1.24.0"` is looked up as `"==1.24.0"`, and `numpy >= 1.0, < 2.0` as `>=1.0,<2.0`. Both miss. A test pins the second miss as expected. Every pcu spec with whitespace, and every bare Poetry pin, is permanently unwritable while JSON says `updatable: true`.

Meanwhile `Dependency::original_line`, documented as "for updating", is filled by every parser and read by no production code.

**Shape.** The requirement type owns its raw text (section 2), and the declaration owns a typed location the updater can splice:

- `section: Option<String>` is a grammar encoded in a string. ccu writes `target.cfg(unix).dependencies` and its updater parses it back by prefix and suffix; pcu uses `dependencies.pip` as a registry marker.
- `None` means "sweep every section", in both ccu's and ncu's updaters. That directly contradicts "`-u` changes only the declarations it checked". No ccu or ncu parser produces `None`; only tests do. An associated `Location` type per tool removes the branch.
- `line_number: Option<usize>` is one-based and converted with `saturating_sub(1)`.

**Which registry owns this?** is also split. `registry: Option<String>` holds a config alias, or the magic string `"<unsupported registry>"` minted by `DeclaredSource::identity`. ccu has the real answer in `DeclaredSource` and `RegistryId`. pcu infers it from a filename plus a section string (`is_conda_channel_dependency`). ncu has `UncheckedClass`. Two aliases of one index share one lookup but count as two crates in the output. One `PackageSource` on the declaration, minted by the parser, replaces all of them.

**Declaration identity** is a joined string in ccu (`name|file|line`), a tuple in ncu, and `(name, section, spec)` in pcu's pyproject parser. pcu's is wrong: two entries with equal specs under different markers or extras (`uvicorn>=0.20`, `uvicorn[standard]>=0.20`) collapse to one, so `-u` updates one line and leaves the other stale. With a typed location, identity is the location.

## 4. `DependencyCheck` is several types in one struct

**Kind: axis that should be a type.** The struct has twelve public fields, most of whose combinations are meaningless. The real states are:

1. the registry never answered (`check_failed: true`, `latest` = installed, else the declared version, else `0.0.0`);
2. up to date (`target: None`);
3. behind, with a baseline (severity present);
4. baseline unknown (`target = latest`, severity absent, spec absent).

Costs already paid:

- `latest` is a `Version` that must not be read. `reported_latest`, `has_newer_available`, `update_blocker`, the renderer, the hand-written `Serialize` and three copies of `retarget_forced` each carry a guard.
- `has_update()` is true in state 4, so "unknown" is indistinguishable from "behind" unless the caller also checks severity.
- `updatable: true` is emitted for up-to-date rows and for failed lookups. A JSON consumer cannot filter on it.
- A lock-less `<3.0` has no baseline, so it targets absolute latest (ignoring the `in_range` beside it, against the field's own doc) and blames "no target could be expressed in this declaration's own syntax", which is false. It is a missing baseline.
- A failed check carries no reason. The `FetchError` goes to a separate `errors` array that consumers must join by name. ccu even constructs a `FetchError` ("no answer from crates.io") in the resolve loop and discards it in the next `match`.
- Over 20 test sites write the struct literally, producing states the resolver cannot. ccu's updater tests build `Pinned` for bare Cargo versions, so they exercise `=1.0.200` writes, not the caret writes ccu performs.

**Shape.**

```rust
struct Check<E> { declaration: Declaration<E>, installed: Installed<E>, outcome: Outcome<E> }
enum Outcome<E> {
    Current { latest: Release<E> },
    Behind(Update<E>),                       // from, target, latest, jump, write: Result<Writable, Refusal>
    NoBaseline { latest: Release<E>, why: NoBaseline },
    LookupFailed(FetchError),
    NotChecked(NotCheckedReason),
}
```

`NotChecked` belongs here as well. It is currently `NotChecked` in ccu, `Unchecked` in ncu and a `&[&Dependency]` in pcu, with three copies of the `registry_unsupported` tag and three different JSON shapes.

The global modes repeat the same mistake three times. ccu and ncu have `latest_version: Option`; pcu has `latest: Version`, filled with the installed version on failure, **and emits that placeholder in JSON**, which project mode takes care never to do. pcu's global JSON also lacks the `severity` the other two add. `has_update` is a stored bool decided in `main.rs`, next to a severity derived from the same pair.

### `Installed` still has two holes

- **`impl From<Option<Version>> for Installed`** mints `Declared` ("nothing was ever locked") from a bare `None`. pcu uses it with a lock file *present*, so an absent, unreadable or VCS-pinned entry becomes "compare against the declared floor", the exact case `Unknown` was created for. pcu also turns "highest of all forks" into `Locked`. The ecosystems do not justify the difference: ccu and ncu return `Unknown` in the equivalent cases. Delete the `From` impl and make pcu answer per declaration.
- **`Unknown(String)`** flattens a typed reason into prose. ncu has a good enum (`Resolution`) and converts it to a sentence on the way into `core`. Two visible effects:
  - ccu's `installed_versions` compares `Installed` values for agreement, and the reasons name the consuming package. Two members that are both merely missing from Cargo.lock compare unequal, and are reported as "workspace members disagree about this declaration". The reasons are then joined in `HashSet` order, so the message changes between runs, JSON included.
  - `UpdateBlocker::UnknownInstalled` tells everyone the version "could not be read from the lock file" and to reinstall, including when there is no lock file or the cause is a `[patch]` or a yarn peer.

## 5. "What will `-u` write?" is decided in seven places

**Kind: duplicated decision. This is the clearest case in the scope.**

| Site | Adds |
|---|---|
| `DependencyCheck::will_update` | force / severity / rewritable. Its doc says it "mirrors the filtering in each crate's `FileUpdater`" |
| ccu `apply_updates` | the same `match`, then strips `+...` |
| ncu `apply_updates` | the same `match`, then requires `to_npm_string` to succeed |
| pcu `apply_updates` | the same `match`, then requires a line number and a text match |
| `retarget_forced` in ccu, ncu, pcu `main.rs` | re-derives what `--force` will write, for display |

They disagree now. A row can be `will_update` = true, listed under "Dependencies updated:", and not written: pcu when the text is not found (section 3), ncu when the spec has no npm rendering (`~=1.2.3`, which node-semver accepts). `update_blocker` inherits the error, since it is defined through `will_update`.

What happens *after* a miss is also decided per tool: ccu and pcu return `not_applied` lists of different shapes, ncu has none and discards the result entirely under `--json`. ccu writes before it prints "Dependencies updated:" and explains why that order matters; ncu and pcu print first. No tool reports applied writes in JSON, and `-uf --json` emits the un-forced `target`, so the JSON names a different version from the one just written.

**Shape.** Three steps with one owner in `core`:

1. `plan(checks, policy) -> Vec<PlannedWrite>`: the only place that applies policy.
2. Each tool implements `apply(&PlannedWrite) -> WriteOutcome` (`Written`, `AlreadySo`, `Missed(reason)`): the only ecosystem-specific part.
3. The table, the counts and JSON are rendered from the outcomes.

`policy` is an enum, `UpTo::{Patch, Minor, Latest}`. Today it is two adjacent bools, `(include_minor, force)`, passed positionally through `will_update` and three `apply_updates`. They can be swapped silently, and one of the four combinations is redundant. Global mode re-derives the same precedence as `args.minor && !args.force`.

## 6. Row selection is decided in `core`, and again before `core`

**Kind: duplicated decision, already diverged.** `TableRenderer::render_deduped` keys on name, registry, "from" cell, target and blocker, specifically so that a row with an unknown installed version cannot vanish into a known one. Its doc says a caller that dedups first is "correct too, just redundant".

ccu and pcu do dedup first, on `(name, target)`. So:

- ccu: member A unknown (`? -> 1.0.5`) and member B locked (`1.0.2 -> 1.0.5`) print one row, whichever came first. The unknown state is hidden, which is what the core key was written to prevent.
- pcu, no lock file: `==2.0` in one file and `==2.1` in another, both going to 2.3, print one row.

ncu does not pre-dedup and is right. The "skipped" and "blocked" counts are also copied three times, with ccu keying by registry and name and the others by name alone. Filtering, dedup, counts and the closing hints should be one `core` report built from the plan in section 5. The "do not pre-dedup" rule cannot be left to callers.

Severity labels are similarly re-mapped in all three `GlobalTableRenderer`s, although `TableRenderer::format_severity` is public. The uv Python table labels anything that is not a patch "minor".

## 7. "What is the latest release?" is decided in four clients

**Kind: duplicated decision with no home.** `PackageInfo` is a plain struct with public fields, so each client repeats: parse, drop yanked, sort, filter pre-releases, pick latest, classify emptiness. Sites: `cratesio::build_package_info`, `registry::parse_index_file`, `npm::build_package_info`, `pypi::build_package_info`.

Disagreements, the first three between two clients of the *same* ecosystem:

- **An unreadable version.** The sparse client fails the lookup, because "an unreadable newest release must not leave an older one reported as latest". The crates.io client warns on stderr, skips it, and reports the older one as latest. npm and PyPI also skip. PyPI has genuine legacy junk, so a different answer may be right there; for crates.io it is not.
- **Only pre-releases exist.** crates.io says `no_stable_versions`; the sparse client says `no_usable_versions`.
- **HTTP 429.** crates.io says `rate_limited` (transient); the sparse client has its own status mapping and says `http_status` (not transient). Its `config.json` timeout is `network` rather than `timeout`.

**Shape.** `Releases::new(Vec<Release>, PrereleasePolicy) -> Result<Releases, NoRelease>` in `core`, private fields, non-empty by construction. `latest()` is then derived, not stored next to the list it must agree with. `Release { version, published_at }` replaces `published_at: HashMap<String, String>`, keyed by spelling, which loses the date whenever the lock file and the registry spell a version differently (`1.2` and `1.2.0`).

`FetchErrorKind`, `FetchError`, `classify_status`, `classify_transport` and the JSON tags are three copies that a machine contract depends on staying equal. They belong in `core` too; the enum and tags need no HTTP dependency.

In npm, `dist-tags.latest` no longer affects the result: the code takes the larger of the tag and the newest published version, and the tag is normally one of those versions.

## 8. Where things should live

`core` mixes a version grammar for three ecosystems, update policy, CLI prose, JSON layout and terminal rendering. `types.rs` alone holds a parsed declaration, a registry answer, a policy filter, sentences that mention `-u` and `--force`, and a hand-written serializer. Proposed layout:

```
core/
  ecosystem.rs    the trait in section 2, Jump, Admits, Refusal
  declaration.rs  Declaration, PackageSource, identity
  installed.rs    Installed, UnknownReason
  releases.rs     Release, Releases, FetchError(Kind)
  check.rs        Check, Outcome, resolve()
  plan.rs         UpTo, PlannedWrite, WriteOutcome
  report/         one report model; table and JSON are two renderings of it
ccu/ ncu/ pcu/
  version.rs      that ecosystem's Version and Requirement
  ...             parsers, lock lookup, client, apply()
```

- `DependencyResolver` is a stateless unit struct. Half its users (global modes, `uv_python`) only want `calculate_severity`, which concerns two versions and belongs with them.
- The bulk of each `main.rs` after parsing (counts, dedup, retargeting, hints, JSON envelope) is the same program with different nouns. It exists three times because `core` stops at `DependencyCheck`.
- Tests follow the accident: because the struct is public and literal, each crate tests its updater against invented checks. With private constructors, tests would go manifest text -> resolve -> plan -> written text. The invariants that would have caught rows 1 to 8 are two lines each, per dialect: *after `-u`, the requirement admits the reported target*, and *re-reading the manifest shows the planned requirement*.

**Order of work.** Each step stands alone.

1. Make `with_version` fallible with the postcondition. Stop rewriting `<`, `<=`, `!=`, `>`. Stops the bad writes now.
2. Keep the raw text on the requirement. Fixes pcu's unwritable rows and removes ncu's manifest re-read.
3. `plan` / `apply` / outcomes, and the `UpTo` enum. Deletes three filters and three `retarget_forced`.
4. `Outcome` enum and typed unknown reasons. Delete `From<Option<Version>>`.
5. `Releases` and shared `FetchError`.
6. Per-ecosystem versions and requirements, ccu first. The largest step, and the one that makes "a reported version is true" hold for partial, zero-major and pre-release requirements.

Doing 6 first is also reasonable if the rest is to be rewritten anyway; it changes the signatures 1 to 4 would introduce.

## Considered and left alone

- `Installed::current` / `floor_version`: one owner, used everywhere. Good.
- The major-series rule for unbounded `>=` in `calculate_in_range`: a different question from `satisfies`, as its comment says. Only its epoch-blindness is a problem.
- `calculate_severity` deciding "is it newer" through `Ord`, and the global modes delegating to it: the right pattern.
- The per-format lock lookups in ncu and ccu: the ecosystems differ, and so should the answers.

## Other things noticed

Bugs:

- **pcu, pipx fallback reads the wrong version.** `get_pipx_package_version` matches dist-info directories by `starts_with(name)`, so the `poetry` venv can report `poetry_core`'s version, depending on directory order.
- **pcu has a second name normalization.** `global.rs` uses `to_lowercase().replace('-', "_")` in three places, while `pep508::normalize_name` documents itself as the only copy. Dotted names already differ. A `PackageName` newtype would settle it.
- **Python versions sorted as strings.** pip `--user` discovery claims newest-first but ranks `python3.9` above `python3.11`, and the first one seen wins. The uv Python table sorts series the same way.
- **`-g -m` commands ignore the cap.** ncu and pcu show the newest release in the installed major, then print `npm install -g pkg` / `pip install --upgrade`, which installs the newest of all. ccu ignores `-m` in global mode.
- **`ccu -g` checks private crates against crates.io.** Any `registry+` source is treated as crates.io, the mistake project mode was careful to remove; `sparse+` installs are dropped silently. It also reads `$HOME/.cargo`, while `registry.rs` honours `CARGO_HOME`.
- **`ncu -u` narrows peer ranges.** `peerDependencies` rows are planned like any other, so `^18.0.0` becomes `^18.3.1` for every consumer of the package.
- **PEP 440 pre-release spellings.** `c`, `pre` and `preview` are all spellings of `rc`, but `marker_rank` puts them below it, so `1.0pre2 < 1.0rc1`.
- **PEP 440 ordered comparisons.** `<=` and `>` should ignore a candidate's local segment, as `==` already does here; `>1.0` should also not match `1.0.post1`.

Dead code:

- No production callers: `Dependency::original_line`, `PackageInfo::latest_stable`, `VersionSpec::version_string`, `Version::{same_major, same_minor, is_postrelease}`, `FetchErrorKind::is_transient`, `Wildcard::pattern`. `VersionError::InvalidSpecifier` is never constructed.
- pcu's conda `=` rewriting is unreachable: conda-channel dependencies are removed before anything is resolved. Comments in `conda.rs` still justify parsing choices by it.
- `examples/test_conda_parser.rs` sits at the root of a virtual workspace, so it belongs to no package and is never compiled.
