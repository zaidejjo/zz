//! Lint levels: `Allow`/`Warn`/`Deny` per lint group, owned by a
//! `LevelSet` that is threaded from the CLI (`--allow`/`--deny`/`--warn`)
//! into the checker's lint emission sites.
//!
//! Lives in `zz_diag_core` (not `zz_lints`) so that `zz_checker_core`
//! can store a `LevelSet` on `Checker` without introducing a dependency
//! cycle (`zz_lints` already depends on `zz_checker_core`).
use std::collections::HashMap;

/// A lint group: a set of related warnings that can be toggled together.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LintGroup {
    Unused, // unused var/import/func/struct/field/variant/alias
    Match,  // match exhaustiveness / redundancy
    Naming, // shadowing, typo suggestions, case conventions
    Style,  // dead mutation, import hygiene, http routes
}

/// The effective level for one group.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum LintLevel {
    #[default]
    Warn,
    Allow,
    Deny,
}

/// Per-group lint levels. Defaults every group to `Warn`.
#[derive(Debug, Clone, Default)]
pub struct LevelSet {
    levels: HashMap<LintGroup, LintLevel>,
}

impl LevelSet {
    pub fn new() -> Self {
        Self::default()
    }

    /// The level for `group` (defaults to `Warn`).
    pub fn level_for(&self, group: LintGroup) -> LintLevel {
        self.levels.get(&group).copied().unwrap_or(LintLevel::Warn)
    }

    /// True when a diagnostic in `group` should be emitted. `Allow`
    /// suppresses it entirely; `Warn` and `Deny` emit it.
    pub fn is_enabled(&self, group: LintGroup) -> bool {
        self.level_for(group) != LintLevel::Allow
    }

    /// Set the level for `group`.
    pub fn set(&mut self, group: LintGroup, level: LintLevel) {
        self.levels.insert(group, level);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_warn_and_enabled() {
        let l = LevelSet::new();
        assert_eq!(l.level_for(LintGroup::Unused), LintLevel::Warn);
        assert!(l.is_enabled(LintGroup::Unused));
    }

    #[test]
    fn allow_disables() {
        let mut l = LevelSet::new();
        l.set(LintGroup::Style, LintLevel::Allow);
        assert!(!l.is_enabled(LintGroup::Style));
        assert!(l.is_enabled(LintGroup::Unused));
    }

    #[test]
    fn deny_stays_enabled() {
        let mut l = LevelSet::new();
        l.set(LintGroup::Match, LintLevel::Deny);
        assert!(l.is_enabled(LintGroup::Match));
    }
}
