//! Turns a parsed query into a plan: resolves names, checks types, inserts casts.

use super::ast::*;
use crate::plan::*;
use crate::types::{parse_date, parse_timestamp, DataType, Result, Value};
use std::sync::Arc;

pub type Catalog<'a> = &'a dyn Fn(&str, Option<u64>) -> Result<Arc<TableDef>>;

pub fn bind(q: &Query, catalog: Catalog) -> Result<Plan> {
    Binder { catalog, ctes: vec![] }.query(q)
}

struct Binder<'a> {
    catalog: Catalog<'a>,
    ctes: Vec<(String, Plan)>,
}

/// What names mean at some point in a SELECT.
#[derive(Default)]
struct Scope {
    schema: Schema,
    /// Set once the query aggregates: group keys come first in the output, then the calls.
    agg: Option<AggScope>,
    /// Window calls already planned, and the column where their results start.
    windows: Vec<(Func, DataType)>,
    window_base: usize,
}

struct AggScope {
    groups: Vec<BExpr>,
    calls: Vec<(Func, AggCall)>,
}

fn agg_fn(name: &str) -> Option<AggFn> {
    Some(match name {
        "count" => AggFn::Count,
        "sum" => AggFn::Sum,
        "avg" | "mean" => AggFn::Avg,
        "min" => AggFn::Min,
        "max" => AggFn::Max,
        "stddev" | "stddev_samp" => AggFn::Stddev,
        "median" => AggFn::Quantile(0.5),
        "quantile_cont" => AggFn::Quantile(f64::NAN),
        _ => return None,
    })
}

fn walk<'e>(e: &'e Expr, f: &mut dyn FnMut(&'e Expr) -> bool) {
    if !f(e) {
        return;
    }
    match e {
        Expr::Col(..) | Expr::Lit(_) => {}
        Expr::Interval(a, _) | Expr::Not(a) | Expr::Neg(a) | Expr::IsNull(a, _) | Expr::Cast(a, _) => walk(a, f),
        Expr::Binary(_, a, b) | Expr::Like(a, b, _) => {
            walk(a, f);
            walk(b, f);
        }
        Expr::InList(a, l, _) => {
            walk(a, f);
            l.iter().for_each(|x| walk(x, f));
        }
        Expr::Case(w, o) => {
            for (a, b) in w {
                walk(a, f);
                walk(b, f);
            }
            if let Some(o) = o {
                walk(o, f);
            }
        }
        Expr::Func(c) => {
            c.args.iter().for_each(|x| walk(x, f));
            if let Some(x) = &c.filter {
                walk(x, f);
            }
            if let Some(o) = &c.over {
                o.partition.iter().for_each(|x| walk(x, f));
                o.order.iter().for_each(|x| walk(&x.expr, f));
            }
        }
    }
}

/// Aggregate calls, including those inside window definitions, but not window calls themselves.
fn aggregates(e: &Expr, out: &mut Vec<Func>) {
    walk(e, &mut |x| match x {
        Expr::Func(c) if c.over.is_none() && agg_fn(&c.name).is_some() => {
            if !out.contains(c) {
                out.push(c.clone());
            }
            false
        }
        _ => true,
    });
}

fn windows(e: &Expr, out: &mut Vec<Func>) {
    walk(e, &mut |x| match x {
        Expr::Func(c) if c.over.is_some() => {
            if !out.contains(c) {
                out.push(c.clone());
            }
            false
        }
        _ => true,
    });
}

fn same(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

fn lookup(schema: &Schema, table: Option<&str>, name: &str) -> Result<Option<usize>> {
    let mut hit = None;
    for (i, f) in schema.iter().enumerate() {
        let table_ok = table.is_none_or(|t| f.table.as_deref().is_some_and(|x| same(x, t)));
        if table_ok && same(&f.name, name) {
            if hit.is_some() {
                return Err(format!("Column {name} is ambiguous. Put the table name in front of it"));
            }
            hit = Some(i);
        }
    }
    Ok(hit)
}

fn missing_column(schema: &Schema, table: Option<&str>, name: &str) -> String {
    let full = table.map_or(name.to_string(), |t| format!("{t}.{name}"));
    let near = schema.iter().map(|f| (distance(&f.name.to_lowercase(), &name.to_lowercase()), &f.name)).min();
    match near {
        Some((d, n)) if d <= 1 + name.len() / 4 => format!("There is no column {full}. Did you mean {n}?"),
        _ => {
            let names: Vec<_> = schema.iter().map(|f| f.name.as_str()).take(20).collect();
            format!("There is no column {full}. Available: {}", names.join(", "))
        }
    }
}

pub fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut diag = row[0];
        row[0] = i + 1;
        for j in 0..b.len() {
            let sub = diag + (ca != b[j]) as usize;
            diag = row[j + 1];
            row[j + 1] = sub.min(row[j] + 1).min(row[j + 1] + 1);
        }
    }
    row[b.len()]
}

pub fn lit(v: Value) -> BExpr {
    let t = v.ty();
    BExpr::Lit(v, t)
}

/// Convert an expression to a type. String literals become dates where a date is needed.
fn coerce(e: BExpr, to: DataType) -> Result<BExpr> {
    let from = e.ty();
    if from == to {
        return Ok(e);
    }
    if let BExpr::Lit(v, _) = &e {
        match (v, to) {
            (Value::Null, _) => return Ok(BExpr::Lit(Value::Null, to)),
            (Value::Int(i), DataType::Float) => return Ok(lit(Value::Float(*i as f64))),
            (Value::Date(d), DataType::Timestamp) => return Ok(lit(Value::Timestamp(d * crate::types::DAY_US))),
            (Value::Str(s), DataType::Date) => {
                return parse_date(s).map(|d| lit(Value::Date(d))).ok_or(format!("'{s}' is not a valid date"))
            }
            (Value::Str(s), DataType::Timestamp) => {
                return parse_timestamp(s)
                    .map(|d| lit(Value::Timestamp(d)))
                    .ok_or(format!("'{s}' is not a valid timestamp"))
            }
            _ => {}
        }
    }
    Ok(BExpr::Cast(Box::new(e), to))
}

/// The type two operands are compared or combined in.
fn common(a: &BExpr, b: &BExpr) -> Option<DataType> {
    use DataType::*;
    let text = |e: &BExpr| matches!(e, BExpr::Lit(Value::Str(_), _));
    Some(match (a.ty(), b.ty()) {
        (x, y) if x == y => x,
        (Null, x) | (x, Null) => x,
        (Int, Float) | (Float, Int) => Float,
        (Date, Timestamp) | (Timestamp, Date) => Timestamp,
        // A string next to a date column may include a time of day.
        (Date, Str) if text(b) => {
            if literal_is_date(b) {
                Date
            } else {
                Timestamp
            }
        }
        (Str, Date) if text(a) => {
            if literal_is_date(a) {
                Date
            } else {
                Timestamp
            }
        }
        (Timestamp, Str) if text(b) => Timestamp,
        (Str, Timestamp) if text(a) => Timestamp,
        _ => return None,
    })
}

fn literal_is_date(e: &BExpr) -> bool {
    matches!(e, BExpr::Lit(Value::Str(s), _) if s.trim().len() <= 10)
}

fn pair(a: BExpr, b: BExpr, what: &str) -> Result<(BExpr, BExpr, DataType)> {
    let t =
        common(&a, &b).ok_or_else(|| format!("Cannot {what} {} and {}. Add a CAST", a.ty().name(), b.ty().name()))?;
    Ok((coerce(a, t)?, coerce(b, t)?, t))
}

fn unify(exprs: Vec<BExpr>, what: &str) -> Result<(Vec<BExpr>, DataType)> {
    let mut t = BExpr::Lit(Value::Null, DataType::Null);
    for e in &exprs {
        let c = common(&t, e).ok_or_else(|| format!("{what} mixes {} and {}", t.ty().name(), e.ty().name()))?;
        t = BExpr::Col(0, c);
    }
    let ty = t.ty();
    Ok((exprs.into_iter().map(|e| coerce(e, ty)).collect::<Result<_>>()?, ty))
}

fn bool_expr(e: BExpr, what: &str) -> Result<BExpr> {
    match e.ty() {
        DataType::Bool => Ok(e),
        DataType::Null => coerce(e, DataType::Bool),
        t => Err(format!("{what} must be a condition, but it is {}", t.name())),
    }
}

fn part(name: &str) -> Result<Part> {
    Ok(match name.to_lowercase().trim_end_matches('s') {
        "second" => Part::Second,
        "minute" => Part::Minute,
        "hour" => Part::Hour,
        "day" => Part::Day,
        "week" => Part::Week,
        "month" => Part::Month,
        "quarter" => Part::Quarter,
        "year" => Part::Year,
        "dow" | "dayofweek" => Part::DayOfWeek,
        "isodow" => Part::IsoDayOfWeek,
        "doy" | "dayofyear" => Part::DayOfYear,
        p => return Err(format!("Unknown date part '{p}'")),
    })
}

fn shift(e: BExpr, by: BExpr, unit: &str, negate: bool) -> Result<BExpr> {
    if !matches!(e.ty(), DataType::Date | DataType::Timestamp) {
        return Err(format!("Cannot add an interval to {}", e.ty().name()));
    }
    let by = if negate { BExpr::Neg(Box::new(by)) } else { by };
    let e = coerce(e, DataType::Timestamp)?;
    Ok(BExpr::Fun(Fun::Shift(part(unit)?), vec![e, by], DataType::Timestamp))
}

impl Binder<'_> {
    fn query(&mut self, q: &Query) -> Result<Plan> {
        let outer = self.ctes.len();
        for (name, sub) in &q.ctes {
            let p = self.query(sub)?;
            self.ctes.push((name.clone(), p));
        }
        let plan = if q.selects.len() == 1 { self.select(&q.selects[0], &q.order)? } else { self.union(q)? };
        self.ctes.truncate(outer);
        if q.limit.is_some() || q.offset > 0 {
            return Ok(Plan::Limit { input: Box::new(plan), limit: q.limit, offset: q.offset });
        }
        Ok(plan)
    }

    fn union(&mut self, q: &Query) -> Result<Plan> {
        let mut plans = q.selects.iter().map(|s| self.select(s, &[])).collect::<Result<Vec<_>>>()?;
        let n = plans[0].schema().len();
        if plans.iter().any(|p| p.schema().len() != n) {
            return Err("Every part of a UNION ALL needs the same number of columns".into());
        }
        let mut types = vec![];
        for i in 0..n {
            let cols = plans.iter().map(|p| BExpr::Col(i, p.schema()[i].ty)).collect();
            types.push(unify(cols, "A UNION ALL column")?.1);
        }
        for p in &mut plans {
            let mut schema = p.schema();
            if schema.iter().zip(&types).any(|(f, t)| f.ty != *t) {
                let exprs = schema
                    .iter()
                    .enumerate()
                    .map(|(i, f)| coerce(BExpr::Col(i, f.ty), types[i]))
                    .collect::<Result<_>>()?;
                schema.iter_mut().zip(&types).for_each(|(f, t)| f.ty = *t);
                let input = Box::new(std::mem::replace(p, Plan::Union { inputs: vec![] }));
                *p = Plan::Project { input, exprs, schema };
            }
        }
        let plan = Plan::Union { inputs: plans };
        if q.order.is_empty() {
            return Ok(plan);
        }
        let scope = Scope { schema: plan.schema(), ..Default::default() };
        let keys = q
            .order
            .iter()
            .map(|k| {
                let expr = match ordinal(&k.expr, n)? {
                    Some(i) => BExpr::Col(i, scope.schema[i].ty),
                    None => scope.bind(&k.expr)?,
                };
                Ok(SortKey { expr, desc: k.desc, nulls_first: k.nulls_first })
            })
            .collect::<Result<_>>()?;
        Ok(Plan::Sort { input: Box::new(plan), keys, limit: None })
    }

    fn from(&mut self, f: &From) -> Result<Plan> {
        match f {
            From::Table { name, version, alias } => {
                if let Some((_, p)) = self.ctes.iter().rev().find(|c| same(&c.0, name)) {
                    if version.is_some() {
                        return Err(format!("{name} is defined by WITH, so it has no versions"));
                    }
                    return Ok(rename(p.clone(), alias.as_ref().unwrap_or(name)));
                }
                let table = (self.catalog)(name, *version)?;
                let cols: Vec<usize> = (0..table.fields.len()).collect();
                Ok(Plan::Scan(ScanNode {
                    alias: alias.clone().unwrap_or_else(|| name.clone()),
                    emit: cols.clone(),
                    files: (0..table.files.len()).collect(),
                    cols,
                    table,
                    filters: vec![],
                    limit: None,
                    runtime: vec![],
                }))
            }
            From::Subquery { query, alias } => {
                let p = self.query(query)?;
                Ok(match alias {
                    Some(a) => rename(p, a),
                    None => p,
                })
            }
            From::Join { kind, left, right, on, using } => {
                let left = self.from(left)?;
                let right = self.from(right)?;
                let (ls, rs) = (left.schema(), right.schema());
                let nl = ls.len();
                let mut conds = vec![];
                for c in using {
                    let l = lookup(&ls, None, c)?.ok_or_else(|| missing_column(&ls, None, c))?;
                    let r = lookup(&rs, None, c)?.ok_or_else(|| missing_column(&rs, None, c))?;
                    let (a, b, _) = pair(BExpr::Col(l, ls[l].ty), BExpr::Col(r + nl, rs[r].ty), "compare")?;
                    conds.push(BExpr::Binary(BinOp::Eq, Box::new(a), Box::new(b), DataType::Bool));
                }
                if let Some(on) = on {
                    let mut schema = ls.clone();
                    schema.extend(rs.clone());
                    let scope = Scope { schema, ..Default::default() };
                    bool_expr(scope.bind(on)?, "ON")?.split_and(&mut conds);
                }
                let (mut pairs, mut left_only, mut right_only, mut rest) = (vec![], vec![], vec![], vec![]);
                for c in conds {
                    match split_equality(c, nl) {
                        Ok(p) => pairs.push(p),
                        Err(c) if *kind == JoinKind::Left && c.all_cols(&|i| i >= nl) => {
                            right_only.push(c.remap(&|i| i - nl))
                        }
                        Err(c) if *kind == JoinKind::Left => left_only.push(c),
                        Err(c) => rest.push(c),
                    }
                }
                if !left_only.is_empty() {
                    return Err(
                        "A LEFT JOIN condition can only compare the two tables with =, or test the right table".into(),
                    );
                }
                let right = match BExpr::join_and(right_only) {
                    Some(pred) => Plan::Filter { input: Box::new(right), pred },
                    None => right,
                };
                let mut plan = Plan::Join {
                    left: Box::new(left),
                    right: Box::new(right),
                    kind: *kind,
                    on: pairs,
                    runtime: vec![],
                };
                if let Some(pred) = BExpr::join_and(rest) {
                    plan = Plan::Filter { input: Box::new(plan), pred };
                }
                if !using.is_empty() {
                    // USING merges the shared columns: hide the right-hand copies.
                    let full = plan.schema();
                    let keep: Vec<usize> =
                        (0..full.len()).filter(|&i| i < nl || !using.iter().any(|u| same(u, &full[i].name))).collect();
                    plan = Plan::Project {
                        input: Box::new(plan),
                        exprs: keep.iter().map(|&i| BExpr::Col(i, full[i].ty)).collect(),
                        schema: keep.iter().map(|&i| full[i].clone()).collect(),
                    };
                }
                Ok(plan)
            }
        }
    }

    fn select(&mut self, s: &Select, order: &[OrderKey]) -> Result<Plan> {
        let mut plan = match &s.from {
            Some(f) => self.from(f)?,
            None => Plan::Values { schema: vec![], rows: vec![vec![]], note: "one row".into() },
        };
        let mut scope = Scope { schema: plan.schema(), ..Default::default() };
        if let Some(f) = &s.filter {
            let mut found = vec![];
            aggregates(f, &mut found);
            if let Some(a) = found.first() {
                return Err(format!("{} cannot be used in WHERE. Use HAVING instead", a.name));
            }
            let pred = bool_expr(scope.bind(f)?, "WHERE")?;
            plan = Plan::Filter { input: Box::new(plan), pred };
        }

        // Expand stars and settle output names.
        let mut items: Vec<(Expr, String)> = vec![];
        for it in &s.items {
            match it {
                Item::Expr(e, alias) => items.push((e.clone(), alias.clone().unwrap_or_else(|| e.to_string()))),
                Item::Star(t) => {
                    let before = items.len();
                    for f in &scope.schema {
                        if t.as_ref().is_none_or(|t| f.table.as_deref().is_some_and(|x| same(x, t))) {
                            items.push((Expr::Col(f.table.clone(), f.name.clone()), f.name.clone()));
                        }
                    }
                    if items.len() == before {
                        return Err(t
                            .as_ref()
                            .map_or("SELECT * needs a FROM".into(), |t| format!("There is no table {t} here")));
                    }
                }
            }
        }

        // ORDER BY and HAVING may use output names. Real columns win over them inside expressions.
        let by_alias = |e: &Expr, whole: bool| -> Expr {
            if let Expr::Col(None, n) = e {
                let real = !whole && scope.schema.iter().any(|f| same(&f.name, n));
                if let Some((x, _)) = items.iter().find(|(_, a)| !real && same(a, n)) {
                    return x.clone();
                }
            }
            e.clone()
        };
        let order: Vec<OrderKey> = order
            .iter()
            .map(|k| {
                let expr = match ordinal(&k.expr, items.len())? {
                    Some(i) => items[i].0.clone(),
                    None => match by_alias(&k.expr, true) {
                        e if e != k.expr => e,
                        e => replace(&e, &|e| by_alias(e, false)),
                    },
                };
                Ok(OrderKey { expr, ..k.clone() })
            })
            .collect::<Result<_>>()?;
        let having = s.having.as_ref().map(|h| replace(h, &|e| by_alias(e, false)));

        // Aggregation.
        let mut calls: Vec<Func> = vec![];
        items.iter().for_each(|(e, _)| aggregates(e, &mut calls));
        having.iter().for_each(|e| aggregates(e, &mut calls));
        order.iter().for_each(|k| aggregates(&k.expr, &mut calls));
        let mut groups: Vec<(Expr, BExpr)> = vec![];
        if s.group_all {
            for (e, _) in &items {
                let mut found = vec![];
                aggregates(e, &mut found);
                if found.is_empty() {
                    groups.push((e.clone(), scope.bind(e)?));
                }
            }
        }
        for g in &s.group {
            let e = match ordinal(g, items.len())? {
                Some(i) => items[i].0.clone(),
                None => replace(g, &|e| by_alias(e, false)),
            };
            groups.push((e.clone(), scope.bind(&e)?));
        }
        if !groups.is_empty() || !calls.is_empty() || having.is_some() {
            let bound = calls.iter().map(|c| Ok((c.clone(), scope.aggregate(c)?))).collect::<Result<Vec<_>>>()?;
            let mut schema: Schema = groups
                .iter()
                .map(|(e, b)| Field {
                    table: match b {
                        BExpr::Col(i, _) => scope.schema[*i].table.clone(),
                        _ => None,
                    },
                    name: e.to_string(),
                    ty: b.ty(),
                })
                .collect();
            schema.extend(bound.iter().map(|(c, a)| Field {
                table: None,
                name: Expr::Func(c.clone()).to_string(),
                ty: a.ty,
            }));
            let groups: Vec<BExpr> = groups.into_iter().map(|g| g.1).collect();
            plan = Plan::Aggregate {
                input: Box::new(plan),
                groups: groups.clone(),
                aggs: bound.iter().map(|b| b.1.clone()).collect(),
                schema,
            };
            scope.agg = Some(AggScope { groups, calls: bound });
            if let Some(h) = &having {
                let pred = bool_expr(scope.bind(h)?, "HAVING")?;
                plan = Plan::Filter { input: Box::new(plan), pred };
            }
        }

        // Window functions run after aggregation.
        let mut wins: Vec<Func> = vec![];
        items.iter().for_each(|(e, _)| windows(e, &mut wins));
        order.iter().for_each(|k| windows(&k.expr, &mut wins));
        if !wins.is_empty() {
            let calls = wins.iter().map(|w| scope.window(w)).collect::<Result<Vec<_>>>()?;
            let mut schema = plan.schema();
            scope.window_base = schema.len();
            scope.windows = wins.iter().cloned().zip(calls.iter().map(|c| c.ty)).collect();
            schema.extend(wins.iter().zip(&calls).map(|(w, c)| Field {
                table: None,
                name: Expr::Func(w.clone()).to_string(),
                ty: c.ty,
            }));
            plan = Plan::Window { input: Box::new(plan), calls, schema };
        }

        let mut exprs = items.iter().map(|(e, _)| scope.bind(e)).collect::<Result<Vec<_>>>()?;
        let mut schema: Schema = items
            .iter()
            .zip(&exprs)
            .map(|((e, name), b)| Field {
                table: match (e, b) {
                    (Expr::Col(..), BExpr::Col(i, _)) if scope.agg.is_none() => {
                        scope.schema.get(*i).and_then(|f| f.table.clone())
                    }
                    _ => None,
                },
                name: name.clone(),
                ty: b.ty(),
            })
            .collect();
        let visible = exprs.len();

        // Sort keys that are not in the output are carried along and dropped after the sort.
        let mut keys = vec![];
        for k in &order {
            let b = scope.bind(&k.expr)?;
            let at = exprs.iter().position(|e| *e == b).unwrap_or_else(|| {
                schema.push(Field { table: None, name: k.expr.to_string(), ty: b.ty() });
                exprs.push(b.clone());
                exprs.len() - 1
            });
            keys.push(SortKey { expr: BExpr::Col(at, b.ty()), desc: k.desc, nulls_first: k.nulls_first });
        }
        if s.distinct && exprs.len() > visible {
            return Err("With SELECT DISTINCT, ORDER BY can only use selected columns".into());
        }
        let out = schema[..visible].to_vec();
        plan = Plan::Project { input: Box::new(plan), exprs, schema: schema.clone() };
        if s.distinct {
            let groups = schema.iter().enumerate().map(|(i, f)| BExpr::Col(i, f.ty)).collect();
            plan = Plan::Aggregate { input: Box::new(plan), groups, aggs: vec![], schema: schema.clone() };
        }
        if !keys.is_empty() {
            plan = Plan::Sort { input: Box::new(plan), keys, limit: None };
        }
        if schema.len() > visible {
            let exprs = out.iter().enumerate().map(|(i, f)| BExpr::Col(i, f.ty)).collect();
            plan = Plan::Project { input: Box::new(plan), exprs, schema: out };
        }
        Ok(plan)
    }
}

/// `a = b` with one side from each input.
pub fn split_equality(c: BExpr, nl: usize) -> std::result::Result<(BExpr, BExpr), BExpr> {
    if let BExpr::Binary(BinOp::Eq, a, b, _) = &c {
        let left = |e: &BExpr| e.all_cols(&|i| i < nl) && !e.all_cols(&|_| false);
        let right = |e: &BExpr| e.all_cols(&|i| i >= nl) && !e.all_cols(&|_| false);
        if left(a) && right(b) {
            return Ok((*a.clone(), b.clone().remap(&|i| i - nl)));
        }
        if right(a) && left(b) {
            return Ok((*b.clone(), a.clone().remap(&|i| i - nl)));
        }
    }
    Err(c)
}

fn ordinal(e: &Expr, n: usize) -> Result<Option<usize>> {
    match e {
        Expr::Lit(Value::Int(i)) if *i >= 1 && *i as usize <= n => Ok(Some(*i as usize - 1)),
        Expr::Lit(Value::Int(i)) => Err(format!("Position {i} is not in the select list")),
        _ => Ok(None),
    }
}

/// Replace columns in a tree, leaving everything else as it is.
fn replace(e: &Expr, f: &dyn Fn(&Expr) -> Expr) -> Expr {
    let r = |e: &Expr| Box::new(replace(e, f));
    match e {
        Expr::Col(..) => f(e),
        Expr::Lit(_) => e.clone(),
        Expr::Interval(a, u) => Expr::Interval(r(a), u.clone()),
        Expr::Not(a) => Expr::Not(r(a)),
        Expr::Neg(a) => Expr::Neg(r(a)),
        Expr::Binary(o, a, b) => Expr::Binary(*o, r(a), r(b)),
        Expr::IsNull(a, n) => Expr::IsNull(r(a), *n),
        Expr::InList(a, l, n) => Expr::InList(r(a), l.iter().map(|x| replace(x, f)).collect(), *n),
        Expr::Like(a, b, n) => Expr::Like(r(a), r(b), *n),
        Expr::Case(w, o) => {
            Expr::Case(w.iter().map(|(a, b)| (replace(a, f), replace(b, f))).collect(), o.as_ref().map(|o| r(o)))
        }
        Expr::Cast(a, t) => Expr::Cast(r(a), *t),
        Expr::Func(c) => Expr::Func(Func {
            args: c.args.iter().map(|x| replace(x, f)).collect(),
            filter: c.filter.as_ref().map(|x| r(x)),
            over: c.over.as_ref().map(|o| Over {
                partition: o.partition.iter().map(|x| replace(x, f)).collect(),
                order: o.order.iter().map(|k| OrderKey { expr: replace(&k.expr, f), ..k.clone() }).collect(),
            }),
            ..c.clone()
        }),
    }
}

fn rename(p: Plan, alias: &str) -> Plan {
    let mut schema = p.schema();
    let exprs = schema.iter().enumerate().map(|(i, f)| BExpr::Col(i, f.ty)).collect();
    schema.iter_mut().for_each(|f| f.table = Some(alias.into()));
    Plan::Project { input: Box::new(p), exprs, schema }
}

impl Scope {
    fn plain(&self, e: &Expr) -> Result<BExpr> {
        let base = Scope { schema: self.schema.clone(), ..Default::default() };
        base.bind(e)
    }

    /// Bind an aggregate's inputs against the rows being aggregated.
    fn aggregate(&self, c: &Func) -> Result<AggCall> {
        let mut nested = vec![];
        c.args.iter().for_each(|a| aggregates(a, &mut nested));
        if !nested.is_empty() {
            return Err(format!("{} cannot contain another aggregate", c.name));
        }
        let mut f = agg_fn(&c.name).unwrap();
        let mut args = c.args.iter().map(|a| self.plain(a)).collect::<Result<Vec<_>>>()?;
        let filter = c.filter.as_ref().map(|x| bool_expr(self.plain(x)?, "FILTER")).transpose()?;
        if let AggFn::Quantile(q) = &mut f {
            if q.is_nan() {
                *q = match args.pop() {
                    Some(BExpr::Lit(v, _)) if args.len() == 1 => v.as_f64().filter(|q| (0.0..=1.0).contains(q)),
                    _ => None,
                }
                .ok_or("quantile_cont needs a column and a number from 0 to 1")?;
            }
        }
        if c.star || (f == AggFn::Count && args.is_empty()) {
            if f != AggFn::Count {
                return Err(format!("{}(*) is not valid. Name a column", c.name));
            }
            return Ok(AggCall { f, arg: None, distinct: false, filter, ty: DataType::Int });
        }
        if args.len() != 1 {
            return Err(format!("{} takes one argument", c.name));
        }
        let mut arg = args.pop().unwrap();
        let t = arg.ty();
        let needs_number = !matches!(f, AggFn::Count | AggFn::Min | AggFn::Max);
        if needs_number && t == DataType::Bool && f == AggFn::Sum {
            arg = coerce(arg, DataType::Int)?;
        } else if needs_number && !t.is_numeric() {
            return Err(format!("{} needs a number, but got {}", c.name, t.name()));
        }
        let ty = match f {
            AggFn::Count => DataType::Int,
            AggFn::Sum if t == DataType::Float => DataType::Float,
            AggFn::Sum => DataType::Int,
            AggFn::Min | AggFn::Max => t,
            _ => {
                arg = coerce(arg, DataType::Float)?;
                DataType::Float
            }
        };
        if c.distinct && !matches!(f, AggFn::Count | AggFn::Min | AggFn::Max) {
            return Err(format!("{}(DISTINCT ...) is not supported. Only count is", c.name));
        }
        Ok(AggCall { f, arg: Some(arg), distinct: c.distinct && f == AggFn::Count, filter, ty })
    }

    fn window(&self, c: &Func) -> Result<WinCall> {
        let over = c.over.as_ref().unwrap();
        if c.distinct || c.filter.is_some() {
            return Err("DISTINCT and FILTER are not supported in window functions".into());
        }
        let mut args = c.args.iter().map(|a| self.bind(a)).collect::<Result<Vec<_>>>()?;
        let partition = over.partition.iter().map(|e| self.bind(e)).collect::<Result<_>>()?;
        let order = over
            .order
            .iter()
            .map(|k| Ok(SortKey { expr: self.bind(&k.expr)?, desc: k.desc, nulls_first: k.nulls_first }))
            .collect::<Result<_>>()?;
        let (f, arg, ty) = match c.name.as_str() {
            "row_number" => (WinFn::RowNumber, None, DataType::Int),
            "rank" => (WinFn::Rank, None, DataType::Int),
            "dense_rank" => (WinFn::DenseRank, None, DataType::Int),
            n @ ("lag" | "lead") => {
                let by = match args.get(1) {
                    None => 1,
                    Some(BExpr::Lit(Value::Int(i), _)) => *i,
                    _ => return Err(format!("The offset of {n} must be a whole number")),
                };
                if args.is_empty() || args.len() > 2 {
                    return Err(format!("{n} takes a value and an optional offset"));
                }
                let a = args.remove(0);
                let t = a.ty();
                (WinFn::Lag(if n == "lag" { by } else { -by }), Some(a), t)
            }
            n => {
                let f = agg_fn(n)
                    .filter(|f| !matches!(f, AggFn::Quantile(_) | AggFn::Stddev))
                    .ok_or(format!("{n} is not a window function here"))?;
                let arg = if c.star { None } else { args.pop() };
                if arg.is_none() && f != AggFn::Count {
                    return Err(format!("{n} takes one argument"));
                }
                let t = arg.as_ref().map_or(DataType::Int, |a| a.ty());
                if matches!(f, AggFn::Sum | AggFn::Avg) && !t.is_numeric() {
                    return Err(format!("{n} needs a number, but got {}", t.name()));
                }
                let ty = match f {
                    AggFn::Count => DataType::Int,
                    AggFn::Avg => DataType::Float,
                    _ => t,
                };
                let arg = if f == AggFn::Avg { arg.map(|a| coerce(a, DataType::Float)).transpose()? } else { arg };
                (WinFn::Agg(f), arg, ty)
            }
        };
        Ok(WinCall { f, arg, partition, order, ty })
    }

    fn bind(&self, e: &Expr) -> Result<BExpr> {
        if let Expr::Func(c) = e {
            if c.over.is_some() {
                let i = self
                    .windows
                    .iter()
                    .position(|w| w.0 == *c)
                    .ok_or("Window functions are only allowed in SELECT and ORDER BY")?;
                return Ok(BExpr::Col(self.window_base + i, self.windows[i].1));
            }
        }
        if let Some(agg) = &self.agg {
            if let Expr::Func(c) = e {
                if let Some(i) = agg.calls.iter().position(|a| a.0 == *c) {
                    return Ok(BExpr::Col(agg.groups.len() + i, agg.calls[i].1.ty));
                }
            }
            if let Ok(b) = self.plain(e) {
                if let Some(i) = agg.groups.iter().position(|g| *g == b) {
                    return Ok(BExpr::Col(i, b.ty()));
                }
            }
            if let Expr::Col(_, n) = e {
                self.plain(e)?;
                return Err(format!("Column {n} must be in GROUP BY or inside an aggregate such as max({n})"));
            }
        }
        let b = |e: &Expr| self.bind(e);
        match e {
            Expr::Col(t, n) => {
                let i = lookup(&self.schema, t.as_deref(), n)?
                    .ok_or_else(|| missing_column(&self.schema, t.as_deref(), n))?;
                Ok(BExpr::Col(i, self.schema[i].ty))
            }
            Expr::Lit(v) => Ok(lit(v.clone())),
            Expr::Interval(..) => Err("INTERVAL can only be added to or subtracted from a date".into()),
            Expr::Not(x) => Ok(BExpr::Not(Box::new(bool_expr(b(x)?, "NOT")?))),
            Expr::Neg(x) => {
                let x = b(x)?;
                if !x.ty().is_numeric() {
                    return Err(format!("Cannot negate {}", x.ty().name()));
                }
                Ok(BExpr::Neg(Box::new(x)))
            }
            Expr::IsNull(x, n) => Ok(BExpr::IsNull(Box::new(b(x)?), *n)),
            Expr::Cast(x, t) => {
                let x = b(x)?;
                let ok = |from: DataType, to: DataType| {
                    use DataType::*;
                    from == to
                        || from == Null
                        || from == Str
                        || to == Str
                        || matches!(
                            (from, to),
                            (Int, Float)
                                | (Float, Int)
                                | (Bool, Int)
                                | (Int, Bool)
                                | (Bool, Float)
                                | (Date, Timestamp)
                                | (Timestamp, Date)
                        )
                };
                if !ok(x.ty(), *t) {
                    return Err(format!("Cannot cast {} to {}", x.ty().name(), t.name()));
                }
                coerce(x, *t)
            }
            Expr::InList(x, l, n) => {
                let mut all = vec![b(x)?];
                for i in l {
                    all.push(b(i)?);
                }
                let (mut all, _) = unify(all, "IN")?;
                let x = all.remove(0);
                let vals: Option<Vec<Value>> = all.iter().map(crate::expr::constant).collect();
                match vals {
                    Some(v) => Ok(BExpr::InList(Box::new(x), v, *n)),
                    // Not constant: same meaning as a chain of ORs.
                    None => {
                        let any = all
                            .into_iter()
                            .map(|v| BExpr::Binary(BinOp::Eq, Box::new(x.clone()), Box::new(v), DataType::Bool))
                            .reduce(|a, b| BExpr::Binary(BinOp::Or, Box::new(a), Box::new(b), DataType::Bool))
                            .unwrap();
                        Ok(if *n { BExpr::Not(Box::new(any)) } else { any })
                    }
                }
            }
            Expr::Like(x, p, n) => {
                let x = b(x)?;
                if !matches!(x.ty(), DataType::Str | DataType::Null) {
                    return Err(format!("LIKE needs text, but got {}", x.ty().name()));
                }
                match b(p)? {
                    BExpr::Lit(Value::Str(p), _) => {
                        Ok(BExpr::Like(Box::new(coerce(x, DataType::Str)?), p.to_string(), *n))
                    }
                    _ => Err("The LIKE pattern must be a string".into()),
                }
            }
            Expr::Case(w, o) => {
                let mut conds = vec![];
                let mut vals = vec![];
                for (c, v) in w {
                    conds.push(bool_expr(b(c)?, "WHEN")?);
                    vals.push(b(v)?);
                }
                if let Some(o) = o {
                    vals.push(b(o)?);
                }
                let (mut vals, ty) = unify(vals, "CASE")?;
                let other = if o.is_some() { vals.pop().map(Box::new) } else { None };
                Ok(BExpr::Case(conds.into_iter().zip(vals).collect(), other, ty))
            }
            Expr::Binary(op, x, y) => {
                if let Expr::Interval(n, u) = y.as_ref() {
                    if matches!(op, BinOp::Add | BinOp::Sub) {
                        return shift(b(x)?, b(n)?, u, *op == BinOp::Sub);
                    }
                }
                if let (Expr::Interval(n, u), BinOp::Add) = (x.as_ref(), op) {
                    return shift(b(y)?, b(n)?, u, false);
                }
                self.binary(*op, b(x)?, b(y)?)
            }
            Expr::Func(c) => self.function(c),
        }
    }

    fn binary(&self, op: BinOp, x: BExpr, y: BExpr) -> Result<BExpr> {
        use DataType::*;
        let make = |a, b, t| Ok(BExpr::Binary(op, Box::new(a), Box::new(b), t));
        match op {
            BinOp::And | BinOp::Or => make(bool_expr(x, op.symbol())?, bool_expr(y, op.symbol())?, Bool),
            BinOp::Concat => make(coerce(x, Str)?, coerce(y, Str)?, Str),
            _ if op.is_comparison() => {
                let (x, y, _) = pair(x, y, "compare")?;
                make(x, y, Bool)
            }
            BinOp::Add | BinOp::Sub if x.ty() == Date && y.ty() == Int => make(x, y, Date),
            BinOp::Sub if x.ty() == Date && y.ty() == Date => make(x, y, Int),
            BinOp::Sub if x.ty() == Timestamp && y.ty() == Timestamp => {
                Err("Subtracting timestamps is not supported. Use date_diff('minute', a, b)".into())
            }
            _ => {
                if !x.ty().is_numeric() || !y.ty().is_numeric() {
                    return Err(format!("Cannot use {} on {} and {}", op.symbol(), x.ty().name(), y.ty().name()));
                }
                if op == BinOp::Div {
                    return make(coerce(x, Float)?, coerce(y, Float)?, Float);
                }
                let (x, y, t) = pair(x, y, "combine")?;
                let t = if t == Null { Int } else { t };
                make(coerce(x, t)?, coerce(y, t)?, t)
            }
        }
    }

    fn function(&self, c: &Func) -> Result<BExpr> {
        use DataType::*;
        if agg_fn(&c.name).is_some() {
            return Err(format!("{} is not allowed here", c.name));
        }
        if c.star || c.distinct || c.filter.is_some() {
            return Err(format!("{} is not an aggregate", c.name));
        }
        let mut a = c.args.iter().map(|x| self.bind(x)).collect::<Result<Vec<_>>>()?;
        let n = &c.name;
        let count = |lo: usize, hi: usize| {
            if (lo..=hi).contains(&a.len()) {
                Ok(())
            } else if lo == hi {
                Err(format!("{n} takes {lo} argument{}", if lo == 1 { "" } else { "s" }))
            } else {
                Err(format!("{n} takes {lo} to {hi} arguments"))
            }
        };
        let cast = |a: Vec<BExpr>, t: &[DataType]| -> Result<Vec<BExpr>> {
            a.into_iter()
                .zip(t)
                .map(|(x, t)| {
                    if x.ty() == *t || x.ty() == Null || (*t == Float && x.ty() == Int) {
                        coerce(x, *t)
                    } else {
                        Err(format!("{n} needs {}, but got {}", t.name(), x.ty().name()))
                    }
                })
                .collect()
        };
        let part_arg = |e: &BExpr| match e {
            BExpr::Lit(Value::Str(s), _) => part(s),
            _ => Err(format!("The first argument of {n} must be a unit such as 'month'")),
        };
        let time = |e: BExpr| match e.ty() {
            Date | Timestamp => Ok(e),
            Null => coerce(e, Timestamp),
            Str => coerce(e, Timestamp),
            t => Err(format!("{n} needs a date, but got {}", t.name())),
        };
        let fun = |f, a, t| Ok(BExpr::Fun(f, a, t));
        match n.as_str() {
            "abs" | "round" | "floor" | "ceil" | "ceiling" => {
                count(1, if n == "round" { 2 } else { 1 })?;
                let t = if a[0].ty() == Int { Int } else { Float };
                let f = match n.as_str() {
                    "abs" => Fun::Abs,
                    "round" => Fun::Round,
                    "floor" => Fun::Floor,
                    _ => Fun::Ceil,
                };
                fun(f, cast(a, &[t, Int])?, t)
            }
            "sqrt" | "ln" | "exp" => {
                count(1, 1)?;
                let f = match n.as_str() {
                    "sqrt" => Fun::Sqrt,
                    "ln" => Fun::Ln,
                    _ => Fun::Exp,
                };
                fun(f, cast(a, &[Float])?, Float)
            }
            "power" | "pow" => {
                count(2, 2)?;
                fun(Fun::Power, cast(a, &[Float, Float])?, Float)
            }
            "coalesce" | "greatest" | "least" => {
                count(1, 100)?;
                let (a, t) = unify(a, n)?;
                fun(
                    match n.as_str() {
                        "coalesce" => Fun::Coalesce,
                        "greatest" => Fun::Greatest,
                        _ => Fun::Least,
                    },
                    a,
                    t,
                )
            }
            "ifnull" => {
                count(2, 2)?;
                let (a, t) = unify(a, n)?;
                fun(Fun::Coalesce, a, t)
            }
            "nullif" => {
                count(2, 2)?;
                let y = a.pop().unwrap();
                let x = a.pop().unwrap();
                let t = x.ty();
                let same = self.binary(BinOp::Eq, x.clone(), y)?;
                Ok(BExpr::Case(vec![(same, BExpr::Lit(Value::Null, t))], Some(Box::new(x)), t))
            }
            "if" => {
                count(3, 3)?;
                let cond = bool_expr(a.remove(0), "IF")?;
                let (mut a, t) = unify(a, "IF")?;
                let other = a.pop().map(Box::new);
                Ok(BExpr::Case(vec![(cond, a.pop().unwrap())], other, t))
            }
            "lower" | "upper" | "trim" => {
                count(1, 1)?;
                fun(
                    match n.as_str() {
                        "lower" => Fun::Lower,
                        "upper" => Fun::Upper,
                        _ => Fun::Trim,
                    },
                    cast(a, &[Str])?,
                    Str,
                )
            }
            "length" | "len" => {
                count(1, 1)?;
                fun(Fun::Length, cast(a, &[Str])?, Int)
            }
            "substr" | "substring" => {
                count(2, 3)?;
                fun(Fun::Substr, cast(a, &[Str, Int, Int])?, Str)
            }
            "left" => {
                count(2, 2)?;
                a.insert(1, lit(Value::Int(1)));
                fun(Fun::Substr, cast(a, &[Str, Int, Int])?, Str)
            }
            "replace" => {
                count(3, 3)?;
                fun(Fun::Replace, cast(a, &[Str, Str, Str])?, Str)
            }
            "starts_with" | "contains" => {
                count(2, 2)?;
                fun(if n == "contains" { Fun::Contains } else { Fun::StartsWith }, cast(a, &[Str, Str])?, Bool)
            }
            "concat" => {
                count(1, 100)?;
                // Unlike ||, concat skips NULLs.
                let mut out = lit(Value::Str("".into()));
                for x in a {
                    let x = BExpr::Fun(Fun::Coalesce, vec![coerce(x, Str)?, lit(Value::Str("".into()))], Str);
                    out = BExpr::Binary(BinOp::Concat, Box::new(out), Box::new(x), Str);
                }
                Ok(out)
            }
            "date_trunc" => {
                count(2, 2)?;
                let p = part_arg(&a[0])?;
                let x = time(a.pop().unwrap())?;
                if matches!(p, Part::DayOfWeek | Part::IsoDayOfWeek | Part::DayOfYear) {
                    return Err("date_trunc cannot use this date part".into());
                }
                let t = x.ty();
                fun(Fun::Trunc(p), vec![x], t)
            }
            "date_part" => {
                count(2, 2)?;
                let p = part_arg(&a[0])?;
                let x = time(a.pop().unwrap())?;
                fun(Fun::Extract(p), vec![x], Int)
            }
            "date_diff" | "datediff" => {
                count(3, 3)?;
                let p = part_arg(&a[0])?;
                let y = coerce(time(a.pop().unwrap())?, Timestamp)?;
                let x = coerce(time(a.pop().unwrap())?, Timestamp)?;
                fun(Fun::Diff(p), vec![x, y], Int)
            }
            "date" => {
                count(1, 1)?;
                coerce(time(a.pop().unwrap())?, Date)
            }
            "dayname" | "monthname" => {
                count(1, 1)?;
                let x = time(a.pop().unwrap())?;
                fun(if n == "dayname" { Fun::DayName } else { Fun::MonthName }, vec![x], Str)
            }
            "row_number" | "rank" | "dense_rank" | "lag" | "lead" => Err(format!("{n} needs an OVER clause")),
            other => {
                if let (Ok(p), 1) = (part(other), a.len()) {
                    let x = time(a.pop().unwrap())?;
                    return fun(Fun::Extract(p), vec![x], Int);
                }
                Err(format!("There is no function {other}"))
            }
        }
    }
}
