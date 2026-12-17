//! Lint level tests (Phase 5, Task 5a).
//!
//! `LevelSet` holds a per-group lint level; `is_enabled` is false at
//! `Allow`, true at `Warn`/`Deny`.

use zz_lints::level::{LevelSet, LintGroup, LintLevel};

#[test]
fn default_levels_warn_on_every_group() {
    let levels = LevelSet::default();
    for group in [
        LintGroup::Unused,
        LintGroup::Match,
        LintGroup::Naming,
        LintGroup::Style,
    ] {
        assert_eq!(levels.level_for(group), LintLevel::Warn, "{group:?}");
        assert!(levels.is_enabled(group), "{group:?}");
    }
}

#[test]
fn allow_disables_a_group() {
    let mut levels = LevelSet::default();
    levels.set(LintGroup::Unused, LintLevel::Allow);
    assert_eq!(levels.level_for(LintGroup::Unused), LintLevel::Allow);
    assert!(!levels.is_enabled(LintGroup::Unused));
    // Other groups stay at Warn.
    assert!(levels.is_enabled(LintGroup::Match));
}

#[test]
fn deny_keeps_a_group_enabled() {
    let mut levels = LevelSet::default();
    levels.set(LintGroup::Naming, LintLevel::Deny);
    assert_eq!(levels.level_for(LintGroup::Naming), LintLevel::Deny);
    assert!(levels.is_enabled(LintGroup::Naming));
}
