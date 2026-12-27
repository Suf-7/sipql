//! Bound expressions and logical plans. Columns are referred to by position from here on.

use crate::parquet::meta::Stats;
use crate::sql::ast::{BinOp, JoinKind};
use crate::store::FileId;
use crate::types::{format_date, DataType, Value, DAY_US};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part {
    Second,
    Minute,
    Hour,
    Day,
    Week,
    Month,
    Quarter,
    Year,
    DayOfWeek,
    IsoDayOfWeek,
    DayOfYear,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Fun {
    Abs,
    Round,
    Floor,
    Ceil,
    Sqrt,
    Ln,
    Exp,
    Power,
    Coalesce,
    Greatest,
    Least,
    Lower,
    Upper,
    Length,
    Substr,
    Trim,
    Replace,
    StartsWith,
    Contains,
    DayName,
    MonthName,
    Extract(Part),
    Trunc(Part),
    /// Whole boundaries of this unit crossed between two dates.
    Diff(Part),
    /// Add n of this unit to a date.
    Shift(Part),
}

#[derive(Clone, Debug, PartialEq)]
pub enum BExpr {
    Col(usize, DataType),
    Lit(Value, DataType),
    Binary(BinOp, Box<BExpr>, Box<BExpr>, DataType),
    Not(Box<BExpr>),
    Neg(Box<BExpr>),
    IsNull(Box<BExpr>, bool),
    InList(Box<BExpr>, Vec<Value>, bool),
    Like(Box<BExpr>, String, bool),
    Case(Vec<(BExpr, BExpr)>, Option<Box<BExpr>>, DataType),
    Cast(Box<BExpr>, DataType),
    Fun(Fun, Vec<BExpr>, DataType),
}

impl BExpr {
    pub fn ty(&self) -> DataType {
        match self {
            BExpr::Col(_, t) | BExpr::Lit(_, t) | BExpr::Binary(_, _, _, t) => *t,
            BExpr::Case(_, _, t) | BExpr::Cast(_, t) | BExpr::Fun(_, _, t) => *t,
            BExpr::Neg(e) => e.ty(),
            _ => DataType::Bool,
        }
    }
    pub fn children(&self) -> Vec<&BExpr> {
        match self {
            BExpr::Col(..) | BExpr::Lit(..) => vec![],
            BExpr::Binary(_, a, b, _) => vec![a, b],
            BExpr::Not(e) | BExpr::Neg(e) | BExpr::IsNull(e, _) | BExpr::InList(e, ..) => vec![e],
            BExpr::Like(e, ..) | BExpr::Cast(e, _) => vec![e],
            BExpr::Case(w, e, _) => w.iter().flat_map(|(a, b)| [a, b]).chain(e.iter().map(|e| e.as_ref())).collect(),
            BExpr::Fun(_, a, _) => a.iter().collect(),
        }
    }
    fn children_mut(&mut self) -> Vec<&mut BExpr> {
        match self {
            BExpr::Col(..) | BExpr::Lit(..) => vec![],
            BExpr::Binary(_, a, b, _) => vec![a, b],
            BExpr::Not(e) | BExpr::Neg(e) | BExpr::IsNull(e, _) | BExpr::InList(e, ..) => vec![e],
            BExpr::Like(e, ..) | BExpr::Cast(e, _) => vec![e],
            BExpr::Case(w, e, _) => {
                w.iter_mut().flat_map(|(a, b)| [a, b]).chain(e.iter_mut().map(|e| e.as_mut())).collect()
            }
            BExpr::Fun(_, a, _) => a.iter_mut().collect(),
        }
    }
    /// Rewrite bottom-up.
    pub fn rewrite(mut self, f: &mut dyn FnMut(BExpr) -> BExpr) -> BExpr {
        for c in self.children_mut() {
            let old = std::mem::replace(c, BExpr::Lit(Value::Null, DataType::Null));
            *c = old.rewrite(f);
        }
        f(self)
    }
    pub fn mark_cols(&self, used: &mut [bool]) {
        if let BExpr::Col(i, _) = self {
            used[*i] = true;
        }
        self.children().into_iter().for_each(|c| c.mark_cols(used));
    }
    /// True if every column passes the test. Expressions without columns pass.
    pub fn all_cols(&self, f: &dyn Fn(usize) -> bool) -> bool {
        match self {
            BExpr::Col(i, _) => f(*i),
            _ => self.children().iter().all(|c| c.all_cols(f)),
        }
    }
    pub fn remap(self, f: &dyn Fn(usize) -> usize) -> BExpr {
        self.rewrite(&mut |e| match e {
            BExpr::Col(i, t) => BExpr::Col(f(i), t),
            e => e,
        })
    }
    /// Replace each column with the expression that produces it.
    pub fn inline(self, exprs: &[BExpr]) -> BExpr {
        self.rewrite(&mut |e| match e {
            BExpr::Col(i, _) => exprs[i].clone(),
            e => e,
        })
    }
    pub fn split_and(self, out: &mut Vec<BExpr>) {
        match self {
            BExpr::Binary(BinOp::And, a, b, _) => {
                a.split_and(out);
                b.split_and(out);
            }
            e => out.push(e),
        }
    }
    pub fn join_and(mut preds: Vec<BExpr>) -> Option<BExpr> {
        let first = if preds.is_empty() { return None } else { preds.remove(0) };
        Some(preds.into_iter().fold(first, |a, b| BExpr::Binary(BinOp::And, Box::new(a), Box::new(b), DataType::Bool)))
    }
    pub fn show(&self, names: &dyn Fn(usize) -> String) -> String {
        let sh = |e: &BExpr| e.show(names);
        let not = |n: bool| if n { "NOT " } else { "" };
        match self {
            BExpr::Col(i, _) => names(*i),
            BExpr::Lit(v, _) => v.to_string(),
            BExpr::Binary(op, a, b, _) => {
                let wrap = |e: &BExpr| match e {
                    BExpr::Binary(o, ..) if !(op.is_comparison() && !o.is_comparison()) && *op != BinOp::And => {
                        format!("({})", sh(e))
                    }
                    BExpr::Binary(BinOp::Or, ..) => format!("({})", sh(e)),
                    e => sh(e),
                };
                format!("{} {} {}", wrap(a), op.symbol(), wrap(b))
            }
            BExpr::Not(e) => format!("NOT ({})", sh(e)),
            BExpr::Neg(e) => format!("-({})", sh(e)),
            BExpr::IsNull(e, n) => format!("{} IS {}NULL", sh(e), not(*n)),
            BExpr::InList(e, l, n) => {
                let mut items: Vec<String> = l.iter().take(5).map(|v| v.to_string()).collect();
                if l.len() > 5 {
                    items.push(format!("… {} more", l.len() - 5));
                }
                format!("{} {}IN ({})", sh(e), not(*n), items.join(", "))
            }
            BExpr::Like(e, p, n) => format!("{} {}LIKE '{p}'", sh(e), not(*n)),
            BExpr::Case(w, e, _) => {
                let mut s = "CASE".to_string();
                for (c, v) in w {
                    s += &format!(" WHEN {} THEN {}", sh(c), sh(v));
                }
                if let Some(e) = e {
                    s += &format!(" ELSE {}", sh(e));
                }
                s + " END"
            }
            BExpr::Cast(e, t) => format!("{}::{}", sh(e), t.name()),
            BExpr::Fun(f, a, _) => {
                format!("{}({})", format!("{f:?}").to_lowercase(), a.iter().map(sh).collect::<Vec<_>>().join(", "))
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum AggFn {
    Count,
    Sum,
    Avg,
    Min,
    Max,
    Stddev,
    /// Continuous quantile. The median is 0.5.
    Quantile(f64),
}

#[derive(Clone, Debug, PartialEq)]
pub struct AggCall {
    pub f: AggFn,
    /// `None` for `count(*)`.
    pub arg: Option<BExpr>,
    pub distinct: bool,
    pub filter: Option<BExpr>,
    pub ty: DataType,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum WinFn {
    RowNumber,
    Rank,
    DenseRank,
    Lag(i64),
    Agg(AggFn),
}

#[derive(Clone, Debug, PartialEq)]
pub struct SortKey {
    pub expr: BExpr,
    pub desc: bool,
    pub nulls_first: bool,
}

#[derive(Clone, Debug)]
pub struct WinCall {
    pub f: WinFn,
    pub arg: Option<BExpr>,
    pub partition: Vec<BExpr>,
    pub order: Vec<SortKey>,
    pub ty: DataType,
}

#[derive(Clone, Debug)]
pub struct Field {
    pub table: Option<String>,
    pub name: String,
    pub ty: DataType,
}

pub type Schema = Vec<Field>;

#[derive(Clone, Debug)]
pub struct DataFile {
    pub file: FileId,
    pub path: String,
    pub size: u64,
    pub rows: Option<u64>,
    /// File-level statistics by table column, from the Delta log.
    pub stats: Vec<Stats>,
}

impl DataFile {
    /// The first date in the file, which is how people tell the files of a table apart.
    pub fn label(&self) -> String {
        self.stats
            .iter()
            .find_map(|s| match s.min {
                Some(Value::Date(d)) => Some(format_date(d)),
                Some(Value::Timestamp(t)) => Some(format_date(t.div_euclid(DAY_US))),
                _ => None,
            })
            .unwrap_or_default()
    }
}

#[derive(Clone, Debug)]
pub struct TableDef {
    pub name: String,
    pub version: Option<u64>,
    pub fields: Vec<(String, DataType)>,
    pub files: Vec<DataFile>,
}

#[derive(Clone, Debug)]
pub struct ScanNode {
    pub table: Arc<TableDef>,
    pub alias: String,
    /// Table columns to read.
    pub cols: Vec<usize>,
    /// Positions in `cols` to output. Columns used only by filters are not passed on.
    pub emit: Vec<usize>,
    /// Predicates over `cols`, applied while reading.
    pub filters: Vec<BExpr>,
    /// Indexes into `table.files` that survived pruning with the Delta log.
    pub files: Vec<usize>,
    /// Stop early once this many rows were produced.
    pub limit: Option<u64>,
    /// (position in `cols`, slot) pairs filled in by a hash join at run time.
    pub runtime: Vec<(usize, usize)>,
}

#[derive(Clone, Debug)]
pub enum Plan {
    Scan(ScanNode),
    /// Constant rows, for `SELECT 1` and answers taken from metadata.
    Values {
        schema: Schema,
        rows: Vec<Vec<Value>>,
        note: String,
    },
    Filter {
        input: Box<Plan>,
        pred: BExpr,
    },
    Project {
        input: Box<Plan>,
        exprs: Vec<BExpr>,
        schema: Schema,
    },
    Aggregate {
        input: Box<Plan>,
        groups: Vec<BExpr>,
        aggs: Vec<AggCall>,
        schema: Schema,
    },
    Join {
        left: Box<Plan>,
        right: Box<Plan>,
        kind: JoinKind,
        /// Equal pairs: left expression over the left input, right over the right input.
        on: Vec<(BExpr, BExpr)>,
        /// Slot to publish build-side keys to, and which key.
        runtime: Vec<(usize, usize)>,
    },
    Window {
        input: Box<Plan>,
        calls: Vec<WinCall>,
        schema: Schema,
    },
    Sort {
        input: Box<Plan>,
        keys: Vec<SortKey>,
        limit: Option<u64>,
    },
    Limit {
        input: Box<Plan>,
        limit: Option<u64>,
        offset: u64,
    },
    Union {
        inputs: Vec<Plan>,
    },
}

impl Plan {
    pub fn schema(&self) -> Schema {
        match self {
            Plan::Scan(s) => s
                .emit
                .iter()
                .map(|&i| {
                    let (name, ty) = &s.table.fields[s.cols[i]];
                    Field { table: Some(s.alias.clone()), name: name.clone(), ty: *ty }
                })
                .collect(),
            Plan::Values { schema, .. } | Plan::Project { schema, .. } => schema.clone(),
            Plan::Aggregate { schema, .. } | Plan::Window { schema, .. } => schema.clone(),
            Plan::Filter { input, .. } | Plan::Sort { input, .. } | Plan::Limit { input, .. } => input.schema(),
            Plan::Join { left, right, .. } => {
                let mut s = left.schema();
                s.extend(right.schema());
                s
            }
            Plan::Union { inputs } => inputs[0].schema(),
        }
    }
    pub fn types(&self) -> Vec<DataType> {
        self.schema().iter().map(|f| f.ty).collect()
    }
    pub fn inputs(&self) -> Vec<&Plan> {
        match self {
            Plan::Scan(_) | Plan::Values { .. } => vec![],
            Plan::Filter { input, .. } | Plan::Project { input, .. } | Plan::Aggregate { input, .. } => vec![input],
            Plan::Window { input, .. } | Plan::Sort { input, .. } | Plan::Limit { input, .. } => vec![input],
            Plan::Join { left, right, .. } => vec![left, right],
            Plan::Union { inputs } => inputs.iter().collect(),
        }
    }
    pub fn inputs_mut(&mut self) -> Vec<&mut Plan> {
        match self {
            Plan::Scan(_) | Plan::Values { .. } => vec![],
            Plan::Filter { input, .. } | Plan::Project { input, .. } | Plan::Aggregate { input, .. } => vec![input],
            Plan::Window { input, .. } | Plan::Sort { input, .. } | Plan::Limit { input, .. } => vec![input],
            Plan::Join { left, right, .. } => vec![left, right],
            Plan::Union { inputs } => inputs.iter_mut().collect(),
        }
    }

    /// Operator name and a one-line description, for EXPLAIN and the plan view.
    pub fn describe(&self) -> (&'static str, String) {
        let names = |s: Schema| move |i: usize| s.get(i).map_or("?".into(), |f| f.name.clone());
        let list = |v: Vec<String>| v.join(", ");
        let keys = |k: &[SortKey], n: &dyn Fn(usize) -> String| {
            list(k.iter().map(|k| k.expr.show(n) + if k.desc { " DESC" } else { "" }).collect())
        };
        match self {
            Plan::Scan(s) => {
                let n = |i: usize| s.table.fields[s.cols[i]].0.clone();
                let mut d = s.table.name.clone();
                if let Some(v) = s.table.version {
                    d += &format!(" v{v}");
                }
                d += &format!(
                    " · columns: {}",
                    if s.cols.is_empty() { "none".into() } else { list((0..s.cols.len()).map(n).collect()) }
                );
                if !s.filters.is_empty() {
                    d += &format!(
                        " · filter: {}",
                        s.filters.iter().map(|f| f.show(&n)).collect::<Vec<_>>().join(" AND ")
                    );
                }
                if !s.runtime.is_empty() {
                    d += &format!(" · join filter on {}", list(s.runtime.iter().map(|r| n(r.0)).collect()));
                }
                if let Some(l) = s.limit {
                    d += &format!(" · stop after {l} rows");
                }
                d += &format!(" · files: {} of {}", s.files.len(), s.table.files.len());
                ("Scan", d)
            }
            Plan::Values { note, .. } => ("Values", note.clone()),
            Plan::Filter { input, pred } => ("Filter", pred.show(&names(input.schema()))),
            Plan::Project { input, exprs, .. } => {
                let n = names(input.schema());
                ("Project", list(exprs.iter().map(|e| e.show(&n)).collect()))
            }
            Plan::Aggregate { input, groups, aggs, .. } => {
                let n = names(input.schema());
                let mut d = list(
                    aggs.iter()
                        .map(|a| {
                            let name = match a.f {
                                AggFn::Quantile(q) => format!("quantile[{q}]"),
                                f => format!("{f:?}").to_lowercase(),
                            };
                            let arg = a.arg.as_ref().map_or("*".into(), |e| e.show(&n));
                            let filter = a.filter.as_ref().map_or(String::new(), |e| format!(" where {}", e.show(&n)));
                            format!("{name}({}{arg}{filter})", if a.distinct { "distinct " } else { "" })
                        })
                        .collect(),
                );
                if !groups.is_empty() {
                    let by = list(groups.iter().map(|g| g.show(&n)).collect());
                    d = if d.is_empty() { format!("distinct {by}") } else { format!("{d} · by {by}") };
                }
                ("Aggregate", d)
            }
            Plan::Join { left, right, kind, on, .. } => {
                let (l, r) = (names(left.schema()), names(right.schema()));
                let cond = on.iter().map(|(a, b)| format!("{} = {}", a.show(&l), b.show(&r))).collect::<Vec<_>>();
                let name = match kind {
                    JoinKind::Left => "Left join",
                    JoinKind::Inner if on.is_empty() => "Cross join",
                    JoinKind::Inner => "Hash join",
                };
                (name, cond.join(" AND "))
            }
            Plan::Window { input, calls, .. } => {
                let n = names(input.schema());
                (
                    "Window",
                    list(
                        calls
                            .iter()
                            .map(|c| {
                                let f = match c.f {
                                    WinFn::Agg(a) => format!("{a:?}").to_lowercase(),
                                    WinFn::Lag(o) if o < 0 => "lead".into(),
                                    WinFn::Lag(_) => "lag".into(),
                                    f => format!("{f:?}").to_lowercase(),
                                };
                                let by = list(c.partition.iter().map(|e| e.show(&n)).collect());
                                let arg = c.arg.as_ref().map_or(String::new(), |e| e.show(&n));
                                format!("{f}({arg}) over (partition by {by} order by {})", keys(&c.order, &n))
                            })
                            .collect(),
                    ),
                )
            }
            Plan::Sort { input, keys: k, limit } => {
                let d = keys(k, &names(input.schema()));
                match limit {
                    Some(l) => ("Top N", format!("{d} · keep {l}")),
                    None => ("Sort", d),
                }
            }
            Plan::Limit { limit, offset, .. } => {
                let mut d = limit.map_or("all".into(), |l| l.to_string());
                if *offset > 0 {
                    d += &format!(" offset {offset}");
                }
                ("Limit", d)
            }
            Plan::Union { inputs } => ("Union all", format!("{} inputs", inputs.len())),
        }
    }

    pub fn explain(&self) -> String {
        fn go(p: &Plan, depth: usize, out: &mut String) {
            let (name, detail) = p.describe();
            *out += &format!("{}{name}  {detail}\n", "  ".repeat(depth));
            p.inputs().into_iter().for_each(|i| go(i, depth + 1, out));
        }
        let mut s = String::new();
        go(self, 0, &mut s);
        s
    }
}
