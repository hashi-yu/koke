//! Core analysis engine for `koke`.
//!
//! Designed to stay decoupled from CLI/LSP transport so both `koke-cli` and
//! future `koke-lsp` share the exact same indexing, rules, and diagnostics.

use std::io;
use std::path::PathBuf;

pub mod config;
pub mod fix;
pub mod git;
pub mod line_diff;
pub mod manifest;
pub mod markdown;
pub mod rules;
pub mod sarif;
pub mod snapshot;
pub mod symbols;
pub mod types;

/// Failure to read the repository at the loader boundary.
#[derive(Debug, thiserror::Error)]
pub enum LoadError {
    #[error("cannot read {}: {source}", path.display())]
    Io { path: PathBuf, source: io::Error },
    #[error("cannot walk repository: {0}")]
    Walk(#[from] ignore::Error),
    #[error("`git {command}` failed: {detail}")]
    Git { command: String, detail: String },
    #[error("invalid config {}: {source}", path.display())]
    Config {
        path: PathBuf,
        source: config::ConfigError,
    },
}

/// Returns the crate version.
#[must_use]
pub const fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exposes_version() {
        assert_ne!(version(), "");
    }
}
