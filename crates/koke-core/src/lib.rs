//! Core analysis engine for `koke`.
//!
//! Designed to stay decoupled from CLI/LSP transport so both `koke-cli` and
//! future `koke-lsp` share the exact same indexing, rules, and diagnostics.

pub mod config;
pub mod markdown;
pub mod types;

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
