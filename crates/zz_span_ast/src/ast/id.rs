//! Stable, per-compile identifiers for AST nodes.
//!
//! `NodeId` is a `u32` newtype assigned incrementally by the parser as each
//! `Expr`/`Stmt` node is built. It gives resolution sites (calls, method
//! dispatch, field access, variant construction, coercion) a stable key
//! that survives the checker → HIR → lowering pipeline, replacing the
//! fragile span-keyed lookup that collides across modules.

use std::fmt;

/// A stable identifier for a single AST node, assigned once at parse time.
///
/// Unique within one parsed program. Re-interning across merged programs is
/// handled by `zz_hir` if needed; within a single compile `NodeId` is enough
/// to key a `Resolution` without span ambiguity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct NodeId(pub u32);

impl fmt::Display for NodeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Assigns incrementing `NodeId`s while parsing a program.
///
/// One parser instance owns one `NodeIdGen`, so ids never collide within a
/// compile. Starts at 1 so synthetic nodes using `NodeId::default()` (0)
/// never collide with parsed nodes.
#[derive(Debug, Clone)]
pub struct NodeIdGen {
    next: u32,
}

impl Default for NodeIdGen {
    fn default() -> Self {
        Self { next: 1 }
    }
}

impl NodeIdGen {
    /// Return the next id and advance the counter.
    pub fn next_id(&mut self) -> NodeId {
        let id = NodeId(self.next);
        self.next += 1;
        id
    }
}
