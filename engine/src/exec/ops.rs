//! Every operator except scan and aggregate.

use super::agg::State;
use super::keys::{KeyEncoder, KeyTable};
use super::{Child, Cx, KeyFilter, Op, Poll, BATCH_ROWS};
use crate::expr::{eval_col, select};
use crate::plan::*;
use crate::sql::ast::JoinKind;
use crate::types::*;
use std::cmp::Ordering;
use std::sync::Arc;

pub struct Values(Option<Batch>);

impl Values {
    pub fn new(schema: &Schema, rows: &[Vec<Value>]) -> Values {
        let cols = schema
            .iter()
            .enumerate()
            .map(|(i, f)| {
                let vals: Vec<Value> = rows.iter().map(|r| r[i].clone()).collect();
                Arc::new(Column::from_values(&vals, f.ty))
            })
            .collect();
        Values(Some(Batch { cols, len: rows.len() }))
    }
}

impl Op for Values {
    fn next(&mut self, _: &mut Cx) -> Result<Poll> {
        Ok(self.0.take().map_or(Poll::Done, Poll::Batch))
    }
}

pub struct Filter {
    pub input: Child,
    pub pred: BExpr,
}

impl Op for Filter {
    fn next(&mut self, cx: &mut Cx) -> Result<Poll> {
        loop {
            match self.input.next(cx)? {
                Poll::Batch(b) => {
                    let keep = select(&self.pred, &b)?;
                    if keep.len() == b.len {
                        return Ok(Poll::Batch(b));
                    }
                    if !keep.is_empty() {
                        return Ok(Poll::Batch(b.take(&keep)));
                    }
                }
                other => return Ok(other),
            }
        }
    }
}

pub struct Project {
    pub input: Child,
    pub exprs: Vec<BExpr>,
}

impl Op for Project {
    fn next(&mut self, cx: &mut Cx) -> Result<Poll> {
        Ok(match self.input.next(cx)? {
            Poll::Batch(b) => {
                let cols = self.exprs.iter().map(|e| eval_col(e, &b)).collect::<Result<_>>()?;
                Poll::Batch(Batch { cols, len: b.len })
            }
            other => other,
        })
    }
}

pub struct Limit {
    pub input: Child,
    pub left: Option<u64>,
    pub skip: u64,
}

impl Op for Limit {
    fn next(&mut self, cx: &mut Cx) -> Result<Poll> {
        loop {
            if self.left == Some(0) {
                return Ok(Poll::Done);
            }
            match self.input.next(cx)? {
                Poll::Batch(b) => {
                    let from = self.skip.min(b.len as u64) as usize;
                    self.skip -= from as u64;
                    let to = self.left.map_or(b.len, |l| b.len.min(from.saturating_add(l as usize)));
                    if from < to {
                        self.left = self.left.map(|l| l - (to - from) as u64);
                        return Ok(Poll::Batch(b.slice(from, to)));
                    }
                }
                other => return Ok(other),
            }
        }
    }
}

pub struct Union {
    pub inputs: Vec<Child>,
    pub at: usize,
}

impl Op for Union {
    fn next(&mut self, cx: &mut Cx) -> Result<Poll> {
        while let Some(c) = self.inputs.get_mut(self.at) {
            match c.next(cx)? {
                Poll::Done => self.at += 1,
                other => return Ok(other),
            }
        }
        Ok(Poll::Done)
    }
}

// ---- Join ----

/// Hash join. The right input is read first and becomes the hash table.
pub struct Join {
    left: Child,
    right: Child,
    kind: JoinKind,
    on: Vec<(BExpr, BExpr)>,
    runtime: Vec<(usize, usize)>,
    right_types: Vec<DataType>,
    encoder: KeyEncoder,
    table: KeyTable,
    building: Vec<Batch>,
    build: Option<Batch>,
    /// First row of each key, and for each row the next one with the same key.
    head: Vec<u32>,
    chain: Vec<u32>,
    /// Current left batch, first match of each row, row cursor, and position in the chain.
    probe: Option<(Batch, Vec<u32>, usize, u32)>,
}

const NONE: u32 = u32::MAX;

impl Join {
    pub fn new(
        left: Child,
        right: Child,
        kind: JoinKind,
        on: Vec<(BExpr, BExpr)>,
        runtime: Vec<(usize, usize)>,
        right_types: Vec<DataType>,
    ) -> Join {
        let encoder = KeyEncoder::new(on.iter().map(|(_, b)| b.ty()).collect());
        let table = KeyTable::new(encoder.width());
        Join {
            left,
            right,
            kind,
            on,
            runtime,
            right_types,
            encoder,
            table,
            building: vec![],
            build: None,
            head: vec![],
            chain: vec![],
            probe: None,
        }
    }

    fn finish_build(&mut self, cx: &mut Cx) -> Result<()> {
        let b = Batch::concat(&self.right_types, &std::mem::take(&mut self.building));
        if b.len >= NONE as usize {
            return Err("The build side of this join is too large".into());
        }
        let cols = self.on.iter().map(|(_, e)| eval_col(e, &b)).collect::<Result<Vec<_>>>()?;
        let w = self.encoder.width();
        let words = self.encoder.encode(&cols, b.len, true);
        self.chain = vec![NONE; b.len];
        // Backwards, so that each chain lists rows in input order.
        for i in (0..b.len).rev() {
            let key = &words[i * w..(i + 1) * w];
            // NULL never equals anything.
            if key[w - 1] != 0 {
                continue;
            }
            let (id, new) = self.table.insert(key);
            if new {
                self.head.push(i as u32);
            } else {
                self.chain[i] = self.head[id as usize];
                self.head[id as usize] = i as u32;
            }
        }
        for &(k, slot) in &self.runtime {
            let mut keys: Vec<i64> = match &cols[k].data {
                Data::I64(v) => (0..b.len).filter(|&i| cols[k].is_valid(i)).map(|i| v[i]).collect(),
                _ => continue,
            };
            keys.sort_unstable();
            keys.dedup();
            let (min, max) = (keys.first().copied().unwrap_or(1), keys.last().copied().unwrap_or(0));
            cx.filters.insert(slot, KeyFilter { min, max, keys: (keys.len() <= 10_000).then_some(keys) });
        }
        self.build = Some(b);
        Ok(())
    }
}

impl Op for Join {
    fn next(&mut self, cx: &mut Cx) -> Result<Poll> {
        while self.build.is_none() {
            match self.right.next(cx)? {
                Poll::Pending => return Ok(Poll::Pending),
                Poll::Batch(b) => self.building.push(b),
                Poll::Done => self.finish_build(cx)?,
            }
        }
        let build = self.build.as_ref().unwrap();
        if build.len == 0 && self.kind == JoinKind::Inner {
            return Ok(Poll::Done);
        }
        loop {
            if self.probe.is_none() {
                match self.left.next(cx)? {
                    Poll::Batch(b) => {
                        let cols = self.on.iter().map(|(e, _)| eval_col(e, &b)).collect::<Result<Vec<_>>>()?;
                        let w = self.encoder.width();
                        let words = self.encoder.encode(&cols, b.len, false);
                        let first: Vec<u32> = words
                            .chunks_exact(w)
                            .map(|k| {
                                if k[w - 1] != 0 {
                                    return NONE;
                                }
                                self.table.find(k).map_or(NONE, |id| self.head[id as usize])
                            })
                            .collect();
                        let start = first.first().copied().unwrap_or(NONE);
                        self.probe = Some((b, first, 0, start));
                    }
                    other => return Ok(other),
                }
            }
            let (b, first, row, at) = self.probe.as_mut().unwrap();
            let (mut l, mut r) = (vec![], vec![]);
            while *row < b.len && l.len() < BATCH_ROWS {
                if *at == NONE {
                    if first[*row] == NONE && self.kind == JoinKind::Left {
                        l.push(*row as u32);
                        r.push(NONE);
                    }
                    *row += 1;
                    *at = first.get(*row).copied().unwrap_or(NONE);
                } else {
                    l.push(*row as u32);
                    r.push(*at);
                    *at = self.chain[*at as usize];
                    if *at == NONE {
                        *row += 1;
                        *at = first.get(*row).copied().unwrap_or(NONE);
                    }
                }
            }
            let out = (!l.is_empty()).then(|| {
                // Looking up a dimension usually matches each row once. Then nothing moves.
                let same = l.len() == b.len && l.iter().enumerate().all(|(i, &r)| i as u32 == r);
                let mut cols = if same { b.cols.clone() } else { b.take(&l).cols };
                cols.extend(
                    build
                        .cols
                        .iter()
                        .map(|c| Arc::new(if self.kind == JoinKind::Left { c.take_or_null(&r) } else { c.take(&r) })),
                );
                Batch { cols, len: l.len() }
            });
            if *row >= b.len {
                self.probe = None;
            }
            if let Some(out) = out {
                return Ok(Poll::Batch(out));
            }
        }
    }
}

// ---- Sort ----

struct SortCols(Vec<(ColRef, bool, bool)>);

impl SortCols {
    fn new(keys: &[SortKey], b: &Batch) -> Result<SortCols> {
        keys.iter().map(|k| Ok((eval_col(&k.expr, b)?, k.desc, k.nulls_first))).collect::<Result<_>>().map(SortCols)
    }
    fn cmp(&self, a: usize, b: usize) -> Ordering {
        for (c, desc, nulls_first) in &self.0 {
            let o = match (c.is_valid(a), c.is_valid(b)) {
                (true, true) => {
                    let o = c.cmp_rows(a, b);
                    if *desc {
                        o.reverse()
                    } else {
                        o
                    }
                }
                (false, false) => Ordering::Equal,
                (a_valid, _) => {
                    if a_valid != *nulls_first {
                        Ordering::Less
                    } else {
                        Ordering::Greater
                    }
                }
            };
            if o != Ordering::Equal {
                return o;
            }
        }
        Ordering::Equal
    }
}

pub struct Sort {
    input: Child,
    keys: Vec<SortKey>,
    limit: Option<u64>,
    types: Vec<DataType>,
    held: Vec<Batch>,
    held_rows: usize,
    out: Option<(Batch, usize)>,
}

impl Sort {
    pub fn new(input: Child, keys: Vec<SortKey>, limit: Option<u64>, types: Vec<DataType>) -> Sort {
        Sort { input, keys, limit, types, held: vec![], held_rows: 0, out: None }
    }
    fn sorted(&mut self) -> Result<Batch> {
        let b = Batch::concat(&self.types, &std::mem::take(&mut self.held));
        let cols = SortCols::new(&self.keys, &b)?;
        let mut idx: Vec<u32> = (0..b.len as u32).collect();
        // Ties keep input order, which makes results repeatable.
        let order = |a: &u32, b: &u32| cols.cmp(*a as usize, *b as usize).then(a.cmp(b));
        let keep = self.limit.map_or(b.len, |l| b.len.min(l as usize));
        if keep < b.len {
            if keep > 0 {
                idx.select_nth_unstable_by(keep - 1, order);
            }
            idx.truncate(keep);
        }
        idx.sort_unstable_by(order);
        Ok(b.take(&idx))
    }
}

impl Op for Sort {
    fn next(&mut self, cx: &mut Cx) -> Result<Poll> {
        while self.out.is_none() {
            match self.input.next(cx)? {
                Poll::Pending => return Ok(Poll::Pending),
                Poll::Batch(b) => {
                    self.held_rows += b.len;
                    self.held.push(b);
                    // With a limit there is no need to hold more than the best rows so far.
                    if self.limit.is_some_and(|l| self.held_rows > (l as usize).saturating_mul(2).max(8 * BATCH_ROWS)) {
                        let best = self.sorted()?;
                        self.held_rows = best.len;
                        self.held.push(best);
                    }
                }
                Poll::Done => self.out = Some((self.sorted()?, 0)),
            }
        }
        let (b, at) = self.out.as_mut().unwrap();
        if *at >= b.len {
            return Ok(Poll::Done);
        }
        let to = (*at + BATCH_ROWS).min(b.len);
        let piece = b.slice(*at, to);
        *at = to;
        Ok(Poll::Batch(piece))
    }
}

// ---- Window ----

pub struct Window {
    input: Child,
    calls: Vec<WinCall>,
    types: Vec<DataType>,
    held: Vec<Batch>,
    out: Option<(Batch, usize)>,
}

impl Window {
    pub fn new(input: Child, calls: Vec<WinCall>, types: Vec<DataType>) -> Window {
        Window { input, calls, types, held: vec![], out: None }
    }
}

fn window_column(call: &WinCall, b: &Batch) -> Result<Column> {
    let n = b.len;
    let part_keys: Vec<SortKey> =
        call.partition.iter().map(|e| SortKey { expr: e.clone(), desc: false, nulls_first: false }).collect();
    let parts = SortCols::new(&part_keys, b)?;
    let order = SortCols::new(&call.order, b)?;
    let mut idx: Vec<u32> = (0..n as u32).collect();
    idx.sort_unstable_by(|&x, &y| {
        let (i, j) = (x as usize, y as usize);
        parts.cmp(i, j).then_with(|| order.cmp(i, j)).then(x.cmp(&y))
    });
    let arg = call.arg.as_ref().map(|e| eval_col(e, b)).transpose()?;
    let same = |s: &SortCols, i: usize, j: usize| s.cmp(idx[i] as usize, idx[j] as usize) == Ordering::Equal;

    // `from[row]` picks the source row for lag and lead.
    if let WinFn::Lag(by) = call.f {
        let mut from = vec![NONE; n];
        let mut start = 0;
        while start < n {
            let end = (start + 1..n).find(|&k| !same(&parts, start, k)).unwrap_or(n);
            for k in start..end {
                let src = k as i64 - by;
                if src >= start as i64 && src < end as i64 {
                    from[idx[k] as usize] = idx[src as usize];
                }
            }
            start = end;
        }
        return Ok(arg.unwrap().take_or_null(&from));
    }

    if let WinFn::Agg(f) = call.f {
        let agg = AggCall { f, arg: call.arg.clone(), distinct: false, filter: None, ty: call.ty };
        // Results in sorted order, one per peer group, then spread back to rows.
        let mut peers = vec![0u32; n];
        let mut results: Vec<Column> = vec![];
        let mut start = 0;
        let mut count = 0u32;
        while start < n {
            let end = (start + 1..n).find(|&k| !same(&parts, start, k)).unwrap_or(n);
            if call.order.is_empty() {
                let mut s = State::new(&agg);
                s.resize(1);
                let rows = &idx[start..end];
                s.update(&vec![0; rows.len()], arg.as_ref().map(|a| a.take(rows)).as_ref())?;
                results.push(s.finish(call.ty));
                rows.iter().for_each(|&r| peers[r as usize] = count);
                count += 1;
            } else {
                // Running frame: from the start of the partition through the current peers.
                let mut run = Running::new(f, call.ty);
                let mut at = start;
                let mut vals = vec![];
                while at < end {
                    let stop = (at + 1..end).find(|&k| !same(&order, at, k)).unwrap_or(end);
                    for k in at..stop {
                        run.add(arg.as_deref(), idx[k] as usize)?;
                        peers[idx[k] as usize] = count;
                    }
                    vals.push(run.value());
                    count += 1;
                    at = stop;
                }
                results.push(Column::from_values(&vals, call.ty));
            }
            start = end;
        }
        let all = Column::concat(call.ty, &results.iter().collect::<Vec<_>>());
        return Ok(all.take(&peers));
    }

    let mut out = vec![0i64; n];
    let (mut row, mut rank, mut dense) = (0, 0, 0);
    for k in 0..n {
        if k == 0 || !same(&parts, k - 1, k) {
            (row, rank, dense) = (0, 1, 1);
        } else if !same(&order, k - 1, k) {
            rank = row + 1;
            dense += 1;
        }
        row += 1;
        out[idx[k] as usize] = match call.f {
            WinFn::RowNumber => row,
            WinFn::Rank => rank,
            _ => dense,
        };
    }
    Ok(Column::new(DataType::Int, Data::I64(out), None))
}

struct Running {
    f: AggFn,
    ty: DataType,
    n: i64,
    int: i64,
    float: f64,
    best: Value,
}

impl Running {
    fn new(f: AggFn, ty: DataType) -> Running {
        Running { f, ty, n: 0, int: 0, float: 0.0, best: Value::Null }
    }
    fn add(&mut self, arg: Option<&Column>, row: usize) -> Result<()> {
        let v = arg.map_or(Value::Int(1), |c| c.get(row));
        if v.is_null() {
            return Ok(());
        }
        self.n += 1;
        match self.f {
            AggFn::Sum | AggFn::Avg => match &v {
                Value::Float(x) => self.float += x,
                v => self.int = self.int.checked_add(v.as_i64().unwrap_or(0)).ok_or("Integer overflow in sum")?,
            },
            AggFn::Min | AggFn::Max => {
                let want = if self.f == AggFn::Max { Ordering::Greater } else { Ordering::Less };
                let better = match (&v, &self.best) {
                    (_, Value::Null) => true,
                    (Value::Float(a), Value::Float(b)) => cmp_f64(*a, *b) == want,
                    (a, b) => a.compare(b) == Some(want),
                };
                if better {
                    self.best = v;
                }
            }
            _ => {}
        }
        Ok(())
    }
    fn value(&self) -> Value {
        match self.f {
            AggFn::Count => Value::Int(self.n),
            _ if self.n == 0 => Value::Null,
            AggFn::Avg => Value::Float(self.float / self.n as f64),
            AggFn::Sum if self.ty == DataType::Float => Value::Float(self.float),
            AggFn::Sum => Value::Int(self.int),
            _ => self.best.clone(),
        }
    }
}

impl Op for Window {
    fn next(&mut self, cx: &mut Cx) -> Result<Poll> {
        while self.out.is_none() {
            match self.input.next(cx)? {
                Poll::Pending => return Ok(Poll::Pending),
                Poll::Batch(b) => self.held.push(b),
                Poll::Done => {
                    let mut b = Batch::concat(&self.types, &std::mem::take(&mut self.held));
                    let extra =
                        self.calls.iter().map(|c| window_column(c, &b).map(Arc::new)).collect::<Result<Vec<_>>>()?;
                    b.cols.extend(extra);
                    self.out = Some((b, 0));
                }
            }
        }
        let (b, at) = self.out.as_mut().unwrap();
        if *at >= b.len {
            return Ok(Poll::Done);
        }
        let to = (*at + BATCH_ROWS).min(b.len);
        let piece = b.slice(*at, to);
        *at = to;
        Ok(Poll::Batch(piece))
    }
}
