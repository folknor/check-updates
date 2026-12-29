# cargo-check-updates

Check for outdated Rust dependencies. Compares installed versions from `Cargo.lock` against the latest on [crates.io](https://crates.io).

## Install

```
cargo install cargo-check-updates
```

## Usage

```
ccu [OPTIONS] [PATH]
```

Run `ccu` in a Rust project directory to see outdated dependencies. Supports workspaces.

| Flag | Description |
|------|-------------|
| `-g` | Check globally installed cargo binaries (crates.io, git, local path) |
| `-u` | Update `Cargo.toml` (patch updates only) |
| `-m` | Include minor updates with `-um`. In global mode, target the newest eligible registry release in the installed major series. |
| `-f` | Force update all to absolute latest (use with `-u` as `-uf`) |
| `-p` | Include pre-release versions |
| `--json` | Emit machine-readable JSON on stdout (human-readable output is suppressed; warnings go to stderr) |

### Example

```
$ ccu
Outdated dependencies:

  tokio       1.50.0 -> 1.51.0  minor
  serde       1.0.200 -> 1.0.210  patch

Run -u to upgrade patch, -um to upgrade patch+minors, and -uf to force upgrade all.
```

### JSON output

`--json` emits a versioned envelope. Versions and specs come through as strings.

```
$ ccu --json | jq '.checks[] | select(.severity != null) | {name: .dependency.name, installed, latest, severity}'
{
  "name": "tokio",
  "installed": "1.50.0",
  "latest": "1.51.0",
  "severity": "minor"
}
```

Schema: `{ schema_version, tool, mode, checks[], errors[], writes[] }`. `checks[]` holds every dependency that was looked up in a registry, including ones whose lookup failed: those carry `check_failed: true` and `latest: null`. `updatable` is true only when some update policy (`-u`, `-um` or `-uf`) selects an edit for the row's `target`. `writes[]` has one outcome per declaration submitted to the writer, and is empty without `-u`. `errors[]` carries one entry per failed registry lookup (`package`, `kind`, `message`), where `kind` separates `not_found` from failures like a rate limit, and one `registry_unsupported` entry per declaration whose registry cannot be queried at all.

stdout carries only the JSON document; progress bars and warnings go to stderr. A hard failure (bad path, unparseable manifest) exits non-zero with nothing on stdout.

In `-g` mode each check nests the installed package under `package`, and lists every installed crate whether or not it has an update:

```
$ ccu -g --json | jq '.checks[] | {name: .package.name, source: .package.source, installed: .package.installed_version, latest: .latest_version}'
```

`package` carries `name`, `installed_version`, `source` (`registry` / `git` / `path`), `binaries`, `git_url`, `git_hash` and `local_path`. The check itself carries `latest_version`, `latest_hash`, `commits_behind`, `has_dirty_changes`, `has_update`, `check_failed` and `severity`. `check_failed: true` means `has_update: false` is "unknown", not "up to date".

In global mode, `errors[]` also includes GitHub lookup failures with their fetch error kinds and failed local path checks with kind `git_check_failed`. A path install whose checkout is up to date with its upstream gets kind `installed_commit_unknown`, because Cargo does not record the commit the installed binary was built from. Each entry gives the package and the failure reason in `message`.

## Supported files

- `Cargo.toml` (root and workspace members). Discovery expands `workspace.members` globs and follows path dependencies recursively. Path dependencies inside the workspace directory become members automatically, and those outside can join by pointing `package.workspace` at the root. Workspace exclusions apply, with explicit member paths taking precedence.
- `Cargo.lock` (for installed version resolution)

## Related

Part of the [check-updates](https://github.com/folknor/check-updates) family:

- [python-check-updates](https://crates.io/crates/python-check-updates) - Python dependency checker (`pcu`)
- [node-check-updates](https://crates.io/crates/node-check-updates) - Node.js dependency checker (`ncu`)
