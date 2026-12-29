# check-updates

Check for outdated dependencies. Supports Python, Rust, and npm ecosystems.

Built with LLMs. See [LLM.md](LLM.md).


## Install

```
cargo install --path pcu   # Python
cargo install --path ccu   # Cargo/Rust
cargo install --path ncu   # npm/pnpm/yarn/bun
```

## Usage

```
pcu [PATH]          # Check Python project
pcu -g              # Check global packages (uv tools, pipx, pip --user)
ccu [PATH]          # Check Cargo project
ccu -g              # Check global cargo binaries (crates.io, git, local path)
ncu [PATH]          # Check npm/pnpm/yarn/bun project
ncu -g              # Check global npm packages (npm only)
```

If `PATH` is omitted, the current directory is scanned.

`ncu` (project mode) supports npm, pnpm, yarn, and bun. `ncu -g` only checks packages installed via `npm -g` - pnpm/yarn/bun globals are not yet supported.

## Options

| Flag | Description |
|------|-------------|
| `-u` | Update dependency files (patch only by default) |
| `-m` | Include minor updates with `-um`. With `-g`, target the newest eligible registry release in the installed major series. |
| `-f` | Force update to absolute latest |
| `-p` | Include pre-release versions |
| `-g` | Global mode |
| `--json` | Emit machine-readable JSON on stdout (see each crate's README for the schema) |

Project mode requires `-u` with `-m` or `-f`. Global mode takes no project path,
ignores `-u` with a warning and lets `-f` override `-m`. For global registry
checks, JSON reports the highest eligible release in `latest` and
`latest_version`. Use `verdict.target` for the selected release under `-m`.
An unavailable series has no target.

## Notes

**pcu -g**: For uv tools, only shows main tool packages, not dependencies within tool environments. Run `uv tool upgrade --all` to upgrade everything including dependencies.

**ccu -g**: Reads `~/.cargo/.crates.toml` to discover installed binaries. For crates.io packages, checks for newer versions. For git installs, queries GitHub to show commits behind. For local path installs, runs `git fetch` and checks for commits behind upstream or dirty working trees.

## Supported Files

**pcu**: `requirements.txt`, `pyproject.toml` (PEP 621/Poetry/PDM), `environment.yml`, lock files

**ccu**: `Cargo.toml`, `Cargo.lock`, workspaces

**ncu**: `package.json`, `package-lock.json`, `pnpm-lock.yaml`, `yarn.lock` (bun.lockb detection only)

## Output

Colors indicate severity: green=patch, yellow=minor, red=major.

Run without `-u` to preview. Run with `-u` to apply. Run your package manager afterward.

## License

MIT
