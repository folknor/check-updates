use clap::Parser;
use std::path::PathBuf;

/// Check for outdated Python dependencies
#[derive(Parser, Debug, Clone)]
#[command(name = "pcu")]
#[command(author, version, about, long_about = None)]
#[command(group(clap::ArgGroup::new("policy_context").multiple(true)))]
pub struct Args {
    /// Path to project directory (defaults to current directory)
    #[arg(value_name = "PATH", conflicts_with = "global")]
    pub path: Option<PathBuf>,

    /// Check globally installed packages (uv tools, pipx, pip --user)
    #[arg(short, long, group = "policy_context")]
    pub global: bool,

    /// Update dependency files (patch updates only by default)
    #[arg(short, long, group = "policy_context")]
    pub update: bool,

    /// Include minor updates with -u. In global mode, target the newest
    /// eligible registry release in the installed major series.
    #[arg(short, long, requires = "policy_context")]
    pub minor: bool,

    /// Target absolute latest with -u. In global mode, override -m and
    /// target the newest eligible registry release across all majors.
    #[arg(short, long, requires = "policy_context")]
    pub force: bool,

    /// Include pre-release versions
    #[arg(short, long)]
    pub pre_release: bool,

    /// Emit results as JSON on stdout (human-readable output is suppressed; warnings go to stderr)
    #[arg(long)]
    pub json: bool,
}

impl Args {
    /// Get the project path, defaulting to current directory
    pub fn project_path(&self) -> PathBuf {
        self.path.clone().unwrap_or_else(|| PathBuf::from("."))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policies_require_an_update_or_global_check() {
        for flag in ["-m", "-f"] {
            assert!(Args::try_parse_from(["tool", flag]).is_err());
            for mode in ["-u", "-g"] {
                assert!(Args::try_parse_from(["tool", mode, flag]).is_ok());
            }
        }
        assert!(Args::try_parse_from(["tool", "-g", "."]).is_err());
    }
}
