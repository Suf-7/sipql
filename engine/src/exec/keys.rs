//! Hashing of composite keys, shared by GROUP BY, DISTINCT, joins and COUNT(DISTINCT).
//!
//! Every key column becomes one 64 bit word. Strings are replaced by the id they get in an
//! interner. One more word marks which columns are NULL. A key is then a fixed number of
//! words, which makes the hash table simple and fast for every combination of types.

use crate::types::*;
use std::collections::HashMap;
use std::sync::Arc;

const EMPTY: u32 = u32::MAX;

pub struct KeyTable {
    width: usize,
    keys: Vec<u64>,
    hashes: Vec<u32>,
    slots: Vec<u32>,
}

#[inline]
fn hash(key: &[u64]) -> u64 {
    let mut h = 0u64;
    for &w in key {
        h = (h.rotate_left(23) ^ w).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        h ^= h >> 32;
    }
    h
}

impl KeyTable {
    pub fn new(width: usize) -> KeyTable {
        KeyTable { width, keys: vec![], hashes: vec![], slots: vec![EMPTY; 64] }
    }
    pub fn len(&self) -> usize {
        self.hashes.len()
    }
    pub fn is_empty(&self) -> bool {
        self.hashes.is_empty()
    }
    pub fn key(&self, id: usize) -> &[u64] {
        &self.keys[id * self.width..(id + 1) * self.width]
    }
    #[inline]
    pub fn find(&self, key: &[u64]) -> Option<u32> {
        let h = hash(key);
        let mask = self.slots.len() - 1;
        let mut at = h as usize & mask;
        loop {
            let id = self.slots[at];
            if id == EMPTY {
                return None;
            }
            if self.hashes[id as usize] == h as u32 && self.key(id as usize) == key {
                return Some(id);
            }
            at = (at + 1) & mask;
        }
    }
    /// The id of the key, and whether it is new. Ids count up from 0.
    #[inline]
    pub fn insert(&mut self, key: &[u64]) -> (u32, bool) {
        let h = hash(key);
        let mask = self.slots.len() - 1;
        let mut at = h as usize & mask;
        loop {
            let id = self.slots[at];
            if id == EMPTY {
                break;
            }
            if self.hashes[id as usize] == h as u32 && self.key(id as usize) == key {
                return (id, false);
            }
            at = (at + 1) & mask;
        }
        let id = self.hashes.len() as u32;
        self.slots[at] = id;
        self.keys.extend_from_slice(key);
        self.hashes.push(h as u32);
        if self.hashes.len() * 2 > self.slots.len() {
            self.grow();
        }
        (id, true)
    }
    fn grow(&mut self) {
        let mask = self.slots.len() * 4 - 1;
        self.slots = vec![EMPTY; mask + 1];
        for (id, &h) in self.hashes.iter().enumerate() {
            // Only 32 bits of each hash are kept, which is enough to place the key while the
            // table is smaller than that.
            let mut at = h as usize & mask;
            while self.slots[at] != EMPTY {
                at = (at + 1) & mask;
            }
            self.slots[at] = id as u32;
        }
    }
}

#[derive(Default)]
struct Interner {
    ids: HashMap<Arc<str>, u32>,
    strings: Vec<Arc<str>>,
    /// Translation from the last dictionary seen, filled in on demand.
    cache: Option<(Dict, Vec<u32>)>,
}

/// Stands for a string that the interner has never seen.
const UNKNOWN: u32 = u32::MAX - 1;

pub struct KeyEncoder {
    types: Vec<DataType>,
    interners: Vec<Interner>,
}

impl KeyEncoder {
    pub fn new(types: Vec<DataType>) -> KeyEncoder {
        let interners = types.iter().map(|_| Interner::default()).collect();
        KeyEncoder { types, interners }
    }
    pub fn width(&self) -> usize {
        self.types.len() + 1
    }
    /// Row-major words for `n` rows. With `add` off, unseen strings get an id that never matches.
    pub fn encode(&mut self, cols: &[ColRef], n: usize, add: bool) -> Vec<u64> {
        let w = self.width();
        let mut out = vec![0u64; n * w];
        for (k, c) in cols.iter().enumerate() {
            match &c.data {
                Data::I64(v) => out.chunks_exact_mut(w).zip(v).for_each(|(o, x)| o[k] = *x as u64),
                Data::F64(v) => out.chunks_exact_mut(w).zip(v).for_each(|(o, x)| {
                    // 0.0 and -0.0 are equal, and so are all NaNs.
                    o[k] = if *x == 0.0 {
                        0
                    } else if x.is_nan() {
                        f64::NAN.to_bits()
                    } else {
                        x.to_bits()
                    }
                }),
                Data::Bool(v) => out.chunks_exact_mut(w).zip(v).for_each(|(o, x)| o[k] = *x as u64),
                Data::Str { codes, dict } => {
                    let it = &mut self.interners[k];
                    let mut map = match it.cache.take() {
                        Some((d, m)) if Arc::ptr_eq(&d, dict) => m,
                        _ => vec![EMPTY; dict.len()],
                    };
                    for (i, &code) in codes.iter().enumerate() {
                        if !c.is_valid(i) {
                            continue;
                        }
                        let slot = &mut map[code as usize];
                        if *slot == EMPTY || (*slot == UNKNOWN && add) {
                            let s = &dict[code as usize];
                            *slot = match it.ids.get(s) {
                                Some(&id) => id,
                                None if add => {
                                    let id = it.strings.len() as u32;
                                    it.strings.push(s.clone());
                                    it.ids.insert(s.clone(), id);
                                    id
                                }
                                None => UNKNOWN,
                            };
                        }
                        out[i * w + k] = *slot as u64;
                    }
                    it.cache = Some((dict.clone(), map));
                }
            }
            if let Some(valid) = &c.valid {
                for (i, ok) in valid.iter().enumerate() {
                    if !ok {
                        out[i * w + k] = 0;
                        out[i * w + w - 1] |= 1 << (k & 63);
                    }
                }
            }
        }
        out
    }
    /// Turn stored keys back into a column.
    pub fn decode(&self, t: &KeyTable, k: usize) -> Column {
        let n = t.len();
        let w = self.width();
        let words = || (0..n).map(|i| t.keys[i * w + k]);
        let valid = (0..n).map(|i| t.keys[i * w + w - 1] >> (k & 63) & 1 == 0).collect();
        let data = match self.types[k] {
            DataType::Float => Data::F64(words().map(f64::from_bits).collect()),
            DataType::Bool => Data::Bool(words().map(|x| x != 0).collect()),
            DataType::Str => {
                let mut dict = self.interners[k].strings.clone();
                if dict.is_empty() {
                    dict.push("".into());
                }
                Data::Str { codes: words().map(|x| x as u32).collect(), dict: Arc::new(dict) }
            }
            _ => Data::I64(words().map(|x| x as i64).collect()),
        };
        Column::new(self.types[k], data, Some(valid))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_survives_growth() {
        let mut t = KeyTable::new(2);
        for i in 0..50_000u64 {
            assert_eq!(t.insert(&[i * 7, i % 3]), (i as u32, true));
        }
        for i in 0..50_000u64 {
            assert_eq!(t.find(&[i * 7, i % 3]), Some(i as u32));
        }
        assert_eq!(t.find(&[1, 1]), None);
    }

    #[test]
    fn same_string_from_two_dictionaries_is_one_key() {
        let c = |v: &[&str]| {
            Arc::new(Column::from_values(&v.iter().map(|s| Value::Str((*s).into())).collect::<Vec<_>>(), DataType::Str))
        };
        let mut e = KeyEncoder::new(vec![DataType::Str]);
        let a = e.encode(&[c(&["x", "y"])], 2, true);
        let b = e.encode(&[c(&["y", "z"])], 2, false);
        assert_eq!(a[2], b[0]);
        assert_eq!(b[2], UNKNOWN as u64);
    }
}
