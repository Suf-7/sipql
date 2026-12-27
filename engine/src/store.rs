//! Byte ranges in, byte ranges out.
//!
//! The engine never does I/O. An operator asks the store for a range. If the range is not
//! here, the store queues a request, the operator returns `Poll::Pending`, and the host
//! (a browser worker or the CLI) fetches it and calls [`Store::supply`]. This is what lets
//! the same synchronous engine run over HTTP range requests in WebAssembly.

use std::collections::BTreeMap;
use std::sync::Arc;

pub type FileId = usize;

/// Ranges closer together than this are fetched as one request.
const COALESCE_GAP: u64 = 48 * 1024;
const MAX_REQUEST: u64 = 8 << 20;
const CACHE_LIMIT: u64 = 320 << 20;

#[derive(Clone)]
pub struct Bytes {
    buf: Arc<Vec<u8>>,
    start: usize,
    end: usize,
}

impl std::ops::Deref for Bytes {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.buf[self.start..self.end]
    }
}

struct Segment {
    buf: Arc<Vec<u8>>,
    used: u64,
}

pub struct StoredFile {
    pub path: String,
    pub size: u64,
    segments: BTreeMap<u64, Segment>,
    /// Ranges the current query looked at, whether or not they were already cached.
    touched: Vec<(u64, u64)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Request {
    pub file: FileId,
    pub offset: u64,
    pub len: u64,
}

#[derive(Default)]
pub struct Store {
    pub files: Vec<StoredFile>,
    wanted: Vec<Request>,
    in_flight: Vec<Request>,
    cached: u64,
    clock: u64,
}

impl Store {
    pub fn add_file(&mut self, path: &str, size: u64) -> FileId {
        if let Some(i) = self.files.iter().position(|f| f.path == path && f.size == size) {
            return i;
        }
        self.files.push(StoredFile { path: path.into(), size, segments: BTreeMap::new(), touched: vec![] });
        self.files.len() - 1
    }

    /// The bytes, or `None` after queueing a request for them. Counts them as read.
    pub fn get(&mut self, file: FileId, offset: u64, len: u64) -> Option<Bytes> {
        let b = self.peek(file, offset, len)?;
        self.files[file].touched.push((offset, offset + len));
        Some(b)
    }

    /// Like `get`, for speculative reads that should not count as bytes the query needed.
    pub fn peek(&mut self, file: FileId, offset: u64, len: u64) -> Option<Bytes> {
        self.clock += 1;
        let clock = self.clock;
        let f = &mut self.files[file];
        // A short segment can sit inside a longer one, so look back past a few.
        for (&at, seg) in f.segments.range_mut(..=offset).rev().take(32) {
            let start = (offset - at) as usize;
            if start + len as usize <= seg.buf.len() {
                seg.used = clock;
                return Some(Bytes { buf: seg.buf.clone(), start, end: start + len as usize });
            }
        }
        let covers = |r: &Request| r.file == file && r.offset <= offset && r.offset + r.len >= offset + len;
        if !self.wanted.iter().any(covers) && !self.in_flight.iter().any(covers) {
            self.wanted.push(Request { file, offset, len });
        }
        None
    }

    /// Drain queued requests, merging neighbours and splitting very large ones.
    pub fn take_requests(&mut self) -> Vec<Request> {
        let mut want = std::mem::take(&mut self.wanted);
        want.sort_by_key(|r| (r.file, r.offset));
        let mut out: Vec<Request> = vec![];
        for r in want {
            if let Some(last) = out.last_mut() {
                let end = last.offset + last.len;
                let new_end = end.max(r.offset + r.len);
                if last.file == r.file && r.offset <= end + COALESCE_GAP && new_end - last.offset <= MAX_REQUEST {
                    last.len = new_end - last.offset;
                    continue;
                }
            }
            out.push(r);
        }
        self.in_flight.extend(&out);
        out
    }

    pub fn supply(&mut self, file: FileId, offset: u64, bytes: Vec<u8>) {
        let len = bytes.len() as u64;
        self.in_flight.retain(|r| !(r.file == file && r.offset >= offset && r.offset + r.len <= offset + len));
        self.clock += 1;
        self.cached += len;
        let seg = Segment { buf: Arc::new(bytes), used: self.clock };
        if let Some(old) = self.files[file].segments.insert(offset, seg) {
            self.cached -= old.buf.len() as u64;
            // Never let a short range replace a longer one that starts at the same byte.
            if old.buf.len() as u64 > len {
                self.cached += old.buf.len() as u64 - len;
                self.files[file].segments.insert(offset, old);
            }
        }
        while self.cached > CACHE_LIMIT {
            let oldest = self
                .files
                .iter()
                .enumerate()
                .flat_map(|(i, f)| f.segments.iter().map(move |(o, s)| (s.used, i, *o)))
                .min();
            let Some((_, i, o)) = oldest else { break };
            if let Some(s) = self.files[i].segments.remove(&o) {
                self.cached -= s.buf.len() as u64;
            }
        }
    }

    pub fn begin_query(&mut self) {
        self.wanted.clear();
        self.in_flight.clear();
        for f in &mut self.files {
            f.touched.clear();
        }
    }

    pub fn clear_cache(&mut self) {
        self.cached = 0;
        for f in &mut self.files {
            f.segments.clear();
        }
    }

    pub fn has_wanted(&self) -> bool {
        !self.wanted.is_empty()
    }

    /// Distinct bytes the current query has read.
    pub fn bytes_read(&mut self) -> u64 {
        let mut total = 0;
        for f in &mut self.files {
            f.touched.sort_unstable();
            let mut merged: Vec<(u64, u64)> = vec![];
            for &(a, b) in &f.touched {
                match merged.last_mut() {
                    Some(l) if a <= l.1 => l.1 = l.1.max(b),
                    _ => merged.push((a, b)),
                }
            }
            total += merged.iter().map(|(a, b)| b - a).sum::<u64>();
            f.touched = merged;
        }
        total
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn misses_become_merged_requests() {
        let mut s = Store::default();
        let f = s.add_file("a", 1 << 30);
        assert!(s.get(f, 0, 100).is_none());
        assert!(s.get(f, 200, 100).is_none());
        assert!(s.get(f, 200, 100).is_none());
        assert!(s.get(f, 10 << 20, 5).is_none());
        let r = s.take_requests();
        assert_eq!(r.len(), 2);
        assert_eq!(r[0], Request { file: f, offset: 0, len: 300 });
        // Still in flight, so asking again queues nothing.
        assert!(s.get(f, 0, 100).is_none());
        assert!(s.take_requests().is_empty());
        s.supply(f, 0, (0..300).map(|i| i as u8).collect());
        assert_eq!(&s.get(f, 200, 3).unwrap()[..], &[200, 201, 202]);
        assert_eq!(s.bytes_read(), 3);
    }
}
