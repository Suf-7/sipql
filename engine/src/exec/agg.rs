use super::keys::{KeyEncoder, KeyTable};
use super::{Child, Cx, Op, Poll, BATCH_ROWS};
use crate::expr::{eval_col, select};
use crate::plan::{AggCall, AggFn, BExpr};
use crate::types::*;
use std::cmp::Ordering;
use std::sync::Arc;

/// Running state of one aggregate, with one entry per group.
pub enum State {
    Count(Vec<i64>),
    SumInt(Vec<i64>, Vec<bool>),
    SumFloat(Vec<f64>, Vec<bool>),
    Avg(Vec<f64>, Vec<i64>),
    /// Integers and dates. The flag is +1 for max and -1 for min.
    BestInt(Vec<i64>, Vec<bool>, bool),
    BestFloat(Vec<f64>, Vec<bool>, bool),
    BestAny(Vec<Value>, bool),
    /// Welford's method: count, mean, sum of squared distances.
    Stddev(Vec<(f64, f64, f64)>),
    Quantile(Vec<Vec<f64>>, f64),
    Distinct(Vec<i64>, KeyEncoder, KeyTable),
}

impl State {
    pub fn new(a: &AggCall) -> State {
        let arg = a.arg.as_ref().map_or(DataType::Int, |e| e.ty());
        match a.f {
            AggFn::Count if a.distinct => State::Distinct(vec![], KeyEncoder::new(vec![arg]), KeyTable::new(3)),
            AggFn::Count => State::Count(vec![]),
            AggFn::Sum if a.ty == DataType::Float => State::SumFloat(vec![], vec![]),
            AggFn::Sum => State::SumInt(vec![], vec![]),
            AggFn::Avg => State::Avg(vec![], vec![]),
            AggFn::Stddev => State::Stddev(vec![]),
            AggFn::Quantile(q) => State::Quantile(vec![], q),
            f => {
                let max = f == AggFn::Max;
                match arg {
                    DataType::Float => State::BestFloat(vec![], vec![], max),
                    DataType::Str | DataType::Bool => State::BestAny(vec![], max),
                    _ => State::BestInt(vec![], vec![], max),
                }
            }
        }
    }

    pub fn resize(&mut self, n: usize) {
        match self {
            State::Count(v) | State::Distinct(v, ..) => v.resize(n, 0),
            State::SumInt(v, s) | State::BestInt(v, s, _) => {
                v.resize(n, 0);
                s.resize(n, false);
            }
            State::SumFloat(v, s) | State::BestFloat(v, s, _) => {
                v.resize(n, 0.0);
                s.resize(n, false);
            }
            State::Avg(v, c) => {
                v.resize(n, 0.0);
                c.resize(n, 0);
            }
            State::BestAny(v, _) => v.resize(n, Value::Null),
            State::Stddev(v) => v.resize(n, (0.0, 0.0, 0.0)),
            State::Quantile(v, _) => v.resize(n, vec![]),
        }
    }

    /// Add rows. `groups[i]` is the group of row i.
    pub fn update(&mut self, groups: &[u32], arg: Option<&Column>) -> Result<()> {
        let Some(c) = arg else {
            if let State::Count(v) = self {
                groups.iter().for_each(|&g| v[g as usize] += 1);
            }
            return Ok(());
        };
        macro_rules! each {
            ($vals:expr, |$g:ident, $x:ident| $body:expr) => {
                match &c.valid {
                    None => groups.iter().zip($vals).for_each(|(&g, &$x)| {
                        let $g = g as usize;
                        $body
                    }),
                    Some(ok) => groups.iter().zip($vals).zip(ok).for_each(|((&g, &$x), ok)| {
                        if *ok {
                            let $g = g as usize;
                            $body
                        }
                    }),
                }
            };
        }
        match (self, &c.data) {
            (State::Count(v), _) => match &c.valid {
                None => groups.iter().for_each(|&g| v[g as usize] += 1),
                Some(ok) => groups.iter().zip(ok).for_each(|(&g, ok)| v[g as usize] += *ok as i64),
            },
            (State::SumInt(v, seen), Data::I64(x)) => {
                let mut overflow = false;
                each!(x, |g, x| {
                    let (s, o) = v[g].overflowing_add(x);
                    v[g] = s;
                    overflow |= o;
                    seen[g] = true;
                });
                if overflow {
                    return Err("Integer overflow in sum. Cast to DOUBLE to allow larger values".into());
                }
            }
            (State::SumFloat(v, seen), Data::F64(x)) => each!(x, |g, x| {
                v[g] += x;
                seen[g] = true;
            }),
            (State::Avg(v, n), Data::F64(x)) => each!(x, |g, x| {
                v[g] += x;
                n[g] += 1;
            }),
            (State::BestInt(v, seen, max), Data::I64(x)) => {
                let max = *max;
                each!(x, |g, x| if !seen[g] || (x != v[g] && (x > v[g]) == max) {
                    v[g] = x;
                    seen[g] = true;
                })
            }
            (State::BestFloat(v, seen, max), Data::F64(x)) => {
                let want = if *max { Ordering::Greater } else { Ordering::Less };
                each!(x, |g, x| if !seen[g] || cmp_f64(x, v[g]) == want {
                    v[g] = x;
                    seen[g] = true;
                })
            }
            (State::BestAny(v, max), data) => {
                let want = if *max { Ordering::Greater } else { Ordering::Less };
                for (i, &g) in groups.iter().enumerate() {
                    if !c.is_valid(i) {
                        continue;
                    }
                    let best = &mut v[g as usize];
                    let better = match (&*best, data) {
                        (Value::Str(b), Data::Str { codes, dict }) => dict[codes[i] as usize].cmp(b) == want,
                        (Value::Bool(b), Data::Bool(x)) => x[i].cmp(b) == want,
                        _ => true,
                    };
                    if better {
                        *best = c.get(i);
                    }
                }
            }
            (State::Stddev(v), Data::F64(x)) => each!(x, |g, x| {
                let (n, mean, m2) = &mut v[g];
                *n += 1.0;
                let d = x - *mean;
                *mean += d / *n;
                *m2 += d * (x - *mean);
            }),
            (State::Quantile(v, _), Data::F64(x)) => each!(x, |g, x| v[g].push(x)),
            (State::Distinct(v, enc, table), _) => {
                let words = enc.encode(&[Arc::new(c.clone())], c.len(), true);
                for (&g, w) in groups.iter().zip(words.chunks_exact(2)) {
                    if w[1] == 0 && table.insert(&[g as u64, w[0], 0]).1 {
                        v[g as usize] += 1;
                    }
                }
            }
            _ => return Err("Internal error: aggregate over the wrong type".into()),
        }
        Ok(())
    }

    pub fn finish(self, ty: DataType) -> Column {
        match self {
            State::Count(v) | State::Distinct(v, ..) => Column::new(ty, Data::I64(v), None),
            State::SumInt(v, s) | State::BestInt(v, s, _) => Column::new(ty, Data::I64(v), Some(s)),
            State::SumFloat(v, s) | State::BestFloat(v, s, _) => Column::new(ty, Data::F64(v), Some(s)),
            State::Avg(v, n) => {
                let vals = v.iter().zip(&n).map(|(v, n)| if *n > 0 { v / *n as f64 } else { 0.0 }).collect();
                Column::new(ty, Data::F64(vals), Some(n.iter().map(|n| *n > 0).collect()))
            }
            State::BestAny(v, _) => Column::from_values(&v, ty),
            State::Stddev(v) => Column::new(
                ty,
                Data::F64(v.iter().map(|(n, _, m2)| if *n > 1.0 { (m2 / (n - 1.0)).sqrt() } else { 0.0 }).collect()),
                Some(v.iter().map(|(n, ..)| *n > 1.0).collect()),
            ),
            State::Quantile(v, q) => {
                let vals: Vec<Value> = v
                    .into_iter()
                    .map(|mut x| {
                        if x.is_empty() {
                            return Value::Null;
                        }
                        let at = q * (x.len() - 1) as f64;
                        let (lo, frac) = (at.floor() as usize, at.fract());
                        let (_, a, rest) = x.select_nth_unstable_by(lo, |a, b| cmp_f64(*a, *b));
                        let a = *a;
                        if frac == 0.0 {
                            return Value::Float(a);
                        }
                        let b = rest.iter().copied().min_by(|a, b| cmp_f64(*a, *b)).unwrap_or(a);
                        Value::Float(a + (b - a) * frac)
                    })
                    .collect();
                Column::from_values(&vals, ty)
            }
        }
    }
}

pub struct Aggregate {
    input: Child,
    groups: Vec<BExpr>,
    aggs: Vec<AggCall>,
    encoder: KeyEncoder,
    table: KeyTable,
    states: Vec<State>,
    /// For one small non-negative integer key: value to group id, without hashing.
    direct: Vec<u32>,
    out: Option<(Batch, usize)>,
}

const DIRECT: usize = 1 << 12;

impl Aggregate {
    pub fn new(input: Child, groups: Vec<BExpr>, aggs: Vec<AggCall>) -> Self {
        let encoder = KeyEncoder::new(groups.iter().map(|g| g.ty()).collect());
        let table = KeyTable::new(encoder.width());
        let states = aggs.iter().map(State::new).collect();
        Aggregate { input, groups, aggs, encoder, table, states, direct: vec![], out: None }
    }

    fn consume(&mut self, b: &Batch) -> Result<()> {
        let ids: Vec<u32> = if self.groups.is_empty() {
            vec![0; b.len]
        } else {
            let cols = self.groups.iter().map(|g| eval_col(g, b)).collect::<Result<Vec<_>>>()?;
            if let [c] = &cols[..] {
                if let (Data::I64(v), None) = (&c.data, &c.valid) {
                    if v.iter().all(|x| (0..DIRECT as i64).contains(x)) {
                        self.direct.resize(DIRECT, u32::MAX);
                        let ids: Vec<u32> = v
                            .iter()
                            .map(|&x| {
                                let id = &mut self.direct[x as usize];
                                if *id == u32::MAX {
                                    *id = self.table.insert(&[x as u64, 0]).0;
                                }
                                *id
                            })
                            .collect();
                        return self.update(b, ids);
                    }
                }
            }
            let words = self.encoder.encode(&cols, b.len, true);
            let w = self.encoder.width();
            // Sorted input repeats keys, so check the previous one first.
            let mut last: (&[u64], u32) = (&[], 0);
            words
                .chunks_exact(w)
                .map(|k| {
                    if k != last.0 {
                        last = (k, self.table.insert(k).0);
                    }
                    last.1
                })
                .collect()
        };
        self.update(b, ids)
    }

    fn update(&mut self, b: &Batch, ids: Vec<u32>) -> Result<()> {
        let n = if self.groups.is_empty() { 1 } else { self.table.len() };
        for (a, s) in self.aggs.iter().zip(&mut self.states) {
            s.resize(n);
            let arg = a.arg.as_ref().map(|e| eval_col(e, b)).transpose()?;
            match &a.filter {
                None => s.update(&ids, arg.as_deref())?,
                Some(f) => {
                    let keep = select(f, b)?;
                    let ids: Vec<u32> = keep.iter().map(|&i| ids[i as usize]).collect();
                    s.update(&ids, arg.map(|c| c.take(&keep)).as_ref())?;
                }
            }
        }
        Ok(())
    }

    fn finish(&mut self) -> Batch {
        let n = if self.groups.is_empty() { 1 } else { self.table.len() };
        let mut cols: Vec<ColRef> =
            (0..self.groups.len()).map(|k| Arc::new(self.encoder.decode(&self.table, k))).collect();
        for (a, mut s) in self.aggs.iter().zip(std::mem::take(&mut self.states)) {
            s.resize(n);
            cols.push(Arc::new(s.finish(a.ty)));
        }
        Batch { cols, len: n }
    }
}

impl Op for Aggregate {
    fn next(&mut self, cx: &mut Cx) -> Result<Poll> {
        while self.out.is_none() {
            match self.input.next(cx)? {
                Poll::Pending => return Ok(Poll::Pending),
                Poll::Batch(b) => self.consume(&b)?,
                Poll::Done => self.out = Some((self.finish(), 0)),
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
