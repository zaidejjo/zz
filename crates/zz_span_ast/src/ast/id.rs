//! Stable, per-compile identifiers for AST nodes.
//!
//! `NodeId` is a `u32` newtype assigned incrementally by the parser as each
//! `Expr`/`Stmt` node is built. It gives resolution sites (calls, method
//! dispatch, field access, variant construction, coercion) a stable key
//! that survives the checker → HIR → lowering pipeline, replacing the
//! fragile span-keyed lookup that collides across modules.

use std::fmt;
use std::sync::atomic::{AtomicU32, Ordering};

/// Process-wide counter: modules are parsed independently, then concatenated
/// and merged, so ids must stay unique across parse calls, not just within
/// one parser instance. Starts at 1 so synthetic `NodeId::default()` (0)
/// never collides.
static NEXT_NODE_ID: AtomicU32 = AtomicU32::new(1);

/// A stable identifier for a single AST node, assigned once at parse time.
///
/// Unique within one parsed program. Re-interning across merged programs is
/// handled by `zz_hir` if needed; within a single compile `NodeId` is enough
/// to key a `Resolution` without span ambiguity.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, Default, serde::Serialize, serde::Deserialize,
)]
pub struct NodeId(pub u32);

impl fmt::Display for NodeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Assigns incrementing `NodeId`s.
///
/// Backed by a process-wide counter so separately parsed modules merged into
/// one program never collide.
#[derive(Debug, Clone, Default)]
pub struct NodeIdGen;

impl NodeIdGen {
    /// Return the next id and advance the counter.
    pub fn next_id(&mut self) -> NodeId {
        NodeId(NEXT_NODE_ID.fetch_add(1, Ordering::Relaxed))
    }
}
