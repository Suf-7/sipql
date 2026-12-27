//! The public face of the crate: register tables, run queries, collect statistics.

use crate::delta::{Commit, DeltaLog};
use crate::exec::{build, scan, Child, Cx, FileTrace, Footer, KeyFilter, NodeStats, Poll};
use crate::optimize::{optimize, Options};
use crate::parquet::meta::{FileMeta, Stats};
use crate::plan::{DataFile, Plan, Schema, TableDef};
use crate::sql::{bind, parser};
use crate::store::{FileId, Store};
use crate::types::*;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::Arc;

enum Source {
    Delta { log: DeltaLog, base: String },
    Parquet { file: FileId, path: String, size: u64 },
}

pub struct Engine {
    pub store: Store,
    tables: Vec<(String, Source)>,
    footers: HashMap<FileId, Footer>,
    now: fn() -> f64,
}

pub struct Query {
    pub plan: Plan,
    pub schema: Schema,
    pub explain: bool,
    root: Child,
    options: Options,
    filters: HashMap<usize, KeyFilter>,
    pub stats: Vec<NodeStats>,
    pub trace: Vec<FileTrace>,
}

pub enum Step {
    Batch(Batch),
    Done,
    /// Call `store.take_requests()`, supply bytes, and step again.
    Pending,
}

impl Engine {
    pub fn new(now: fn() -> f64) -> Engine {
        Engine { store: Store::default(), tables: vec![], footers: HashMap::new(), now }
    }

    fn put(&mut self, name: &str, s: Source) {
        self.tables.retain(|t| !t.0.eq_ignore_ascii_case(name));
        self.tables.push((name.into(), s));
    }

    /// `commits` holds the text of each JSON commit file, starting at version 0.
    pub fn add_delta(&mut self, name: &str, base: &str, commits: &[String]) -> Result<Vec<Commit>> {
        let log = DeltaLog::parse(commits)?;
        log.snapshot(None)?;
        let history = log.history();
        self.put(name, Source::Delta { log, base: base.trim_end_matches('/').into() });
        Ok(history)
    }

    /// Register one Parquet file. Returns `None` until its footer has been supplied.
    pub fn add_parquet(&mut self, name: &str, path: &str, size: u64) -> Result<Option<Arc<FileMeta>>> {
        let file = self.store.add_file(path, size);
        let (mut filters, mut stats, mut trace) = Default::default();
        let mut cx = Cx {
            store: &mut self.store,
            footers: &mut self.footers,
            options: Options::all(true),
            filters: &mut filters,
            stats: &mut stats,
            trace: &mut trace,
            now: self.now,
            deadline: f64::MAX,
        };
        let meta = scan::footer(&mut cx, file)?;
        if let Some(m) = &meta {
            if m.leaves.is_empty() {
                return Err("This file has no columns that can be queried".into());
            }
            self.put(name, Source::Parquet { file, path: path.into(), size });
        }
        Ok(meta)
    }

    pub fn tables(&self) -> Vec<(String, Option<u64>)> {
        self.tables
            .iter()
            .map(|(n, s)| {
                (
                    n.clone(),
                    match s {
                        Source::Delta { log, .. } => Some(log.latest()),
                        _ => None,
                    },
                )
            })
            .collect()
    }

    pub fn table(&mut self, name: &str, version: Option<u64>) -> Result<TableDef> {
        let Some((name, source)) = self.tables.iter().find(|t| t.0.eq_ignore_ascii_case(name)) else {
            let near = self.tables.iter().map(|t| (bind::distance(&t.0, name), &t.0)).min();
            return Err(match near {
                Some((d, n)) if d <= 3 => format!("There is no table {name}. Did you mean {n}?"),
                _ => format!(
                    "There is no table {name}. Available: {}",
                    self.tables.iter().map(|t| t.0.as_str()).collect::<Vec<_>>().join(", ")
                ),
            });
        };
        match source {
            Source::Delta { log, base } => {
                let snap = log.snapshot(version)?;
                let files = snap
                    .files
                    .into_iter()
                    .map(|mut f| {
                        let stats = snap.fields.iter().map(|(n, _)| f.stats.remove(n).unwrap_or_default()).collect();
                        let path = if base.is_empty() { f.path } else { format!("{base}/{}", f.path) };
                        DataFile { file: self.store.add_file(&path, f.size), path, size: f.size, rows: f.rows, stats }
                    })
                    .collect();
                Ok(TableDef { name: name.clone(), version: Some(snap.version), fields: snap.fields, files })
            }
            Source::Parquet { file, path, size } => {
                if version.is_some() {
                    return Err(format!("{name} is a plain Parquet file, so it has no versions"));
                }
                let meta = &self.footers[file].meta;
                let rows = meta.row_groups.iter().map(|g| g.rows).sum();
                Ok(TableDef {
                    name: name.clone(),
                    version: None,
                    fields: meta.leaves.iter().map(|l| (l.name.clone(), l.ty)).collect(),
                    files: vec![DataFile {
                        file: *file,
                        path: path.clone(),
                        size: *size,
                        rows: Some(rows),
                        stats: merged_stats(meta),
                    }],
                })
            }
        }
    }

    pub fn prepare(&mut self, sql: &str, options: Options) -> Result<Query> {
        let stmt = parser::parse(sql)?;
        let me = std::cell::RefCell::new(&mut *self);
        let catalog = |name: &str, version| me.borrow_mut().table(name, version).map(Arc::new);
        let plan = bind::bind(&stmt.query, &catalog)?;
        let schema = plan.schema();
        let plan = optimize(plan, &options);
        self.store.begin_query();
        let mut count = 0;
        let root = build(&plan, &mut count);
        Ok(Query {
            plan,
            schema,
            root,
            options,
            explain: stmt.explain,
            filters: HashMap::new(),
            stats: vec![NodeStats::default(); count],
            trace: vec![],
        })
    }

    /// Run until there is a batch, the end, missing bytes, or `budget_ms` has passed.
    pub fn step(&mut self, q: &mut Query, budget_ms: f64) -> Result<Step> {
        let mut cx = Cx {
            store: &mut self.store,
            footers: &mut self.footers,
            options: q.options,
            filters: &mut q.filters,
            stats: &mut q.stats,
            trace: &mut q.trace,
            now: self.now,
            deadline: (self.now)() + budget_ms,
        };
        Ok(match q.root.next(&mut cx)? {
            Poll::Batch(b) => Step::Batch(b),
            Poll::Done => Step::Done,
            Poll::Pending => Step::Pending,
        })
    }
}

/// File-level statistics for a file without a Delta log, from its row groups.
fn merged_stats(meta: &FileMeta) -> Vec<Stats> {
    (0..meta.leaves.len())
        .map(|i| {
            let parts: Vec<&Stats> =
                meta.row_groups.iter().filter(|g| g.rows > 0).map(|g| &g.chunks[i].stats).collect();
            let bound = |pick: fn(&Stats) -> &Option<Value>, want: Ordering| -> Option<Value> {
                let mut best: Option<Value> = None;
                for s in &parts {
                    if s.nulls == Some(s.rows) {
                        continue;
                    }
                    let v = pick(s).clone()?;
                    if best.as_ref().is_none_or(|b| v.compare(b) == Some(want)) {
                        best = Some(v);
                    }
                }
                best
            };
            Stats {
                min: bound(|s| &s.min, Ordering::Less),
                max: bound(|s| &s.max, Ordering::Greater),
                nulls: parts.iter().map(|s| s.nulls).sum(),
                rows: parts.iter().map(|s| s.rows).sum(),
            }
        })
        .collect()
}
