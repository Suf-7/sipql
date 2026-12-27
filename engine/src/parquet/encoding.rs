//! Parquet value encodings and codecs.

use crate::types::Result;

const SHORT: &str = "Parquet page ended early";

pub fn decompress(codec: i64, src: &[u8], out_len: usize) -> Result<Vec<u8>> {
    if out_len > 1 << 30 {
        return Err("Parquet page is unreasonably large".into());
    }
    let out = match codec {
        1 => snap::raw::Decoder::new().decompress_vec(src).map_err(|e| format!("Snappy: {e}"))?,
        2 => gunzip(src, out_len)?,
        6 => {
            let mut out = vec![0; out_len];
            let n = ruzstd::decoding::FrameDecoder::new()
                .decode_all(src, &mut out)
                .map_err(|e| format!("Zstandard: {e}"))?;
            out.truncate(n);
            out
        }
        7 => lz4_flex::block::decompress(src, out_len).map_err(|e| format!("LZ4: {e}"))?,
        c => {
            let name = match c {
                3 => "LZO",
                4 => "Brotli",
                5 => "legacy LZ4",
                _ => "unknown",
            };
            return Err(format!("{name} compression is not supported"));
        }
    };
    if out.len() != out_len {
        return Err(format!("Page decompressed to {} bytes, expected {out_len}", out.len()));
    }
    Ok(out)
}

fn gunzip(src: &[u8], out_len: usize) -> Result<Vec<u8>> {
    let bad = || "Gzip: invalid header".to_string();
    if src.len() < 18 || src[0] != 0x1f || src[1] != 0x8b {
        return Err(bad());
    }
    let flags = src[3];
    let mut p = 10;
    if flags & 4 != 0 {
        p += 2 + u16::from_le_bytes([src[p], src[p + 1]]) as usize;
    }
    for bit in [8, 16] {
        if flags & bit != 0 {
            p += src.get(p..).and_then(|s| s.iter().position(|&b| b == 0)).ok_or_else(bad)? + 1;
        }
    }
    if flags & 2 != 0 {
        p += 2;
    }
    miniz_oxide::inflate::decompress_to_vec_with_limit(src.get(p..).ok_or_else(bad)?, out_len)
        .map_err(|e| format!("Gzip: {e}"))
}

fn uleb(buf: &[u8], pos: &mut usize) -> Result<u64> {
    let mut out = 0u64;
    for shift in (0..64).step_by(7) {
        let b = *buf.get(*pos).ok_or(SHORT)?;
        *pos += 1;
        out |= ((b & 0x7f) as u64) << shift;
        if b & 0x80 == 0 {
            return Ok(out);
        }
    }
    Err("Parquet page has an invalid integer".into())
}

fn zigzag(v: u64) -> i64 {
    (v >> 1) as i64 ^ -((v & 1) as i64)
}

/// Unpack `n` little-endian values of `width` bits each. `buf` must hold all of them.
fn unpack(buf: &[u8], width: usize, n: usize, mut push: impl FnMut(u64)) -> Result<()> {
    if width == 0 {
        (0..n).for_each(|_| push(0));
        return Ok(());
    }
    if buf.len() * 8 < n * width || width > 64 {
        return Err(SHORT.into());
    }
    let mask = if width == 64 { u64::MAX } else { (1 << width) - 1 };
    for i in 0..n {
        let bit = i * width;
        let (at, shift) = (bit / 8, bit % 8);
        let mut v = match buf.get(at..at + 8) {
            Some(w) => u64::from_le_bytes(w.try_into().unwrap()),
            None => {
                let mut w = [0u8; 8];
                w[..buf.len() - at].copy_from_slice(&buf[at..]);
                u64::from_le_bytes(w)
            }
        } >> shift;
        if shift + width > 64 {
            v |= (buf[at + 8] as u64) << (64 - shift);
        }
        push(v & mask);
    }
    Ok(())
}

/// The RLE / bit-packing hybrid used for levels, dictionary indexes and booleans.
pub fn rle(buf: &[u8], width: usize, n: usize) -> Result<Vec<u32>> {
    let mut out = Vec::with_capacity(n);
    if width == 0 {
        out.resize(n, 0);
        return Ok(out);
    }
    if width > 32 {
        return Err("Parquet page has an invalid bit width".into());
    }
    let mut pos = 0;
    let bytes = width.div_ceil(8);
    while out.len() < n {
        let head = uleb(buf, &mut pos)? as usize;
        if head & 1 == 1 {
            let count = (head >> 1) * 8;
            // The final run may be cut short once it holds enough values.
            let take = count.min(n - out.len());
            let end = (pos + (head >> 1) * width).min(buf.len());
            unpack(buf.get(pos..end).ok_or(SHORT)?, width, take, |v| out.push(v as u32))?;
            pos = end;
        } else {
            let raw = buf.get(pos..pos + bytes).ok_or(SHORT)?;
            pos += bytes;
            let mut w = [0u8; 4];
            w[..bytes].copy_from_slice(raw);
            let run = (head >> 1).min(n - out.len());
            if run == 0 {
                return Err("Parquet page has an empty run".into());
            }
            out.resize(out.len() + run, u32::from_le_bytes(w));
        }
    }
    Ok(out)
}

/// Definition levels as a validity mask. `None` when every value is present, which most pages
/// state in a single run.
pub fn validity(buf: &[u8], width: usize, n: usize, max: u32) -> Result<Option<Vec<bool>>> {
    let mut pos = 0;
    let head = uleb(buf, &mut pos)? as usize;
    if head & 1 == 0 && head >> 1 >= n && width <= 8 && buf.get(pos) == Some(&(max as u8)) {
        return Ok(None);
    }
    let valid: Vec<bool> = rle(buf, width, n)?.into_iter().map(|l| l == max).collect();
    Ok(if valid.iter().all(|v| *v) { None } else { Some(valid) })
}

/// DELTA_BINARY_PACKED. Returns the values and how many bytes they took.
pub fn delta_binary(buf: &[u8]) -> Result<(Vec<i64>, usize)> {
    let mut pos = 0;
    let block = uleb(buf, &mut pos)? as usize;
    let minis = uleb(buf, &mut pos)? as usize;
    let total = uleb(buf, &mut pos)? as usize;
    let mut last = zigzag(uleb(buf, &mut pos)?);
    if minis == 0 || !block.is_multiple_of(minis) || block > 1 << 20 || total > 1 << 30 {
        return Err("Parquet delta page has an invalid header".into());
    }
    let per_mini = block / minis;
    let mut out = Vec::with_capacity(total.min(1 << 20));
    if total > 0 {
        out.push(last);
    }
    while out.len() < total {
        let min_delta = zigzag(uleb(buf, &mut pos)?);
        let widths = buf.get(pos..pos + minis).ok_or(SHORT)?;
        pos += minis;
        for &w in widths {
            if out.len() >= total {
                break;
            }
            let len = per_mini * w as usize / 8;
            let take = per_mini.min(total - out.len());
            let end = (pos + len).min(buf.len());
            unpack(&buf[pos..end], w as usize, take, |v| {
                last = last.wrapping_add(min_delta).wrapping_add(v as i64);
                out.push(last);
            })?;
            pos = end;
        }
    }
    Ok((out, pos))
}

/// DELTA_LENGTH_BYTE_ARRAY: all lengths, then all bytes.
pub fn delta_length(buf: &[u8]) -> Result<(Vec<Vec<u8>>, usize)> {
    let (lens, mut pos) = delta_binary(buf)?;
    let mut out = Vec::with_capacity(lens.len());
    for l in lens {
        let end = usize::try_from(l).ok().and_then(|l| pos.checked_add(l)).ok_or(SHORT)?;
        out.push(buf.get(pos..end).ok_or(SHORT)?.to_vec());
        pos = end;
    }
    Ok((out, pos))
}

/// DELTA_BYTE_ARRAY: each value shares a prefix with the one before it.
pub fn delta_bytes(buf: &[u8]) -> Result<Vec<Vec<u8>>> {
    let (prefix, used) = delta_binary(buf)?;
    let (suffix, _) = delta_length(&buf[used..])?;
    let mut out: Vec<Vec<u8>> = Vec::with_capacity(prefix.len());
    if prefix.len() != suffix.len() {
        return Err(SHORT.into());
    }
    for (p, s) in prefix.into_iter().zip(suffix) {
        let mut v = match (out.last(), p) {
            (_, 0) => vec![],
            (Some(prev), p) => prev.get(..p as usize).ok_or(SHORT)?.to_vec(),
            _ => return Err(SHORT.into()),
        };
        v.extend(s);
        out.push(v);
    }
    Ok(out)
}

/// BYTE_STREAM_SPLIT: byte k of every value is stored together. Undo that.
pub fn unsplit(buf: &[u8], width: usize) -> Vec<u8> {
    let n = buf.len() / width.max(1);
    let mut out = vec![0; n * width];
    for k in 0..width {
        for i in 0..n {
            out[i * width + k] = buf[k * n + i];
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hybrid_runs() {
        // Example from the Parquet specification: 0..7 bit-packed with width 3.
        assert_eq!(rle(&[0b11, 0b1000_1000, 0b1100_0110, 0b1111_1010], 3, 8).unwrap(), (0..8).collect::<Vec<_>>());
        assert_eq!(rle(&[10, 7], 3, 5).unwrap(), vec![7; 5]);
        assert!(rle(&[10], 3, 5).is_err());
    }

    #[test]
    fn delta_example_from_the_specification() {
        // 7, 5, 3, 1, 2, 3, 4, 5 with a block of 128 and 4 miniblocks.
        let mut b = vec![128, 1, 4, 8, 14, 3, 2, 0, 0, 0];
        b.extend([0b1100_0000, 0b0011_1111, 0, 0, 0, 0, 0, 0]);
        assert_eq!(delta_binary(&b).unwrap().0, vec![7, 5, 3, 1, 2, 3, 4, 5]);
    }

    #[test]
    fn wide_values_cross_nine_bytes() {
        let vals: Vec<u64> = (0..16).map(|i| (1u64 << 60) + i * 12345).collect();
        let mut bits = vec![0u8; 16 * 61 / 8 + 1];
        for (i, v) in vals.iter().enumerate() {
            for b in 0..61 {
                if v >> b & 1 == 1 {
                    bits[(i * 61 + b) / 8] |= 1 << ((i * 61 + b) % 8);
                }
            }
        }
        let mut out = vec![];
        unpack(&bits, 61, 16, |v| out.push(v)).unwrap();
        assert_eq!(out, vals);
    }
}
