//! Just enough of Thrift's compact protocol to read Parquet metadata.
//!
//! Structs decode into a list of `(field id, value)`, which the metadata module then picks
//! apart. Unknown fields need no special handling, so newer writers do not break us.

use crate::types::Result;

#[derive(Debug, Clone)]
pub enum Thrift<'a> {
    Bool(bool),
    Int(i64),
    Double(f64),
    Bytes(&'a [u8]),
    List(Vec<Thrift<'a>>),
    Struct(Vec<(i16, Thrift<'a>)>),
}

impl<'a> Thrift<'a> {
    pub fn field(&self, id: i16) -> Option<&Thrift<'a>> {
        match self {
            Thrift::Struct(f) => f.iter().find(|(i, _)| *i == id).map(|(_, v)| v),
            _ => None,
        }
    }
    pub fn int(&self, id: i16) -> Option<i64> {
        match self.field(id)? {
            Thrift::Int(v) => Some(*v),
            _ => None,
        }
    }
    pub fn need_int(&self, id: i16, what: &str) -> Result<i64> {
        self.int(id).ok_or_else(|| format!("Parquet metadata is missing {what}"))
    }
    pub fn bool(&self, id: i16) -> Option<bool> {
        match self.field(id)? {
            Thrift::Bool(v) => Some(*v),
            _ => None,
        }
    }
    pub fn bytes(&self, id: i16) -> Option<&'a [u8]> {
        match self.field(id)? {
            Thrift::Bytes(v) => Some(v),
            _ => None,
        }
    }
    pub fn list(&self, id: i16) -> &[Thrift<'a>] {
        match self.field(id) {
            Some(Thrift::List(v)) => v,
            _ => &[],
        }
    }
    pub fn as_int(&self) -> i64 {
        if let Thrift::Int(v) = self {
            *v
        } else {
            0
        }
    }
    pub fn as_bytes(&self) -> &'a [u8] {
        if let Thrift::Bytes(v) = self {
            v
        } else {
            &[]
        }
    }
    pub fn as_bool(&self) -> bool {
        matches!(self, Thrift::Bool(true))
    }
}

pub struct Reader<'a> {
    pub buf: &'a [u8],
    pub pos: usize,
}

const TRUNCATED: &str = "Parquet metadata is truncated";
const MAX_DEPTH: usize = 32;

impl<'a> Reader<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Reader { buf, pos: 0 }
    }
    fn byte(&mut self) -> Result<u8> {
        let b = *self.buf.get(self.pos).ok_or(TRUNCATED)?;
        self.pos += 1;
        Ok(b)
    }
    fn varint(&mut self) -> Result<u64> {
        let mut out = 0u64;
        for shift in (0..64).step_by(7) {
            let b = self.byte()?;
            out |= ((b & 0x7f) as u64) << shift;
            if b & 0x80 == 0 {
                return Ok(out);
            }
        }
        Err("Parquet metadata has an invalid integer".into())
    }
    fn zigzag(&mut self) -> Result<i64> {
        let v = self.varint()?;
        Ok((v >> 1) as i64 ^ -((v & 1) as i64))
    }
    pub fn read_struct(&mut self) -> Result<Thrift<'a>> {
        self.structure(0)
    }
    fn structure(&mut self, depth: usize) -> Result<Thrift<'a>> {
        if depth > MAX_DEPTH {
            return Err("Parquet metadata is nested too deeply".into());
        }
        let mut fields = vec![];
        let mut id = 0i16;
        loop {
            let head = self.byte()?;
            if head == 0 {
                return Ok(Thrift::Struct(fields));
            }
            let delta = head >> 4;
            id = if delta == 0 { self.zigzag()? as i16 } else { id.wrapping_add(delta as i16) };
            let v = match head & 0x0f {
                1 => Thrift::Bool(true),
                2 => Thrift::Bool(false),
                t => self.value(t, depth)?,
            };
            fields.push((id, v));
        }
    }
    fn value(&mut self, ty: u8, depth: usize) -> Result<Thrift<'a>> {
        Ok(match ty {
            // Booleans inside lists take a byte of their own.
            1 | 2 => Thrift::Bool(self.byte()? == 1),
            3 => Thrift::Int(self.byte()? as i8 as i64),
            4..=6 => Thrift::Int(self.zigzag()?),
            7 => {
                let b = self.buf.get(self.pos..self.pos + 8).ok_or(TRUNCATED)?;
                self.pos += 8;
                Thrift::Double(f64::from_le_bytes(b.try_into().unwrap()))
            }
            8 => {
                let n = self.varint()? as usize;
                let end = self.pos.checked_add(n).ok_or(TRUNCATED)?;
                let b = self.buf.get(self.pos..end).ok_or(TRUNCATED)?;
                self.pos = end;
                Thrift::Bytes(b)
            }
            9 | 10 => {
                let head = self.byte()?;
                let n = if head >> 4 == 15 { self.varint()? as usize } else { (head >> 4) as usize };
                if n > self.buf.len() - self.pos {
                    return Err(TRUNCATED.into());
                }
                let mut v = Vec::with_capacity(n);
                for _ in 0..n {
                    v.push(self.value(head & 0x0f, depth + 1)?);
                }
                Thrift::List(v)
            }
            11 => {
                let n = self.varint()? as usize;
                let kinds = if n > 0 { self.byte()? } else { 0 };
                for _ in 0..n {
                    self.value(kinds >> 4, depth + 1)?;
                    self.value(kinds & 0x0f, depth + 1)?;
                }
                Thrift::List(vec![])
            }
            12 => self.structure(depth + 1)?,
            t => return Err(format!("Parquet metadata has an unknown type code {t}")),
        })
    }
}
