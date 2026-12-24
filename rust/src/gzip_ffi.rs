//! Minimal safe RFC 1952 Gzip compression wrapper backed by system `libz`.
//! Keeps binary tiny and avoids pure-Rust compression bloat while delivering C-speed gzip.

use libc::{c_int, c_uchar, c_uint, c_ulong, c_void};
use std::mem::MaybeUninit;

#[repr(C)]
struct ZStream {
    next_in: *const c_uchar,
    avail_in: c_uint,
    total_in: c_ulong,
    next_out: *mut c_uchar,
    avail_out: c_uint,
    total_out: c_ulong,
    msg: *const libc::c_char,
    state: *mut c_void,
    zalloc: *const c_void,
    zfree: *const c_void,
    opaque: *mut c_void,
    data_type: c_int,
    adler: c_ulong,
    reserved: c_ulong,
}

const Z_OK: c_int = 0;
const Z_STREAM_END: c_int = 1;
const Z_DEFLATED: c_int = 8;
const Z_DEFAULT_STRATEGY: c_int = 0;
const Z_FINISH: c_int = 4;

unsafe extern "C" {
    fn deflateInit2_(
        strm: *mut ZStream,
        level: c_int,
        method: c_int,
        window_bits: c_int,
        mem_level: c_int,
        strategy: c_int,
        version: *const libc::c_char,
        stream_size: c_int,
    ) -> c_int;
    fn deflateBound(strm: *mut ZStream, source_len: c_ulong) -> c_ulong;
    fn deflate(strm: *mut ZStream, flush: c_int) -> c_int;
    fn deflateEnd(strm: *mut ZStream) -> c_int;
}

/// Compresses `input` into RFC 1952 Gzip format using system `libz` (level 6).
pub fn compress_gzip(input: &[u8]) -> Option<Vec<u8>> {
    // SAFETY: ZStream is zero-initialized and properly finalized via deflateEnd.
    unsafe {
        let mut strm = MaybeUninit::<ZStream>::zeroed().assume_init();
        let rc = deflateInit2_(
            &mut strm,
            6,
            Z_DEFLATED,
            15 + 16, // RFC 1952 gzip header/trailer
            8,
            Z_DEFAULT_STRATEGY,
            c"1.3".as_ptr(),
            std::mem::size_of::<ZStream>() as c_int,
        );
        if rc != Z_OK {
            return None;
        }
        let bound = deflateBound(&mut strm, input.len() as c_ulong) as usize + 32;
        let mut out = vec![0u8; bound];
        strm.next_in = input.as_ptr();
        strm.avail_in = input.len() as c_uint;
        strm.next_out = out.as_mut_ptr();
        strm.avail_out = out.len() as c_uint;

        let fin = deflate(&mut strm, Z_FINISH);
        let written = strm.total_out as usize;
        deflateEnd(&mut strm);
        if fin != Z_STREAM_END {
            return None;
        }
        out.truncate(written);
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gzip_produces_valid_rfc1952_magic() {
        let src = b"XGbot Rust zero-GC gzip payload repeated repeated repeated repeated repeated!";
        let gz = compress_gzip(src).expect("gzip compress");
        assert_eq!(&gz[0..2], &[0x1f, 0x8b]);
        assert!(gz.len() < src.len() + 20);
    }
}
