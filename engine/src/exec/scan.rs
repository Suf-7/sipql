//! The scan: where bytes are saved.
//!
//! Work narrows in steps, and each step decides what the next one has to read:
//!
//! 1. Files whose Delta log statistics rule out a match were dropped by the optimizer.
//! 2. The footer's statistics rule out row groups.
//! 3. The page index rules out pages, giving row ranges that may match.
//! 4. Only the filter columns are read for those ranges, and the filters run.
//! 5. The other columns are read last, and only the pages that hold surviving rows.
//!
//! Several row groups go through these steps at once, so their requests overlap in time.

use super::{Cx, FileTrace, Footer, GroupTrace, KeyFilter, Op, Poll, BATCH_ROWS};
use crate::expr::{self, int_set};
use crate::optimize::may_match;
use crate::parquet::meta::*;
use crate::parquet::page::{pages_for, ColumnReader, RowRange};
use crate::plan::{BExpr, ScanNode};
use crate::store::FileId;
use crate::types::*;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

/// First guess at how much of a file's end to read. Usually covers the footer and page index.
const TAIL: u64 = 64 * 1024;
const WINDOW: usize = 6;

/// The file's metadata, or `None` while it is being fetched.
pub fn footer(cx: &mut Cx, file: FileId) -> Result<Option<Arc<FileMeta>>> {
    if let Some(f) = cx.footers.get(&file) {
        // Already parsed, but this query depends on it too, so it still counts as read.
        cx.store.get(file, f.offset, f.len);
        return Ok(Some(f.meta.clone()));
    }
    let size = cx.store.files[file].size;
    if size < 12 {
        return Err(format!("{} is not a Parquet file", cx.store.files[file].path));
    }
    let tail = TAIL.min(size);
    let Some(b) = cx.store.peek(file, size - tail, tail) else { return Ok(None) };
    let len = footer_len(&b)?;
    if len > size {
        return Err("This Parquet file is damaged: its footer is larger than the file".into());
    }
    let offset = size - len;
    let Some(b) = cx.store.get(file, offset, len) else { return Ok(None) };
    let meta = Arc::new(parse_footer(&b[..b.len() - 8])?);
    cx.footers.insert(file, Footer { meta: meta.clone(), offset, len });
    Ok(Some(meta))
}

struct Task {
    file: FileId,
    group: usize,
    meta: Arc<FileMeta>,
    /// For each scanned column, its position in the file, if the file has it.
    leaves: Arc<Vec<Option<usize>>>,
    trace: (usize, usize),
    stage: Stage,
    /// Rows still in play. `None` means all of them.
    rows: Option<Vec<u32>>,
    cols: Vec<Option<ColRef>>,
    pages: HashMap<usize, Vec<PageLoc>>,
}

#[derive(PartialEq, Clone, Copy)]
enum Stage {
    Pages,
    Filters,
    Rest,
    Done,
}

pub struct Scan {
    node: ScanNode,
    /// Scanned columns that some filter needs.
    filter_cols: Vec<usize>,
    started: bool,
    next_file: usize,
    tasks: VecDeque<Task>,
    out: VecDeque<Batch>,
    join_filters: Vec<(usize, KeyFilter)>,
    produced: u64,
    window: usize,
    trace_base: usize,
}

impl Scan {
    pub fn new(node: ScanNode) -> Scan {
        let mut used = vec![false; node.cols.len()];
        node.filters.iter().for_each(|f| f.mark_cols(&mut used));
        node.runtime.iter().for_each(|r| used[r.0] = true);
        let filter_cols = (0..used.len()).filter(|&i| used[i]).collect();
        // With a row limit, start with one row group and widen only if that was not enough.
        let window = if node.limit.is_some() { 1 } else { WINDOW };
        Scan {
            node,
            filter_cols,
            window,
            started: false,
            next_file: 0,
            tasks: VecDeque::new(),
            out: VecDeque::new(),
            join_filters: vec![],
            produced: 0,
            trace_base: 0,
        }
    }

    fn start(&mut self, cx: &mut Cx) {
        self.started = true;
        for (col, slot) in &self.node.runtime {
            if let Some(f) = cx.filters.get(slot) {
                self.join_filters.push((*col, f.clone()));
            }
        }
        self.trace_base = cx.trace.len();
        for (i, f) in self.node.table.files.iter().enumerate() {
            cx.trace.push(FileTrace {
                table: self.node.alias.clone(),
                path: f.path.clone(),
                label: f.label(),
                size: f.size,
                rows: f.rows.unwrap_or(0),
                state: if self.node.files.contains(&i) { "unread" } else { "skipped_by_log" },
                groups: vec![],
            });
        }
        // The keys from a join can rule out files as well.
        if cx.options.file_skipping {
            let (node, filters) = (&mut self.node, &self.join_filters);
            let table = node.table.clone();
            let cols = &node.cols;
            let base = self.trace_base;
            node.files.retain(|&f| {
                let keep =
                    filters.iter().all(|(c, k)| table.files[f].stats.get(cols[*c]).is_none_or(|s| key_match(k, s)));
                if !keep {
                    cx.trace[base + f].state = "skipped_by_join";
                }
                keep
            });
        }
    }

    /// Open the next file and queue its row groups. Returns false while its footer is missing.
    fn open_next(&mut self, cx: &mut Cx) -> Result<bool> {
        let at = self.node.files[self.next_file];
        let f = &self.node.table.files[at];
        let Some(meta) = footer(cx, f.file)? else { return Ok(false) };
        self.next_file += 1;
        let table = &self.node.table;
        let leaves: Vec<Option<usize>> = self
            .node
            .cols
            .iter()
            .map(|&c| {
                let name = &table.fields[c].0;
                meta.leaves.iter().position(|l| l.name == *name)
            })
            .collect();
        let leaves = Arc::new(leaves);
        let names = Arc::new(meta.leaves.iter().map(|l| l.name.clone()).collect::<Vec<_>>());
        let trace = self.trace_base + at;
        cx.trace[trace].state = "opened";
        for (g, rg) in meta.row_groups.iter().enumerate() {
            let stats = |i: usize| leaves[i].map(|l| rg.chunks[l].stats.clone());
            let mut state = "read";
            if cx.options.row_group_skipping {
                if !self.node.filters.iter().all(|p| may_match(p, &stats)) {
                    state = "skipped_by_footer";
                } else if !self.join_filters.iter().all(|(c, k)| stats(*c).is_none_or(|s| key_match(k, &s))) {
                    state = "skipped_by_join";
                }
            }
            if rg.rows == 0 {
                state = "skipped_by_footer";
            }
            cx.trace[trace].groups.push(GroupTrace {
                rows: rg.rows,
                state,
                sizes: rg.chunks.iter().map(|c| c.size).collect(),
                names: names.clone(),
                reads: vec![],
            });
            if state == "read" {
                self.tasks.push_back(Task {
                    file: f.file,
                    group: g,
                    meta: meta.clone(),
                    leaves: leaves.clone(),
                    trace: (trace, g),
                    stage: Stage::Pages,
                    rows: None,
                    cols: vec![None; self.node.cols.len()],
                    pages: HashMap::new(),
                });
            }
        }
        Ok(true)
    }

    fn emit(&mut self, mut t: Task) {
        let total = t.meta.row_groups[t.group].rows as usize;
        let n = t.rows.as_ref().map_or(total, |r| r.len());
        let cols = self.node.emit.iter().map(|&i| t.cols[i].clone().unwrap()).collect();
        t.cols.clear();
        let b = Batch { cols, len: n };
        let mut at = 0;
        while at < n {
            let to = (at + BATCH_ROWS).min(n);
            self.out.push_back(b.slice(at, to));
            at = to;
        }
    }
}

fn key_match(k: &KeyFilter, s: &Stats) -> bool {
    let lo = s.min.as_ref().and_then(|v| v.as_i64()).unwrap_or(i64::MIN);
    let hi = s.max.as_ref().and_then(|v| v.as_i64()).unwrap_or(i64::MAX);
    match &k.keys {
        Some(keys) => {
            let i = keys.partition_point(|x| *x < lo);
            i < keys.len() && keys[i] <= hi
        }
        None => k.min <= hi && k.max >= lo,
    }
}

fn intersect(a: &[RowRange], b: &[RowRange]) -> Vec<RowRange> {
    let (mut i, mut j) = (0, 0);
    let mut out = vec![];
    while i < a.len() && j < b.len() {
        let (lo, hi) = (a[i].0.max(b[j].0), a[i].1.min(b[j].1));
        if lo < hi {
            out.push((lo, hi));
        }
        if a[i].1 < b[j].1 {
            i += 1
        } else {
            j += 1
        }
    }
    out
}

impl Task {
    fn chunk(&self, leaf: usize) -> (&Leaf, &Chunk) {
        (&self.meta.leaves[leaf], &self.meta.row_groups[self.group].chunks[leaf])
    }

    fn page_locations(&mut self, cx: &mut Cx, leaf: usize) -> Result<bool> {
        if self.pages.contains_key(&leaf) {
            return Ok(true);
        }
        let Some((at, len)) = self.chunk(leaf).1.offset_index else { return Ok(true) };
        let Some(b) = cx.store.get(self.file, at, len) else { return Ok(false) };
        let pages = parse_offset_index(&b, self.meta.row_groups[self.group].rows)?;
        self.pages.insert(leaf, pages);
        Ok(true)
    }

    /// Step 3: intersect the row ranges that each filter leaves possible.
    fn skip_pages(&mut self, cx: &mut Cx, scan: (&[BExpr], &[usize], &[(usize, KeyFilter)])) -> Result<bool> {
        let (filters, filter_cols, join_filters) = scan;
        let total = self.meta.row_groups[self.group].rows;
        let mut ready = true;
        let mut indexed = vec![];
        for &c in filter_cols {
            let Some(leaf) = self.leaves[c] else { continue };
            let Some((at, len)) = self.chunk(leaf).1.column_index else { continue };
            ready &= self.page_locations(cx, leaf)?;
            match cx.store.get(self.file, at, len) {
                Some(b) => indexed.push((c, leaf, b)),
                None => ready = false,
            }
        }
        if !ready {
            return Ok(false);
        }
        let mut ranges: Vec<RowRange> = vec![(0, total)];
        for (c, leaf, bytes) in indexed {
            let Some(pages) = self.pages.get(&leaf) else { continue };
            let stats = parse_column_index(&bytes, &self.meta.leaves[leaf], pages)?;
            let mut possible: Vec<RowRange> = vec![];
            for (p, s) in pages.iter().zip(stats) {
                // Filters that involve other columns too count as "may match" for those.
                let lookup = |i: usize| (i == c).then(|| s.clone());
                let keep = filters.iter().all(|f| may_match(f, &lookup))
                    && join_filters.iter().all(|(k, f)| *k != c || key_match(f, &s));
                if keep {
                    match possible.last_mut() {
                        Some(l) if l.1 == p.first_row => l.1 += p.rows,
                        _ => possible.push((p.first_row, p.first_row + p.rows)),
                    }
                }
            }
            ranges = intersect(&ranges, &possible);
        }
        if ranges != [(0, total)] {
            self.rows = Some(ranges.iter().flat_map(|r| r.0 as u32..r.1 as u32).collect());
        }
        Ok(true)
    }

    /// Read columns for the rows still in play. All of them are requested before any is
    /// decoded. Returns false while bytes are missing.
    fn load(&mut self, cx: &mut Cx, cols: &[usize], table: &ScanNode) -> Result<bool> {
        let total = self.meta.row_groups[self.group].rows;
        let mut ready = true;
        let mut plan = vec![];
        for &c in cols {
            if self.cols[c].is_some() {
                continue;
            }
            let ty = table.table.fields[table.cols[c]].1;
            let Some(leaf) = self.leaves[c] else {
                // The column was added to the table after this file was written.
                let n = self.rows.as_ref().map_or(total as usize, |r| r.len());
                self.cols[c] = Some(Arc::new(Column::repeat(&Value::Null, ty, n)));
                continue;
            };
            let mut pick = None;
            if self.rows.is_some() && cx.options.page_skipping {
                if !self.page_locations(cx, leaf)? {
                    ready = false;
                    continue;
                }
                if let Some(pages) = self.pages.get(&leaf) {
                    let some = pages_with_rows(pages, self.rows.as_ref().unwrap());
                    if some.len() < pages.len() {
                        pick = Some(some);
                    }
                }
            }
            let (l, chunk) = self.chunk(leaf);
            let reader = ColumnReader { leaf: l, chunk, file: self.file };
            let pages = pick.as_ref().map(|p| (&self.pages[&leaf][..], &p[..]));
            ready &= reader.ready(cx.store, pages);
            plan.push((c, leaf, ty, pick));
        }
        if !ready {
            return Ok(false);
        }
        for (c, leaf, ty, pick) in plan {
            let (l, chunk) = self.chunk(leaf);
            let reader = ColumnReader { leaf: l, chunk, file: self.file };
            let pages = pick.as_ref().map(|p| (&self.pages[&leaf][..], &p[..]));
            let mut col = reader.read(cx.store, total, pages)?;
            let (bytes, ranges) = match &pages {
                None => (chunk.size, vec![(0, total)]),
                Some((all, pick)) => (
                    pick.iter().map(|&i| all[i].size).sum(),
                    pick.iter().map(|&i| (all[i].first_row, all[i].first_row + all[i].rows)).collect(),
                ),
            };
            if let Some(rows) = &self.rows {
                let at: Vec<u32> = match &pages {
                    None => rows.clone(),
                    Some((all, pick)) => {
                        // Where each row landed in the pages that were read.
                        let (mut p, mut base) = (0, 0u64);
                        rows.iter()
                            .map(|&r| {
                                while r as u64 >= all[pick[p]].first_row + all[pick[p]].rows {
                                    base += all[pick[p]].rows;
                                    p += 1;
                                }
                                (base + r as u64 - all[pick[p]].first_row) as u32
                            })
                            .collect()
                    }
                };
                col = col.take(&at);
            }
            if col.ty != ty {
                let (from, n) = (col.ty, col.len());
                col = expr::cast(expr::Datum::Col(Arc::new(col)), from, ty, n)?.into_col(ty, n).as_ref().clone();
            }
            cx.trace[self.trace.0].groups[self.trace.1].reads.push((leaf, bytes, ranges));
            self.cols[c] = Some(Arc::new(col));
        }
        Ok(true)
    }

    /// Step 4: run the filters and shrink every loaded column to the survivors.
    fn apply_filters(
        &mut self,
        filters: &[BExpr],
        join_filters: &[(usize, KeyFilter)],
        types: &[DataType],
    ) -> Result<()> {
        let total = self.meta.row_groups[self.group].rows as usize;
        let n = self.rows.as_ref().map_or(total, |r| r.len());
        let cols = self
            .cols
            .iter()
            .zip(types)
            .map(|(c, t)| c.clone().unwrap_or_else(|| Arc::new(Column::empty(*t))))
            .collect();
        let b = Batch { cols, len: n };
        let mut keep: Option<Vec<u32>> = None;
        let mut narrow = |rows: Vec<u32>| {
            keep = Some(match keep.take() {
                None => rows,
                Some(old) => {
                    let mut hit = vec![false; n];
                    rows.iter().for_each(|&i| hit[i as usize] = true);
                    old.into_iter().filter(|&i| hit[i as usize]).collect()
                }
            });
        };
        for f in filters {
            narrow(expr::select(f, &b)?);
        }
        for (c, k) in join_filters {
            let col = &b.cols[*c];
            let Data::I64(v) = &col.data else { continue };
            let hit: Vec<bool> = match &k.keys {
                Some(keys) => int_set(v, keys),
                None => v.iter().map(|x| *x >= k.min && *x <= k.max).collect(),
            };
            narrow((0..n as u32).filter(|&i| hit[i as usize] && col.is_valid(i as usize)).collect());
        }
        if let Some(keep) = keep.filter(|k| k.len() < n) {
            for c in self.cols.iter_mut().flatten() {
                *c = Arc::new(c.take(&keep));
            }
            self.rows = Some(match &self.rows {
                Some(r) => keep.iter().map(|&i| r[i as usize]).collect(),
                None => keep,
            });
        }
        Ok(())
    }

    fn none_left(&self) -> bool {
        self.rows.as_ref().is_some_and(|r| r.is_empty())
    }

    /// Get as far as the available bytes allow.
    fn advance(
        &mut self,
        cx: &mut Cx,
        node: &ScanNode,
        filter_cols: &[usize],
        join_filters: &[(usize, KeyFilter)],
    ) -> Result<()> {
        let all: Vec<usize> = (0..node.cols.len()).collect();
        if self.stage == Stage::Pages {
            let filtered = !filter_cols.is_empty();
            if filtered
                && cx.options.page_skipping
                && !self.skip_pages(cx, (&node.filters, filter_cols, join_filters))?
            {
                return Ok(());
            }
            if let (Some(l), false) = (node.limit, filtered) {
                let total = self.meta.row_groups[self.group].rows;
                if l < total {
                    self.rows = Some((0..l as u32).collect());
                }
            }
            self.stage = if filtered || !node.filters.is_empty() { Stage::Filters } else { Stage::Rest };
            if self.none_left() {
                self.finish(cx, "skipped_by_pages");
            }
        }
        if self.stage == Stage::Filters {
            let first = if cx.options.late_materialization { filter_cols } else { &all[..] };
            if !self.load(cx, first, node)? {
                return Ok(());
            }
            let types: Vec<DataType> = node.cols.iter().map(|&c| node.table.fields[c].1).collect();
            self.apply_filters(&node.filters, join_filters, &types)?;
            self.stage = Stage::Rest;
            if self.none_left() {
                self.finish(cx, "read");
            }
        }
        if self.stage == Stage::Rest {
            // Filter columns are loaded already, so this reads only what the output still needs.
            if self.load(cx, &all, node)? {
                self.stage = Stage::Done;
            }
        }
        Ok(())
    }

    fn finish(&mut self, cx: &mut Cx, state: &'static str) {
        cx.trace[self.trace.0].groups[self.trace.1].state = state;
        self.stage = Stage::Done;
    }
}

fn pages_with_rows(pages: &[PageLoc], rows: &[u32]) -> Vec<usize> {
    // Long runs of rows are common, so go through ranges instead of single rows.
    if let (Some(&a), Some(&b)) = (rows.first(), rows.last()) {
        if (b - a) as usize + 1 == rows.len() {
            return pages_for(pages, &[(a as u64, b as u64 + 1)]);
        }
    }
    (0..pages.len())
        .filter(|&i| {
            let p = &pages[i];
            let at = rows.partition_point(|&r| (r as u64) < p.first_row);
            at < rows.len() && (rows[at] as u64) < p.first_row + p.rows
        })
        .collect()
}

impl Op for Scan {
    fn next(&mut self, cx: &mut Cx) -> Result<Poll> {
        if (cx.now)() > cx.deadline {
            return Ok(Poll::Pending);
        }
        if !self.started {
            self.start(cx);
        }
        loop {
            if let Some(b) = self.out.pop_front() {
                self.produced += b.len as u64;
                return Ok(Poll::Batch(b));
            }
            if self.node.limit.is_some_and(|l| self.produced >= l) {
                return Ok(Poll::Done);
            }
            while self.tasks.len() < self.window && self.next_file < self.node.files.len() {
                if !self.open_next(cx)? {
                    // Ask for the other footers now, so that they arrive together.
                    if self.node.limit.is_none() {
                        for i in self.next_file + 1..self.node.files.len() {
                            let file = self.node.table.files[self.node.files[i]].file;
                            footer(cx, file)?;
                        }
                    }
                    break;
                }
            }
            if self.tasks.is_empty() {
                return Ok(if self.next_file < self.node.files.len() { Poll::Pending } else { Poll::Done });
            }
            for t in self.tasks.iter_mut().take(self.window) {
                t.advance(cx, &self.node, &self.filter_cols, &self.join_filters)?;
                // Decoding ahead would hold many row groups in memory. Requesting ahead does not.
                if t.stage == Stage::Done {
                    break;
                }
            }
            if self.tasks[0].stage != Stage::Done {
                return Ok(Poll::Pending);
            }
            let t = self.tasks.pop_front().unwrap();
            self.window = (self.window * 2).min(WINDOW);
            if !t.none_left() {
                self.emit(t);
            }
        }
    }
}
