#![allow(non_snake_case)]

use core::ffi::{c_char, c_int, c_uint, c_void};
use core::mem::size_of;
use core::ptr;
use std::panic::{catch_unwind, AssertUnwindSafe};

use crate::ffi::types::{
    bz_stream, BzFreeFn, BZ_CONFIG_ERROR, BZ_FINISH, BZ_FLUSH, BZ_MEM_ERROR, BZ_OK,
    BZ_PARAM_ERROR, BZ_RUN, BZ_SEQUENCE_ERROR,
};
use crate::pipeline::{
    configured_threads, CompressAction, ParallelCompressor, ParallelDecompressor, StreamStatus,
};

#[repr(C)]
struct StreamWrapper<T> {
    inner: *mut T,
    bzfree: Option<BzFreeFn>,
    opaque: *mut c_void,
}

#[inline]
fn add_to_u64_pair(lo: &mut c_uint, hi: &mut c_uint, delta: usize) {
    let prev = ((*hi as u64) << 32) | (*lo as u64);
    let next = prev.wrapping_add(delta as u64);
    *lo = next as c_uint;
    *hi = (next >> 32) as c_uint;
}

// SAFETY: `strm` must be either null or a valid, writable pointer to a `bz_stream`.
unsafe fn init_stream_state<T, F>(strm: *mut bz_stream, make_engine: F) -> c_int
where
    F: FnOnce() -> Result<T, StreamStatus>,
{
    if strm.is_null() {
        return BZ_PARAM_ERROR;
    }
    // SAFETY: Non-null `strm` is guaranteed by the caller to be valid and uniquely accessed.
    let s = unsafe { &mut *strm };
    if s.bzalloc.is_some() != s.bzfree.is_some() {
        return BZ_PARAM_ERROR;
    }

    if let (Some(alloc_fn), Some(free_fn)) = (s.bzalloc, s.bzfree) {
        let alloc_size = size_of::<StreamWrapper<T>>() as c_int;
        // SAFETY: `alloc_fn` is a caller-supplied `bzalloc` callback receiving `s.opaque` and positive counts.
        let raw = unsafe { alloc_fn(s.opaque, 1, alloc_size) };
        if raw.is_null() {
            return BZ_MEM_ERROR;
        }
        let engine = match make_engine() {
            Ok(e) => e,
            Err(status) => {
                // SAFETY: `raw` was just returned by `alloc_fn` with `s.opaque` and has not been freed.
                unsafe { free_fn(s.opaque, raw) };
                return status.code();
            }
        };
        let inner = Box::into_raw(Box::new(engine));
        // SAFETY: `raw` is a valid non-null allocation of `size_of::<StreamWrapper<T>>()` bytes.
        unsafe {
            ptr::write_unaligned(
                raw.cast::<StreamWrapper<T>>(),
                StreamWrapper {
                    inner,
                    bzfree: Some(free_fn),
                    opaque: s.opaque,
                },
            );
        }
        s.state = raw;
    } else {
        let engine = match make_engine() {
            Ok(e) => e,
            Err(status) => return status.code(),
        };
        let inner = Box::into_raw(Box::new(engine));
        let wrapper = Box::into_raw(Box::new(StreamWrapper {
            inner,
            bzfree: None,
            opaque: ptr::null_mut(),
        }));
        s.state = wrapper.cast::<c_void>();
    }

    s.total_in_lo32 = 0;
    s.total_in_hi32 = 0;
    s.total_out_lo32 = 0;
    s.total_out_hi32 = 0;

    BZ_OK
}

// SAFETY: `strm` must be either null or a valid `bz_stream` initialized by `init_stream_state`,
// with valid `next_in`/`avail_in` and `next_out`/`avail_out` buffers.
unsafe fn process_stream<T, F>(strm: *mut bz_stream, op: F) -> c_int
where
    F: FnOnce(&mut T, &[u8], &mut [u8]) -> (usize, usize, StreamStatus),
{
    if strm.is_null() {
        return BZ_PARAM_ERROR;
    }
    // SAFETY: Non-null `strm` is guaranteed by the caller to be valid and uniquely accessed.
    let s = unsafe { &mut *strm };
    if s.state.is_null() {
        return BZ_PARAM_ERROR;
    }

    // SAFETY: `s.state` was initialized by `init_stream_state` to hold a valid `StreamWrapper<T>`.
    let wrapper = unsafe { ptr::read_unaligned(s.state.cast::<StreamWrapper<T>>()) };
    if wrapper.inner.is_null() {
        return BZ_SEQUENCE_ERROR;
    }

    let in_slice: &[u8] = if s.avail_in == 0 {
        &[]
    } else {
        if s.next_in.is_null() {
            return BZ_PARAM_ERROR;
        }
        // SAFETY: `s.next_in` is non-null and caller guarantees `s.avail_in` readable bytes.
        unsafe { std::slice::from_raw_parts(s.next_in.cast::<u8>(), s.avail_in as usize) }
    };

    let out_slice: &mut [u8] = if s.avail_out == 0 {
        &mut []
    } else {
        if s.next_out.is_null() {
            return BZ_PARAM_ERROR;
        }
        // SAFETY: `s.next_out` is non-null and caller guarantees `s.avail_out` writable bytes.
        unsafe { std::slice::from_raw_parts_mut(s.next_out.cast::<u8>(), s.avail_out as usize) }
    };

    // SAFETY: `wrapper.inner` was allocated with `Box::into_raw` and is uniquely accessed here.
    let engine = unsafe { &mut *wrapper.inner };
    let (consumed, written, status) = op(engine, in_slice, out_slice);

    let consumed = consumed.min(in_slice.len());
    let written = written.min(out_slice.len());

    if consumed > 0 {
        // SAFETY: `consumed <= s.avail_in as usize`, so advancing `s.next_in` stays within the buffer.
        s.next_in = unsafe { s.next_in.add(consumed) };
        s.avail_in -= consumed as c_uint;
        add_to_u64_pair(&mut s.total_in_lo32, &mut s.total_in_hi32, consumed);
    }

    if written > 0 {
        // SAFETY: `written <= s.avail_out as usize`, so advancing `s.next_out` stays within the buffer.
        s.next_out = unsafe { s.next_out.add(written) };
        s.avail_out -= written as c_uint;
        add_to_u64_pair(&mut s.total_out_lo32, &mut s.total_out_hi32, written);
    }

    status.code()
}

// SAFETY: `strm` must be either null or a valid `bz_stream` whose `state` was created by `init_stream_state`.
unsafe fn end_stream_state<T>(strm: *mut bz_stream) -> c_int {
    if strm.is_null() {
        return BZ_PARAM_ERROR;
    }
    // SAFETY: Non-null `strm` is guaranteed by the caller to be valid and uniquely accessed.
    let s = unsafe { &mut *strm };
    if s.state.is_null() {
        return BZ_PARAM_ERROR;
    }

    let raw = s.state;
    s.state = ptr::null_mut();

    // SAFETY: `raw` points to a valid `StreamWrapper<T>` created by `init_stream_state`.
    let wrapper = unsafe { ptr::read_unaligned(raw.cast::<StreamWrapper<T>>()) };
    if !wrapper.inner.is_null() {
        // SAFETY: `wrapper.inner` was allocated via `Box::into_raw` and has not been dropped yet.
        unsafe { drop(Box::from_raw(wrapper.inner)) };
    }

    if let Some(free_fn) = wrapper.bzfree {
        // SAFETY: `raw` was allocated by the paired `bzalloc` callback with `wrapper.opaque`.
        unsafe { free_fn(wrapper.opaque, raw) };
    } else {
        // SAFETY: `raw` was allocated via `Box::into_raw(Box::new(StreamWrapper))`.
        unsafe { drop(Box::from_raw(raw.cast::<StreamWrapper<T>>())) };
    }

    BZ_OK
}

/// # Safety
/// `strm` must be null or a valid, writable pointer to a `bz_stream`.
// SAFETY: C FFI entry point; `strm` must be null or a valid pointer to `bz_stream`.
#[no_mangle]
pub unsafe extern "C" fn BZ2_bzCompressInit(
    strm: *mut bz_stream,
    blockSize100k: c_int,
    verbosity: c_int,
    workFactor: c_int,
) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        if !(1..=9).contains(&blockSize100k)
            || !(0..=4).contains(&verbosity)
            || !(0..=250).contains(&workFactor)
        {
            return BZ_PARAM_ERROR;
        }
        let wf = if workFactor == 0 { 30 } else { workFactor };
        let threads = configured_threads();
        // SAFETY: `strm` validity is guaranteed by the FFI caller.
        unsafe {
            init_stream_state(strm, || {
                ParallelCompressor::new(blockSize100k as u8, verbosity, wf, threads)
            })
        }
    }))
    .unwrap_or(BZ_CONFIG_ERROR)
}

/// # Safety
/// `strm` must be null or an initialized compression `bz_stream` with valid `next_in`/`next_out` buffers.
// SAFETY: C FFI entry point; `strm` must be null or an initialized compression `bz_stream`.
#[no_mangle]
pub unsafe extern "C" fn BZ2_bzCompress(strm: *mut bz_stream, action: c_int) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        let compress_action = match action {
            BZ_RUN => CompressAction::Run,
            BZ_FLUSH => CompressAction::Flush,
            BZ_FINISH => CompressAction::Finish,
            _ => return BZ_PARAM_ERROR,
        };
        // SAFETY: `strm` validity and buffer bounds are guaranteed by the FFI caller.
        unsafe {
            process_stream(strm, |engine: &mut ParallelCompressor, input, output| {
                engine.process(input, output, compress_action)
            })
        }
    }))
    .unwrap_or(BZ_CONFIG_ERROR)
}

/// # Safety
/// `strm` must be null or an initialized compression `bz_stream`.
// SAFETY: C FFI entry point; `strm` must be null or an initialized compression `bz_stream`.
#[no_mangle]
pub unsafe extern "C" fn BZ2_bzCompressEnd(strm: *mut bz_stream) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `strm` validity is guaranteed by the FFI caller.
        unsafe { end_stream_state::<ParallelCompressor>(strm) }
    }))
    .unwrap_or(BZ_CONFIG_ERROR)
}

/// # Safety
/// `strm` must be null or a valid, writable pointer to a `bz_stream`.
// SAFETY: C FFI entry point; `strm` must be null or a valid pointer to `bz_stream`.
#[no_mangle]
pub unsafe extern "C" fn BZ2_bzDecompressInit(
    strm: *mut bz_stream,
    verbosity: c_int,
    small: c_int,
) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        if !(0..=4).contains(&verbosity) || !(0..=1).contains(&small) {
            return BZ_PARAM_ERROR;
        }
        let threads = configured_threads();
        // SAFETY: `strm` validity is guaranteed by the FFI caller.
        unsafe {
            init_stream_state(strm, || {
                ParallelDecompressor::new(verbosity, small != 0, threads)
            })
        }
    }))
    .unwrap_or(BZ_CONFIG_ERROR)
}

/// # Safety
/// `strm` must be null or an initialized decompression `bz_stream` with valid `next_in`/`next_out` buffers.
// SAFETY: C FFI entry point; `strm` must be null or an initialized decompression `bz_stream`.
#[no_mangle]
pub unsafe extern "C" fn BZ2_bzDecompress(strm: *mut bz_stream) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `strm` validity and buffer bounds are guaranteed by the FFI caller.
        unsafe {
            process_stream(strm, |engine: &mut ParallelDecompressor, input, output| {
                engine.process(input, output)
            })
        }
    }))
    .unwrap_or(BZ_CONFIG_ERROR)
}

/// # Safety
/// `strm` must be null or an initialized decompression `bz_stream`.
// SAFETY: C FFI entry point; `strm` must be null or an initialized decompression `bz_stream`.
#[no_mangle]
pub unsafe extern "C" fn BZ2_bzDecompressEnd(strm: *mut bz_stream) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `strm` validity is guaranteed by the FFI caller.
        unsafe { end_stream_state::<ParallelDecompressor>(strm) }
    }))
    .unwrap_or(BZ_CONFIG_ERROR)
}

/// # Safety
/// When non-null, `dest` must be writable for `*destLen` bytes, `destLen` must be writable, and `source` must be readable for `sourceLen` bytes.
// SAFETY: C FFI entry point; `dest`, `destLen`, and `source` must be valid for the specified lengths when non-null.
#[no_mangle]
pub unsafe extern "C" fn BZ2_bzBuffToBuffCompress(
    dest: *mut c_char,
    destLen: *mut c_uint,
    source: *mut c_char,
    sourceLen: c_uint,
    blockSize100k: c_int,
    verbosity: c_int,
    workFactor: c_int,
) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        if dest.is_null()
            || destLen.is_null()
            || source.is_null()
            || !(1..=9).contains(&blockSize100k)
            || !(0..=4).contains(&verbosity)
            || !(0..=250).contains(&workFactor)
        {
            return BZ_PARAM_ERROR;
        }

        // SAFETY: `destLen` was checked non-null and is valid per the FFI contract.
        let dst_len = unsafe { *destLen } as usize;
        let src: &[u8] = if sourceLen == 0 {
            &[]
        } else {
            // SAFETY: `source` is non-null and caller guarantees `sourceLen` readable bytes.
            unsafe { std::slice::from_raw_parts(source.cast::<u8>(), sourceLen as usize) }
        };
        let dst: &mut [u8] = if dst_len == 0 {
            &mut []
        } else {
            // SAFETY: `dest` is non-null and caller guarantees `dst_len` writable bytes.
            unsafe { std::slice::from_raw_parts_mut(dest.cast::<u8>(), dst_len) }
        };

        let wf = if workFactor == 0 { 30 } else { workFactor };
        match crate::pipeline::compress_buffer(src, dst, blockSize100k as u8, verbosity, wf) {
            Ok(written) => {
                // SAFETY: `destLen` is valid and writable per the FFI contract.
                unsafe { *destLen = written as c_uint };
                BZ_OK
            }
            Err(status) => status.code(),
        }
    }))
    .unwrap_or(BZ_CONFIG_ERROR)
}

/// # Safety
/// When non-null, `dest` must be writable for `*destLen` bytes, `destLen` must be writable, and `source` must be readable for `sourceLen` bytes.
// SAFETY: C FFI entry point; `dest`, `destLen`, and `source` must be valid for the specified lengths when non-null.
#[no_mangle]
pub unsafe extern "C" fn BZ2_bzBuffToBuffDecompress(
    dest: *mut c_char,
    destLen: *mut c_uint,
    source: *mut c_char,
    sourceLen: c_uint,
    small: c_int,
    verbosity: c_int,
) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        if dest.is_null()
            || destLen.is_null()
            || source.is_null()
            || !(0..=1).contains(&small)
            || !(0..=4).contains(&verbosity)
        {
            return BZ_PARAM_ERROR;
        }

        // SAFETY: `destLen` was checked non-null and is valid per the FFI contract.
        let dst_len = unsafe { *destLen } as usize;
        let src: &[u8] = if sourceLen == 0 {
            &[]
        } else {
            // SAFETY: `source` is non-null and caller guarantees `sourceLen` readable bytes.
            unsafe { std::slice::from_raw_parts(source.cast::<u8>(), sourceLen as usize) }
        };
        let dst: &mut [u8] = if dst_len == 0 {
            &mut []
        } else {
            // SAFETY: `dest` is non-null and caller guarantees `dst_len` writable bytes.
            unsafe { std::slice::from_raw_parts_mut(dest.cast::<u8>(), dst_len) }
        };

        match crate::pipeline::decompress_buffer(src, dst, small != 0, verbosity) {
            Ok(written) => {
                // SAFETY: `destLen` is valid and writable per the FFI contract.
                unsafe { *destLen = written as c_uint };
                BZ_OK
            }
            Err(status) => status.code(),
        }
    }))
    .unwrap_or(BZ_CONFIG_ERROR)
}
