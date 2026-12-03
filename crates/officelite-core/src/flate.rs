//! Deflate / inflate front-end.
//!
//! With the default `libdeflate` feature the work is done by libdeflate (MIT licensed C,
//! roughly 2x faster than the pure-Rust code). Without it — `--no-default-features` —
//! everything runs on `miniz_oxide`, so the build needs no C compiler at all.

use miniz_oxide::deflate::core::{compress, create_comp_flags_from_zip_params, CompressorOxide, TDEFLFlush, TDEFLStatus};

/// Inflate a raw deflate stream (ZIP entries). `expected` is the size announced by the
/// container (0 = unknown); output larger than `limit` is rejected.
pub fn inflate_raw(data: &[u8], expected: usize, limit: usize) -> Option<Vec<u8>> {
    if expected > limit {
        return None;
    }
    #[cfg(feature = "libdeflate")]
    {
        if expected > 0 {
            match fast::inflate(data, expected, false) {
                fast::Outcome::Done(v) => return Some(v),
                fast::Outcome::Bad => return None,
                fast::Outcome::Retry => {} // announced size was wrong: use the streaming decoder
            }
        }
    }
    miniz_oxide::inflate::decompress_to_vec_with_limit(data, limit).ok()
}

/// Inflate a zlib stream (PNG image data). Same contract as [`inflate_raw`].
pub fn inflate_zlib(data: &[u8], expected: usize, limit: usize) -> Option<Vec<u8>> {
    if expected > limit {
        return None;
    }
    #[cfg(feature = "libdeflate")]
    {
        if expected > 0 {
            match fast::inflate(data, expected, true) {
                fast::Outcome::Done(v) => return Some(v),
                fast::Outcome::Bad => return None,
                fast::Outcome::Retry => {}
            }
        }
    }
    miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(data, limit).ok()
}

/// Reusable zlib compressor. Creating the internal state costs more than compressing a
/// small PDF page, so one instance is kept per document.
pub struct Deflater {
    #[cfg(feature = "libdeflate")]
    fast: libdeflater::Compressor,
    #[cfg(not(feature = "libdeflate"))]
    slow: Box<CompressorOxide>,
}

impl Deflater {
    /// `level` 1 (fastest) ..= 9 (smallest).
    pub fn new(level: u8) -> Deflater {
        let level = level.clamp(1, 9);
        #[cfg(feature = "libdeflate")]
        {
            // libdeflate's own scale is finer at the low end; measured on real page content its
            // level 4 costs the same as level 3 but compresses 13% better, so the default (3) maps to 4.
            const MAP: [i32; 10] = [1, 1, 2, 4, 5, 6, 7, 8, 9, 12];
            let lvl = libdeflater::CompressionLvl::new(MAP[level as usize]).unwrap_or_default();
            Deflater { fast: libdeflater::Compressor::new(lvl) }
        }
        #[cfg(not(feature = "libdeflate"))]
        {
            Deflater { slow: Box::new(CompressorOxide::new(create_comp_flags_from_zip_params(level as i32, 1, 0))) }
        }
    }

    /// Compress `data` into `out` (cleared first) as a zlib stream.
    pub fn compress_zlib(&mut self, data: &[u8], out: &mut Vec<u8>) {
        out.clear();
        #[cfg(feature = "libdeflate")]
        {
            let bound = self.fast.zlib_compress_bound(data.len());
            out.resize(bound, 0);
            match self.fast.zlib_compress(data, out) {
                Ok(n) => out.truncate(n),
                // Cannot happen with a buffer of `bound` bytes; keep a correct fallback anyway.
                Err(_) => *out = miniz_oxide::deflate::compress_to_vec_zlib(data, 3),
            }
        }
        #[cfg(not(feature = "libdeflate"))]
        {
            self.slow.reset();
            miniz_compress(&mut self.slow, data, out);
        }
    }
}

/// One-shot zlib compression (re-encoded images).
pub fn compress_zlib(data: &[u8], level: u8) -> Vec<u8> {
    let mut out = Vec::new();
    Deflater::new(level).compress_zlib(data, &mut out);
    out
}

#[allow(dead_code)]
fn miniz_compress(comp: &mut CompressorOxide, data: &[u8], out: &mut Vec<u8>) {
    out.resize((data.len() / 3).max(256), 0);
    let (mut input, mut pos) = (data, 0usize);
    loop {
        let (status, n_in, n_out) = compress(comp, input, &mut out[pos..], TDEFLFlush::Finish);
        pos += n_out;
        match status {
            TDEFLStatus::Done => break,
            TDEFLStatus::Okay => {
                input = &input[n_in.min(input.len())..];
                if out.len() - pos < 64 {
                    let grow = out.len().max(256);
                    out.resize(out.len() + grow, 0);
                }
            }
            // Not reachable with valid parameters.
            _ => {
                *out = miniz_oxide::deflate::compress_to_vec_zlib(data, 3);
                return;
            }
        }
    }
    out.truncate(pos);
}

#[allow(dead_code)]
fn _keep_imports_used() {
    let _ = create_comp_flags_from_zip_params(1, 1, 0);
}

#[cfg(feature = "libdeflate")]
mod fast {
    use std::cell::RefCell;

    pub enum Outcome {
        Done(Vec<u8>),
        /// The stream is corrupt.
        Bad,
        /// The output did not fit `expected` bytes: the caller should use a growing decoder.
        Retry,
    }

    thread_local! {
        static DECOMP: RefCell<libdeflater::Decompressor> = RefCell::new(libdeflater::Decompressor::new());
    }

    pub fn inflate(data: &[u8], expected: usize, zlib: bool) -> Outcome {
        let mut out = vec![0u8; expected];
        let res = DECOMP.with(|d| {
            let mut d = d.borrow_mut();
            if zlib {
                d.zlib_decompress(data, &mut out)
            } else {
                d.deflate_decompress(data, &mut out)
            }
        });
        match res {
            Ok(n) => {
                out.truncate(n);
                Outcome::Done(out)
            }
            Err(libdeflater::DecompressionError::InsufficientSpace) => Outcome::Retry,
            Err(_) => Outcome::Bad,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_zlib_and_raw() {
        let data: Vec<u8> = (0..50_000u32).flat_map(|i| format!("<c r=\"A{}\"><v>{}</v></c>", i, i % 97).into_bytes()).collect();
        for level in [1u8, 3, 9] {
            let z = compress_zlib(&data, level);
            assert!(z.len() < data.len() / 3);
            assert_eq!(inflate_zlib(&z, data.len(), data.len() + 64).unwrap(), data);
            // A wrong size hint must still work (falls back to the growing decoder).
            assert_eq!(inflate_zlib(&z, 10, data.len() + 64).unwrap(), data);
            assert_eq!(inflate_zlib(&z, 0, data.len() + 64).unwrap(), data);
        }
        let raw = miniz_oxide::deflate::compress_to_vec(&data, 6);
        assert_eq!(inflate_raw(&raw, data.len(), usize::MAX).unwrap(), data);
        assert_eq!(inflate_raw(&raw, 0, usize::MAX).unwrap(), data);
    }

    #[test]
    fn limits_and_corruption() {
        let data = vec![7u8; 100_000];
        let raw = miniz_oxide::deflate::compress_to_vec(&data, 6);
        assert!(inflate_raw(&raw, data.len(), 1000).is_none(), "announced size above the limit");
        assert!(inflate_raw(&raw, 0, 1000).is_none(), "actual size above the limit");
        assert!(inflate_raw(&raw, 500, 1000).is_none(), "lying header must not bypass the limit");
        assert!(inflate_raw(b"\xff\xff\xff\xff garbage", 100, 1000).is_none());
        let mut d = Deflater::new(3);
        let mut out = Vec::new();
        d.compress_zlib(b"", &mut out);
        assert_eq!(inflate_zlib(&out, 0, 10).unwrap(), b"");
    }
}
