# node-check-updates

Check for outdated npm dependencies. Compares installed versions against the latest on the [npm registry](https://www.npmjs.com).

## Install

```
cargo install node-check-updates
```

## Usage

```
ncu [OPTIONS] [PATH]
```

Run `ncu` in a Node.js project directory to see outdated dependencies. Supports workspaces.

| Flag | Description |
|------|-------------|
| `-g` | Check globally installed packages (npm only for now) |
| `-u` | Update `package.json` (patch updates only) |
| `-m` | Include minor updates with `-um`. In global mode, target the newest eligible registry release in the installed major series. |
| `-f` | Force update all to absolute latest (use with `-u` as `-uf`) |
| `-p` | Include pre-release versions |
| `--json` | Emit machine-readable JSON on stdout (human-readable output is suppressed; warnings go to stderr) |

### Example

```
$ ncu
Outdated dependencies:

  express     4.18.2 -> 4.21.0  minor
  typescript  5.4.5 -> 5.6.3  minor

Run -u to upgrade patch, -um to upgrade patch+minors, and -uf to force upgrade all.
```

### JSON output

`--json` emits a versioned envelope. Versions and specs come through as strings.

```
$ ncu --json | jq '.checks[] | select(.severity != null) | {name: .dependency.name, installed, latest, severity}'
{
  "name": "express",
  "installed": "4.18.2",
  "latest": "4.21.0",
  "severity": "minor"
}
```

Schema: `{ schema_version, tool, mode, checks[], errors[], warnings[], writes[] }`. `checks[]` holds every dependency that was looked up in a registry, including ones whose lookup failed: those carry `check_failed: true` and `latest: null`. `updatable` is true only when some update policy (`-u`, `-um` or `-uf`) selects an edit for the row's `target`. `warnings[]` carries setup and installed-version diagnostics. `writes[]` has one outcome per declaration submitted to the writer, and is empty without `-u`. `errors[]` carries one entry per failed registry lookup (`package`, `kind`, `message`), and one `registry_unsupported` entry per declaration whose registry cannot be queried at all.

stdout carries only the JSON document; progress bars and warnings go to stderr. A hard failure (bad path, unparseable manifest) exits non-zero with nothing on stdout.

In `-g` mode each check nests the installed package under `package` and lists every global package whether or not it has an update:

```
$ ncu -g --json | jq '.checks[] | {name: .package.name, installed: .package.installed_version, latest: .latest_version, severity}'
```

`package` carries `name`, `installed_version` and `source` (`npm`, `non_public_registry` or `unverified_tarball`). The check itself carries `latest_version`, `has_update`, `check_failed` and `severity`, the same names `ccu -g` uses. `check_failed: true` means `has_update: false` is "unknown", not "up to date".

## Supported files

- `package.json` (root + workspace members; `node_modules` is skipped when expanding workspace globs)
- Lock files: `package-lock.json` (npm), `pnpm-lock.yaml`, `yarn.lock`, `bun.lock`

Bun's text `bun.lock` is read for installed versions and is preferred when both bun lock files are present. When the binary `bun.lockb` governs, ncu reports installed versions as unknown and suggests `bun install --save-text-lockfile` to produce a readable lock file.

An npm `lockfileVersion` 1 lock and a yarn classic (v1) `yarn.lock` record what was installed but not which project declared each range, so ncu reports the installed versions they govern as unknown. `npm install --lockfile-version=3` (npm 8 or newer) rewrites an npm lock; yarn berry locks are read.

## Related

Part of the [check-updates](https://github.com/folknor/check-updates) family:

- [cargo-check-updates](https://crates.io/crates/cargo-check-updates) - Rust dependency checker (`ccu`)
- [python-check-updates](https://crates.io/crates/python-check-updates) - Python dependency checker (`pcu`)
