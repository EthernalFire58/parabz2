//! Safe wrappers over `libbz2-rs-sys` for single-block codec and fallback streaming.
//! All `unsafe` interactions with `libbz2-rs-sys` are isolated here.

#![allow(dead_code)]

use core::ffi::{c_char, c_int, c_uint, c_void};
use std::alloc::{alloc, dealloc, Layout};
use std::cell::RefCell;
use std::collections::HashMap;
use std::ptr;

use crate::ffi::types::{
    BZ_CONFIG_ERROR, BZ_DATA_ERROR, BZ_DATA_ERROR_MAGIC, BZ_FINISH, BZ_FINISH_OK, BZ_MEM_ERROR,
    BZ_OK, BZ_OUTBUFF_FULL, BZ_PARAM_ERROR, BZ_SEQUENCE_ERROR, BZ_STREAM_END, BZ_UNEXPECTED_EOF,
};

// Thread-local slab cache for `bzalloc`/`bzfree` to avoid repeated multi-MB OS allocations across blocks.
// Note: `libbz2-rs-sys` zeroes every custom `bzalloc` buffer inside `Allocator::allocate_zeroed`,
// so `ThreadSlab` intentionally avoids redundant pre-zeroing.
struct ThreadSlab {
    buckets: HashMap<usize, Vec<*mut u8>>,
}

impl ThreadSlab {
    fn new() -> Self {
        Self {
            buckets: HashMap::new(),
        }
    }

    fn layout_for(bytes: usize) -> Option<Layout> {
        Layout::from_size_align(bytes, 64).ok()
    }

    fn alloc(&mut self, bytes: usize) -> *mut c_void {
        if bytes == 0 {
            return ptr::null_mut();
        }
        if let Some(list) = self.buckets.get_mut(&bytes) {
            if let Some(p) = list.pop() {
                return p.cast::<c_void>();
            }
        }
        let Some(layout) = Self::layout_for(bytes) else {
            return ptr::null_mut();
        };
        // SAFETY: `bytes > 0` and `layout` has valid 64-byte alignment; `libbz2-rs-sys` zeroes before reading.
        let p = unsafe { alloc(layout) };
        p.cast::<c_void>()
    }

    // SAFETY: `ptr` must have been returned by `ThreadSlab::alloc(bytes)` on this thread (or be NULL).
    unsafe fn free(&mut self, ptr: *mut c_void, bytes: usize) {
        if ptr.is_null() {
            return;
        }
        let list = self.buckets.entry(bytes).or_default();
        if list.len() < 8 {
            list.push(ptr.cast::<u8>());
        } else if let Some(layout) = Self::layout_for(bytes) {
            // SAFETY: `ptr` was allocated with `Self::layout_for(bytes)`.
            unsafe { dealloc(ptr.cast::<u8>(), layout) };
        }
    }
}

impl Drop for ThreadSlab {
    fn drop(&mut self) {
        for (bytes, list) in self.buckets.drain() {
            if let Some(layout) = Self::layout_for(bytes) {
                for p in list {
                    // SAFETY: Each `p` in `list` was allocated with `Self::layout_for(bytes)`.
                    unsafe { dealloc(p, layout) };
                }
            }
        }
    }
}

struct SlabContext {
    slab: ThreadSlab,
    sizes: HashMap<usize, usize>,
}

thread_local! {
    static LOCAL_SLAB: RefCell<SlabContext> = RefCell::new(SlabContext {
        slab: ThreadSlab::new(),
        sizes: HashMap::new(),
    });
}

// SAFETY: Must follow the `bzalloc` C callback contract (`items * size` zeroed bytes or NULL).
unsafe extern "C" fn tl_bzalloc(_opaque: *mut c_void, items: c_int, size: c_int) -> *mut c_void {
    if items <= 0 || size <= 0 {
        return ptr::null_mut();
    }
    let Some(total) = (items as usize).checked_mul(size as usize) else {
        return ptr::null_mut();
    };
    LOCAL_SLAB.with(|cell| {
        let mut ctx = cell.borrow_mut();
        let p = ctx.slab.alloc(total);
        if !p.is_null() {
            ctx.sizes.insert(p as usize, total);
        }
        p
    })
}

// SAFETY: `addr` must have been allocated by `tl_bzalloc` on the same thread (or be NULL).
unsafe extern "C" fn tl_bzfree(_opaque: *mut c_void, addr: *mut c_void) {
    if addr.is_null() {
        return;
    }
    LOCAL_SLAB.with(|cell| {
        let mut ctx = cell.borrow_mut();
        if let Some(total) = ctx.sizes.remove(&(addr as usize)) {
            // SAFETY: `addr` was allocated by `ctx.slab.alloc(total)` on this thread.
            unsafe { ctx.slab.free(addr, total) };
        }
    });
}

fn zeroed_sys_stream(use_tl_slab: bool) -> libbz2_rs_sys::bz_stream {
    // SAFETY: `bz_stream` is a `#[repr(C)]` struct of pointers, integers, and `Option<fn>` where all-zero is valid.
    let mut strm: libbz2_rs_sys::bz_stream = unsafe { std::mem::zeroed() };
    if use_tl_slab {
        strm.bzalloc = Some(tl_bzalloc);
        strm.bzfree = Some(tl_bzfree);
    }
    strm
}

pub(crate) fn sys_compress_buffer_into_vec(
    input: &[u8],
    block_size_100k: u8,
    work_factor: i32,
    out: &mut Vec<u8>,
) -> Result<(), i32> {
    out.clear();
    let mut strm = zeroed_sys_stream(true);
    // SAFETY: `strm` is a valid, properly initialized `libbz2_rs_sys::bz_stream`.
    let rc = unsafe {
        libbz2_rs_sys::BZ2_bzCompressInit(&mut strm, block_size_100k as c_int, 0, work_factor as c_int)
    };
    if rc != BZ_OK {
        return Err(rc);
    }

    let bound = input.len() + input.len() / 100 + 600 + 128;
    out.reserve(bound);
    let cap = out.capacity();

    strm.next_in = input.as_ptr().cast::<c_char>();
    strm.avail_in = input.len().min(u32::MAX as usize) as c_uint;
    strm.next_out = out.as_mut_ptr().cast::<c_char>();
    strm.avail_out = cap.min(u32::MAX as usize) as c_uint;

    // SAFETY: `strm` has valid input slice and writable spare capacity `cap` in `out`.
    let rc_comp = unsafe { libbz2_rs_sys::BZ2_bzCompress(&mut strm, BZ_FINISH) };
    let avail_cap = cap.min(u32::MAX as usize);
    let written = avail_cap - strm.avail_out as usize;
    // SAFETY: `strm` was initialized by `BZ2_bzCompressInit` above.
    unsafe {
        libbz2_rs_sys::BZ2_bzCompressEnd(&mut strm);
    }

    if rc_comp == BZ_STREAM_END {
        // SAFETY: `libbz2_rs_sys::BZ2_bzCompress` initialized `out[0..written]` and `written <= cap`.
        unsafe { out.set_len(written) };
        Ok(())
    } else if rc_comp == BZ_OK || rc_comp == BZ_FINISH_OK {
        Err(BZ_OUTBUFF_FULL)
    } else {
        Err(rc_comp)
    }
}

pub(crate) fn sys_compress_buffer(
    input: &[u8],
    block_size_100k: u8,
    work_factor: i32,
) -> Result<Vec<u8>, i32> {
    let mut out = Vec::new();
    sys_compress_buffer_into_vec(input, block_size_100k, work_factor, &mut out)?;
    Ok(out)
}

pub(crate) fn sys_decompress_buffer_into(
    input: &[u8],
    out: &mut [u8],
    small: bool,
) -> Result<(usize, usize), i32> {
    let mut strm = zeroed_sys_stream(true);
    // SAFETY: `strm` is a valid `libbz2_rs_sys::bz_stream`.
    let rc = unsafe { libbz2_rs_sys::BZ2_bzDecompressInit(&mut strm, 0, c_int::from(small)) };
    if rc != BZ_OK {
        return Err(rc);
    }

    let mut total_in = 0usize;
    let mut total_out = 0usize;

    let res = loop {
        let in_rem = input.len() - total_in;
        let out_rem = out.len() - total_out;
        let in_chunk = in_rem.min(u32::MAX as usize);
        let out_chunk = out_rem.min(u32::MAX as usize);

        // SAFETY: `total_in <= input.len()`, so `add(total_in)` is in bounds.
        strm.next_in = unsafe { input.as_ptr().add(total_in).cast::<c_char>() };
        strm.avail_in = in_chunk as c_uint;
        // SAFETY: `total_out <= out.len()`, so `add(total_out)` is in bounds.
        strm.next_out = unsafe { out.as_mut_ptr().add(total_out).cast::<c_char>() };
        strm.avail_out = out_chunk as c_uint;

        // SAFETY: `strm` is initialized and `next_in`/`next_out` cover `avail_in`/`avail_out`.
        let rc_dec = unsafe { libbz2_rs_sys::BZ2_bzDecompress(&mut strm) };
        let consumed = in_chunk - strm.avail_in as usize;
        let written = out_chunk - strm.avail_out as usize;
        total_in += consumed;
        total_out += written;

        match rc_dec {
            BZ_STREAM_END => break Ok((total_out, total_in)),
            BZ_OK => {
                if total_out == out.len() {
                    break Err(BZ_OUTBUFF_FULL);
                }
                if strm.avail_out == 0 || (strm.avail_in == 0 && total_in < input.len()) {
                    continue;
                }
                if total_in == input.len() {
                    break Err(BZ_UNEXPECTED_EOF);
                }
                break Err(BZ_DATA_ERROR);
            }
            err => break Err(err),
        }
    };

    // SAFETY: `strm` was initialized by `BZ2_bzDecompressInit`.
    unsafe {
        libbz2_rs_sys::BZ2_bzDecompressEnd(&mut strm);
    }

    res
}

pub(crate) fn sys_decompress_buffer_into_vec(
    input: &[u8],
    out: &mut Vec<u8>,
    initial_out_cap: usize,
    small: bool,
) -> Result<usize, i32> {
    out.clear();
    let target_cap = initial_out_cap.max(4096);
    if out.capacity() < target_cap {
        out.reserve(target_cap);
    }

    let mut strm = zeroed_sys_stream(true);
    // SAFETY: `strm` is a valid `libbz2_rs_sys::bz_stream`.
    let rc = unsafe { libbz2_rs_sys::BZ2_bzDecompressInit(&mut strm, 0, c_int::from(small)) };
    if rc != BZ_OK {
        return Err(rc);
    }

    let mut total_out = 0usize;
    strm.next_in = input.as_ptr().cast::<c_char>();
    strm.avail_in = input.len().min(u32::MAX as usize) as c_uint;

    let res = loop {
        if total_out == out.capacity() {
            let grow = out.capacity().max(4096);
            out.reserve(grow);
        }
        let avail = (out.capacity() - total_out).min(u32::MAX as usize);
        // SAFETY: `total_out <= out.capacity()`, so `add(total_out)` points to `avail` writable spare bytes.
        strm.next_out = unsafe { out.as_mut_ptr().add(total_out).cast::<c_char>() };
        strm.avail_out = avail as c_uint;

        // SAFETY: `strm` is valid and `next_in`/`next_out` point within `input` and `out` spare capacity.
        let rc_dec = unsafe { libbz2_rs_sys::BZ2_bzDecompress(&mut strm) };
        let newly_written = avail - strm.avail_out as usize;
        total_out += newly_written;
        // SAFETY: `BZ2_bzDecompress` initialized `out[old_len..total_out]` and `total_out <= out.capacity()`.
        unsafe { out.set_len(total_out) };

        match rc_dec {
            BZ_STREAM_END => {
                let consumed = input.len() - strm.avail_in as usize;
                break Ok(consumed);
            }
            BZ_OK => {
                if strm.avail_out == 0 {
                    continue;
                }
                if strm.avail_in == 0 {
                    break Err(BZ_UNEXPECTED_EOF);
                }
                break Err(BZ_DATA_ERROR);
            }
            err => break Err(err),
        }
    };

    // SAFETY: `strm` was initialized by `BZ2_bzDecompressInit`.
    unsafe {
        libbz2_rs_sys::BZ2_bzDecompressEnd(&mut strm);
    }

    res
}

pub(crate) fn sys_decompress_buffer(
    input: &[u8],
    initial_out_cap: usize,
    small: bool,
) -> Result<(Vec<u8>, usize), i32> {
    let mut out = Vec::new();
    let consumed = sys_decompress_buffer_into_vec(input, &mut out, initial_out_cap, small)?;
    Ok((out, consumed))
}

/// Safe stateful wrapper around `libbz2_rs_sys` streaming decompressor.
pub(crate) struct SysDecompressor {
    strm: Box<libbz2_rs_sys::bz_stream>,
    initialized: bool,
    finished: bool,
}

// SAFETY: `SysDecompressor` owns its heap-pinned `bz_stream` state exclusively and uses the thread-safe Rust global allocator.
unsafe impl Send for SysDecompressor {}

impl SysDecompressor {
    pub(crate) fn new(verbosity: i32, small: bool) -> Result<Self, i32> {
        let mut strm = Box::new(zeroed_sys_stream(false));
        // SAFETY: `strm` is zero-initialized at its stable heap address and uses the default Rust allocator.
        let rc = unsafe {
            libbz2_rs_sys::BZ2_bzDecompressInit(&mut *strm, verbosity as c_int, c_int::from(small))
        };
        if rc != BZ_OK {
            return Err(rc);
        }
        Ok(Self {
            strm,
            initialized: true,
            finished: false,
        })
    }

    pub(crate) fn process(&mut self, input: &[u8], output: &mut [u8]) -> (usize, usize, i32) {
        if !self.initialized || self.finished {
            return (0, 0, BZ_SEQUENCE_ERROR);
        }
        let in_len = input.len().min(u32::MAX as usize);
        let out_len = output.len().min(u32::MAX as usize);
        self.strm.next_in = input.as_ptr().cast::<c_char>();
        self.strm.avail_in = in_len as c_uint;
        self.strm.next_out = output.as_mut_ptr().cast::<c_char>();
        self.strm.avail_out = out_len as c_uint;

        // SAFETY: `self.strm` is initialized and `next_in`/`next_out` cover `avail_in`/`avail_out`.
        let rc = unsafe { libbz2_rs_sys::BZ2_bzDecompress(&mut *self.strm) };
        let consumed = in_len - self.strm.avail_in as usize;
        let written = out_len - self.strm.avail_out as usize;
        if rc == BZ_STREAM_END {
            self.finished = true;
        }
        (consumed, written, rc)
    }
}

impl Drop for SysDecompressor {
    fn drop(&mut self) {
        if self.initialized {
            // SAFETY: `self.strm` was initialized by `BZ2_bzDecompressInit` and has not been ended yet.
            unsafe {
                libbz2_rs_sys::BZ2_bzDecompressEnd(&mut *self.strm);
            }
            self.initialized = false;
        }
    }
}

/// Safe stateful wrapper around `libbz2_rs_sys` streaming compressor.
pub(crate) struct SysCompressor {
    strm: Box<libbz2_rs_sys::bz_stream>,
    initialized: bool,
    finished: bool,
}

// SAFETY: `SysCompressor` owns its heap-pinned `bz_stream` state exclusively and uses the thread-safe Rust global allocator.
unsafe impl Send for SysCompressor {}

impl SysCompressor {
    pub(crate) fn new(block_size_100k: u8, verbosity: i32, work_factor: i32) -> Result<Self, i32> {
        let mut strm = Box::new(zeroed_sys_stream(false));
        // SAFETY: `strm` is zero-initialized at its stable heap address and uses the default Rust allocator.
        let rc = unsafe {
            libbz2_rs_sys::BZ2_bzCompressInit(
                &mut *strm,
                block_size_100k as c_int,
                verbosity as c_int,
                work_factor as c_int,
            )
        };
        if rc != BZ_OK {
            return Err(rc);
        }
        Ok(Self {
            strm,
            initialized: true,
            finished: false,
        })
    }

    pub(crate) fn process(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        action: i32,
    ) -> (usize, usize, i32) {
        if !self.initialized || self.finished {
            return (0, 0, BZ_SEQUENCE_ERROR);
        }
        let in_len = input.len().min(u32::MAX as usize);
        let out_len = output.len().min(u32::MAX as usize);
        self.strm.next_in = input.as_ptr().cast::<c_char>();
        self.strm.avail_in = in_len as c_uint;
        self.strm.next_out = output.as_mut_ptr().cast::<c_char>();
        self.strm.avail_out = out_len as c_uint;

        // SAFETY: `self.strm` is initialized and `next_in`/`next_out` cover `avail_in`/`avail_out`.
        let rc = unsafe { libbz2_rs_sys::BZ2_bzCompress(&mut *self.strm, action as c_int) };
        let consumed = in_len - self.strm.avail_in as usize;
        let written = out_len - self.strm.avail_out as usize;
        if rc == BZ_STREAM_END {
            self.finished = true;
        }
        (consumed, written, rc)
    }
}

impl Drop for SysCompressor {
    fn drop(&mut self) {
        if self.initialized {
            // SAFETY: `self.strm` was initialized by `BZ2_bzCompressInit` and has not been ended yet.
            unsafe {
                libbz2_rs_sys::BZ2_bzCompressEnd(&mut *self.strm);
            }
            self.initialized = false;
        }
    }
}

#[allow(dead_code)]
pub(crate) fn map_sys_error_code(code: i32) -> i32 {
    match code {
        BZ_OK | 1 | 2 | 3 | 4 | BZ_SEQUENCE_ERROR | BZ_PARAM_ERROR | BZ_MEM_ERROR
        | BZ_DATA_ERROR | BZ_DATA_ERROR_MAGIC | BZ_UNEXPECTED_EOF | BZ_OUTBUFF_FULL
        | BZ_CONFIG_ERROR => code,
        _ => BZ_CONFIG_ERROR,
    }
}
