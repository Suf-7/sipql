//! Rule-based optimizer.
//!
//! The goal of nearly every rule is the same: move work into the scan, where knowing what a
//! query needs turns directly into bytes that are never requested.

use crate::expr::constant;
use crate::parquet::meta::Stats;
use crate::plan::*;
use crate::sql::ast::{BinOp, JoinKind};
use crate::sql::bind::{lit, split_equality};
use crate::types::*;

/// Each rule can be switched off, to measure what it contributes.
#[derive(Clone, Copy, Debug)]
pub struct Options {
    pub filter_pushdown: bool,
    pub column_pruning: bool,
    pub file_skipping: bool,
    pub row_group_skipping: bool,
    pub page_skipping: bool,
    pub late_materialization: bool,
    pub join_filters: bool,
    pub limit_pushdown: bool,
    pub metadata_answers: bool,
}

impl Options {
    pub const NAMES: [&'static str; 9] = [
        "filter_pushdown",
        "column_pruning",
        "file_skipping",
        "row_group_skipping",
        "page_skipping",
        "late_materialization",
        "join_filters",
        "limit_pushdown",
        "metadata_answers",
    ];
    pub fn all(on: bool) -> Options {
        Options {
            filter_pushdown: on,
            column_pruning: on,
            file_skipping: on,
            row_group_skipping: on,
            page_skipping: on,
            late_materialization: on,
            join_filters: on,
            limit_pushdown: on,
            metadata_answers: on,
        }
    }
    pub fn set(&mut self, name: &str, on: bool) -> bool {
        let slot = match name {
            "filter_pushdown" => &mut self.filter_pushdown,
            "column_pruning" => &mut self.column_pruning,
            "file_skipping" => &mut self.file_skipping,
            "row_group_skipping" => &mut self.row_group_skipping,
            "page_skipping" => &mut self.page_skipping,
            "late_materialization" => &mut self.late_materialization,
            "join_filters" => &mut self.join_filters,
            "limit_pushdown" => &mut self.limit_pushdown,
            "metadata_answers" => &mut self.metadata_answers,
            _ => return false,
        };
        *slot = on;
        true
    }
}

pub fn optimize(plan: Plan, o: &Options) -> Plan {
    let mut plan = map_exprs(plan, &mut simplify);
    if o.filter_pushdown {
        plan = push_filters(plan, vec![]);
    } else {
        plan = join_keys_only(plan);
    }
    if o.metadata_answers {
        plan = answer_from_metadata(plan);
    }
    if o.column_pruning {
        let n = plan.schema().len();
        plan = prune_columns(plan, &vec![true; n]).0;
    }
    plan = smaller_side_right(plan);
    if o.limit_pushdown {
        plan = push_limits(plan);
    }
    if o.file_skipping {
        skip_files(&mut plan);
    }
    if o.join_filters {
        let mut slots = 0;
        join_filters(&mut plan, &mut slots);
    }
    plan
}

fn bin(op: BinOp, a: BExpr, b: BExpr) -> BExpr {
    BExpr::Binary(op, Box::new(a), Box::new(b), DataType::Bool)
}

/// Apply a rewrite to every expression in the plan.
fn map_exprs(mut plan: Plan, f: &mut dyn FnMut(BExpr) -> BExpr) -> Plan {
    let take = |e: &mut BExpr, f: &mut dyn FnMut(BExpr) -> BExpr| {
        *e = std::mem::replace(e, lit(Value::Null)).rewrite(f);
    };
    match &mut plan {
        Plan::Filter { pred, .. } => take(pred, f),
        Plan::Project { exprs, .. } => exprs.iter_mut().for_each(|e| take(e, f)),
        Plan::Aggregate { groups, aggs, .. } => {
            groups.iter_mut().for_each(|e| take(e, f));
            for a in aggs {
                a.arg.iter_mut().chain(a.filter.iter_mut()).for_each(|e| take(e, f));
            }
        }
        Plan::Join { on, .. } => on.iter_mut().for_each(|(a, b)| {
            take(a, f);
            take(b, f);
        }),
        _ => {}
    }
    for i in plan.inputs_mut() {
        let old = std::mem::replace(i, Plan::Union { inputs: vec![] });
        *i = map_exprs(old, f);
    }
    plan
}

/// Fold constants and rewrite predicates into forms that can be compared with statistics.
fn simplify(e: BExpr) -> BExpr {
    let ty = e.ty();
    if !matches!(e, BExpr::Lit(..)) {
        if let Some(v) = constant(&e) {
            return BExpr::Lit(v, ty);
        }
    }
    match e {
        BExpr::Binary(op, a, b, t) if op.is_comparison() => {
            // Put the constant on the right.
            if matches!(*a, BExpr::Lit(..)) && !matches!(*b, BExpr::Lit(..)) {
                return simplify(BExpr::Binary(op.flip(), b, a, t));
            }
            match (&*a, &*b) {
                // date(ts) >= '2025-01-05' becomes a range on ts, which min/max can check.
                (BExpr::Cast(x, DataType::Date), BExpr::Lit(Value::Date(d), _)) if x.ty() == DataType::Timestamp => {
                    period_range(op, x, d * DAY_US, (d + 1) * DAY_US).unwrap_or(BExpr::Binary(op, a, b, t))
                }
                (BExpr::Cast(x, DataType::Timestamp), BExpr::Lit(Value::Timestamp(v), _))
                    if x.ty() == DataType::Date =>
                {
                    let d = v.div_euclid(DAY_US);
                    let exact = v.rem_euclid(DAY_US) == 0;
                    let (op, d) = match op {
                        _ if exact => (op, d),
                        BinOp::Lt | BinOp::Le => (BinOp::Le, d),
                        BinOp::Gt | BinOp::Ge => (BinOp::Gt, d),
                        _ => return BExpr::Binary(op, a, b, t),
                    };
                    bin(op, (**x).clone(), lit(Value::Date(d)))
                }
                (BExpr::Fun(Fun::Extract(Part::Year), x, _), BExpr::Lit(Value::Int(y), _)) if (1..9999).contains(y) => {
                    let (lo, hi) = (days_from_civil(*y, 1, 1), days_from_civil(*y + 1, 1, 1));
                    let scale = if x[0].ty() == DataType::Date { 1 } else { DAY_US };
                    period_range(op, &x[0], lo * scale, hi * scale).unwrap_or(BExpr::Binary(op, a, b, t))
                }
                (BExpr::Fun(Fun::Trunc(p), x, _), BExpr::Lit(v, _))
                    if v.as_i64().is_some()
                        && !(x[0].ty() == DataType::Date && matches!(p, Part::Second | Part::Minute | Part::Hour)) =>
                {
                    // Only when the constant is itself the start of a period.
                    let scale = if x[0].ty() == DataType::Date { DAY_US } else { 1 };
                    let lo = v.as_i64().unwrap() * scale;
                    let same = constant(&BExpr::Fun(Fun::Trunc(*p), vec![lit(v.clone())], v.ty())).as_ref() == Some(v);
                    let hi = crate::expr::shift(lo, 1, *p);
                    let rewritten = if same { period_range(op, &x[0], lo / scale, hi / scale) } else { None };
                    rewritten.unwrap_or(BExpr::Binary(op, a, b, t))
                }
                _ => BExpr::Binary(op, a, b, t),
            }
        }
        // Keep AND/OR free of constants.
        BExpr::Binary(op @ (BinOp::And | BinOp::Or), a, b, t) => {
            let settles = Value::Bool(op == BinOp::Or);
            let neutral = Value::Bool(op == BinOp::And);
            match (&*a, &*b) {
                (BExpr::Lit(v, _), _) | (_, BExpr::Lit(v, _)) if *v == settles => lit(settles),
                (BExpr::Lit(v, _), _) if *v == neutral => *b,
                (_, BExpr::Lit(v, _)) if *v == neutral => *a,
                _ => BExpr::Binary(op, a, b, t),
            }
        }
        BExpr::Not(x) => match *x {
            BExpr::Not(y) => *y,
            BExpr::IsNull(y, n) => BExpr::IsNull(y, !n),
            BExpr::InList(y, l, n) => BExpr::InList(y, l, !n),
            BExpr::Like(y, p, n) => BExpr::Like(y, p, !n),
            // NaN breaks `NOT a < b` = `a >= b`, so leave floats alone.
            BExpr::Binary(op, a, b, t) if op.is_comparison() && a.ty() != DataType::Float => {
                let op = match op {
                    BinOp::Eq => BinOp::Ne,
                    BinOp::Ne => BinOp::Eq,
                    BinOp::Lt => BinOp::Ge,
                    BinOp::Ge => BinOp::Lt,
                    BinOp::Gt => BinOp::Le,
                    _ => BinOp::Gt,
                };
                BExpr::Binary(op, a, b, t)
            }
            y => BExpr::Not(Box::new(y)),
        },
        e => e,
    }
}

/// `f(x) op c`, where f maps exactly `[lo, hi)` to c and is monotonic.
fn period_range(op: BinOp, x: &BExpr, lo: i64, hi: i64) -> Option<BExpr> {
    let at = |op, v| bin(op, x.clone(), lit(Value::from_i64(v, x.ty())));
    Some(match op {
        BinOp::Eq => bin(BinOp::And, at(BinOp::Ge, lo), at(BinOp::Lt, hi)),
        BinOp::Lt => at(BinOp::Lt, lo),
        BinOp::Le => at(BinOp::Lt, hi),
        BinOp::Gt => at(BinOp::Ge, hi),
        BinOp::Ge => at(BinOp::Ge, lo),
        _ => return None,
    })
}

fn wrap_filter(plan: Plan, preds: Vec<BExpr>) -> Plan {
    match BExpr::join_and(preds) {
        Some(pred) => Plan::Filter { input: Box::new(plan), pred },
        None => plan,
    }
}

/// Move predicates as close to the scan as they can go.
fn push_filters(plan: Plan, mut preds: Vec<BExpr>) -> Plan {
    match plan {
        Plan::Filter { input, pred } => {
            pred.split_and(&mut preds);
            push_filters(*input, preds)
        }
        Plan::Project { input, exprs, schema } => {
            let below = preds.into_iter().map(|p| p.inline(&exprs).rewrite(&mut simplify)).collect();
            Plan::Project { input: Box::new(push_filters(*input, below)), exprs, schema }
        }
        Plan::Scan(mut s) => {
            let mut split = vec![];
            preds.into_iter().for_each(|p| p.split_and(&mut split));
            // Scan filters refer to `cols`. Nothing was pruned yet, so positions still match.
            s.filters.extend(split);
            Plan::Scan(s)
        }
        Plan::Aggregate { input, groups, aggs, schema } => {
            let n = groups.len();
            let (below, above): (Vec<_>, Vec<_>) =
                preds.into_iter().partition(|p| n > 0 && p.all_cols(&|i| i < n) && !p.all_cols(&|_| false));
            let below = below.into_iter().map(|p| p.inline(&groups).rewrite(&mut simplify)).collect();
            let input = Box::new(push_filters(*input, below));
            wrap_filter(Plan::Aggregate { input, groups, aggs, schema }, above)
        }
        Plan::Join { left, right, kind, mut on, runtime } => {
            let nl = left.schema().len();
            let (mut l, mut r, mut above) = (vec![], vec![], vec![]);
            for p in preds {
                if p.all_cols(&|_| false) {
                    above.push(p);
                } else if p.all_cols(&|i| i < nl) {
                    l.push(p);
                } else if kind == JoinKind::Left {
                    above.push(p);
                } else if p.all_cols(&|i| i >= nl) {
                    r.push(p.remap(&|i| i - nl));
                } else {
                    match split_equality(p, nl) {
                        Ok(pair) => on.push(pair),
                        Err(p) => above.push(p),
                    }
                }
            }
            let join = Plan::Join {
                left: Box::new(push_filters(*left, l)),
                right: Box::new(push_filters(*right, r)),
                kind,
                on,
                runtime,
            };
            wrap_filter(join, above)
        }
        Plan::Window { input, calls, schema } => {
            // Safe only if the filter keeps or drops whole partitions.
            let base = schema.len() - calls.len();
            let whole = |i: usize| {
                i < base && calls.iter().all(|c| c.partition.iter().any(|p| matches!(p, BExpr::Col(k, _) if *k == i)))
            };
            let (below, above): (Vec<_>, Vec<_>) =
                preds.into_iter().partition(|p| p.all_cols(&whole) && !p.all_cols(&|_| false));
            wrap_filter(Plan::Window { input: Box::new(push_filters(*input, below)), calls, schema }, above)
        }
        Plan::Sort { input, keys, limit: None } => {
            Plan::Sort { input: Box::new(push_filters(*input, preds)), keys, limit: None }
        }
        Plan::Union { inputs } => {
            Plan::Union { inputs: inputs.into_iter().map(|i| push_filters(i, preds.clone())).collect() }
        }
        // A filter must not move below a limit, because that changes which rows are kept.
        mut other => {
            for i in other.inputs_mut() {
                let old = std::mem::replace(i, Plan::Union { inputs: vec![] });
                *i = push_filters(old, vec![]);
            }
            wrap_filter(other, preds)
        }
    }
}

/// With pushdown off, comma joins still need their equality keys. Without this they would be
/// cross products and never finish.
fn join_keys_only(plan: Plan) -> Plan {
    let mut plan = match plan {
        Plan::Filter { input, pred } => match *input {
            Plan::Join { left, right, kind: JoinKind::Inner, mut on, runtime } => {
                let nl = left.schema().len();
                let mut preds = vec![];
                pred.split_and(&mut preds);
                let mut rest = vec![];
                for p in preds {
                    match split_equality(p, nl) {
                        Ok(k) => on.push(k),
                        Err(p) => rest.push(p),
                    }
                }
                wrap_filter(Plan::Join { left, right, kind: JoinKind::Inner, on, runtime }, rest)
            }
            other => Plan::Filter { input: Box::new(other), pred },
        },
        p => p,
    };
    for i in plan.inputs_mut() {
        let old = std::mem::replace(i, Plan::Union { inputs: vec![] });
        *i = join_keys_only(old);
    }
    plan
}

/// `count(*)` over a whole table is a sum of row counts in the Delta log. The same goes for
/// the minimum and maximum of integer and date columns.
fn answer_from_metadata(mut plan: Plan) -> Plan {
    if let Plan::Aggregate { input, groups, aggs, schema } = &plan {
        if groups.is_empty() && !aggs.is_empty() {
            if let Some((scan, exprs)) = scan_below(input) {
                if scan.filters.is_empty() {
                    let answers: Option<Vec<Value>> = aggs.iter().map(|a| metadata_value(a, scan, exprs)).collect();
                    if let Some(row) = answers {
                        let note = format!("answered from the metadata of {}, no data read", scan.table.name);
                        return Plan::Values { schema: schema.clone(), rows: vec![row], note };
                    }
                }
            }
        }
    }
    for i in plan.inputs_mut() {
        let old = std::mem::replace(i, Plan::Union { inputs: vec![] });
        *i = answer_from_metadata(old);
    }
    plan
}

fn scan_below(p: &Plan) -> Option<(&ScanNode, Option<&Vec<BExpr>>)> {
    match p {
        Plan::Scan(s) => Some((s, None)),
        Plan::Project { input, exprs, .. } => match input.as_ref() {
            Plan::Scan(s) => Some((s, Some(exprs))),
            _ => None,
        },
        _ => None,
    }
}

fn metadata_value(a: &AggCall, s: &ScanNode, exprs: Option<&Vec<BExpr>>) -> Option<Value> {
    if a.filter.is_some() || a.distinct {
        return None;
    }
    let total: u64 = s.table.files.iter().map(|f| f.rows).sum::<Option<u64>>()?;
    let col = match &a.arg {
        None => return (a.f == AggFn::Count).then_some(Value::Int(total as i64)),
        Some(BExpr::Col(i, _)) => match exprs.map(|e| &e[*i]) {
            None => *i,
            Some(BExpr::Col(j, _)) => *j,
            _ => return None,
        },
        _ => return None,
    };
    let col = s.cols[s.emit[col]];
    let stats: Vec<&Stats> = s.table.files.iter().map(|f| f.stats.get(col)).collect::<Option<_>>()?;
    match a.f {
        AggFn::Count => {
            let nulls: u64 = stats.iter().map(|s| s.nulls).sum::<Option<u64>>()?;
            Some(Value::Int((total - nulls) as i64))
        }
        // Bounds of other types may be truncated, so they are not exact answers.
        AggFn::Min | AggFn::Max if matches!(a.ty, DataType::Int | DataType::Date) => {
            let mut best: Option<Value> = None;
            for s in stats {
                let v = if a.f == AggFn::Min { &s.min } else { &s.max };
                match v {
                    Some(v) => {
                        let better = best.as_ref().is_none_or(|b| {
                            let o = v.compare(b);
                            o == Some(if a.f == AggFn::Min {
                                std::cmp::Ordering::Less
                            } else {
                                std::cmp::Ordering::Greater
                            })
                        });
                        if better {
                            best = Some(v.clone());
                        }
                    }
                    None if s.nulls == Some(s.rows) => {}
                    None => return None,
                }
            }
            Some(best.unwrap_or(Value::Null))
        }
        _ => None,
    }
}

/// Drop columns nobody uses. Returns the new plan and where each old column went.
fn prune_columns(plan: Plan, need: &[bool]) -> (Plan, Vec<usize>) {
    /// old position -> new position, for a list of kept flags
    fn positions(keep: &[bool]) -> Vec<usize> {
        let mut next = 0;
        keep.iter()
            .map(|k| {
                let at = if *k { next } else { usize::MAX };
                next += *k as usize;
                at
            })
            .collect()
    }
    fn keep_only<T>(v: Vec<T>, keep: &[bool]) -> Vec<T> {
        v.into_iter().zip(keep).filter(|(_, k)| **k).map(|(x, _)| x).collect()
    }
    let sort_keys = |keys: Vec<SortKey>, map: &[usize]| -> Vec<SortKey> {
        keys.into_iter().map(|k| SortKey { expr: k.expr.remap(&|i| map[i]), ..k }).collect()
    };
    match plan {
        Plan::Scan(mut s) => {
            let mut used: Vec<bool> = vec![false; s.cols.len()];
            s.filters.iter().for_each(|f| f.mark_cols(&mut used));
            s.emit.iter().zip(need).filter(|(_, n)| **n).for_each(|(e, _)| used[*e] = true);
            let map = positions(&used);
            s.cols = keep_only(s.cols, &used);
            s.filters = s.filters.into_iter().map(|f| f.remap(&|i| map[i])).collect();
            s.emit = keep_only(s.emit, need).into_iter().map(|e| map[e]).collect();
            (Plan::Scan(s), positions(need))
        }
        Plan::Filter { input, pred } => {
            let mut below = need.to_vec();
            pred.mark_cols(&mut below);
            let (input, map) = prune_columns(*input, &below);
            (Plan::Filter { input: Box::new(input), pred: pred.remap(&|i| map[i]) }, map)
        }
        Plan::Project { input, exprs, schema } => {
            let mut below = vec![false; input.schema().len()];
            let exprs = keep_only(exprs, need);
            exprs.iter().for_each(|e| e.mark_cols(&mut below));
            let (input, map) = prune_columns(*input, &below);
            let exprs = exprs.into_iter().map(|e| e.remap(&|i| map[i])).collect();
            (Plan::Project { input: Box::new(input), exprs, schema: keep_only(schema, need) }, positions(need))
        }
        Plan::Aggregate { input, groups, aggs, schema } => {
            // Group keys decide the rows, so they stay. Unused aggregates can go.
            let n = groups.len();
            let keep: Vec<bool> = need.iter().enumerate().map(|(i, k)| i < n || *k).collect();
            let aggs = keep_only(aggs, &keep[n..]);
            let mut below = vec![false; input.schema().len()];
            groups.iter().for_each(|e| e.mark_cols(&mut below));
            aggs.iter().flat_map(|a| a.arg.iter().chain(&a.filter)).for_each(|e| e.mark_cols(&mut below));
            let (input, map) = prune_columns(*input, &below);
            let fix = |e: BExpr| e.remap(&|i| map[i]);
            let groups = groups.into_iter().map(fix).collect();
            let aggs =
                aggs.into_iter().map(|a| AggCall { arg: a.arg.map(fix), filter: a.filter.map(fix), ..a }).collect();
            (
                Plan::Aggregate { input: Box::new(input), groups, aggs, schema: keep_only(schema, &keep) },
                positions(&keep),
            )
        }
        Plan::Join { left, right, kind, on, runtime } => {
            let nl = left.schema().len();
            let (mut l, mut r) = (need[..nl].to_vec(), need[nl..].to_vec());
            on.iter().for_each(|(a, b)| {
                a.mark_cols(&mut l);
                b.mark_cols(&mut r);
            });
            let (left, lm) = prune_columns(*left, &l);
            let (right, rm) = prune_columns(*right, &r);
            let on = on.into_iter().map(|(a, b)| (a.remap(&|i| lm[i]), b.remap(&|i| rm[i]))).collect();
            let shift = left.schema().len();
            let map =
                lm.into_iter().chain(rm.into_iter().map(|i| if i == usize::MAX { i } else { i + shift })).collect();
            (Plan::Join { left: Box::new(left), right: Box::new(right), kind, on, runtime }, map)
        }
        Plan::Window { input, calls, schema } => {
            let base = schema.len() - calls.len();
            let mut below = need[..base].to_vec();
            let exprs = |c: &WinCall| -> Vec<BExpr> {
                c.arg.iter().chain(&c.partition).chain(c.order.iter().map(|k| &k.expr)).cloned().collect()
            };
            calls.iter().flat_map(exprs).for_each(|e| e.mark_cols(&mut below));
            let (input, map) = prune_columns(*input, &below);
            let fix = |e: BExpr| e.remap(&|i| map[i]);
            let calls: Vec<WinCall> = calls
                .into_iter()
                .map(|c| WinCall {
                    arg: c.arg.map(fix),
                    partition: c.partition.into_iter().map(fix).collect(),
                    order: sort_keys(c.order, &map),
                    ..c
                })
                .collect();
            let mut out = input.schema();
            let width = out.len();
            let full: Vec<usize> = map.into_iter().chain((0..calls.len()).map(|i| width + i)).collect();
            out.extend(schema[base..].iter().cloned());
            (Plan::Window { input: Box::new(input), calls, schema: out }, full)
        }
        Plan::Sort { input, keys, limit } => {
            let mut below = need.to_vec();
            keys.iter().for_each(|k| k.expr.mark_cols(&mut below));
            let (input, map) = prune_columns(*input, &below);
            let keys = sort_keys(keys, &map);
            (Plan::Sort { input: Box::new(input), keys, limit }, map)
        }
        Plan::Limit { input, limit, offset } => {
            let (input, map) = prune_columns(*input, need);
            (Plan::Limit { input: Box::new(input), limit, offset }, map)
        }
        Plan::Union { inputs } => {
            // Inputs may keep different extra columns, so line them up again.
            let inputs = inputs
                .into_iter()
                .map(|p| {
                    let schema = p.schema();
                    let (p, map) = prune_columns(p, need);
                    let want: Vec<usize> = (0..schema.len()).filter(|i| need[*i]).collect();
                    if p.schema().len() == want.len() {
                        return p;
                    }
                    Plan::Project {
                        input: Box::new(p),
                        exprs: want.iter().map(|&i| BExpr::Col(map[i], schema[i].ty)).collect(),
                        schema: want.iter().map(|&i| schema[i].clone()).collect(),
                    }
                })
                .collect();
            (Plan::Union { inputs }, positions(need))
        }
        Plan::Values { schema, rows, note } => {
            let rows = rows.into_iter().map(|r| keep_only(r, need)).collect();
            (Plan::Values { schema: keep_only(schema, need), rows, note }, positions(need))
        }
    }
}

fn estimate(p: &Plan) -> f64 {
    match p {
        Plan::Scan(s) => {
            let rows: f64 = s.files.iter().map(|&f| s.table.files[f].rows.unwrap_or(1_000_000) as f64).sum();
            let factor: f64 = s
                .filters
                .iter()
                .map(|f| match f {
                    BExpr::Binary(BinOp::Eq, ..) | BExpr::InList(_, _, false) => 0.05,
                    BExpr::Binary(BinOp::Ne, ..) => 0.9,
                    _ => 0.3,
                })
                .product();
            rows * factor
        }
        Plan::Values { rows, .. } => rows.len() as f64,
        Plan::Filter { input, .. } => estimate(input) * 0.3,
        Plan::Aggregate { input, groups, .. } => {
            if groups.is_empty() {
                1.0
            } else {
                estimate(input) * 0.1
            }
        }
        Plan::Join { left, right, .. } => estimate(left).max(estimate(right)),
        Plan::Limit { input, limit, .. } | Plan::Sort { input, limit, .. } => {
            estimate(input).min(limit.map_or(f64::MAX, |l| l as f64))
        }
        Plan::Union { inputs } => inputs.iter().map(estimate).sum(),
        Plan::Project { input, .. } | Plan::Window { input, .. } => estimate(input),
    }
}

/// The hash table is built from the right input, so the smaller one should be there.
fn smaller_side_right(mut plan: Plan) -> Plan {
    for i in plan.inputs_mut() {
        let old = std::mem::replace(i, Plan::Union { inputs: vec![] });
        *i = smaller_side_right(old);
    }
    match plan {
        Plan::Join { left, right, kind: JoinKind::Inner, on, runtime } if estimate(&left) < estimate(&right) => {
            let (ls, rs) = (left.schema(), right.schema());
            let (nl, nr) = (ls.len(), rs.len());
            let on = on.into_iter().map(|(a, b)| (b, a)).collect();
            let join = Plan::Join { left: right, right: left, kind: JoinKind::Inner, on, runtime };
            // Restore the column order that the rest of the plan expects.
            let schema: Schema = ls.into_iter().chain(rs).collect();
            let exprs = (0..nl + nr).map(|i| BExpr::Col(if i < nl { i + nr } else { i - nl }, schema[i].ty)).collect();
            Plan::Project { input: Box::new(join), exprs, schema }
        }
        p => p,
    }
}

fn push_limits(plan: Plan) -> Plan {
    let mut plan = match plan {
        Plan::Limit { mut input, limit: Some(n), offset } => {
            limit_into(&mut input, n.saturating_add(offset));
            Plan::Limit { input, limit: Some(n), offset }
        }
        p => p,
    };
    for i in plan.inputs_mut() {
        let old = std::mem::replace(i, Plan::Union { inputs: vec![] });
        *i = push_limits(old);
    }
    plan
}

fn limit_into(p: &mut Plan, n: u64) {
    match p {
        Plan::Project { input, .. } => limit_into(input, n),
        Plan::Sort { limit, .. } => *limit = Some(limit.map_or(n, |l| l.min(n))),
        Plan::Scan(s) => s.limit = Some(n),
        Plan::Union { inputs } => inputs.iter_mut().for_each(|i| limit_into(i, n)),
        _ => {}
    }
}

/// Could any row in a block with these statistics satisfy the predicate?
/// "Yes" is always a safe answer.
pub fn may_match(e: &BExpr, stats: &dyn Fn(usize) -> Option<Stats>) -> bool {
    use std::cmp::Ordering::*;
    match e {
        BExpr::Lit(Value::Bool(false) | Value::Null, _) => false,
        BExpr::Binary(BinOp::And, a, b, _) => may_match(a, stats) && may_match(b, stats),
        BExpr::Binary(BinOp::Or, a, b, _) => may_match(a, stats) || may_match(b, stats),
        BExpr::Binary(op, a, b, _) if op.is_comparison() => {
            let (BExpr::Col(i, _), BExpr::Lit(v, _)) = (&**a, &**b) else { return true };
            let Some(s) = stats(*i) else { return true };
            if v.is_null() || (s.rows > 0 && s.nulls == Some(s.rows)) {
                return false;
            }
            let lo = s.min.as_ref().and_then(|m| m.compare(v));
            let hi = s.max.as_ref().and_then(|m| m.compare(v));
            match op {
                BinOp::Eq => lo != Some(Greater) && hi != Some(Less),
                BinOp::Lt => !matches!(lo, Some(Greater | Equal)),
                BinOp::Le => lo != Some(Greater),
                BinOp::Gt => !matches!(hi, Some(Less | Equal)),
                BinOp::Ge => hi != Some(Less),
                // Bounds can be truncated, so equal bounds do not prove one value.
                _ => true,
            }
        }
        BExpr::InList(x, list, false) => {
            let BExpr::Col(i, _) = &**x else { return true };
            let Some(s) = stats(*i) else { return true };
            list.iter().any(|v| {
                !v.is_null()
                    && s.min.as_ref().and_then(|m| m.compare(v)) != Some(Greater)
                    && s.max.as_ref().and_then(|m| m.compare(v)) != Some(Less)
            })
        }
        BExpr::Like(x, p, false) => {
            // A pattern with a fixed start is a range.
            let BExpr::Col(i, _) = &**x else { return true };
            let prefix: String = p.chars().take_while(|c| *c != '%' && *c != '_').collect();
            let Some(s) = stats(*i) else { return true };
            let below = matches!(&s.max, Some(Value::Str(m)) if m.as_ref() < prefix.as_str());
            let above =
                matches!(&s.min, Some(Value::Str(m)) if m.as_ref() > prefix.as_str() && !m.starts_with(&prefix));
            prefix.is_empty() || !(below || above)
        }
        BExpr::IsNull(x, not) => {
            let BExpr::Col(i, _) = &**x else { return true };
            let Some(s) = stats(*i) else { return true };
            match s.nulls {
                Some(n) if s.rows > 0 => {
                    if *not {
                        n < s.rows
                    } else {
                        n > 0
                    }
                }
                _ => true,
            }
        }
        _ => true,
    }
}

fn skip_files(plan: &mut Plan) {
    if let Plan::Scan(s) = plan {
        let (table, cols, filters) = (s.table.clone(), &s.cols, &s.filters);
        s.files.retain(|&f| {
            let stats = |i: usize| table.files[f].stats.get(cols[i]).cloned();
            filters.iter().all(|p| may_match(p, &stats))
        });
    }
    plan.inputs_mut().into_iter().for_each(skip_files);
}

/// Let the build side of a join tell the probe-side scan which keys can match.
fn join_filters(plan: &mut Plan, slots: &mut usize) {
    if let Plan::Join { left, right, kind: JoinKind::Inner, on, runtime } = plan {
        // Without a filter on the build side there is usually nothing to skip.
        if narrows(right) {
            for (k, (a, _)) in on.iter().enumerate() {
                if let (BExpr::Col(i, DataType::Int | DataType::Date | DataType::Timestamp), slot) = (a, *slots) {
                    if reach_scan(left, *i, slot) {
                        runtime.push((k, slot));
                        *slots += 1;
                    }
                }
            }
        }
    }
    plan.inputs_mut().into_iter().for_each(|p| join_filters(p, slots));
}

fn narrows(p: &Plan) -> bool {
    match p {
        Plan::Scan(s) => !s.filters.is_empty(),
        Plan::Filter { .. } | Plan::Limit { .. } | Plan::Aggregate { .. } | Plan::Values { .. } => true,
        Plan::Sort { input, limit, .. } => limit.is_some() || narrows(input),
        p => p.inputs().into_iter().any(narrows),
    }
}

/// Follow a column down to the scan that reads it.
fn reach_scan(p: &mut Plan, col: usize, slot: usize) -> bool {
    match p {
        Plan::Scan(s) if s.limit.is_none() => {
            s.runtime.push((s.emit[col], slot));
            true
        }
        Plan::Filter { input, .. } => reach_scan(input, col, slot),
        Plan::Project { input, exprs, .. } => match exprs[col] {
            BExpr::Col(i, _) => reach_scan(input, i, slot),
            _ => false,
        },
        Plan::Join { left, .. } if col < left.schema().len() => reach_scan(left, col, slot),
        _ => false,
    }
}
