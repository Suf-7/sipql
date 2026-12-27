//! Vectorised expression evaluation: one operator at a time over whole columns.

use crate::plan::{BExpr, Fun, Part};
use crate::sql::ast::BinOp;
use crate::types::*;
use std::cmp::Ordering;
use std::sync::Arc;

/// A column, or one value that stands for every row.
#[derive(Clone, Debug)]
pub enum Datum {
    Col(ColRef),
    Scalar(Value),
}

impl Datum {
    pub fn into_col(self, ty: DataType, n: usize) -> ColRef {
        match self {
            Datum::Col(c) => c,
            Datum::Scalar(v) => Arc::new(Column::repeat(&v, ty, n)),
        }
    }
    fn is_null_scalar(&self) -> bool {
        matches!(self, Datum::Scalar(Value::Null))
    }
    fn valid(&self) -> Option<&Vec<bool>> {
        match self {
            Datum::Col(c) => c.valid.as_ref(),
            _ => None,
        }
    }
    fn get(&self, i: usize) -> Value {
        match self {
            Datum::Col(c) => c.get(i),
            Datum::Scalar(v) => v.clone(),
        }
    }
}

enum Arg<'a, T> {
    Slice(&'a [T]),
    Const(T),
}

fn ints(d: &Datum) -> Arg<'_, i64> {
    match d {
        Datum::Col(c) => match &c.data {
            Data::I64(v) => Arg::Slice(v),
            _ => Arg::Const(0),
        },
        Datum::Scalar(v) => Arg::Const(v.as_i64().unwrap_or(0)),
    }
}

fn floats(d: &Datum) -> Arg<'_, f64> {
    match d {
        Datum::Col(c) => match &c.data {
            Data::F64(v) => Arg::Slice(v),
            _ => Arg::Const(0.0),
        },
        Datum::Scalar(v) => Arg::Const(v.as_f64().unwrap_or(0.0)),
    }
}

#[inline(always)]
fn zip<A: Copy, B: Copy, R>(a: Arg<A>, b: Arg<B>, n: usize, f: impl Fn(A, B) -> R) -> Vec<R> {
    match (a, b) {
        (Arg::Slice(a), Arg::Slice(b)) => a.iter().zip(b).map(|(x, y)| f(*x, *y)).collect(),
        (Arg::Slice(a), Arg::Const(y)) => a.iter().map(|x| f(*x, y)).collect(),
        (Arg::Const(x), Arg::Slice(b)) => b.iter().map(|y| f(x, *y)).collect(),
        (Arg::Const(x), Arg::Const(y)) => (0..n).map(|_| f(x, y)).collect(),
    }
}

fn both_valid(a: &Datum, b: &Datum) -> Option<Vec<bool>> {
    match (a.valid(), b.valid()) {
        (None, None) => None,
        (Some(v), None) | (None, Some(v)) => Some(v.clone()),
        (Some(x), Some(y)) => Some(x.iter().zip(y).map(|(a, b)| *a && *b).collect()),
    }
}

fn col(ty: DataType, data: Data, valid: Option<Vec<bool>>) -> Datum {
    Datum::Col(Arc::new(Column::new(ty, data, valid)))
}

/// Evaluate an expression that uses no columns.
pub fn constant(e: &BExpr) -> Option<Value> {
    if let BExpr::Lit(v, _) = e {
        return Some(v.clone());
    }
    if !e.all_cols(&|_| false) {
        return None;
    }
    match eval(e, &Batch { cols: vec![], len: 1 }).ok()? {
        Datum::Scalar(v) => Some(v),
        Datum::Col(c) => Some(c.get(0)),
    }
}

pub fn eval_col(e: &BExpr, b: &Batch) -> Result<ColRef> {
    Ok(eval(e, b)?.into_col(e.ty(), b.len))
}

/// Row numbers where the predicate is true. NULL counts as false.
pub fn select(pred: &BExpr, b: &Batch) -> Result<Vec<u32>> {
    Ok(match eval(pred, b)? {
        Datum::Scalar(Value::Bool(true)) => (0..b.len as u32).collect(),
        Datum::Scalar(_) => vec![],
        Datum::Col(c) => {
            let Data::Bool(v) = &c.data else { return Err("Internal error: predicate is not a condition".into()) };
            match &c.valid {
                None => v.iter().enumerate().filter(|(_, x)| **x).map(|(i, _)| i as u32).collect(),
                Some(ok) => (0..b.len).filter(|&i| v[i] && ok[i]).map(|i| i as u32).collect(),
            }
        }
    })
}

pub fn eval(e: &BExpr, b: &Batch) -> Result<Datum> {
    let n = b.len;
    match e {
        BExpr::Col(i, _) => Ok(Datum::Col(b.cols[*i].clone())),
        BExpr::Lit(v, _) => Ok(Datum::Scalar(v.clone())),
        BExpr::Binary(op @ (BinOp::And | BinOp::Or), x, y, _) => logic(*op, eval(x, b)?, eval(y, b)?, n),
        BExpr::Binary(op, x, y, ty) => binary(*op, eval(x, b)?, eval(y, b)?, x.ty(), *ty, n),
        BExpr::Not(x) => Ok(match eval(x, b)? {
            Datum::Scalar(Value::Bool(v)) => Datum::Scalar(Value::Bool(!v)),
            Datum::Scalar(_) => Datum::Scalar(Value::Null),
            Datum::Col(c) => match &c.data {
                Data::Bool(v) => col(DataType::Bool, Data::Bool(v.iter().map(|x| !x).collect()), c.valid.clone()),
                _ => return Err("Internal error: NOT on a non-condition".into()),
            },
        }),
        BExpr::Neg(x) => {
            let zero = if x.ty() == DataType::Float { Value::Float(-0.0) } else { Value::Int(0) };
            binary(BinOp::Sub, Datum::Scalar(zero), eval(x, b)?, x.ty(), x.ty(), n)
        }
        BExpr::IsNull(x, not) => Ok(match eval(x, b)? {
            Datum::Scalar(v) => Datum::Scalar(Value::Bool(v.is_null() != *not)),
            Datum::Col(c) => match &c.valid {
                None => Datum::Scalar(Value::Bool(*not)),
                Some(v) => col(DataType::Bool, Data::Bool(v.iter().map(|ok| ok == not).collect()), None),
            },
        }),
        BExpr::InList(x, list, not) => {
            let has_null = list.iter().any(|v| v.is_null());
            let x = eval(x, b)?;
            if let Datum::Scalar(Value::Null) = x {
                return Ok(Datum::Scalar(Value::Null));
            }
            let x = x.into_col(e_ty(e), n);
            let hit: Vec<bool> = match &x.data {
                Data::I64(v) => {
                    let mut set: Vec<i64> = list.iter().filter_map(|v| v.as_i64()).collect();
                    set.sort_unstable();
                    set.dedup();
                    int_set(v, &set)
                }
                Data::F64(v) => {
                    let set: Vec<f64> = list.iter().filter_map(|v| v.as_f64()).collect();
                    v.iter().map(|x| set.contains(x)).collect()
                }
                Data::Bool(v) => v.iter().map(|x| list.contains(&Value::Bool(*x))).collect(),
                Data::Str { codes, dict } => {
                    by_dict(codes, dict, |s| list.iter().any(|v| matches!(v, Value::Str(t) if t.as_ref() == s)))
                }
            };
            // `x IN (1, NULL)` is true or NULL, never false.
            let valid =
                if has_null { Some((0..n).map(|i| hit[i] && x.is_valid(i)).collect()) } else { x.valid.clone() };
            Ok(col(DataType::Bool, Data::Bool(hit.into_iter().map(|h| h != *not).collect()), valid))
        }
        BExpr::Like(x, pattern, not) => {
            let c = eval(x, b)?;
            if c.is_null_scalar() {
                return Ok(Datum::Scalar(Value::Null));
            }
            let c = c.into_col(DataType::Str, n);
            let Data::Str { codes, dict } = &c.data else { return Err("Internal error: LIKE on a non-string".into()) };
            let p: Vec<char> = pattern.chars().collect();
            let hit = by_dict(codes, dict, |s| like(&s.chars().collect::<Vec<_>>(), &p) != *not);
            Ok(col(DataType::Bool, Data::Bool(hit), c.valid.clone()))
        }
        BExpr::Case(whens, other, ty) => {
            // choice[i] is the branch that row i takes.
            let mut choice = vec![u32::MAX; n];
            let mut vals = vec![];
            for (k, (c, v)) in whens.iter().enumerate() {
                for i in select(c, b)? {
                    let slot = &mut choice[i as usize];
                    if *slot == u32::MAX {
                        *slot = k as u32;
                    }
                }
                vals.push(eval_col(v, b)?);
            }
            if let Some(o) = other {
                choice.iter_mut().filter(|c| **c == u32::MAX).for_each(|c| *c = vals.len() as u32);
                vals.push(eval_col(o, b)?);
            }
            Ok(Datum::Col(Arc::new(pick(&choice, &vals, *ty, n))))
        }
        BExpr::Cast(x, to) => cast(eval(x, b)?, x.ty(), *to, n),
        BExpr::Fun(f, args, ty) => {
            let vals = args.iter().map(|a| eval(a, b)).collect::<Result<Vec<_>>>()?;
            function(*f, vals, *ty, n)
        }
    }
}

fn e_ty(e: &BExpr) -> DataType {
    e.children()[0].ty()
}

/// Row i takes its value from `vals[choice[i]]`.
fn pick(choice: &[u32], vals: &[ColRef], ty: DataType, n: usize) -> Column {
    let parts: Vec<&Column> = vals.iter().map(|c| c.as_ref()).collect();
    let all = Column::concat(ty, &parts);
    let idx: Vec<u32> = (0..n)
        .map(|i| match choice[i] {
            u32::MAX => u32::MAX,
            k => k * n as u32 + i as u32,
        })
        .collect();
    all.take_or_null(&idx)
}

pub fn int_set(v: &[i64], set: &[i64]) -> Vec<bool> {
    match set {
        [] => vec![false; v.len()],
        [one] => v.iter().map(|x| x == one).collect(),
        [first, .., last] => {
            let span = last.wrapping_sub(*first) as u64;
            // Dense sets become a lookup table.
            if span < 1 << 16 {
                let mut table = vec![false; span as usize + 1];
                set.iter().for_each(|s| table[(s - first) as usize] = true);
                return v
                    .iter()
                    .map(|x| {
                        let d = x.wrapping_sub(*first) as u64;
                        d <= span && table[d as usize]
                    })
                    .collect();
            }
            v.iter().map(|x| set.binary_search(x).is_ok()).collect()
        }
    }
}

/// Test each distinct string once, unless there are more of them than rows.
fn by_dict(codes: &[u32], dict: &Dict, f: impl Fn(&str) -> bool) -> Vec<bool> {
    if dict.len() > codes.len() {
        return codes.iter().map(|&c| f(&dict[c as usize])).collect();
    }
    let hit: Vec<bool> = dict.iter().map(|s| f(s)).collect();
    codes.iter().map(|&c| hit[c as usize]).collect()
}

fn map_dict(c: &Column, f: impl Fn(&str) -> String) -> Datum {
    let Data::Str { codes, dict } = &c.data else { return Datum::Scalar(Value::Null) };
    let data = if dict.len() > codes.len() {
        let dict = codes.iter().map(|&c| f(&dict[c as usize]).into()).collect();
        Data::Str { codes: (0..codes.len() as u32).collect(), dict: Arc::new(dict) }
    } else {
        Data::Str { codes: codes.clone(), dict: Arc::new(dict.iter().map(|s| f(s).into()).collect()) }
    };
    col(DataType::Str, data, c.valid.clone())
}

/// SQL LIKE with % and _. Iterative with one point of backtracking, so it cannot blow up.
fn like(s: &[char], p: &[char]) -> bool {
    let (mut i, mut j) = (0, 0);
    let mut back: Option<(usize, usize)> = None;
    while i < s.len() {
        if j < p.len() && p[j] == '%' {
            back = Some((i, j));
            j += 1;
        } else if j < p.len() && (p[j] == '_' || p[j] == s[i]) {
            i += 1;
            j += 1;
        } else if let Some((bi, bj)) = back {
            i = bi + 1;
            j = bj + 1;
            back = Some((bi + 1, bj));
        } else {
            return false;
        }
    }
    p[j..].iter().all(|c| *c == '%')
}

fn logic(op: BinOp, x: Datum, y: Datum, n: usize) -> Result<Datum> {
    let decides = op == BinOp::Or; // the value that settles the result on its own
    let scalar = |d: &Datum| match d {
        Datum::Scalar(Value::Bool(v)) => Some(Some(*v)),
        Datum::Scalar(_) => Some(None),
        _ => None,
    };
    for (a, b) in [(&x, &y), (&y, &x)] {
        match scalar(a) {
            Some(Some(v)) if v == decides => return Ok(Datum::Scalar(Value::Bool(v))),
            Some(Some(_)) => return Ok(b.clone()),
            _ => {}
        }
    }
    let (x, y) = (x.into_col(DataType::Bool, n), y.into_col(DataType::Bool, n));
    let (Data::Bool(a), Data::Bool(b)) = (&x.data, &y.data) else {
        return Err("Internal error: AND/OR on a non-condition".into());
    };
    if x.valid.is_none() && y.valid.is_none() {
        let v = a.iter().zip(b).map(|(a, b)| if decides { a | b } else { a & b }).collect();
        return Ok(col(DataType::Bool, Data::Bool(v), None));
    }
    let mut vals = Vec::with_capacity(n);
    let mut valid = Vec::with_capacity(n);
    for i in 0..n {
        let (av, bv) = (x.is_valid(i), y.is_valid(i));
        let settled = (av && a[i] == decides) || (bv && b[i] == decides);
        vals.push(settled == decides);
        valid.push(settled || (av && bv));
    }
    Ok(col(DataType::Bool, Data::Bool(vals), Some(valid)))
}

fn binary(op: BinOp, x: Datum, y: Datum, arg: DataType, out: DataType, n: usize) -> Result<Datum> {
    use BinOp::*;
    if x.is_null_scalar() || y.is_null_scalar() {
        return Ok(Datum::Scalar(Value::Null));
    }
    if let (Datum::Scalar(a), Datum::Scalar(b)) = (&x, &y) {
        if n != 1 {
            // Work out constants once.
            let one = binary(op, Datum::Scalar(a.clone()), Datum::Scalar(b.clone()), arg, out, 1)?;
            return Ok(Datum::Scalar(one.get(0)));
        }
    }
    let mut valid = both_valid(&x, &y);

    if op.is_comparison() {
        macro_rules! cmp {
            ($a:expr, $b:expr) => {
                match op {
                    Eq => zip($a, $b, n, |a, b| a == b),
                    Ne => zip($a, $b, n, |a, b| a != b),
                    Lt => zip($a, $b, n, |a, b| a < b),
                    Le => zip($a, $b, n, |a, b| a <= b),
                    Gt => zip($a, $b, n, |a, b| a > b),
                    _ => zip($a, $b, n, |a, b| a >= b),
                }
            };
        }
        let holds = |o: Ordering| match op {
            Eq => o.is_eq(),
            Ne => o.is_ne(),
            Lt => o.is_lt(),
            Le => o.is_le(),
            Gt => o.is_gt(),
            _ => o.is_ge(),
        };
        let v = match arg {
            DataType::Float => cmp!(floats(&x), floats(&y)),
            DataType::Str => match (&x, &y) {
                (Datum::Col(c), Datum::Scalar(Value::Str(s))) => {
                    let Data::Str { codes, dict } = &c.data else { return Err("Internal error: not text".into()) };
                    by_dict(codes, dict, |d| holds(d.cmp(s)))
                }
                (Datum::Scalar(Value::Str(s)), Datum::Col(c)) => {
                    let Data::Str { codes, dict } = &c.data else { return Err("Internal error: not text".into()) };
                    by_dict(codes, dict, |d| holds(s.as_ref().cmp(d)))
                }
                _ => {
                    let (a, b) = (x.clone().into_col(arg, n), y.clone().into_col(arg, n));
                    let (Data::Str { codes: ca, dict: da }, Data::Str { codes: cb, dict: db }) = (&a.data, &b.data)
                    else {
                        return Err("Internal error: not text".into());
                    };
                    ca.iter().zip(cb).map(|(&i, &j)| holds(da[i as usize].cmp(&db[j as usize]))).collect()
                }
            },
            DataType::Bool => {
                let (a, b) = (x.clone().into_col(arg, n), y.clone().into_col(arg, n));
                let (Data::Bool(a), Data::Bool(b)) = (&a.data, &b.data) else {
                    return Err("Internal error: not a condition".into());
                };
                a.iter().zip(b).map(|(a, b)| holds(a.cmp(b))).collect()
            }
            _ => cmp!(ints(&x), ints(&y)),
        };
        return Ok(col(DataType::Bool, Data::Bool(v), valid));
    }

    if op == Concat {
        let text = |d: &Datum, i: usize| match d.get(i) {
            Value::Str(s) => s,
            _ => "".into(),
        };
        // One side constant is the usual case, and keeps the dictionary small.
        match (&x, &y) {
            (Datum::Col(c), Datum::Scalar(Value::Str(s))) => return Ok(map_dict(c, |d| format!("{d}{s}"))),
            (Datum::Scalar(Value::Str(s)), Datum::Col(c)) => return Ok(map_dict(c, |d| format!("{s}{d}"))),
            _ => {}
        }
        let dict: Vec<Arc<str>> = (0..n).map(|i| format!("{}{}", text(&x, i), text(&y, i)).into()).collect();
        return Ok(col(DataType::Str, Data::Str { codes: (0..n as u32).collect(), dict: Arc::new(dict) }, valid));
    }

    if matches!(op, Div | Mod) {
        // Division by zero is NULL.
        let zero = match arg {
            DataType::Float => zip(floats(&y), Arg::Const(()), n, |v, _| v != 0.0),
            _ => zip(ints(&y), Arg::Const(()), n, |v, _| v != 0),
        };
        let zero = if zero.len() == n { zero } else { vec![zero[0]; n] };
        if zero.iter().any(|z| !z) {
            valid = Some(match valid {
                Some(v) => v.iter().zip(&zero).map(|(a, b)| *a && *b).collect(),
                None => zero,
            });
        }
    }
    if arg == DataType::Float {
        let (a, b) = (floats(&x), floats(&y));
        let v = match op {
            Add => zip(a, b, n, |a, b| a + b),
            Sub => zip(a, b, n, |a, b| a - b),
            Mul => zip(a, b, n, |a, b| a * b),
            Div => zip(a, b, n, |a, b| a / b),
            _ => zip(a, b, n, |a, b| a % b),
        };
        return Ok(col(out, Data::F64(v), valid));
    }
    let overflow = std::cell::Cell::new(false);
    let checked = |r: Option<i64>| {
        r.unwrap_or_else(|| {
            overflow.set(true);
            0
        })
    };
    let (a, b) = (ints(&x), ints(&y));
    let v = match op {
        Add => zip(a, b, n, |a, b| checked(a.checked_add(b))),
        Sub => zip(a, b, n, |a, b| checked(a.checked_sub(b))),
        Mul => zip(a, b, n, |a, b| checked(a.checked_mul(b))),
        _ => zip(a, b, n, |a, b| a.checked_rem(b).unwrap_or(0)),
    };
    if overflow.get() {
        return Err("Integer overflow. Cast to DOUBLE to allow larger values".into());
    }
    Ok(col(out, Data::I64(v), valid))
}

pub fn cast(d: Datum, from: DataType, to: DataType, n: usize) -> Result<Datum> {
    use DataType::*;
    if from == to {
        return Ok(d);
    }
    if d.is_null_scalar() || from == Null {
        return Ok(Datum::Scalar(Value::Null));
    }
    let c = d.into_col(from, n);
    let valid = c.valid.clone();
    if to == Str {
        let dict: Vec<Arc<str>> = (0..c.len())
            .map(|i| match c.get(i) {
                Value::Null => "".into(),
                Value::Float(v) if v.fract() == 0.0 && v.abs() < 1e15 => format!("{v:.1}").into(),
                v => v.to_string().into(),
            })
            .collect();
        return Ok(col(Str, Data::Str { codes: (0..dict.len() as u32).collect(), dict: Arc::new(dict) }, valid));
    }
    let data = match (&c.data, to) {
        (Data::I64(v), Float) => Data::F64(v.iter().map(|x| *x as f64).collect()),
        (Data::I64(v), Bool) => Data::Bool(v.iter().map(|x| *x != 0).collect()),
        (Data::I64(v), Date) => Data::I64(v.iter().map(|x| x.div_euclid(DAY_US)).collect()),
        (Data::I64(v), Timestamp) => Data::I64(v.iter().map(|x| x * DAY_US).collect()),
        (Data::F64(v), Int) => {
            let mut out = Vec::with_capacity(v.len());
            for (i, x) in v.iter().enumerate() {
                if c.is_valid(i) && !(x.abs() < 9.2e18) {
                    return Err(format!("{x} does not fit in BIGINT"));
                }
                out.push(x.round_ties_even() as i64);
            }
            Data::I64(out)
        }
        (Data::Bool(v), Int) => Data::I64(v.iter().map(|x| *x as i64).collect()),
        (Data::Bool(v), Float) => Data::F64(v.iter().map(|x| *x as i64 as f64).collect()),
        (Data::Str { codes, dict }, _) => {
            let parse = |s: &str| -> Option<Value> {
                let t = s.trim();
                match to {
                    Int => t.parse().ok().or_else(|| t.parse::<f64>().ok().map(|f| f.round() as i64)).map(Value::Int),
                    Float => t.parse().ok().map(Value::Float),
                    Date => parse_date(t).or_else(|| parse_timestamp(t).map(|x| x.div_euclid(DAY_US))).map(Value::Date),
                    Timestamp => parse_timestamp(t).map(Value::Timestamp),
                    Bool => match t.to_lowercase().as_str() {
                        "true" | "t" | "1" => Some(Value::Bool(true)),
                        "false" | "f" | "0" => Some(Value::Bool(false)),
                        _ => None,
                    },
                    _ => None,
                }
            };
            let mut vals = Vec::with_capacity(codes.len());
            for (i, &code) in codes.iter().enumerate() {
                if !c.is_valid(i) {
                    vals.push(Value::Null);
                    continue;
                }
                let s = &dict[code as usize];
                vals.push(parse(s).ok_or_else(|| format!("Cannot read '{s}' as {}", to.name()))?);
            }
            return Ok(Datum::Col(Arc::new(Column::from_values(&vals, to))));
        }
        _ => return Err(format!("Cannot cast {} to {}", from.name(), to.name())),
    };
    Ok(col(to, data, valid))
}

const UNITS: [(Part, i64); 5] = [
    (Part::Second, 1_000_000),
    (Part::Minute, 60_000_000),
    (Part::Hour, 3_600_000_000),
    (Part::Day, DAY_US),
    (Part::Week, 7 * DAY_US),
];

/// The start of the period that contains `t`, and the start of the next one.
fn period(t: i64, p: Part) -> (i64, i64) {
    let day = t.div_euclid(DAY_US);
    let months = |y: i64, m: u32, len: u32| {
        let end = m + len;
        let (y2, m2) = if end > 12 { (y + 1, end - 12) } else { (y, end) };
        (days_from_civil(y, m, 1) * DAY_US, days_from_civil(y2, m2, 1) * DAY_US)
    };
    match p {
        Part::Month | Part::Quarter | Part::Year => {
            let (y, m, _) = civil_from_days(day);
            match p {
                Part::Month => months(y, m, 1),
                Part::Quarter => months(y, (m - 1) / 3 * 3 + 1, 3),
                _ => months(y, 1, 12),
            }
        }
        Part::Week => {
            // 1970-01-01 was a Thursday. Weeks start on Monday.
            let monday = day - (day + 3).rem_euclid(7);
            (monday * DAY_US, (monday + 7) * DAY_US)
        }
        _ => {
            let u = UNITS.iter().find(|u| u.0 == p).map_or(DAY_US, |u| u.1);
            let s = t.div_euclid(u) * u;
            (s, s + u)
        }
    }
}

fn extract(t: i64, p: Part) -> i64 {
    let day = t.div_euclid(DAY_US);
    let us = t.rem_euclid(DAY_US);
    match p {
        Part::Second => us / 1_000_000 % 60,
        Part::Minute => us / 60_000_000 % 60,
        Part::Hour => us / 3_600_000_000,
        Part::DayOfWeek => (day + 4).rem_euclid(7),
        Part::IsoDayOfWeek => (day + 3).rem_euclid(7) + 1,
        Part::Day => civil_from_days(day).2 as i64,
        Part::Month => civil_from_days(day).1 as i64,
        Part::Quarter => (civil_from_days(day).1 as i64 - 1) / 3 + 1,
        Part::Year => civil_from_days(day).0,
        Part::DayOfYear => day - days_from_civil(civil_from_days(day).0, 1, 1) + 1,
        Part::Week => {
            // ISO week: the week belongs to the year that holds its Thursday.
            let thursday = day - (day + 3).rem_euclid(7) + 3;
            (thursday - days_from_civil(civil_from_days(thursday).0, 1, 1)) / 7 + 1
        }
    }
}

/// How many boundaries of `p` lie between two times.
fn diff(a: i64, b: i64, p: Part) -> i64 {
    if p == Part::Week {
        // Weeks are the exception: whole weeks elapsed, as in DuckDB.
        return (b.div_euclid(DAY_US) - a.div_euclid(DAY_US)) / 7;
    }
    let index = |t: i64| {
        let (y, m, _) = civil_from_days(t.div_euclid(DAY_US));
        match p {
            Part::Year => y,
            Part::Quarter => y * 4 + (m as i64 - 1) / 3,
            Part::Month => y * 12 + m as i64,
            _ => t.div_euclid(UNITS.iter().find(|u| u.0 == p).map_or(DAY_US, |u| u.1)),
        }
    };
    index(b) - index(a)
}

pub fn shift(t: i64, by: i64, p: Part) -> i64 {
    let months = match p {
        Part::Month => by,
        Part::Quarter => by * 3,
        Part::Year => by * 12,
        _ => return t + by * UNITS.iter().find(|u| u.0 == p).map_or(DAY_US, |u| u.1),
    };
    let (y, m, d) = civil_from_days(t.div_euclid(DAY_US));
    let total = y * 12 + m as i64 - 1 + months;
    let (y, m) = (total.div_euclid(12), total.rem_euclid(12) as u32 + 1);
    days_from_civil(y, m, d.min(days_in_month(y, m))) * DAY_US + t.rem_euclid(DAY_US)
}

/// Round v * p to a whole number, judging ties by the exact product. 10.95 is stored as
/// 10.9499..., but times 10 it becomes exactly 109.5, which would wrongly round up.
fn round_scaled(v: f64, p: f64) -> f64 {
    let t = v * p;
    if t.fract().abs() == 0.5 && v.mul_add(p, -t) * t < 0.0 {
        return t.trunc();
    }
    t.round()
}

const DAYS: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

fn function(f: Fun, args: Vec<Datum>, ty: DataType, n: usize) -> Result<Datum> {
    use DataType::*;
    match f {
        Fun::Coalesce => {
            let mut choice = vec![u32::MAX; n];
            let cols: Vec<ColRef> = args.into_iter().map(|a| a.into_col(ty, n)).collect();
            for (i, slot) in choice.iter_mut().enumerate() {
                if let Some(k) = cols.iter().position(|c| c.is_valid(i)) {
                    *slot = k as u32;
                }
            }
            return Ok(Datum::Col(Arc::new(pick(&choice, &cols, ty, n))));
        }
        Fun::Greatest | Fun::Least => {
            let want = if f == Fun::Greatest { Ordering::Greater } else { Ordering::Less };
            let vals: Vec<Value> = (0..n)
                .map(|i| {
                    args.iter()
                        .map(|a| a.get(i))
                        .filter(|v| !v.is_null())
                        .reduce(|a, b| if b.compare(&a) == Some(want) { b } else { a })
                        .unwrap_or(Value::Null)
                })
                .collect();
            return Ok(Datum::Col(Arc::new(Column::from_values(&vals, ty))));
        }
        _ => {}
    }
    if args.iter().any(|a| a.is_null_scalar()) {
        return Ok(Datum::Scalar(Value::Null));
    }
    let x = &args[0];
    let valid = args.iter().skip(1).fold(x.valid().cloned(), |v, a| match (v, a.valid()) {
        (Some(v), Some(w)) => Some(v.iter().zip(w).map(|(a, b)| *a && *b).collect()),
        (v, w) => v.or_else(|| w.cloned()),
    });
    let one = || Arg::Const(());
    let float =
        |g: &dyn Fn(f64) -> f64| Ok(col(Float, Data::F64(zip(floats(x), one(), n, |v, _| g(v))), valid.clone()));
    // Results outside the real numbers become NULL.
    let partial = |ok: &dyn Fn(f64) -> bool, g: &dyn Fn(f64) -> f64| {
        let keep = zip(floats(x), one(), n, |v, _| ok(v));
        let vals = zip(floats(x), one(), n, |v, _| if ok(v) { g(v) } else { 0.0 });
        let valid = Some((0..n).map(|i| keep[i] && valid.as_ref().is_none_or(|v| v[i])).collect());
        Ok(col(Float, Data::F64(vals), valid))
    };
    match f {
        Fun::Abs if ty == Int => Ok(col(Int, Data::I64(zip(ints(x), one(), n, |v, _| v.wrapping_abs())), valid)),
        Fun::Round | Fun::Floor | Fun::Ceil if ty == Int && args.len() == 1 => Ok(x.clone()),
        Fun::Round if args.len() == 2 => {
            let digits = |d: i64| 10f64.powi(d.clamp(-300, 300) as i32);
            if ty == Int {
                let v = zip(ints(x), ints(&args[1]), n, |v, d| {
                    if d >= 0 {
                        v
                    } else {
                        ((v as f64 * digits(d)).round() / digits(d)) as i64
                    }
                });
                return Ok(col(Int, Data::I64(v), valid));
            }
            let v = zip(floats(x), ints(&args[1]), n, |v, d| {
                let p = digits(d);
                let r = round_scaled(v, p) / p;
                if r.is_finite() {
                    r
                } else {
                    v
                }
            });
            Ok(col(Float, Data::F64(v), valid))
        }
        Fun::Abs => float(&f64::abs),
        Fun::Round => float(&f64::round),
        Fun::Floor => float(&f64::floor),
        Fun::Ceil => float(&f64::ceil),
        Fun::Exp => float(&f64::exp),
        Fun::Sqrt => partial(&|v| v >= 0.0, &f64::sqrt),
        Fun::Ln => partial(&|v| v > 0.0, &f64::ln),
        Fun::Power => Ok(col(Float, Data::F64(zip(floats(x), floats(&args[1]), n, f64::powf)), valid)),
        Fun::Lower | Fun::Upper | Fun::Trim => {
            let c = x.clone().into_col(Str, n);
            Ok(map_dict(&c, |s| match f {
                Fun::Lower => s.to_lowercase(),
                Fun::Upper => s.to_uppercase(),
                _ => s.trim_matches(' ').to_string(),
            }))
        }
        Fun::Length => {
            let c = x.clone().into_col(Str, n);
            let Data::Str { codes, dict } = &c.data else { return Err("Internal error: not text".into()) };
            Ok(col(Int, Data::I64(codes.iter().map(|&k| dict[k as usize].chars().count() as i64).collect()), valid))
        }
        Fun::Substr | Fun::Replace | Fun::StartsWith | Fun::Contains => {
            let vals: Vec<Value> = (0..n)
                .map(|i| {
                    let get = |k: usize| args[k].get(i);
                    let (Value::Str(s), b) = (get(0), get(1)) else { return Value::Null };
                    match (f, b) {
                        (Fun::Substr, Value::Int(from)) => {
                            let len = match args.get(2).map(|a| a.get(i)) {
                                None => i64::MAX,
                                Some(Value::Int(l)) => l,
                                _ => return Value::Null,
                            };
                            // Positions start at 1. A negative start counts from the end.
                            let total = s.chars().count() as i64;
                            let start = if from < 0 { (total + from).max(0) } else { from - 1 };
                            let end = start.saturating_add(len).min(total);
                            let start = start.max(0);
                            Value::Str(
                                s.chars()
                                    .skip(start as usize)
                                    .take((end - start).max(0) as usize)
                                    .collect::<String>()
                                    .into(),
                            )
                        }
                        (Fun::Replace, Value::Str(a)) => match get(2) {
                            Value::Str(_) if a.is_empty() => Value::Str(s),
                            Value::Str(b) => Value::Str(s.replace(a.as_ref(), &b).into()),
                            _ => Value::Null,
                        },
                        (Fun::StartsWith, Value::Str(a)) => Value::Bool(s.starts_with(a.as_ref())),
                        (Fun::Contains, Value::Str(a)) => Value::Bool(s.contains(a.as_ref())),
                        _ => Value::Null,
                    }
                })
                .collect();
            Ok(Datum::Col(Arc::new(Column::from_values(&vals, ty))))
        }
        Fun::Extract(_) | Fun::Trunc(_) | Fun::DayName | Fun::MonthName => {
            let c = match x {
                Datum::Col(c) => c.clone(),
                Datum::Scalar(v) => Arc::new(Column::repeat(v, v.ty(), n)),
            };
            let Data::I64(v) = &c.data else { return Err("Internal error: not a date".into()) };
            let scale = if c.ty == Date { DAY_US } else { 1 };
            match f {
                Fun::Trunc(p) => {
                    // Times are usually sorted or clustered, so remember the last period.
                    let (mut lo, mut hi) = (0, 0);
                    let out = v
                        .iter()
                        .map(|&t| {
                            let t = t * scale;
                            if t < lo || t >= hi {
                                (lo, hi) = period(t, p);
                            }
                            lo.div_euclid(scale)
                        })
                        .collect();
                    Ok(col(ty, Data::I64(out), valid))
                }
                Fun::Extract(p) => {
                    let cached = matches!(
                        p,
                        Part::Day | Part::Month | Part::Year | Part::Quarter | Part::Week | Part::DayOfYear
                    );
                    let (mut day, mut last) = (i64::MIN, 0);
                    let out = v
                        .iter()
                        .map(|&t| {
                            let t = t * scale;
                            if !cached {
                                return extract(t, p);
                            }
                            let d = t.div_euclid(DAY_US);
                            if d != day {
                                (day, last) = (d, extract(t, p));
                            }
                            last
                        })
                        .collect();
                    Ok(col(Int, Data::I64(out), valid))
                }
                _ => {
                    let (names, p, base): (&[&str], _, _) =
                        if f == Fun::DayName { (&DAYS, Part::DayOfWeek, 0) } else { (&MONTHS, Part::Month, 1) };
                    let codes = v.iter().map(|&t| (extract(t * scale, p) - base) as u32).collect();
                    let dict = Arc::new(names.iter().map(|s| Arc::from(*s)).collect());
                    Ok(col(Str, Data::Str { codes, dict }, valid))
                }
            }
        }
        Fun::Diff(p) => Ok(col(Int, Data::I64(zip(ints(x), ints(&args[1]), n, |a, b| diff(a, b, p))), valid)),
        Fun::Shift(p) => Ok(col(ty, Data::I64(zip(ints(x), ints(&args[1]), n, |a, b| shift(a, b, p))), valid)),
        Fun::Coalesce | Fun::Greatest | Fun::Least => unreachable!(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn like_patterns() {
        let m = |s: &str, p: &str| like(&s.chars().collect::<Vec<_>>(), &p.chars().collect::<Vec<_>>());
        assert!(m("JFK Airport", "%Air%"));
        assert!(m("abc", "a_c") && !m("abbc", "a_c"));
        assert!(m("", "%") && !m("", "_"));
        assert!(m("aXbXc", "a%X%c") && !m("aaaaaaaaaaaaaaaaaaaaab", "%a%a%a%a%c"));
    }

    #[test]
    fn rounding_uses_the_exact_value() {
        let r = |v: f64, p: f64| round_scaled(v, p) / p;
        assert_eq!((r(10.95, 10.0), r(1.005, 100.0), r(-1.45, 10.0)), (10.9, 1.0, -1.4));
        assert_eq!((r(0.25, 10.0), r(-0.25, 10.0), r(2.5, 1.0)), (0.3, -0.3, 3.0));
    }

    #[test]
    fn three_valued_logic() {
        let c = |v: &[Option<bool>]| {
            let v: Vec<Value> = v.iter().map(|x| x.map_or(Value::Null, Value::Bool)).collect();
            Datum::Col(Arc::new(Column::from_values(&v, DataType::Bool)))
        };
        let (t, f, u) = (Some(true), Some(false), None);
        let a = c(&[t, t, t, f, f, f, u, u, u]);
        let b = c(&[t, f, u, t, f, u, t, f, u]);
        let show = |d: Datum| {
            (0..9)
                .map(|i| match d.get(i) {
                    Value::Bool(true) => 'T',
                    Value::Bool(_) => 'F',
                    _ => '?',
                })
                .collect::<String>()
        };
        assert_eq!(show(logic(BinOp::And, a.clone(), b.clone(), 9).unwrap()), "TF?FFF?F?");
        assert_eq!(show(logic(BinOp::Or, a, b, 9).unwrap()), "TTTTF?T??");
    }

    #[test]
    fn iso_weeks_and_month_ends() {
        let t = |s| parse_timestamp(s).unwrap();
        assert_eq!(extract(t("2021-01-03"), Part::Week), 53);
        assert_eq!(extract(t("2024-12-30"), Part::Week), 1);
        assert_eq!(format_timestamp(shift(t("2024-01-31"), 1, Part::Month)), "2024-02-29 00:00:00");
        assert_eq!(diff(t("2024-12-31 23:59"), t("2025-01-01"), Part::Year), 1);
    }
}
