//! Values, columns and batches. Everything the engine touches is one of these.

use std::cmp::Ordering;
use std::sync::Arc;

pub type Result<T> = std::result::Result<T, String>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DataType {
    Null,
    Bool,
    Int,
    Float,
    Str,
    /// Days since 1970-01-01.
    Date,
    /// Microseconds since 1970-01-01, without a time zone.
    Timestamp,
}

impl DataType {
    pub fn name(self) -> &'static str {
        match self {
            DataType::Null => "NULL",
            DataType::Bool => "BOOLEAN",
            DataType::Int => "BIGINT",
            DataType::Float => "DOUBLE",
            DataType::Str => "VARCHAR",
            DataType::Date => "DATE",
            DataType::Timestamp => "TIMESTAMP",
        }
    }
    pub fn is_numeric(self) -> bool {
        matches!(self, DataType::Int | DataType::Float | DataType::Null)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(Arc<str>),
    Date(i64),
    Timestamp(i64),
}

impl Value {
    pub fn ty(&self) -> DataType {
        match self {
            Value::Null => DataType::Null,
            Value::Bool(_) => DataType::Bool,
            Value::Int(_) => DataType::Int,
            Value::Float(_) => DataType::Float,
            Value::Str(_) => DataType::Str,
            Value::Date(_) => DataType::Date,
            Value::Timestamp(_) => DataType::Timestamp,
        }
    }
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Value::Int(v) | Value::Date(v) | Value::Timestamp(v) => Some(*v),
            Value::Bool(b) => Some(*b as i64),
            _ => None,
        }
    }
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Value::Float(v) => Some(*v),
            Value::Int(v) => Some(*v as f64),
            _ => None,
        }
    }
    /// Order two values of compatible types. `None` for NULL, NaN or a type mismatch.
    pub fn compare(&self, other: &Value) -> Option<Ordering> {
        match (self, other) {
            (Value::Str(a), Value::Str(b)) => Some(a.cmp(b)),
            (Value::Float(_), _) | (_, Value::Float(_)) => {
                self.as_f64()?.partial_cmp(&other.as_f64()?)
            }
            _ if self.ty() == other.ty() => Some(self.as_i64()?.cmp(&other.as_i64()?)),
            _ => None,
        }
    }
    pub fn from_i64(v: i64, ty: DataType) -> Value {
        match ty {
            DataType::Date => Value::Date(v),
            DataType::Timestamp => Value::Timestamp(v),
            DataType::Bool => Value::Bool(v != 0),
            _ => Value::Int(v),
        }
    }
}

impl std::fmt::Display for Value {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Value::Null => write!(f, "NULL"),
            Value::Bool(b) => write!(f, "{b}"),
            Value::Int(v) => write!(f, "{v}"),
            Value::Float(v) => write!(f, "{v}"),
            Value::Str(s) => write!(f, "'{s}'"),
            Value::Date(d) => write!(f, "{}", format_date(*d)),
            Value::Timestamp(t) => write!(f, "{}", format_timestamp(*t)),
        }
    }
}

pub type Dict = Arc<Vec<Arc<str>>>;

#[derive(Clone, Debug)]
pub enum Data {
    /// Int, Date and Timestamp share one physical layout.
    I64(Vec<i64>),
    F64(Vec<f64>),
    Bool(Vec<bool>),
    /// Strings always stay dictionary encoded, so filters and group-bys work on codes.
    Str { codes: Vec<u32>, dict: Dict },
}

#[derive(Clone, Debug)]
pub struct Column {
    pub ty: DataType,
    pub data: Data,
    /// `None` means no row is NULL.
    pub valid: Option<Vec<bool>>,
}

pub type ColRef = Arc<Column>;

impl Column {
    pub fn new(ty: DataType, data: Data, valid: Option<Vec<bool>>) -> Column {
        let valid = valid.filter(|v| v.iter().any(|b| !b));
        Column { ty, data, valid }
    }
    pub fn len(&self) -> usize {
        match &self.data {
            Data::I64(v) => v.len(),
            Data::F64(v) => v.len(),
            Data::Bool(v) => v.len(),
            Data::Str { codes, .. } => codes.len(),
        }
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    #[inline]
    pub fn is_valid(&self, i: usize) -> bool {
        self.valid.as_ref().map_or(true, |v| v[i])
    }
    pub fn get(&self, i: usize) -> Value {
        if !self.is_valid(i) {
            return Value::Null;
        }
        match &self.data {
            Data::I64(v) => Value::from_i64(v[i], self.ty),
            Data::F64(v) => Value::Float(v[i]),
            Data::Bool(v) => Value::Bool(v[i]),
            Data::Str { codes, dict } => Value::Str(dict[codes[i] as usize].clone()),
        }
    }
    pub fn empty(ty: DataType) -> Column {
        Column::repeat(&Value::Null, ty, 0)
    }
    /// A column holding `v` in every row.
    pub fn repeat(v: &Value, ty: DataType, n: usize) -> Column {
        let null = v.is_null();
        let data = match ty {
            DataType::Float => Data::F64(vec![v.as_f64().unwrap_or(0.0); n]),
            DataType::Bool => Data::Bool(vec![matches!(v, Value::Bool(true)); n]),
            DataType::Str => {
                let s: Arc<str> = match v {
                    Value::Str(s) => s.clone(),
                    _ => "".into(),
                };
                Data::Str { codes: vec![0; n], dict: Arc::new(vec![s]) }
            }
            _ => Data::I64(vec![v.as_i64().unwrap_or(0); n]),
        };
        Column { ty, data, valid: if null && n > 0 { Some(vec![false; n]) } else { None } }
    }
    pub fn from_values(vals: &[Value], ty: DataType) -> Column {
        let valid = vals.iter().map(|v| !v.is_null()).collect();
        let data = match ty {
            DataType::Float => Data::F64(vals.iter().map(|v| v.as_f64().unwrap_or(0.0)).collect()),
            DataType::Bool => Data::Bool(vals.iter().map(|v| matches!(v, Value::Bool(true))).collect()),
            DataType::Str => {
                let dict: Vec<Arc<str>> = vals
                    .iter()
                    .map(|v| if let Value::Str(s) = v { s.clone() } else { "".into() })
                    .collect();
                Data::Str { codes: (0..vals.len() as u32).collect(), dict: Arc::new(dict) }
            }
            _ => Data::I64(vals.iter().map(|v| v.as_i64().unwrap_or(0)).collect()),
        };
        Column::new(ty, data, Some(valid))
    }
    pub fn take(&self, idx: &[u32]) -> Column {
        fn pick<T: Copy>(v: &[T], idx: &[u32]) -> Vec<T> {
            idx.iter().map(|&i| v[i as usize]).collect()
        }
        let data = match &self.data {
            Data::I64(v) => Data::I64(pick(v, idx)),
            Data::F64(v) => Data::F64(pick(v, idx)),
            Data::Bool(v) => Data::Bool(pick(v, idx)),
            Data::Str { codes, dict } => Data::Str { codes: pick(codes, idx), dict: dict.clone() },
        };
        Column::new(self.ty, data, self.valid.as_ref().map(|v| pick(v, idx)))
    }
    /// Like `take`, but `u32::MAX` produces NULL. Used for unmatched LEFT JOIN rows.
    pub fn take_or_null(&self, idx: &[u32]) -> Column {
        if self.is_empty() {
            return Column::repeat(&Value::Null, self.ty, idx.len());
        }
        let safe: Vec<u32> = idx.iter().map(|&i| if i == u32::MAX { 0 } else { i }).collect();
        let mut c = self.take(&safe);
        let valid = idx.iter().map(|&i| i != u32::MAX && self.is_valid(i as usize)).collect();
        c.valid = Some(valid);
        Column::new(c.ty, c.data, c.valid)
    }
    pub fn slice(&self, from: usize, to: usize) -> Column {
        let data = match &self.data {
            Data::I64(v) => Data::I64(v[from..to].to_vec()),
            Data::F64(v) => Data::F64(v[from..to].to_vec()),
            Data::Bool(v) => Data::Bool(v[from..to].to_vec()),
            Data::Str { codes, dict } => {
                Data::Str { codes: codes[from..to].to_vec(), dict: dict.clone() }
            }
        };
        Column::new(self.ty, data, self.valid.as_ref().map(|v| v[from..to].to_vec()))
    }
    pub fn concat(ty: DataType, cols: &[&Column]) -> Column {
        let n: usize = cols.iter().map(|c| c.len()).sum();
        let valid = cols.iter().any(|c| c.valid.is_some()).then(|| {
            let mut out = Vec::with_capacity(n);
            for c in cols {
                match &c.valid {
                    Some(v) => out.extend_from_slice(v),
                    None => out.resize(out.len() + c.len(), true),
                }
            }
            out
        });
        let data = match ty {
            DataType::Float => {
                let mut out = Vec::with_capacity(n);
                for c in cols {
                    if let Data::F64(v) = &c.data { out.extend_from_slice(v) }
                }
                Data::F64(out)
            }
            DataType::Bool => {
                let mut out = Vec::with_capacity(n);
                for c in cols {
                    if let Data::Bool(v) = &c.data { out.extend_from_slice(v) }
                }
                Data::Bool(out)
            }
            DataType::Str => {
                let mut out = Vec::with_capacity(n);
                let mut merged: Vec<Arc<str>> = vec![];
                let mut shared: Option<Dict> = None;
                let mut last: Option<(Dict, u32)> = None;
                let same = cols.windows(2).all(|w| match (&w[0].data, &w[1].data) {
                    (Data::Str { dict: a, .. }, Data::Str { dict: b, .. }) => Arc::ptr_eq(a, b),
                    _ => false,
                });
                for c in cols {
                    if let Data::Str { codes, dict } = &c.data {
                        if same {
                            shared = Some(dict.clone());
                            out.extend_from_slice(codes);
                            continue;
                        }
                        let base = match &last {
                            Some((d, base)) if Arc::ptr_eq(d, dict) => *base,
                            _ => {
                                let base = merged.len() as u32;
                                merged.extend(dict.iter().cloned());
                                last = Some((dict.clone(), base));
                                base
                            }
                        };
                        out.extend(codes.iter().map(|c| c + base));
                    }
                }
                Data::Str { codes: out, dict: shared.unwrap_or_else(|| Arc::new(merged)) }
            }
            _ => {
                let mut out = Vec::with_capacity(n);
                for c in cols {
                    if let Data::I64(v) = &c.data { out.extend_from_slice(v) }
                }
                Data::I64(out)
            }
        };
        Column::new(ty, data, valid)
    }
    /// Compare two rows for sorting. NaN sorts above every number. NULLs are the caller's job.
    pub fn cmp_rows(&self, a: usize, b: usize) -> Ordering {
        match &self.data {
            Data::I64(v) => v[a].cmp(&v[b]),
            Data::F64(v) => cmp_f64(v[a], v[b]),
            Data::Bool(v) => v[a].cmp(&v[b]),
            Data::Str { codes, dict } => {
                if codes[a] == codes[b] {
                    Ordering::Equal
                } else {
                    dict[codes[a] as usize].cmp(&dict[codes[b] as usize])
                }
            }
        }
    }
}

pub fn cmp_f64(a: f64, b: f64) -> Ordering {
    a.partial_cmp(&b).unwrap_or_else(|| a.is_nan().cmp(&b.is_nan()))
}

#[derive(Clone, Debug)]
pub struct Batch {
    pub cols: Vec<ColRef>,
    pub len: usize,
}

impl Batch {
    pub fn take(&self, idx: &[u32]) -> Batch {
        Batch { cols: self.cols.iter().map(|c| Arc::new(c.take(idx))).collect(), len: idx.len() }
    }
    pub fn slice(&self, from: usize, to: usize) -> Batch {
        if from == 0 && to == self.len {
            return self.clone();
        }
        Batch { cols: self.cols.iter().map(|c| Arc::new(c.slice(from, to))).collect(), len: to - from }
    }
    pub fn concat(types: &[DataType], batches: &[Batch]) -> Batch {
        if batches.len() == 1 {
            return batches[0].clone();
        }
        let cols = types
            .iter()
            .enumerate()
            .map(|(i, &ty)| {
                let parts: Vec<&Column> = batches.iter().map(|b| b.cols[i].as_ref()).collect();
                Arc::new(Column::concat(ty, &parts))
            })
            .collect();
        Batch { cols, len: batches.iter().map(|b| b.len).sum() }
    }
}

// ---- Calendar arithmetic (proleptic Gregorian, after Howard Hinnant's algorithms) ----

pub const DAY_US: i64 = 86_400_000_000;

pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + (m <= 2) as i64, m, d)
}

pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
}

pub fn days_in_month(y: i64, m: u32) -> u32 {
    let (ny, nm) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
    (days_from_civil(ny, nm, 1) - days_from_civil(y, m, 1)) as u32
}

pub fn format_date(d: i64) -> String {
    let (y, m, d) = civil_from_days(d);
    format!("{y:04}-{m:02}-{d:02}")
}

pub fn format_timestamp(t: i64) -> String {
    let us = t.rem_euclid(DAY_US);
    let s = us / 1_000_000;
    let mut out = format!(
        "{} {:02}:{:02}:{:02}",
        format_date(t.div_euclid(DAY_US)), s / 3600, s / 60 % 60, s % 60
    );
    if us % 1_000_000 != 0 {
        out += format!(".{:06}", us % 1_000_000).trim_end_matches('0');
    }
    out
}

pub fn parse_date(s: &str) -> Option<i64> {
    let mut it = s.trim().splitn(3, '-');
    let y: i64 = it.next()?.parse().ok()?;
    let m: u32 = it.next()?.parse().ok()?;
    let d: u32 = it.next()?.parse().ok()?;
    if !(1..=12).contains(&m) || d < 1 || d > days_in_month(y, m) {
        return None;
    }
    Some(days_from_civil(y, m, d))
}

/// `2025-01-05`, `2025-01-05 07:30`, `2025-01-05T07:30:00.123Z`. A UTC offset is applied.
pub fn parse_timestamp(s: &str) -> Option<i64> {
    let s = s.trim();
    let Some(date) = s.get(..10) else { return None };
    let day = parse_date(date)?;
    let mut rest = s[10..].trim_start_matches(['T', ' ']).trim_end_matches('Z').to_string();
    let mut offset = 0;
    if let Some(p) = rest.rfind(['+', '-']) {
        let sign = if rest.as_bytes()[p] == b'-' { -1 } else { 1 };
        let tz = rest[p + 1..].replace(':', "");
        let h: i64 = tz.get(..2)?.parse().ok()?;
        let m: i64 = tz.get(2..4).map_or(Some(0), |x| x.parse().ok())?;
        offset = sign * (h * 60 + m) * 60_000_000;
        rest.truncate(p);
    }
    if rest.is_empty() {
        return Some(day * DAY_US - offset);
    }
    let mut parts = rest.split(':');
    let h: i64 = parts.next()?.parse().ok()?;
    let m: i64 = parts.next()?.parse().ok()?;
    let sec = parts.next().unwrap_or("0");
    let (s, frac) = sec.split_once('.').unwrap_or((sec, ""));
    let s: i64 = s.parse().ok()?;
    let us: i64 = if frac.is_empty() { 0 } else { format!("{frac:0<6}").get(..6)?.parse().ok()? };
    if h > 23 || m > 59 || s > 59 || parts.next().is_some() {
        return None;
    }
    Some(day * DAY_US + ((h * 60 + m) * 60 + s) * 1_000_000 + us - offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calendar_round_trips() {
        for d in (-800_000..800_000).step_by(97) {
            let (y, m, dd) = civil_from_days(d);
            assert_eq!(days_from_civil(y, m, dd), d);
        }
        assert_eq!(format_date(0), "1970-01-01");
        assert_eq!(parse_date("2024-02-29"), Some(19_782));
        assert_eq!(parse_date("2025-02-29"), None);
    }

    #[test]
    fn timestamps_parse_and_print() {
        let t = parse_timestamp("2025-01-05T07:30:01.25Z").unwrap();
        assert_eq!(format_timestamp(t), "2025-01-05 07:30:01.25");
        assert_eq!(parse_timestamp("2025-01-05 05:00:00+05:00"), parse_timestamp("2025-01-05"));
        assert_eq!(parse_timestamp("not a date at all"), None);
        assert_eq!(format_timestamp(-1), "1969-12-31 23:59:59.999999");
    }

    #[test]
    fn concat_merges_different_dictionaries() {
        let a = Column::from_values(&[Value::Str("x".into()), Value::Null], DataType::Str);
        let b = Column::from_values(&[Value::Str("y".into())], DataType::Str);
        let c = Column::concat(DataType::Str, &[&a, &b]);
        assert_eq!((c.get(0), c.get(1), c.get(2)), (Value::Str("x".into()), Value::Null, Value::Str("y".into())));
    }
}
