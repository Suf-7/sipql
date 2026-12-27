//! Reading the pages of one column chunk.

use super::encoding as enc;
use super::meta::{Chunk, Convert, Leaf, PageLoc, Physical};
use super::thrift::{Reader, Thrift};
use crate::store::{FileId, Store};
use crate::types::{Column, Data, Dict, Result, DAY_US};
use std::sync::Arc;

/// Half-open row range `[start, end)` inside a row group.
pub type RowRange = (u64, u64);

const SHORT: &str = "Parquet page ended early";

/// Values as stored, before NULLs are put back.
enum Raw {
    I64(Vec<i64>),
    F64(Vec<f64>),
    Bool(Vec<bool>),
    Str(Vec<u32>, Dict),
}

pub struct ColumnReader<'a> {
    pub leaf: &'a Leaf,
    pub chunk: &'a Chunk,
    pub file: FileId,
}

/// Pages that overlap any of the ranges. Both inputs are sorted.
pub fn pages_for(pages: &[PageLoc], ranges: &[RowRange]) -> Vec<usize> {
    let mut out = vec![];
    let mut r = 0;
    for (i, p) in pages.iter().enumerate() {
        while r < ranges.len() && ranges[r].1 <= p.first_row {
            r += 1;
        }
        if r < ranges.len() && ranges[r].0 < p.first_row + p.rows {
            out.push(i);
        }
    }
    out
}

impl ColumnReader<'_> {
    /// Queue every byte this read needs. Returns true once they are all here.
    pub fn ready(&self, store: &mut Store, pages: Option<(&[PageLoc], &[usize])>) -> bool {
        match pages {
            None => store.get(self.file, self.chunk.start(), self.chunk.size).is_some(),
            Some((all, pick)) => {
                let mut ok = true;
                if let Some((at, len)) = self.dict_span(all) {
                    ok &= store.get(self.file, at, len).is_some();
                }
                for &i in pick {
                    ok &= store.get(self.file, all[i].offset, all[i].size).is_some();
                }
                ok
            }
        }
    }

    fn dict_span(&self, pages: &[PageLoc]) -> Option<(u64, u64)> {
        let first = pages.first()?.offset;
        let at = self.chunk.start();
        (at < first).then(|| (at, first - at))
    }

    /// Decode the chosen pages (or the whole chunk) into one column.
    /// Call only after [`ColumnReader::ready`] returned true.
    pub fn read(&self, store: &mut Store, rows: u64, pages: Option<(&[PageLoc], &[usize])>) -> Result<Column> {
        const GONE: &str = "Internal error: bytes left the cache while they were being read";
        let mut dict = None;
        let mut parts = vec![];
        match pages {
            None => {
                let buf = store.get(self.file, self.chunk.start(), self.chunk.size).ok_or(GONE)?;
                let mut pos = 0;
                let mut seen = 0;
                while seen < rows {
                    let (col, used) = self.page(&buf[pos..], &mut dict)?;
                    pos += used;
                    if let Some(c) = col {
                        seen += c.len() as u64;
                        parts.push(c);
                    }
                }
            }
            Some((all, pick)) => {
                if let Some((at, len)) = self.dict_span(all) {
                    let buf = store.get(self.file, at, len).ok_or(GONE)?;
                    self.page(&buf, &mut dict)?;
                }
                for &i in pick {
                    let buf = store.get(self.file, all[i].offset, all[i].size).ok_or(GONE)?;
                    let col = self.page(&buf, &mut dict)?.0.ok_or("Parquet page index points at a dictionary")?;
                    if col.len() as u64 != all[i].rows {
                        return Err("Parquet page index disagrees with a page".into());
                    }
                    parts.push(col);
                }
            }
        }
        if parts.len() == 1 {
            return Ok(parts.pop().unwrap());
        }
        Ok(Column::concat(self.leaf.ty, &parts.iter().collect::<Vec<_>>()))
    }

    /// Decode one page. Returns the column (`None` for a dictionary page) and bytes consumed.
    fn page(&self, buf: &[u8], dict: &mut Option<Raw>) -> Result<(Option<Column>, usize)> {
        let mut r = Reader::new(buf);
        let head = r.read_struct()?;
        let raw_len = head.need_int(2, "a page size")? as usize;
        let len = head.need_int(3, "a page size")? as usize;
        let used = r.pos.checked_add(len).ok_or(SHORT)?;
        let body = buf.get(r.pos..used).ok_or(SHORT)?;
        let codec = self.chunk.codec;
        let inflate = |src: &[u8], n: usize| -> Result<Vec<u8>> {
            if codec == 0 {
                Ok(src.to_vec())
            } else if n == 0 {
                Ok(vec![])
            } else {
                enc::decompress(codec, src, n)
            }
        };
        let level_width = (32 - self.leaf.max_def.leading_zeros()) as usize;

        match head.need_int(1, "a page type")? {
            2 => {
                let h = head.field(7).ok_or("Parquet dictionary page has no header")?;
                let n = h.need_int(1, "a value count")? as usize;
                *dict = Some(self.plain(&inflate(body, raw_len)?, n)?);
                Ok((None, used))
            }
            0 => {
                let h = head.field(5).ok_or("Parquet data page has no header")?;
                let n = h.need_int(1, "a value count")? as usize;
                let encoding = h.need_int(2, "an encoding")?;
                let data = inflate(body, raw_len)?;
                let mut data = &data[..];
                let mut def = None;
                if self.leaf.max_def > 0 {
                    let size = u32::from_le_bytes(data.get(..4).ok_or(SHORT)?.try_into().unwrap()) as usize;
                    def = enc::validity(data.get(4..4 + size).ok_or(SHORT)?, level_width, n, self.leaf.max_def)?;
                    data = &data[4 + size..];
                }
                Ok((Some(self.data(data, encoding, n, def, dict)?), used))
            }
            3 => {
                let h: &Thrift = head.field(8).ok_or("Parquet data page has no header")?;
                let n = h.need_int(1, "a value count")? as usize;
                let encoding = h.need_int(4, "an encoding")?;
                let def_len = h.need_int(5, "a level size")? as usize;
                let rep_len = h.need_int(6, "a level size")? as usize;
                let levels = def_len + rep_len;
                let packed = body.get(levels..).ok_or(SHORT)?;
                let plain_len = raw_len.checked_sub(levels).ok_or(SHORT)?;
                let data = if h.bool(7) == Some(false) { packed.to_vec() } else { inflate(packed, plain_len)? };
                let def = if self.leaf.max_def > 0 {
                    enc::validity(&body[rep_len..levels], level_width, n, self.leaf.max_def)?
                } else {
                    None
                };
                Ok((Some(self.data(&data, encoding, n, def, dict)?), used))
            }
            t => Err(format!("Unknown Parquet page type {t}")),
        }
    }

    fn data(
        &self,
        buf: &[u8],
        encoding: i64,
        n: usize,
        valid: Option<Vec<bool>>,
        dict: &Option<Raw>,
    ) -> Result<Column> {
        let present = valid.as_ref().map_or(n, |v| v.iter().filter(|b| **b).count());
        let raw = self.decode(buf, encoding, present, dict)?;

        fn spread<T: Copy + Default>(vals: Vec<T>, valid: &Option<Vec<bool>>, present: usize) -> Result<Vec<T>> {
            if vals.len() < present {
                return Err(SHORT.into());
            }
            match valid {
                Some(v) if present < v.len() => {
                    let mut it = vals.into_iter();
                    Ok(v.iter().map(|&ok| if ok { it.next().unwrap_or_default() } else { T::default() }).collect())
                }
                _ => {
                    let mut vals = vals;
                    vals.truncate(present);
                    Ok(vals)
                }
            }
        }
        let data = match raw {
            Raw::I64(v) => Data::I64(spread(v, &valid, present)?),
            Raw::F64(v) => Data::F64(spread(v, &valid, present)?),
            Raw::Bool(v) => Data::Bool(spread(v, &valid, present)?),
            Raw::Str(codes, mut dict) => {
                // Code 0 stands in for NULL rows, so it has to exist.
                if dict.is_empty() {
                    dict = Arc::new(vec!["".into()]);
                }
                Data::Str { codes: spread(codes, &valid, present)?, dict }
            }
        };
        Ok(Column::new(self.leaf.ty, data, valid))
    }

    fn decode(&self, buf: &[u8], encoding: i64, n: usize, dict: &Option<Raw>) -> Result<Raw> {
        if n == 0 {
            return self.plain(&[], 0);
        }
        match encoding {
            0 => self.plain(buf, n),
            2 | 8 => {
                let width = *buf.first().ok_or(SHORT)? as usize;
                let idx = enc::rle(&buf[1..], width, n)?;
                fn look<T: Copy>(d: &[T], idx: &[u32]) -> Result<Vec<T>> {
                    if idx.iter().any(|&i| i as usize >= d.len()) {
                        return Err("Parquet page refers past the end of its dictionary".into());
                    }
                    Ok(idx.iter().map(|&i| d[i as usize]).collect())
                }
                Ok(match dict.as_ref().ok_or("Parquet page needs a dictionary that is missing")? {
                    Raw::I64(d) => Raw::I64(look(d, &idx)?),
                    Raw::F64(d) => Raw::F64(look(d, &idx)?),
                    Raw::Bool(d) => Raw::Bool(look(d, &idx)?),
                    Raw::Str(codes, d) => Raw::Str(look(codes, &idx)?, d.clone()),
                })
            }
            3 if self.leaf.physical == Physical::Boolean => {
                Ok(Raw::Bool(enc::rle(buf.get(4..).ok_or(SHORT)?, 1, n)?.into_iter().map(|b| b != 0).collect()))
            }
            5 => {
                let mut v = enc::delta_binary(buf)?.0;
                if self.leaf.physical == Physical::Int32 {
                    // Deltas between 32 bit values wrap around at 32 bits.
                    v.iter_mut().for_each(|x| *x = *x as i32 as i64);
                }
                self.ints(v)
            }
            6 => self.byte_arrays(enc::delta_length(buf)?.0.iter().map(|v| &v[..])),
            7 => self.byte_arrays(enc::delta_bytes(buf)?.iter().map(|v| &v[..])),
            9 => {
                let width = match self.leaf.physical {
                    Physical::Int32 | Physical::Float => 4,
                    Physical::Int64 | Physical::Double => 8,
                    Physical::Fixed(w) => w,
                    _ => return Err("BYTE_STREAM_SPLIT is not valid for this column".into()),
                };
                self.plain(&enc::unsplit(buf.get(..n * width).ok_or(SHORT)?, width), n)
            }
            e => Err(format!("Parquet encoding {e} is not supported for column {}", self.leaf.name)),
        }
    }

    fn ints(&self, mut v: Vec<i64>) -> Result<Raw> {
        match self.leaf.convert {
            Convert::None => {}
            Convert::Unsigned32 => v.iter_mut().for_each(|x| *x = *x as u32 as i64),
            Convert::MillisToMicros => v.iter_mut().for_each(|x| *x = x.wrapping_mul(1000)),
            Convert::NanosToMicros => v.iter_mut().for_each(|x| *x = x.div_euclid(1000)),
            Convert::Decimal(s) => {
                let div = 10f64.powi(s);
                return Ok(Raw::F64(v.into_iter().map(|x| x as f64 / div).collect()));
            }
        }
        Ok(Raw::I64(v))
    }

    fn byte_arrays<'b>(&self, vals: impl Iterator<Item = &'b [u8]>) -> Result<Raw> {
        if let Convert::Decimal(s) = self.leaf.convert {
            let div = 10f64.powi(s);
            return Ok(Raw::F64(vals.map(|b| big_endian(b) / div).collect()));
        }
        let fixed = matches!(self.leaf.physical, Physical::Fixed(_));
        let dict: Vec<Arc<str>> = vals
            .map(|b| match std::str::from_utf8(b) {
                Ok(s) if !fixed => s.into(),
                // Binary that is not text is shown as hex.
                _ => b.iter().map(|x| format!("{x:02x}")).collect::<String>().into(),
            })
            .collect();
        Ok(Raw::Str((0..dict.len() as u32).collect(), Arc::new(dict)))
    }

    fn plain(&self, buf: &[u8], n: usize) -> Result<Raw> {
        let need = |w: usize| buf.get(..n.checked_mul(w).ok_or(SHORT)?).ok_or(SHORT);
        match self.leaf.physical {
            Physical::Boolean => {
                let b = buf.get(..n.div_ceil(8)).ok_or(SHORT)?;
                Ok(Raw::Bool((0..n).map(|i| b[i / 8] >> (i % 8) & 1 == 1).collect()))
            }
            Physical::Int32 => {
                self.ints(need(4)?.chunks_exact(4).map(|c| i32::from_le_bytes(c.try_into().unwrap()) as i64).collect())
            }
            Physical::Int64 => {
                self.ints(need(8)?.chunks_exact(8).map(|c| i64::from_le_bytes(c.try_into().unwrap())).collect())
            }
            // Legacy timestamps: nanoseconds within the day, then a Julian day number.
            Physical::Int96 => Ok(Raw::I64(
                need(12)?
                    .chunks_exact(12)
                    .map(|c| {
                        let nanos = i64::from_le_bytes(c[..8].try_into().unwrap());
                        let day = u32::from_le_bytes(c[8..].try_into().unwrap()) as i64 - 2_440_588;
                        day.wrapping_mul(DAY_US).wrapping_add(nanos.div_euclid(1000))
                    })
                    .collect(),
            )),
            Physical::Float => Ok(Raw::F64(
                need(4)?.chunks_exact(4).map(|c| f32::from_le_bytes(c.try_into().unwrap()) as f64).collect(),
            )),
            Physical::Double => {
                Ok(Raw::F64(need(8)?.chunks_exact(8).map(|c| f64::from_le_bytes(c.try_into().unwrap())).collect()))
            }
            Physical::Fixed(w) => self.byte_arrays(need(w)?.chunks_exact(w.max(1))),
            Physical::ByteArray => {
                let mut vals = Vec::with_capacity(n.min(buf.len()));
                let mut pos = 0usize;
                for _ in 0..n {
                    let len = u32::from_le_bytes(buf.get(pos..pos + 4).ok_or(SHORT)?.try_into().unwrap()) as usize;
                    vals.push(buf.get(pos + 4..pos + 4 + len).ok_or(SHORT)?);
                    pos += 4 + len;
                }
                self.byte_arrays(vals.into_iter())
            }
        }
    }
}

/// Two's complement big-endian integer, as used by byte-array decimals.
fn big_endian(b: &[u8]) -> f64 {
    let mut v: i128 = if b.first().is_some_and(|x| x & 0x80 != 0) { -1 } else { 0 };
    for &x in b.iter().take(16) {
        v = (v << 8) | x as i128;
    }
    v as f64
}
