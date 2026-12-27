//! Recursive descent for statements, precedence climbing for expressions.

use super::ast::*;
use super::lexer::{lex, Tok, Token};
use crate::types::{parse_date, parse_timestamp, DataType, Result, Value};

pub struct Statement {
    pub explain: bool,
    pub query: Query,
}

struct Parser {
    toks: Vec<Token>,
    pos: usize,
    depth: usize,
}

const RESERVED: [&str; 33] = [
    "select", "from", "where", "group", "having", "order", "limit", "offset", "union", "join", "inner", "left",
    "right", "full", "cross", "on", "using", "and", "or", "not", "as", "case", "when", "then", "else", "end", "is",
    "in", "like", "between", "with", "distinct", "version",
];

pub fn parse(sql: &str) -> Result<Statement> {
    let mut p = Parser { toks: lex(sql)?, pos: 0, depth: 0 };
    let explain = p.word("explain");
    let query = p.query()?;
    p.sym(";");
    if *p.peek() != Tok::End {
        return Err(p.unexpected("the end of the query"));
    }
    Ok(Statement { explain, query })
}

impl Parser {
    fn peek(&self) -> &Tok {
        &self.toks[self.pos].tok
    }
    fn next(&mut self) -> Tok {
        let t = self.toks[self.pos].tok.clone();
        if self.pos + 1 < self.toks.len() {
            self.pos += 1;
        }
        t
    }
    fn is_word(&self, w: &str) -> bool {
        matches!(self.peek(), Tok::Word(x) if x.eq_ignore_ascii_case(w))
    }
    fn word(&mut self, w: &str) -> bool {
        let hit = self.is_word(w);
        if hit {
            self.next();
        }
        hit
    }
    fn words(&mut self, a: &str, b: &str) -> bool {
        let second =
            matches!(self.toks.get(self.pos + 1).map(|t| &t.tok), Some(Tok::Word(x)) if x.eq_ignore_ascii_case(b));
        if self.is_word(a) && second {
            self.pos += 2;
            return true;
        }
        false
    }
    fn need_word(&mut self, w: &str) -> Result<()> {
        if self.word(w) {
            Ok(())
        } else {
            Err(self.unexpected(&w.to_uppercase()))
        }
    }
    fn sym(&mut self, s: &str) -> bool {
        let hit = matches!(self.peek(), Tok::Sym(x) if *x == s);
        if hit {
            self.next();
        }
        hit
    }
    fn need(&mut self, s: &str) -> Result<()> {
        if self.sym(s) {
            Ok(())
        } else {
            Err(self.unexpected(&format!("'{s}'")))
        }
    }
    fn unexpected(&self, wanted: &str) -> String {
        let t = &self.toks[self.pos];
        let got = match &t.tok {
            Tok::Word(w) => format!("'{w}'"),
            Tok::Quoted(w) => format!("\"{w}\""),
            Tok::Str(s) => format!("the string '{s}'"),
            Tok::Num(n) => n.clone(),
            Tok::Sym(s) => format!("'{s}'"),
            Tok::End => "the end of the query".into(),
        };
        format!("Expected {wanted} but found {got} at position {}", t.at + 1)
    }
    fn ident(&mut self, what: &str) -> Result<String> {
        match self.peek().clone() {
            Tok::Quoted(s) => {
                self.next();
                Ok(s)
            }
            Tok::Word(w) if !RESERVED.contains(&w.to_lowercase().as_str()) => {
                self.next();
                Ok(w)
            }
            _ => Err(self.unexpected(what)),
        }
    }
    fn alias(&mut self) -> Result<Option<String>> {
        if self.word("as") {
            return self.ident("an alias").map(Some);
        }
        Ok(self.ident("").ok())
    }
    fn number(&mut self) -> Result<u64> {
        match self.next() {
            Tok::Num(n) => n.parse().map_err(|_| format!("{n} is not a whole number")),
            _ => {
                self.pos = self.pos.saturating_sub(1);
                Err(self.unexpected("a whole number"))
            }
        }
    }

    fn query(&mut self) -> Result<Query> {
        self.depth += 1;
        if self.depth > 40 {
            return Err("The query is nested too deeply".into());
        }
        let mut ctes = vec![];
        if self.word("with") {
            loop {
                let name = self.ident("a name")?;
                self.need_word("as")?;
                self.need("(")?;
                ctes.push((name, self.query()?));
                self.need(")")?;
                if !self.sym(",") {
                    break;
                }
            }
        }
        let mut selects = vec![self.select()?];
        while self.word("union") {
            if !self.word("all") {
                return Err("Only UNION ALL is supported. Wrap it in SELECT DISTINCT to remove duplicates".into());
            }
            selects.push(self.select()?);
        }
        let order = if self.words("order", "by") { self.order_keys()? } else { vec![] };
        let (mut limit, mut offset) = (None, 0);
        loop {
            if self.word("limit") {
                limit = Some(self.number()?);
            } else if self.word("offset") {
                offset = self.number()?;
            } else {
                break;
            }
        }
        self.depth -= 1;
        Ok(Query { ctes, selects, order, limit, offset })
    }

    fn order_keys(&mut self) -> Result<Vec<OrderKey>> {
        let mut out = vec![];
        loop {
            let expr = self.expr()?;
            let desc = self.word("desc") || (self.word("asc") && false);
            let mut nulls_first = false;
            if self.word("nulls") {
                nulls_first = self.word("first");
                if !nulls_first {
                    self.need_word("last")?;
                }
            }
            out.push(OrderKey { expr, desc, nulls_first });
            if !self.sym(",") {
                return Ok(out);
            }
        }
    }

    fn select(&mut self) -> Result<Select> {
        self.need_word("select")?;
        let distinct = self.word("distinct");
        let mut items = vec![];
        loop {
            // Allow a trailing comma before FROM.
            if !items.is_empty() && self.is_word("from") {
                break;
            }
            items.push(self.item()?);
            if !self.sym(",") {
                break;
            }
        }
        let from = if self.word("from") { Some(self.from()?) } else { None };
        let filter = if self.word("where") { Some(self.expr()?) } else { None };
        let (mut group, mut group_all) = (vec![], false);
        if self.words("group", "by") {
            if self.word("all") {
                group_all = true;
            } else {
                group = self.expr_list()?;
            }
        }
        let having = if self.word("having") { Some(self.expr()?) } else { None };
        Ok(Select { distinct, items, from, filter, group, group_all, having })
    }

    fn item(&mut self) -> Result<Item> {
        if self.sym("*") {
            return Ok(Item::Star(None));
        }
        let start = self.pos;
        if let Ok(t) = self.ident("") {
            if self.sym(".") && self.sym("*") {
                return Ok(Item::Star(Some(t)));
            }
        }
        self.pos = start;
        let e = self.expr()?;
        Ok(Item::Expr(e, self.alias()?))
    }

    fn from(&mut self) -> Result<From> {
        let mut left = self.table()?;
        loop {
            let (kind, needs_on) = if self.sym(",") || self.words("cross", "join") {
                (JoinKind::Inner, false)
            } else if self.word("join") || self.words("inner", "join") {
                (JoinKind::Inner, true)
            } else if self.is_word("left") {
                self.next();
                self.word("outer");
                self.need_word("join")?;
                (JoinKind::Left, true)
            } else if self.is_word("right") || self.is_word("full") {
                return Err(
                    "Only INNER, LEFT and CROSS joins are supported. A RIGHT join can be written as a LEFT join".into(),
                );
            } else {
                return Ok(left);
            };
            let right = self.table()?;
            let (mut on, mut using) = (None, vec![]);
            if needs_on {
                if self.word("using") {
                    self.need("(")?;
                    loop {
                        using.push(self.ident("a column")?);
                        if !self.sym(",") {
                            break;
                        }
                    }
                    self.need(")")?;
                } else {
                    self.need_word("on")?;
                    on = Some(self.expr()?);
                }
            }
            left = From::Join { kind, left: Box::new(left), right: Box::new(right), on, using };
        }
    }

    fn table(&mut self) -> Result<From> {
        if self.sym("(") {
            let query = Box::new(self.query()?);
            self.need(")")?;
            return Ok(From::Subquery { query, alias: self.alias()? });
        }
        let name = self.ident("a table name")?;
        let mut version = None;
        if self.word("version") {
            self.need_word("as")?;
            self.need_word("of")?;
            version = Some(self.number()?);
        }
        Ok(From::Table { name, version, alias: self.alias()? })
    }

    fn expr_list(&mut self) -> Result<Vec<Expr>> {
        let mut out = vec![self.expr()?];
        while self.sym(",") {
            out.push(self.expr()?);
        }
        Ok(out)
    }

    pub fn expr(&mut self) -> Result<Expr> {
        self.binary(0)
    }

    fn operator(&self) -> Option<(BinOp, u8)> {
        use BinOp::*;
        Some(match self.peek() {
            Tok::Word(w) if w.eq_ignore_ascii_case("or") => (Or, 1),
            Tok::Word(w) if w.eq_ignore_ascii_case("and") => (And, 2),
            Tok::Sym(s) => match *s {
                "=" => (Eq, 4),
                "<>" | "!=" => (Ne, 4),
                "<" => (Lt, 4),
                "<=" => (Le, 4),
                ">" => (Gt, 4),
                ">=" => (Ge, 4),
                "||" => (Concat, 6),
                "+" => (Add, 7),
                "-" => (Sub, 7),
                "*" => (Mul, 8),
                "/" => (Div, 8),
                "%" => (Mod, 8),
                _ => return None,
            },
            _ => return None,
        })
    }

    fn binary(&mut self, min: u8) -> Result<Expr> {
        self.depth += 1;
        if self.depth > 200 {
            return Err("The expression is nested too deeply".into());
        }
        let mut left = if min <= 3 && self.word("not") { Expr::Not(Box::new(self.binary(3)?)) } else { self.unary()? };
        loop {
            if let Some((op, power)) = self.operator() {
                if power < min {
                    break;
                }
                self.next();
                let right = self.binary(power + 1)?;
                left = Expr::Binary(op, Box::new(left), Box::new(right));
                continue;
            }
            if min > 5 {
                break;
            }
            let start = self.pos;
            if min <= 4 && self.word("is") {
                let not = self.word("not");
                if self.word("distinct") {
                    return Err("IS DISTINCT FROM is not supported".into());
                }
                left = if self.word("null") {
                    Expr::IsNull(Box::new(left), not)
                } else {
                    // `x IS TRUE` is never NULL, unlike `x = TRUE`.
                    let want = if self.word("true") {
                        true
                    } else {
                        self.need_word("false")?;
                        false
                    };
                    let e = Expr::Binary(BinOp::Eq, Box::new(left), Box::new(Expr::Lit(Value::Bool(want))));
                    let e = func("coalesce", vec![e, Expr::Lit(Value::Bool(false))]);
                    if not {
                        Expr::Not(Box::new(e))
                    } else {
                        e
                    }
                };
                continue;
            }
            let not = self.word("not");
            if self.word("in") {
                self.need("(")?;
                if self.is_word("select") || self.is_word("with") {
                    return Err("IN with a subquery is not supported. Use a join instead".into());
                }
                let list = self.expr_list()?;
                self.need(")")?;
                left = Expr::InList(Box::new(left), list, not);
            } else if self.word("like") {
                left = Expr::Like(Box::new(left), Box::new(self.binary(6)?), not);
            } else if self.word("between") {
                let low = self.binary(6)?;
                self.need_word("and")?;
                let high = self.binary(6)?;
                let x = Box::new(left);
                let e = Expr::Binary(
                    BinOp::And,
                    Box::new(Expr::Binary(BinOp::Ge, x.clone(), Box::new(low))),
                    Box::new(Expr::Binary(BinOp::Le, x, Box::new(high))),
                );
                left = if not { Expr::Not(Box::new(e)) } else { e };
            } else {
                self.pos = start;
                break;
            }
        }
        self.depth -= 1;
        Ok(left)
    }

    fn unary(&mut self) -> Result<Expr> {
        let mut e = if self.sym("-") {
            match self.binary(9)? {
                Expr::Lit(Value::Int(v)) => Expr::Lit(Value::Int(-v)),
                Expr::Lit(Value::Float(v)) => Expr::Lit(Value::Float(-v)),
                e => Expr::Neg(Box::new(e)),
            }
        } else if self.sym("+") {
            self.binary(9)?
        } else {
            self.primary()?
        };
        while self.sym("::") {
            e = Expr::Cast(Box::new(e), self.data_type()?);
        }
        Ok(e)
    }

    fn data_type(&mut self) -> Result<DataType> {
        let name = self.ident("a type")?.to_lowercase();
        let ty = match name.as_str() {
            "int" | "integer" | "bigint" | "smallint" | "tinyint" | "int4" | "int8" | "long" => DataType::Int,
            "double" | "float" | "real" | "float8" | "float4" | "decimal" | "numeric" => {
                self.word("precision");
                DataType::Float
            }
            "varchar" | "text" | "string" | "char" => DataType::Str,
            "bool" | "boolean" => DataType::Bool,
            "date" => DataType::Date,
            "timestamp" | "datetime" => DataType::Timestamp,
            t => return Err(format!("Unknown type {t}")),
        };
        if self.sym("(") {
            self.number()?;
            if self.sym(",") {
                self.number()?;
            }
            self.need(")")?;
        }
        Ok(ty)
    }

    fn primary(&mut self) -> Result<Expr> {
        if self.sym("(") {
            if self.is_word("select") {
                return Err("Subqueries are only supported in FROM and WITH".into());
            }
            let e = self.expr()?;
            self.need(")")?;
            return Ok(e);
        }
        match self.peek().clone() {
            Tok::Num(n) => {
                self.next();
                if let Ok(v) = n.parse::<i64>() {
                    return Ok(Expr::Lit(Value::Int(v)));
                }
                n.parse().map(|v| Expr::Lit(Value::Float(v))).map_err(|_| format!("{n} is not a number"))
            }
            Tok::Str(s) => {
                self.next();
                Ok(Expr::Lit(Value::Str(s.into())))
            }
            Tok::Word(w) => {
                let followed_by = |p: &Parser, f: fn(&Tok) -> bool| p.toks.get(p.pos + 1).is_some_and(|t| f(&t.tok));
                match w.to_lowercase().as_str() {
                    "null" => return self.literal(Value::Null),
                    "true" => return self.literal(Value::Bool(true)),
                    "false" => return self.literal(Value::Bool(false)),
                    "case" => return self.case(),
                    "cast" => {
                        self.next();
                        self.need("(")?;
                        let e = self.expr()?;
                        self.need_word("as")?;
                        let ty = self.data_type()?;
                        self.need(")")?;
                        return Ok(Expr::Cast(Box::new(e), ty));
                    }
                    "extract" => {
                        self.next();
                        self.need("(")?;
                        let part = self.ident("a date part")?.to_lowercase();
                        self.need_word("from")?;
                        let e = self.expr()?;
                        self.need(")")?;
                        return Ok(func(&part, vec![e]));
                    }
                    k @ ("date" | "timestamp") if followed_by(self, |t| matches!(t, Tok::Str(_))) => {
                        let k = k.to_string();
                        self.next();
                        let Tok::Str(s) = self.next() else { unreachable!() };
                        let v = if k == "date" {
                            parse_date(&s).map(Value::Date)
                        } else {
                            parse_timestamp(&s).map(Value::Timestamp)
                        };
                        return v.map(Expr::Lit).ok_or(format!("'{s}' is not a valid {k}"));
                    }
                    "interval" if followed_by(self, |t| matches!(t, Tok::Str(_) | Tok::Num(_))) => {
                        self.next();
                        let (n, unit) = match self.next() {
                            Tok::Num(n) => (n, None),
                            Tok::Str(s) => match s.trim().split_once(' ') {
                                Some((n, u)) => (n.to_string(), Some(u.trim().to_string())),
                                None => (s, None),
                            },
                            _ => unreachable!(),
                        };
                        let unit = match unit {
                            Some(u) => u,
                            None => self.ident("a unit such as DAY")?,
                        };
                        let n: i64 = n.trim().parse().map_err(|_| format!("'{n}' is not a whole number of units"))?;
                        let unit = unit.to_lowercase().trim_end_matches('s').to_string();
                        return Ok(Expr::Interval(Box::new(Expr::Lit(Value::Int(n))), unit));
                    }
                    _ => {}
                }
                // LEFT is a keyword and also a function.
                if followed_by(self, |t| *t == Tok::Sym("("))
                    && (w.eq_ignore_ascii_case("left") || !RESERVED.contains(&w.to_lowercase().as_str()))
                {
                    self.next();
                    return self.call(w.to_lowercase());
                }
                self.column()
            }
            Tok::Quoted(_) => self.column(),
            _ => Err(self.unexpected("an expression")),
        }
    }

    fn literal(&mut self, v: Value) -> Result<Expr> {
        self.next();
        Ok(Expr::Lit(v))
    }

    fn column(&mut self) -> Result<Expr> {
        let first = self.ident("an expression")?;
        if self.sym(".") {
            return Ok(Expr::Col(Some(first), self.ident("a column name")?));
        }
        Ok(Expr::Col(None, first))
    }

    fn case(&mut self) -> Result<Expr> {
        self.next();
        let subject = if self.is_word("when") { None } else { Some(self.expr()?) };
        let mut whens = vec![];
        while self.word("when") {
            let mut c = self.expr()?;
            if let Some(s) = &subject {
                c = Expr::Binary(BinOp::Eq, Box::new(s.clone()), Box::new(c));
            }
            self.need_word("then")?;
            whens.push((c, self.expr()?));
        }
        if whens.is_empty() {
            return Err(self.unexpected("WHEN"));
        }
        let other = if self.word("else") { Some(Box::new(self.expr()?)) } else { None };
        self.need_word("end")?;
        Ok(Expr::Case(whens, other))
    }

    fn call(&mut self, name: String) -> Result<Expr> {
        self.need("(")?;
        let mut f = Func { name, args: vec![], star: false, distinct: false, filter: None, over: None };
        if self.sym("*") {
            f.star = true;
        } else if !matches!(self.peek(), Tok::Sym(")")) {
            f.distinct = self.word("distinct");
            f.args = self.expr_list()?;
        }
        self.need(")")?;
        if self.is_word("filter") && matches!(self.toks[self.pos + 1].tok, Tok::Sym("(")) {
            self.next();
            self.need("(")?;
            self.need_word("where")?;
            f.filter = Some(Box::new(self.expr()?));
            self.need(")")?;
        }
        if self.word("over") {
            self.need("(")?;
            let mut over = Over { partition: vec![], order: vec![] };
            if self.words("partition", "by") {
                over.partition = self.expr_list()?;
            }
            if self.words("order", "by") {
                over.order = self.order_keys()?;
            }
            if self.is_word("rows") || self.is_word("range") {
                return Err("Custom window frames are not supported. The default frame is used".into());
            }
            self.need(")")?;
            f.over = Some(over);
        }
        Ok(Expr::Func(f))
    }
}

pub fn func(name: &str, args: Vec<Expr>) -> Expr {
    Expr::Func(Func { name: name.into(), args, star: false, distinct: false, filter: None, over: None })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn show(e: &str) -> String {
        match parse(&format!("select {e}")).unwrap().query.selects.remove(0).items.remove(0) {
            Item::Expr(e, _) => e.to_string(),
            _ => panic!(),
        }
    }

    #[test]
    fn precedence() {
        assert_eq!(show("1 + 2 * 3"), "1 + (2 * 3)");
        assert_eq!(show("1 - 2 - 3"), "(1 - 2) - 3");
        assert_eq!(show("a or b and not c = d"), "a OR (b AND NOT c = d)");
        assert_eq!(show("a between 1 and 2 and b"), "((a >= 1) AND (a <= 2)) AND b");
        assert_eq!(show("not a is null"), "NOT a IS NULL");
        assert_eq!(show("-a * 2"), "-a * 2");
    }

    #[test]
    fn errors_say_where() {
        let e = |s| parse(s).err().unwrap();
        assert_eq!(e("select a from"), "Expected a table name but found the end of the query at position 14");
        assert_eq!(e("select a frm t where"), "Expected the end of the query but found 't' at position 14");
        assert!(e("select 'abc").contains("Unclosed string"));
        assert!(e("select $").contains("Unexpected character '$'"));
    }
}
