//! Footer, column statistics and page index.

use super::thrift::{Reader, Thrift};
use crate::types::{DataType, Result, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Physical {
    Boolean,
    Int32,
    Int64,
    Int96,
    Float,
    Double,
    ByteArray,
    Fixed(usize),
}

/// How stored numbers become engine values.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Convert {
    None,
    /// Unsigned 32 bit integers are stored in a signed slot.
    Unsigned32,
    MillisToMicros,
    NanosToMicros,
    /// Decimals are read as DOUBLE after dividing by 10^scale.
    Decimal(i32),
}

#[derive(Clone, Debug)]
pub struct Leaf {
    pub name: String,
    pub physical: Physical,
    pub convert: Convert,
    pub ty: DataType,
    pub max_def: u32,
    /// Position among all leaves, including nested ones that we do not expose.
    pub index: usize,
}

#[derive(Clone, Debug, Default)]
pub struct Stats {
    pub min: Option<Value>,
    pub max: Option<Value>,
    pub nulls: Option<u64>,
    pub rows: u64,
}

#[derive(Clone, Debug)]
pub struct Chunk {
    pub codec: i64,
    pub data_offset: u64,
    pub dict_offset: Option<u64>,
    pub size: u64,
    pub stats: Stats,
    pub column_index: Option<(u64, u64)>,
    pub offset_index: Option<(u64, u64)>,
}

impl Chunk {
    pub fn start(&self) -> u64 {
        self.dict_offset.map_or(self.data_offset, |d| d.min(self.data_offset))
    }
}

#[derive(Clone, Debug)]
pub struct RowGroup {
    pub rows: u64,
    /// One entry per exposed leaf.
    pub chunks: Vec<Chunk>,
}

#[derive(Clone, Debug)]
pub struct FileMeta {
    pub leaves: Vec<Leaf>,
    pub row_groups: Vec<RowGroup>,
    /// Columns we cannot read: repeated or map types.
    pub skipped: Vec<String>,
}

/// Length of the footer (metadata plus the 8 byte trailer), from the last 8 bytes of a file.
pub fn footer_len(tail: &[u8]) -> Result<u64> {
    let n = tail.len();
    if n < 8 || &tail[n - 4..] != b"PAR1" {
        return Err(if n >= 4 && &tail[n - 4..] == b"PARE" {
            "This Parquet file is encrypted, which is not supported".into()
        } else {
            "This is not a Parquet file".into()
        });
    }
    Ok(u32::from_le_bytes(tail[n - 8..n - 4].try_into().unwrap()) as u64 + 8)
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn leaf_type(e: &Thrift, name: &str) -> Result<(Physical, Convert, DataType)> {
    let physical = match e.need_int(1, "a column type")? {
        0 => Physical::Boolean,
        1 => Physical::Int32,
        2 => Physical::Int64,
        3 => Physical::Int96,
        4 => Physical::Float,
        5 => Physical::Double,
        6 => Physical::ByteArray,
        7 => Physical::Fixed(e.need_int(2, "a fixed column length")?.clamp(0, 1 << 20) as usize),
        t => return Err(format!("Column {name} has unknown physical type {t}")),
    };
    let converted = e.int(6);
    let logical = e.field(10);
    let has = |id| logical.is_some_and(|l| l.field(id).is_some());
    let int_like = matches!(physical, Physical::Int32 | Physical::Int64);

    if converted == Some(5) || has(5) {
        let scale = e.int(7).or_else(|| logical?.field(5)?.int(1)).unwrap_or(0) as i32;
        return Ok((physical, Convert::Decimal(scale), DataType::Float));
    }
    if int_like && (converted == Some(6) || has(6)) {
        return Ok((physical, Convert::None, DataType::Date));
    }
    if physical == Physical::Int96 {
        return Ok((physical, Convert::None, DataType::Timestamp));
    }
    if physical == Physical::Int64 {
        let unit = logical.and_then(|l| l.field(8)).and_then(|t| t.field(2));
        let convert = match (unit, converted) {
            (Some(u), _) if u.field(1).is_some() => Some(Convert::MillisToMicros),
            (Some(u), _) if u.field(3).is_some() => Some(Convert::NanosToMicros),
            (Some(_), _) | (None, Some(10)) => Some(Convert::None),
            (None, Some(9)) => Some(Convert::MillisToMicros),
            _ => None,
        };
        if let Some(c) = convert {
            return Ok((physical, c, DataType::Timestamp));
        }
    }
    let unsigned = converted == Some(13) || logical.and_then(|l| l.field(10)).is_some_and(|t| t.bool(2) == Some(false));
    Ok(match physical {
        Physical::Boolean => (physical, Convert::None, DataType::Bool),
        Physical::Int32 if unsigned => (physical, Convert::Unsigned32, DataType::Int),
        Physical::Int32 | Physical::Int64 => (physical, Convert::None, DataType::Int),
        Physical::Float | Physical::Double => (physical, Convert::None, DataType::Float),
        _ => (physical, Convert::None, DataType::Str),
    })
}

/// Decode one PLAIN statistics value. `None` when the bytes cannot be trusted as a bound.
pub fn stat_value(b: &[u8], leaf: &Leaf) -> Option<Value> {
    let int = |v: i64| -> Option<Value> {
        Some(match leaf.convert {
            Convert::None => Value::from_i64(v, leaf.ty),
            Convert::Unsigned32 => Value::Int(v as u32 as i64),
            Convert::MillisToMicros => Value::Timestamp(v.checked_mul(1000)?),
            Convert::NanosToMicros => Value::Timestamp(v.div_euclid(1000)),
            Convert::Decimal(s) => Value::Float(v as f64 / 10f64.powi(s)),
        })
    };
    match leaf.physical {
        Physical::Boolean => Some(Value::Bool(*b.first()? != 0)),
        Physical::Int32 => int(i32::from_le_bytes(b.try_into().ok()?) as i64),
        Physical::Int64 => int(i64::from_le_bytes(b.try_into().ok()?)),
        Physical::Float => {
            Some(f32::from_le_bytes(b.try_into().ok()?) as f64).filter(|v| !v.is_nan()).map(Value::Float)
        }
        Physical::Double => Some(f64::from_le_bytes(b.try_into().ok()?)).filter(|v| !v.is_nan()).map(Value::Float),
        // A truncated bound may cut a character in half. Then it is not usable as text.
        Physical::ByteArray if leaf.ty == DataType::Str => std::str::from_utf8(b).ok().map(|s| Value::Str(s.into())),
        _ => None,
    }
}

fn stats(t: Option<&Thrift>, leaf: &Leaf, rows: u64) -> Stats {
    let Some(t) = t else { return Stats { rows, ..Default::default() } };
    // Fields 1 and 2 are the deprecated bounds, whose sort order is undefined for strings.
    let old = |id| if leaf.ty == DataType::Str { None } else { t.bytes(id) };
    Stats {
        max: t.bytes(5).or_else(|| old(1)).and_then(|b| stat_value(b, leaf)),
        min: t.bytes(6).or_else(|| old(2)).and_then(|b| stat_value(b, leaf)),
        nulls: t.int(3).map(|n| n as u64),
        rows,
    }
}

pub fn parse_footer(buf: &[u8]) -> Result<FileMeta> {
    let root = Reader::new(buf).read_struct()?;
    let schema = root.list(2);
    let mut leaves: Vec<Leaf> = vec![];
    let mut skipped: Vec<String> = vec![];
    let mut leaf_count = 0;

    // The schema is a tree flattened depth first. `open` holds (children left, name, def, rep).
    let mut open: Vec<(i64, String, u32, bool)> = vec![];
    for (i, e) in schema.iter().enumerate() {
        let name = text(e.bytes(4).unwrap_or(b""));
        let children = e.int(5).unwrap_or(0);
        while open.last().is_some_and(|o| o.0 == 0) {
            open.pop();
        }
        let (prefix, def, rep) = match open.last_mut() {
            Some(o) => {
                o.0 -= 1;
                (o.1.clone(), o.2, o.3)
            }
            None => (String::new(), 0, false),
        };
        let repetition = e.int(3).unwrap_or(0);
        let (def, rep) = if i == 0 { (0, false) } else { (def + (repetition != 0) as u32, rep || repetition == 2) };
        let full = if prefix.is_empty() { name } else { format!("{prefix}.{name}") };
        if children > 0 || i == 0 {
            open.push((children, if i == 0 { String::new() } else { full }, def, rep));
            continue;
        }
        if rep {
            skipped.push(full);
        } else {
            let (physical, convert, ty) = leaf_type(e, &full)?;
            leaves.push(Leaf { name: full, physical, convert, ty, max_def: def, index: leaf_count });
        }
        leaf_count += 1;
    }

    let mut row_groups = vec![];
    for g in root.list(4) {
        let rows = g.need_int(3, "a row count")? as u64;
        let all = g.list(1);
        let mut chunks = Vec::with_capacity(leaves.len());
        for leaf in &leaves {
            let c = all.get(leaf.index).ok_or("Parquet metadata is missing a column chunk")?;
            let m = c.field(3).ok_or("Parquet metadata is missing column details")?;
            let span = |off, len| Some((c.int(off)? as u64, c.int(len)? as u64));
            chunks.push(Chunk {
                codec: m.need_int(4, "a compression codec")?,
                size: m.need_int(7, "a chunk size")? as u64,
                data_offset: m.need_int(9, "a data offset")? as u64,
                dict_offset: m.int(11).filter(|&o| o > 0).map(|o| o as u64),
                stats: stats(m.field(12), leaf, rows),
                offset_index: span(4, 5),
                column_index: span(6, 7),
            });
        }
        row_groups.push(RowGroup { rows, chunks });
    }
    Ok(FileMeta { leaves, row_groups, skipped })
}

#[derive(Clone, Copy, Debug)]
pub struct PageLoc {
    pub offset: u64,
    pub size: u64,
    pub first_row: u64,
    pub rows: u64,
}

pub fn parse_offset_index(buf: &[u8], total_rows: u64) -> Result<Vec<PageLoc>> {
    let t = Reader::new(buf).read_struct()?;
    let mut out: Vec<PageLoc> = vec![];
    for p in t.list(1) {
        out.push(PageLoc {
            offset: p.need_int(1, "a page offset")? as u64,
            size: p.need_int(2, "a page size")? as u64,
            first_row: p.need_int(3, "a page row")? as u64,
            rows: 0,
        });
    }
    for i in 0..out.len() {
        let end = out.get(i + 1).map_or(total_rows, |n| n.first_row);
        out[i].rows = end.checked_sub(out[i].first_row).ok_or("Parquet page index is out of order")?;
    }
    Ok(out)
}

/// Per-page statistics, in the same order as the offset index.
pub fn parse_column_index(buf: &[u8], leaf: &Leaf, pages: &[PageLoc]) -> Result<Vec<Stats>> {
    let t = Reader::new(buf).read_struct()?;
    let (empty, min, max, nulls) = (t.list(1), t.list(2), t.list(3), t.list(5));
    if min.len() != pages.len() || max.len() != pages.len() || empty.len() != pages.len() {
        return Err("Parquet page index does not match its pages".into());
    }
    Ok(pages
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let all_null = empty[i].as_bool();
            let bound = |l: &[Thrift]| if all_null { None } else { stat_value(l[i].as_bytes(), leaf) };
            Stats {
                min: bound(min),
                max: bound(max),
                nulls: if all_null { Some(p.rows) } else { nulls.get(i).map(|n| n.as_int() as u64) },
                rows: p.rows,
            }
        })
        .collect())
}
