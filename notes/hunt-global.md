# Hunt: global checks and Python toolchains

Scope: `ccu/src/global.rs`, `ncu/src/global.rs`, `pcu/src/global.rs`, `pcu/src/uv_python.rs`, `pcu/src/python.rs`, plus the `main.rs` and `output.rs` code that runs and renders them.

## Verdict

Global mode needs a rewrite, not a tidy-up. Project mode now has types for "what is installed", "which registry owns this" and "could not be established". Global mode has none of them: it carries a `Version`, some booleans and some `Option`s, and it answers those questions again in three `main.rs` files, three renderers and three command generators. Many of those answers already disagree, and several print false statements today.

The worst, by what they do to a user:

| # | What happens today | Root cause |
|---|---|---|
| 1 | With the registry unreachable, all three tools print "All packages up to date." | "Is this row unknown?" is decided per renderer (D1) |
| 2 | `ccu -g` leaves out path installs that are workspace members. That includes `ccu`, `pcu` and `ncu` as installed from this repo. | Discovery has no "found but not checkable" outcome (D2, T2) |
| 3 | Upgrade commands do not install the version the row shows. `ncu -g -m` hides a major update and then prints a command that installs it. | Commands never see the target (D4) |
| 4 | An installed private, git or local package is compared with the public package of the same name, and the printed command replaces it with that package. | Origin is missing or collapsed (D3) |
| 5 | `ccu -g` offline reports path installs as current, from a stale remote ref | The `git fetch` result is discarded (D5) |
| 6 | `ncu -g` reports "No globally installed npm packages found." whenever `npm list` exits non-zero | No outcome type for discovery (D2) |
| 7 | `pcu`'s pipx fallback can report the version of a different distribution | A second, weaker name rule (D7) |

What I checked: almost everything below comes from reading the code. I also read this machine's `.crates.toml` and ran `npm list -g`. I was not permitted to run `uv`, so claims about its output or behaviour are marked **[uv unverified]**. Other claims about external tools that I did not run are marked **[unverified]**.

## The target shape

Three pieces. Most findings below are symptoms of one of them being missing.

**A. `core` owns the result of a global check.** Discovery and command syntax stay in each tool, because the ecosystems really do differ there. What a result can be does not differ.

```rust
/// What one discovery source produced. pcu has a private version of this already.
pub enum Discovery<T> { Found(Vec<T>), Absent, Failed(DiscoveryFailure) }

/// What is known about one installed thing.
pub enum Verdict {
    Current { latest: Version },
    Outdated(Release),          // private fields; only built by comparing versions
    SourceDrift(SourceDrift),   // git and path installs: commits behind, dirty tree
    NotChecked(Reason),         // found, but no registry we query owns it
    Unknown(CheckFailure),      // we asked and got no answer; typed kind
}
```

`Outdated` holds target, absolute latest and severity together, so "update with no severity" and "failed check with an update" cannot be built. One `Serialize`, one `needs_attention()` for renderers, and one command generator input.

**B. Each tool has an `Origin` enum whose variants carry their own data.** For ccu: `CratesIo`, `Registry(..)`, `Git { remote, reference, commit }`, `Path(PathBuf)`. For pcu: `UvTool`, `Pipx`, `PipUser { python: PythonSeries }`, each saying whether the package came from PyPI. For ncu: registry or linked/other. Only a registry origin can be sent to a registry client.

**C. Python release data becomes one value that cannot exist without a baseline.** `PythonReleases::from_listing(..) -> Result<PythonReleases, PythonReleasesError>`, with `newest_in(series)` and `newest()`. The project header and the global table both ask it.

Then `run_global_mode` moves out of each binary into the library as `check(..) -> GlobalReport`, and `main.rs` only picks JSON or table.

## 1. Decisions made in more than one place

### D1. Is this row known to be up to date?

| Site | Failed lookup |
|---|---|
| `core::TableRenderer::render` | listed as "could not check" |
| ccu `render_commits_group` | listed as "could not check" |
| ccu `render_registry_group` | filtered out |
| ncu `render_group_or_uptodate` | filtered out |
| pcu `render_group_or_uptodate` | filtered out |

**Already disagrees.** The last three filter on `has_update` alone. If every lookup in a group failed, they print "All packages up to date." The failure list follows later, contradicting it. ccu's commits renderer has a comment explaining exactly why the filter is wrong, a few lines below the registry renderer that has it.

`generate_upgrade_commands` is another answer: ccu also offers a command for a dirty path install whose `has_update` is false. So the JSON says no update where the human output prints a command.

**Owner:** `Verdict::needs_attention()` in `core`. "Up to date" is printed only when every row is `Current`.

### D2. Is this source absent, broken, or empty?

| Site | Not installed | Installed but failing |
|---|---|---|
| pcu `SourceOutcome` | silent | reported |
| pcu `UvPythonError`, as used by global `main.rs` | reported as an error | reported |
| pcu `python.rs` header | "latest unknown: ..." | "latest unknown: ..." |
| ncu `discover_npm_packages` | silent | **silent** |
| ccu `discover` | silent | aborts the run |

**Already disagrees, even inside pcu.**

- `UvPythonError::NotInstalled` is documented as benign and not to be shown. `run_global_mode` converts every error to text and shows it. On a machine without `uv`, pcu prints "Some sources could not be checked: uv python list: `uv` is not installed", while `print_tool_errors` documents a missing `uv` as silent.
- `npm list -g` exits non-zero for dependency-tree problems such as an invalid peer dependency, while still printing the full list **[unverified]**. ncu drops the output on any non-zero exit, and `unwrap_or_default()` drops parse errors too.

The same question exists per record, and the answer everywhere is "drop it": an unreadable version, a missing `[v1]` table, a missing `venvs` key. `parse_uv_tool_list` and `parse_uv_python_list` return `Result` but can never fail, so the "unparseable" branch for `uv tool list` is dead and a changed output format reads as a clean machine.

ccu's path installs are the worst case. `parse_crate_key` requires `path.join(".git")`, but Cargo records the **member** directory and `.git` sits at the workspace root. The path is also a URL that is never percent-decoded. This machine's `.crates.toml` has 24 path installs. Eleven are recorded in subdirectories that look like workspace members, and one more has a percent-encoded path. I confirmed the missing `.git` for this repo's three members and inferred the rest from their paths. All are omitted without a word.

**Owner:** `Discovery<T>` in `core`, promoted from pcu's private `SourceOutcome`. Records that were found but not understood become `NotChecked` or `Unknown` rows. For paths, ask `git rev-parse --show-toplevel` instead of probing for `.git`.

### D3. Does the registry we query own this package?

| Site | Answer |
|---|---|
| ccu `CargoLock` (`Expected`, `CRATES_IO`) | exact source identity |
| ccu `DeclaredSource` / `RegistryId` | exact, no fallback to crates.io |
| ncu `classify_specifier` / `UncheckedClass` | allow-list, rest reported as unchecked |
| pcu `is_conda_channel_dependency` | excluded and reported |
| ccu `parse_crate_key` | any `registry+` source is crates.io; `sparse+` is dropped |
| ncu global | always npmjs |
| pcu global | always PyPI |

**Already disagrees: project mode answers carefully and global mode does not ask.**

- A crate installed from a private git-index registry is compared with the crates.io crate of that name. The command is `cargo install NAME`, which installs the public one. That is the dependency-confusion shape.
- A crate from a private sparse registry is missing from the report.
- `uv tool install` from git or a path, `pipx install` from a URL, `pip install --user` from git, and `npm link` packages are all compared with the public registry. The records do say: PEP 610 `direct_url.json`, pipx's `package_or_url`, uv's tool receipt, and npm's `resolved` field **[unverified for pipx, uv and npm]**.

**Owner:** one Cargo source parser in ccu, used by `.crates.toml` and `Cargo.lock` alike, producing the `Origin` enum. `CRATES_IO`, `is_registry_source`, `strip_fragment` and `parse_crate_key` each hold part of it today. ncu and pcu need an `Origin` of their own.

### D4. Which version will the upgrade install?

The row answers with a target. The command answers with whatever the package manager defaults to. `generate_upgrade_commands` ignores the target in all three tools.

| Case | Row says | Command does |
|---|---|---|
| `ncu -g -m` | newest in the installed major | `npm install -g NAME` takes the `latest` tag, crossing the major |
| `ncu -g`, `latest` tag behind the highest release | the highest release (deliberate in `npm.rs`) | installs the tag, so the row never clears |
| `ccu -g -p` | a pre-release | `cargo install NAME` picks stable |
| `pcu -g -m` | newest in the major | `uv tool upgrade --all`, `pipx upgrade-all` and `pip --upgrade` have no such cap |
| `pcu -g`, any uv or pipx row | the packages listed | upgrades **every** tool, including ones that failed the check |

The last row breaks, in printed form, the promise that only checked declarations change.

More Cargo cases: `cargo install --git URL` omits the crate name, which fails for a repository with several binary packages **[unverified]**. Reinstalling by name also loses the original feature selection, which `.crates2.json` records **[unverified]**.

**Owner:** commands are built from `Outdated`, and name the package and target: `npm install -g NAME@5.6.3`, `cargo install NAME@0.27.0`, `pip install --user NAME==2.32.3`. Where a manager cannot reach the target, emit advice, not a command. The test to write is "every command names a package and a version that appear in the report".

### D5. Is this source install behind?

Git, path and registry installs each represent "not determined" differently: `GitStatus::unknown`, `PathStatus::unknown`, a missing map entry, and `GlobalCheck::check_failed`. `main.rs` translates between them in six arms. **They disagree in the JSON:** a git check that failed emits `commits_behind: 0` and `latest_hash` set to the *installed* hash, while a check that never ran emits `null` for both.

False "up to date" results in this area:

- **Offline path installs.** `check_local_git_repo` discards the result of `git fetch`, then counts against the old remote ref. Its comment says a failed fetch makes the row unknown; the code only does that when `rev-list` fails. Setting `GIT_SSH_COMMAND` also replaces the user's own SSH command, which makes a silent fetch failure more likely.
- **Rewritten history.** `check_github_repo` treats every status except `"ahead"` as current. GitHub's `"diverged"` means upstream has commits the install lacks.
- **Pulled but not reinstalled.** For path installs, the check compares the checkout with its upstream. Nothing compares the installed binary with the checkout. After `git pull` with no reinstall, the row says up to date. Cargo records no commit for path installs, so this is *unknown*, and the report should claim only what it knows about the checkout.
- **A failed `git status`** reads as a clean tree.

Installs made with `--branch`, `--tag` or `--rev` are recorded with a query string **[unverified]**. `parse_github_url` keeps it inside the repo name, so these always say "could not check". Simply stripping the query would be worse: a tag-pinned install would then be compared with `HEAD`, and the command would move it off its tag. The reference has to be a field.

**Owner:** a `source_repo.rs` in ccu that returns a verdict for git remotes and checkouts.

### D6. What counts as the same release series, and what may be recommended?

**Staying within a major** is answered by identical blocks in the ncu and pcu `run_global_mode`, by `DependencyResolver::calculate_in_range`, and by `Version::same_major`, which has no callers. ccu accepts `-m` in global mode and ignores it.

**The blocks disagree with `calculate_severity`,** which calls an epoch change major. `v.major == installed.major` does not look at the epoch, so from `1.9`, `pcu -g -m` can offer `1!1.0` as in-major and then label it MAJOR.

Both blocks also fall back to the installed version when the major has no releases, which reports a registry answer nobody gave.

**The Python series** (`major.minor`) is formatted by hand in five places across `uv_python.rs`, `python.rs` and `python_header`.

**Whether a pre-release may be recommended** is decided by the registry clients from `--pre-release`. The Python toolchain code never receives the flag, so the header can advertise an alpha of the next Python if uv lists one **[uv unverified]**.

**Owner:** `PackageInfo::target_for(installed, cap)` in `core`, where the cap is an enum built once from the flags, and the candidate filter uses `calculate_severity`. `PythonSeries` in pcu.

### D7. Are these two Python names the same distribution?

`pep508::normalize_name` says it is the only copy of the rule and must stay so. `pcu/src/global.rs` has a weaker copy in two places (`to_lowercase().replace('-', "_")`), which ignores dots and separator runs. Those two disagree with it on `zope.interface`.

`get_pipx_package_version` also matches by **prefix**. Looking for `poetry`, it accepts `poetry_core-1.9.0.dist-info` if the directory listing yields that first, and reports Poetry at poetry-core's version. This affects only the fallback used when `pipx list` fails.

**Owner:** `normalize_name`, with an exact comparison against the parsed dist-info name. Better, a `DistName` type that can only be built through it.

### D8. What is the newest Python in this series?

`UvPythonDiscovery::checks_from_versions` and `python.rs::latest_from_listing` each apply the "no download rows" guard and each compute the maximum. A comment says they are kept the same on purpose, and each has its own test. That is two copies held in step.

The guard is also weaker than it looks in both. It tests `!is_installed`, which is true for a download row **and** for a row whose second column was not recognised. One unrecognised row therefore counts as proof that uv listed downloads. The existing `some-marker` test builds exactly such a row.

**Owner:** `PythonReleases` (piece C). Rows become `Installed(path)`, `Downloadable` or `Unrecognised`, and only `Downloadable` proves a baseline.

### D9. Where is Cargo's home?

`registry.rs::config_files` honours `CARGO_HOME`. `ccu/src/global.rs` uses `$HOME/.cargo` only. **Already disagrees:** with `CARGO_HOME` set, `ccu -g` can print "No globally installed cargo crates found." Cargo's install root can also come from `CARGO_INSTALL_ROOT` or `install.root`. `.filter(|p| p.exists())` adds to it by turning a permission error into an empty machine.

**Owner:** one `cargo_home.rs` in ccu with `cargo_home()` and `install_root()`.

### D10. Why did a remote lookup fail?

`FetchErrorKind` and its classifiers exist three times, once per registry client. Sparse registries classify on their own, and **disagree**: a 429 is `rate_limited` from crates.io and `http_status` from `SparseClient::check_one`. GitHub checks keep no reason at all: `check_github_repo` turns a rate limit, a 404 and a bad body into `None`. The JSON row then says `check_failed` with nothing in `errors`.

**Owner:** one `FetchErrorKind`, with `from_status` and `from_transport`, in `core`. The GitHub check uses it too.

## 2. Axes that should be types

### T1. `GlobalCheck`: three structs with impossible states

`has_update`, `check_failed`, an optional or placeholder latest, and, for ccu, three more fields that apply to some sources only. A ccu test constructs a failed check that has an update. `update_severity` exists three times to guard against such values.

The wire shape has drifted too, under the same `schema_version`:

| | ccu | ncu | pcu |
|---|---|---|---|
| field | `latest_version` | `latest_version` | `latest` |
| failed lookup | `null` | `null` | **the installed version** |
| `severity` | yes | yes | absent |

Under `-m`, ncu's `latest_version` and pcu's `latest` hold the capped target, not the latest. `DependencyCheck` already keeps `target` and `latest` apart. **Fix:** `Verdict`.

### T2. `installed_version: Version` forces silent omission

The field cannot say "installed, version unreadable", so every parser drops such a package. This is what `Installed` fixed for project mode. `Installed` itself does not fit, because its `Declared` state means nothing here; a verdict of `Unknown` with the raw text does.

### T3. Origin as an enum plus loose `Option`s

- ccu: `source` with `git_url`, `git_hash`, `local_path`. `check_git_updates` skips a git package missing either of the first two, although its doc says every git package gets an entry.
- pcu: `python_version: Option<String>`, set only for pip. Two sites fall back to `"unknown"`, which could produce `pythonunknown -m pip`.
- Results are joined back to packages by **name** (`HashMap<String, GitStatus>`, `HashMap<String, PathStatus>`). Cargo can hold two installs of one crate name from different sources if their binaries differ **[unverified]**; one then gets the other's status. Return the verdict with the package and the join disappears.

### T4. Python versions as strings

`discover_pip_user_packages` sorts directory names as text to put newer Pythons first. `python3.9` sorts above `python3.12`. Because packages are then deduplicated across Pythons, the older interpreter's copy is reported and the newer one's is **hidden**.

The deduplication is itself wrong: each interpreter has its own site-packages, so the same package under two Pythons is two installs and two upgrades. The key should be (series, name). `UvPythonTableRenderer` also sorts `series` as text, undoing the version sort from `checks_from_versions`. **Fix:** an ordered `PythonSeries`.

### T5. `PythonInfo`: three options that only make sense together

`latest`, `latest_overall` and `latest_unknown_reason` are really one answer: not asked, unknown (why), or known (in series, overall). `fetch_latest_python_versions` returns a bare `(Option<Version>, Option<Version>)`, whose halves can be swapped, and turns a typed `UvPythonError` into a `String`.

The interpreter's implementation is not recorded either. A PyPy virtualenv prints `Python 3.10.x` and is compared with CPython releases.

### T6. Commands as strings

ccu returns `Vec<String>`, and uses it for things that are not commands: a dirty-and-behind install prints `$ cd /p  # 3 commit(s) behind ...`, which runs as a bare `cd`. pcu has `UpgradeCommand::{Command, Comment}` for this. Paths are not quoted, so a path with a space breaks the command.

No tool includes upgrade commands in its JSON, so a machine caller cannot get them at all. **Fix:** a `core` type with program, arguments and working directory, plus an advice variant; quote once, when rendering.

### T7. Failures that are only prose

- pcu's `DiscoveryOutcome::errors` is `Vec<String>` and becomes `{"message": ...}`, with no `kind` and no source, beside entries that have both. `UvPythonError` is typed and gets flattened into the same list.
- GitHub and local-git failures reach no list (D10).
- `latest_hash` can be the literal string `"unknown"`.

## 3. Structure

### S1. Global mode's logic lives in the binaries

`run_global_mode` in each `main.rs` does discovery, lookup, the `-m` policy, the comparison, row construction, rendering and commands. The library `global.rs` files hold discovery and formatting, which are the two ends, and nothing tests the middle. That is where D1, D4, D5 and D6 live. Move it into the library as `check(..) -> GlobalReport`, with registry answers passed in so it can be tested from fixtures.

**A live bug from this shape:** when pcu finds no packages it returns early. The JSON branch includes uv-managed Pythons, and the human branch does not, so a user with Pythons but no tools never sees the Python table.

### S2. `ccu/src/global.rs` does four jobs

It reads Cargo's install record, talks to GitHub, drives git in local checkouts, and writes shell commands. Suggested split:

```
ccu/src/cargo_home.rs        # D9
ccu/src/source.rs            # Cargo source identity, shared with cargo_lock.rs
ccu/src/global/installed.rs  # .crates.toml to installed crates
ccu/src/global/github.rs     # remote comparison
ccu/src/global/checkout.rs   # local git
ccu/src/global/upgrade.rs    # commands
```

### S3. The Python toolchain modules are split along the wrong line

`python.rs` (project header) imports from `uv_python.rs` (global check) to get release data, and `uv_python.rs` imports `UpgradeCommand` from `global.rs`. Release data, installed interpreters and the current interpreter are three subjects, and the code is divided by which command first needed it.

```
pcu/src/python/releases.rs     # runs uv, PythonReleases, PythonSeries
pcu/src/python/interpreter.rs  # which Python this project or PATH uses
pcu/src/python/installed.rs    # installed Pythons and their verdicts
```

Newer uv versions may offer JSON output for `uv python list`, which would replace the column guessing in `is_path_like` and `parse_uv_python_list` **[uv unverified]**.

### S4. "The current Python" has no subject

`detect_python_version()` takes no arguments and looks for `.venv` in the **working directory**.

- `pcu /some/project` reports the Python of wherever the user is standing, above that project's table. The function's own doc says it exists to avoid this.
- `pcu -g` reports a project virtualenv's Python as the header of a global report.

Pass the context: `Project(&Path)` or `Global`.

### S5. Three copies of one table

The global registry tables in ccu, ncu and pcu are the same layout with the same severity colouring, and `TableRenderer::format_severity` in `core` is the fourth copy of the colouring. The copied code is harmless; the copied filter is D1. With `Verdict` in `core`, one renderer takes grouped rows, and each tool supplies group headings.

`UvPythonCheck::is_patch_update` turns a severity into a bool, and the renderer labels everything else "minor". Both versions are always in one series, so "minor" cannot occur.

### S6. Types with no state

`GlobalPackageDiscovery` (three times) and `UvPythonDiscovery` are empty structs that namespace functions. pcu's takes a flag only to discard it. `discover_and_check` is `async` with nothing to await, and is driven through `block_on` from a blocking thread. Make them functions.

### S7. Tests follow the machine, not the design

`test_generate_upgrade_commands` in pcu runs `python3.11` and accepts either outcome, because command generation probes the system. `test_detect_python_version` passes when nothing is found. `test_parse_crate_key_path_with_git` needs the source to be a git checkout. Gather facts first, then decide, and all three become fixture tests. No integration test covers global mode.

## Other things noticed

**Bugs**

- **pipx names:** `parse_pipx_json` uses the virtualenv name as the package name. With `pipx install --suffix`, that is a different string, and it gets looked up on PyPI **[unverified]**.
- **pipx location:** the fallback looks only in `~/.local/pipx/venvs`. Newer pipx versions use another default and honour `PIPX_HOME` **[unverified]**. It can also print `pipx upgrade-all` when pipx is not installed.
- **ncu has no HTTP timeout.** `NpmClient` uses `reqwest::Client::new()`; the other clients set 30 seconds. One stalled connection hangs the run.
- **`ccu -g PATH` silently ignores the path.** ncu and pcu reject the combination.
- **Unstable JSON order:** ncu and pcu global mode build the lookup list from an unsorted `HashSet`, so the `errors` order changes between runs. ccu project mode sorts for this reason.

**Performance**

- pcu project mode calls the blocking `get_python_info` before starting the PyPI requests, under a comment saying they run in parallel. Every project run waits for `uv python list`.
- Once workspace members are found (D2), several crates will share one checkout. Run `git fetch` once per repository, or concurrent fetches will contend.

**Dead or stale**

- `PathStatus::head_hash` and `remote_url` are computed, one with its own git process, and never read.
- `UvPythonCheck::latest_version` says its data comes from endoflife.date. It comes from uv.
- The GitHub, crates.io and PyPI user agents hard-code version 0.1.0.
- Outside this scope: the lock-refresh command per Python package manager is listed in both `pcu/src/detector.rs` and `pcu/src/updater.rs`.

## What should stay different

- Discovery per package manager, and the syntax of upgrade commands.
- Git and path installs measured in commits, and registry installs in versions.
- ncu treating the highest release, not the `latest` tag, as newest. Only the command is wrong.
- Python toolchains using uv as the source of release data.
- `GlobalCheck` severity already delegating to `calculate_severity`. That is one answer, used several times.

## Suggested order

1. `Verdict`, `Discovery` and the shared failure kind in `core`; one renderer. Fixes D1, D2, D10, T1 and T2.
2. `Origin` in each tool, with ccu sharing one source parser with `cargo_lock.rs`. Fixes D3, D9 and T3.
3. Move `run_global_mode` into the libraries, with the target policy in `core`. Fixes D6 and S1.
4. Commands built from verdicts, and included in the JSON. Fixes D4 and T6.
5. ccu git and checkout checks rebuilt to return verdicts. Fixes D5.
6. The `pcu/src/python/` split. Fixes D8, T4, T5, S3 and S4.

D7 stands alone and can go at any point. Step 1 changes the global JSON, so bump `schema_version` once and make all three tools match in the same release.
