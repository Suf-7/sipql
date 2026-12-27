use crate::types::{DataType, Value};
use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Concat,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    And,
    Or,
}

impl BinOp {
    pub fn symbol(self) -> &'static str {
        use BinOp::*;
        match self {
            Add => "+",
            Sub => "-",
            Mul => "*",
            Div => "/",
            Mod => "%",
            Concat => "||",
            Eq => "=",
            Ne => "<>",
            Lt => "<",
            Le => "<=",
            Gt => ">",
            Ge => ">=",
            And => "AND",
            Or => "OR",
        }
    }
    pub fn is_comparison(self) -> bool {
        use BinOp::*;
        matches!(self, Eq | Ne | Lt | Le | Gt | Ge)
    }
    /// The operator that means the same with its operands swapped.
    pub fn flip(self) -> BinOp {
        use BinOp::*;
        match self {
            Lt => Gt,
            Le => Ge,
            Gt => Lt,
            Ge => Le,
            o => o,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Expr {
    Col(Option<String>, String),
    Lit(Value),
    /// `INTERVAL n unit`, only valid next to + or -.
    Interval(Box<Expr>, String),
    Not(Box<Expr>),
    Neg(Box<Expr>),
    Binary(BinOp, Box<Expr>, Box<Expr>),
    IsNull(Box<Expr>, bool),
    InList(Box<Expr>, Vec<Expr>, bool),
    Like(Box<Expr>, Box<Expr>, bool),
    Case(Vec<(Expr, Expr)>, Option<Box<Expr>>),
    Cast(Box<Expr>, DataType),
    Func(Func),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Func {
    pub name: String,
    pub args: Vec<Expr>,
    /// `count(*)`
    pub star: bool,
    pub distinct: bool,
    pub filter: Option<Box<Expr>>,
    pub over: Option<Over>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Over {
    pub partition: Vec<Expr>,
    pub order: Vec<OrderKey>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct OrderKey {
    pub expr: Expr,
    pub desc: bool,
    pub nulls_first: bool,
}

#[derive(Clone, Debug)]
pub enum Item {
    Star(Option<String>),
    Expr(Expr, Option<String>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JoinKind {
    Inner,
    Left,
}

#[derive(Clone, Debug)]
pub enum From {
    Table { name: String, version: Option<u64>, alias: Option<String> },
    Subquery { query: Box<Query>, alias: Option<String> },
    Join { kind: JoinKind, left: Box<From>, right: Box<From>, on: Option<Expr>, using: Vec<String> },
}

#[derive(Clone, Debug)]
pub struct Select {
    pub distinct: bool,
    pub items: Vec<Item>,
    pub from: Option<From>,
    pub filter: Option<Expr>,
    pub group: Vec<Expr>,
    pub group_all: bool,
    pub having: Option<Expr>,
}

#[derive(Clone, Debug)]
pub struct Query {
    pub ctes: Vec<(String, Query)>,
    /// More than one means UNION ALL.
    pub selects: Vec<Select>,
    pub order: Vec<OrderKey>,
    pub limit: Option<u64>,
    pub offset: u64,
}

fn list<T: fmt::Display>(v: &[T]) -> String {
    v.iter().map(|x| x.to_string()).collect::<Vec<_>>().join(", ")
}

/// Printed form, used to name columns that have no alias.
impl fmt::Display for Expr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let not = |n: &bool| if *n { "NOT " } else { "" };
        match self {
            Expr::Col(_, c) => write!(f, "{c}"),
            Expr::Lit(v) => write!(f, "{v}"),
            Expr::Interval(e, u) => write!(f, "INTERVAL {e} {u}"),
            Expr::Not(e) => write!(f, "NOT {e}"),
            Expr::Neg(e) => write!(f, "-{e}"),
            Expr::Binary(o, a, b) => {
                let wrap = |e: &Expr| if matches!(e, Expr::Binary(..)) { format!("({e})") } else { e.to_string() };
                write!(f, "{} {} {}", wrap(a), o.symbol(), wrap(b))
            }
            Expr::IsNull(e, n) => write!(f, "{e} IS {}NULL", not(n)),
            Expr::InList(e, l, n) => write!(f, "{e} {}IN ({})", not(n), list(l)),
            Expr::Like(e, p, n) => write!(f, "{e} {}LIKE {p}", not(n)),
            Expr::Case(w, e) => {
                write!(f, "CASE")?;
                for (c, v) in w {
                    write!(f, " WHEN {c} THEN {v}")?;
                }
                if let Some(e) = e {
                    write!(f, " ELSE {e}")?;
                }
                write!(f, " END")
            }
            Expr::Cast(e, t) => write!(f, "CAST({e} AS {})", t.name()),
            Expr::Func(c) => {
                let args = if c.star { "*".into() } else { list(&c.args) };
                write!(f, "{}({}{args})", c.name, if c.distinct { "DISTINCT " } else { "" })?;
                if c.over.is_some() {
                    write!(f, " OVER (...)")?;
                }
                Ok(())
            }
        }
    }
}
