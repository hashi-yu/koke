//! Analysis configuration.

use std::collections::BTreeSet;

use crate::types::RuleId;

/// Settings that shape an analysis run. `Default` enables every rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub enabled_rules: BTreeSet<RuleId>,
}

impl Config {
    /// Returns whether `rule` runs.
    #[must_use]
    pub fn is_enabled(&self, rule: RuleId) -> bool {
        self.enabled_rules.contains(&rule)
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled_rules: RuleId::ALL.into_iter().collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_enables_every_rule() {
        let config = Config::default();
        assert!(RuleId::ALL.into_iter().all(|rule| config.is_enabled(rule)));
    }
}
