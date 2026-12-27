//! Pull-based execution over batches.
//!
//! Operators work like hand-written futures. `next` returns a batch, `Done`, or `Pending`
//! when bytes are missing. An operator keeps its progress in `self`, so after the host has
//! supplied the bytes the same call simply continues.

pub mod agg;
pub mod keys;
pub mod ops;
pub mod scan;

use crate::optimize::Options;
use crate::parquet::meta::FileMeta;
use crate::plan::Plan;
use crate::store::{FileId, Store};
use crate::types::{Batch, Result};
use std::collections::HashMap;
use std::sync::Arc;

pub const BATCH_ROWS: usize = 32 * 1024;

pub enum Poll {
    Batch(Batch),
    Done,
    /// Waiting for bytes, or giving the host a turn after a long stretch of work.
    Pending,
}

/// Keys seen on the build side of a join, for the probe-side scan to filter with.
#[derive(Clone, Debug)]
pub struct KeyFilter {
    pub min: i64,
    pub max: i64,
    /// Sorted. `None` when there are too many to be worth listing.
    pub keys: Option<Vec<i64>>,
}

pub struct Footer {
    pub meta: Arc<FileMeta>,
    pub offset: u64,
    pub len: u64,
}

#[derive(Default, Clone, Debug)]
pub struct NodeStats {
    pub rows: u64,
    pub ms: f64,
}

/// What happened to each part of a table, for the read map.
#[derive(Clone, Debug, Default)]
pub struct FileTrace {
    pub table: String,
    pub path: String,
    /// Where the file starts on its first date column, such as `2025-01-01`.
    pub label: String,
    pub size: u64,
    pub rows: u64,
    pub state: &'static str,
    pub groups: Vec<GroupTrace>,
}

#[derive(Clone, Debug, Default)]
pub struct GroupTrace {
    pub rows: u64,
    pub state: &'static str,
    /// Compressed size of every column chunk, in file order.
    pub sizes: Vec<u64>,
    pub names: Arc<Vec<String>>,
    /// (column, bytes read, row ranges read)
    pub reads: Vec<(usize, u64, Vec<(u64, u64)>)>,
}

pub struct Cx<'a> {
    pub store: &'a mut Store,
    pub footers: &'a mut HashMap<FileId, Footer>,
    pub options: Options,
    pub filters: &'a mut HashMap<usize, KeyFilter>,
    pub stats: &'a mut Vec<NodeStats>,
    pub trace: &'a mut Vec<FileTrace>,
    pub now: fn() -> f64,
    pub deadline: f64,
}

pub trait Op {
    fn next(&mut self, cx: &mut Cx) -> Result<Poll>;
}

/// An operator and its place in the plan, where time and rows are recorded.
pub struct Child {
    op: Box<dyn Op>,
    id: usize,
}

impl Child {
    pub fn next(&mut self, cx: &mut Cx) -> Result<Poll> {
        let start = (cx.now)();
        let r = self.op.next(cx);
        let s = &mut cx.stats[self.id];
        s.ms += (cx.now)() - start;
        if let Ok(Poll::Batch(b)) = &r {
            s.rows += b.len as u64;
        }
        r
    }
}

/// Build operators for a plan. Ids follow a depth-first walk, the same order as EXPLAIN.
pub fn build(plan: &Plan, next_id: &mut usize) -> Child {
    let id = *next_id;
    *next_id += 1;
    let mut kids: Vec<Child> = plan.inputs().into_iter().map(|p| build(p, next_id)).collect();
    let types: Vec<_> = plan.inputs().iter().map(|p| p.types()).collect();
    let mut kid = || kids.remove(0);
    let op: Box<dyn Op> = match plan {
        Plan::Scan(s) => Box::new(scan::Scan::new(s.clone())),
        Plan::Values { schema, rows, .. } => Box::new(ops::Values::new(schema, rows)),
        Plan::Filter { pred, .. } => Box::new(ops::Filter { input: kid(), pred: pred.clone() }),
        Plan::Project { exprs, .. } => Box::new(ops::Project { input: kid(), exprs: exprs.clone() }),
        Plan::Aggregate { groups, aggs, .. } => Box::new(agg::Aggregate::new(kid(), groups.clone(), aggs.clone())),
        Plan::Join { kind, on, runtime, .. } => {
            let left = kid();
            Box::new(ops::Join::new(left, kid(), *kind, on.clone(), runtime.clone(), types[1].clone()))
        }
        Plan::Window { calls, .. } => Box::new(ops::Window::new(kid(), calls.clone(), types[0].clone())),
        Plan::Sort { keys, limit, .. } => Box::new(ops::Sort::new(kid(), keys.clone(), *limit, types[0].clone())),
        Plan::Limit { limit, offset, .. } => Box::new(ops::Limit { input: kid(), left: *limit, skip: *offset }),
        Plan::Union { inputs } => Box::new(ops::Union { inputs: (0..inputs.len()).map(|_| kid()).collect(), at: 0 }),
    };
    Child { op, id }
}
