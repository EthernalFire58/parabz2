#![allow(non_snake_case)]

use core::ffi::{c_char, c_int, c_uint, c_void, CStr};
use core::ptr;
use std::panic::{catch_unwind, AssertUnwindSafe};

use crate::ffi::low_level::{
    BZ2_bzCompress, BZ2_bzCompressEnd, BZ2_bzCompressInit, BZ2_bzDecompress, BZ2_bzDecompressEnd,
    BZ2_bzDecompressInit,
};
use crate::ffi::types::{
    bz_stream, BZFILE, BZ_CONFIG_ERROR, BZ_FINISH, BZ_FINISH_OK, BZ_IO_ERROR, BZ_MAX_UNUSED, BZ_OK,
    BZ_PARAM_ERROR, BZ_RUN, BZ_RUN_OK, BZ_SEQUENCE_ERROR, BZ_STREAM_END, BZ_UNEXPECTED_EOF,
};

#[cfg(target_os = "windows")]
extern "C" {
    fn __acrt_iob_func(idx: c_uint) -> *mut libc::FILE;
    fn _fdopen(fd: c_int, mode: *const c_char) -> *mut libc::FILE;
}

#[cfg(all(unix, not(any(target_os = "macos", target_os = "ios"))))]
extern "C" {
    static stdin: *mut libc::FILE;
    static stdout: *mut libc::FILE;
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
extern "C" {
    static __stdinp: *mut libc::FILE;
    static __stdoutp: *mut libc::FILE;
}

fn stdio_stdin() -> *mut libc::FILE {
    #[cfg(target_os = "windows")]
    {
        // SAFETY: Windows UCRT `__acrt_iob_func(0)` returns the process `stdin` `FILE*`.
        unsafe { __acrt_iob_func(0) }
    }
    #[cfg(all(unix, not(any(target_os = "macos", target_os = "ios"))))]
    {
        // SAFETY: POSIX `stdin` global `FILE*` symbol.
        unsafe { stdin }
    }
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        // SAFETY: Darwin `__stdinp` global `FILE*` symbol.
        unsafe { __stdinp }
    }
}

fn stdio_stdout() -> *mut libc::FILE {
    #[cfg(target_os = "windows")]
    {
        // SAFETY: Windows UCRT `__acrt_iob_func(1)` returns the process `stdout` `FILE*`.
        unsafe { __acrt_iob_func(1) }
    }
    #[cfg(all(unix, not(any(target_os = "macos", target_os = "ios"))))]
    {
        // SAFETY: POSIX `stdout` global `FILE*` symbol.
        unsafe { stdout }
    }
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        // SAFETY: Darwin `__stdoutp` global `FILE*` symbol.
        unsafe { __stdoutp }
    }
}

// SAFETY: `mode` must be a valid NUL-terminated C string.
unsafe fn c_fdopen(fd: c_int, mode: *const c_char) -> *mut libc::FILE {
    #[cfg(target_os = "windows")]
    {
        // SAFETY: Caller ensures `mode` is a valid C string; negative `fd` is rejected before calling `_fdopen`.
        unsafe { _fdopen(fd, mode) }
    }
    #[cfg(unix)]
    {
        // SAFETY: Caller ensures `mode` is a valid C string.
        unsafe { libc::fdopen(fd, mode) }
    }
}

struct BzFileImpl {
    handle: *mut libc::FILE,
    buf: [u8; BZ_MAX_UNUSED as usize],
    buf_n: usize,
    strm: bz_stream,
    last_err: c_int,
    writing: bool,
    initialised_ok: bool,
}

fn zeroed_bz_stream() -> bz_stream {
    bz_stream {
        next_in: ptr::null_mut(),
        avail_in: 0,
        total_in_lo32: 0,
        total_in_hi32: 0,
        next_out: ptr::null_mut(),
        avail_out: 0,
        total_out_lo32: 0,
        total_out_hi32: 0,
        state: ptr::null_mut(),
        bzalloc: None,
        bzfree: None,
        opaque: ptr::null_mut(),
    }
}

// SAFETY: `bzerror` must be null or writable; `bzf` must be null or point to a valid `BzFileImpl`.
unsafe fn set_err(bzerror: *mut c_int, bzf: *mut BzFileImpl, err: c_int) {
    if !bzerror.is_null() {
        // SAFETY: Caller guarantees `bzerror` is valid and writable when non-null.
        unsafe { *bzerror = err };
    }
    if !bzf.is_null() {
        // SAFETY: Caller guarantees `bzf` is valid and writable when non-null.
        unsafe { (*bzf).last_err = err };
    }
}

// SAFETY: `f` must be a valid open `FILE*`.
unsafe fn my_feof(f: *mut libc::FILE) -> bool {
    // SAFETY: Caller guarantees `f` is a valid `FILE*`.
    let c = unsafe { libc::fgetc(f) };
    if c == libc::EOF {
        return true;
    }
    // SAFETY: `c` was just read from `f` and is not `EOF`, so `ungetc` pushes it back safely.
    unsafe {
        libc::ungetc(c, f);
    }
    false
}

// SAFETY: `mode` must be null or a valid NUL-terminated C string; if `path` is non-null it must be NUL-terminated.
unsafe fn bzopen_or_bzdopen(
    path: *const c_char,
    fd: c_int,
    mode: *const c_char,
    open_by_path: bool,
) -> *mut BZFILE {
    if mode.is_null() {
        return ptr::null_mut();
    }

    let mut block_size_100k: c_int = 9;
    let mut small_mode: c_int = 0;
    let verbosity: c_int = 0;
    let work_factor: c_int = 30;
    let mut writing = false;

    // SAFETY: `mode` was checked non-null and is guaranteed NUL-terminated by the FFI caller.
    let mode_bytes = unsafe { CStr::from_ptr(mode).to_bytes() };
    for &ch in mode_bytes {
        match ch {
            b'r' => writing = false,
            b'w' => writing = true,
            b's' => small_mode = 1,
            b'1'..=b'9' => block_size_100k = (ch - b'0') as c_int,
            _ => {}
        }
    }

    let mode_cstr = if writing { c"wb" } else { c"rb" };
    let fp: *mut libc::FILE = if open_by_path {
        let is_stdio = if path.is_null() {
            true
        } else {
            // SAFETY: `path` is non-null and guaranteed NUL-terminated by the FFI caller.
            unsafe { *path == 0 }
        };
        if is_stdio {
            if writing {
                stdio_stdout()
            } else {
                stdio_stdin()
            }
        } else {
            // SAFETY: `path` and `mode_cstr` are valid NUL-terminated C strings.
            unsafe { libc::fopen(path, mode_cstr.as_ptr()) }
        }
    } else {
        if fd < 0 {
            return ptr::null_mut();
        }
        // SAFETY: `fd >= 0` and `mode_cstr` is a valid NUL-terminated C string.
        unsafe { c_fdopen(fd, mode_cstr.as_ptr()) }
    };

    if fp.is_null() {
        return ptr::null_mut();
    }

    let mut bzerr: c_int = BZ_OK;
    let bzf = if writing {
        // SAFETY: `fp` is an open `FILE*` and `&mut bzerr` is valid.
        unsafe { BZ2_bzWriteOpen(&mut bzerr, fp, block_size_100k, verbosity, work_factor) }
    } else {
        // SAFETY: `fp` is an open `FILE*` and `&mut bzerr` is valid.
        unsafe { BZ2_bzReadOpen(&mut bzerr, fp, verbosity, small_mode, ptr::null_mut(), 0) }
    };

    if bzf.is_null() {
        if fp != stdio_stdin() && fp != stdio_stdout() {
            // SAFETY: `fp` was opened by `fopen`/`fdopen` above and is not `stdin`/`stdout`.
            unsafe {
                libc::fclose(fp);
            }
        }
        return ptr::null_mut();
    }

    bzf
}

static BZ_ERROR_STRINGS: [&CStr; 16] = [
    c"OK",
    c"SEQUENCE_ERROR",
    c"PARAM_ERROR",
    c"MEM_ERROR",
    c"DATA_ERROR",
    c"DATA_ERROR_MAGIC",
    c"IO_ERROR",
    c"UNEXPECTED_EOF",
    c"OUTBUFF_FULL",
    c"CONFIG_ERROR",
    c"???",
    c"???",
    c"???",
    c"???",
    c"???",
    c"???",
];

/// # Safety
/// Always safe to call; returns a static NUL-terminated C string.
// SAFETY: C FFI entry point returning a static NUL-terminated version string.
#[no_mangle]
pub unsafe extern "C" fn BZ2_bzlibVersion() -> *const c_char {
    catch_unwind(AssertUnwindSafe(|| {
        c"1.0.8, 13-Jul-2019 (parabz2)".as_ptr()
    }))
    .unwrap_or(c"1.0.8, 13-Jul-2019 (parabz2)".as_ptr())
}

/// # Safety
/// `f` must be a valid open `FILE*`, `bzerror` null or writable, and `unused` readable for `nUnused` bytes when `nUnused > 0`.
// SAFETY: C FFI entry point; `f` must be a valid open `FILE*`, `bzerror` null or writable,
// and `unused` readable for `nUnused` bytes when `nUnused > 0`.
#[no_mangle]
pub unsafe extern "C" fn BZ2_bzReadOpen(
    bzerror: *mut c_int,
    f: *mut libc::FILE,
    verbosity: c_int,
    small: c_int,
    unused: *mut c_void,
    nUnused: c_int,
) -> *mut BZFILE {
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `bzerror` is null or valid per FFI contract.
        unsafe { set_err(bzerror, ptr::null_mut(), BZ_OK) };

        let invalid_unused = if unused.is_null() {
            nUnused != 0
        } else {
            !(0..=BZ_MAX_UNUSED).contains(&nUnused)
        };
        if f.is_null()
            || !(0..=1).contains(&small)
            || !(0..=4).contains(&verbosity)
            || invalid_unused
        {
            // SAFETY: `bzerror` is null or valid per FFI contract.
            unsafe { set_err(bzerror, ptr::null_mut(), BZ_PARAM_ERROR) };
            return ptr::null_mut();
        }

        // SAFETY: `f` is non-null and valid per FFI contract.
        if unsafe { libc::ferror(f) } != 0 {
            // SAFETY: `bzerror` is null or valid per FFI contract.
            unsafe { set_err(bzerror, ptr::null_mut(), BZ_IO_ERROR) };
            return ptr::null_mut();
        }

        let mut bzf = Box::new(BzFileImpl {
            handle: f,
            buf: [0u8; BZ_MAX_UNUSED as usize],
            buf_n: 0,
            strm: zeroed_bz_stream(),
            last_err: BZ_OK,
            writing: false,
            initialised_ok: false,
        });

        if nUnused > 0 {
            let n = nUnused as usize;
            // SAFETY: `unused` is non-null and valid for `n <= BZ_MAX_UNUSED` readable bytes;
            // `bzf.buf` has length `BZ_MAX_UNUSED` and does not overlap `unused`.
            unsafe {
                ptr::copy_nonoverlapping(unused.cast::<u8>(), bzf.buf.as_mut_ptr(), n);
            }
            bzf.buf_n = n;
        }

        // SAFETY: `&mut bzf.strm` is a valid `bz_stream`.
        let ret = unsafe { BZ2_bzDecompressInit(&mut bzf.strm, verbosity, small) };
        if ret != BZ_OK {
            // SAFETY: `bzerror` is null or valid per FFI contract.
            unsafe { set_err(bzerror, ptr::null_mut(), ret) };
            return ptr::null_mut();
        }

        let raw = Box::into_raw(bzf);
        // SAFETY: `raw` is a stable heap allocation; setting `strm.next_in` into `(*raw).buf` after `into_raw` avoids dangling stack pointers.
        unsafe {
            (*raw).strm.avail_in = (*raw).buf_n as c_uint;
            (*raw).strm.next_in = (*raw).buf.as_mut_ptr().cast::<c_char>();
            (*raw).initialised_ok = true;
            set_err(bzerror, raw, BZ_OK);
        }

        raw.cast::<BZFILE>()
    }))
    .unwrap_or_else(|_| {
        // SAFETY: `bzerror` is null or valid per FFI contract.
        unsafe { set_err(bzerror, ptr::null_mut(), BZ_CONFIG_ERROR) };
        ptr::null_mut()
    })
}

/// # Safety
/// `b` must be null or a valid `BZFILE*` returned by `BZ2_bzReadOpen`, and `bzerror` null or writable.
// SAFETY: C FFI entry point; `b` must be null or returned by `BZ2_bzReadOpen`, and `bzerror` null or writable.
#[no_mangle]
pub unsafe extern "C" fn BZ2_bzReadClose(bzerror: *mut c_int, b: *mut BZFILE) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `bzerror` is null or valid per FFI contract.
        unsafe { set_err(bzerror, ptr::null_mut(), BZ_OK) };
        if b.is_null() {
            return;
        }
        let bzf = b.cast::<BzFileImpl>();
        // SAFETY: `bzf` was created by `Box::into_raw` in `BZ2_bzReadOpen` (or `BZ2_bzWriteOpen`).
        unsafe {
            if (*bzf).writing {
                set_err(bzerror, bzf, BZ_SEQUENCE_ERROR);
                return;
            }
            if (*bzf).initialised_ok {
                BZ2_bzDecompressEnd(&mut (*bzf).strm);
            }
            drop(Box::from_raw(bzf));
        }
    }));
}

/// # Safety
/// `b` must be null or a valid read `BZFILE*`, and `bzerror`/`unused`/`nUnused` must be null or valid writable pointers.
// SAFETY: C FFI entry point; `b` must be valid if non-null, and `bzerror`/`unused`/`nUnused` valid writable pointers.
#[no_mangle]
pub unsafe extern "C" fn BZ2_bzReadGetUnused(
    bzerror: *mut c_int,
    b: *mut BZFILE,
    unused: *mut *mut c_void,
    nUnused: *mut c_int,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if b.is_null() {
            // SAFETY: `bzerror` is null or valid per FFI contract.
            unsafe { set_err(bzerror, ptr::null_mut(), BZ_PARAM_ERROR) };
            return;
        }
        let bzf = b.cast::<BzFileImpl>();
        // SAFETY: `bzf` is non-null and valid per FFI contract.
        unsafe {
            if (*bzf).last_err != BZ_STREAM_END {
                set_err(bzerror, bzf, BZ_SEQUENCE_ERROR);
                return;
            }
            if unused.is_null() || nUnused.is_null() {
                set_err(bzerror, bzf, BZ_PARAM_ERROR);
                return;
            }
            set_err(bzerror, bzf, BZ_OK);
            *nUnused = (*bzf).strm.avail_in as c_int;
            *unused = (*bzf).strm.next_in.cast::<c_void>();
        }
    }));
}

/// # Safety
/// `b` must be null or a valid read `BZFILE*`, `buf` writable for `len` bytes, and `bzerror` null or writable.
// SAFETY: C FFI entry point; `b` must be a valid read `BZFILE*`, `buf` writable for `len` bytes, `bzerror` null or writable.
#[no_mangle]
pub unsafe extern "C" fn BZ2_bzRead(
    bzerror: *mut c_int,
    b: *mut BZFILE,
    buf: *mut c_void,
    len: c_int,
) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `bzerror` is null or valid per FFI contract.
        unsafe { set_err(bzerror, ptr::null_mut(), BZ_OK) };
        if b.is_null() || buf.is_null() || len < 0 {
            // SAFETY: `bzerror` and `b` are checked or handled by `set_err`.
            unsafe { set_err(bzerror, b.cast::<BzFileImpl>(), BZ_PARAM_ERROR) };
            return 0;
        }

        let bzf = b.cast::<BzFileImpl>();
        // SAFETY: `bzf` is a valid `BzFileImpl` pointer.
        unsafe {
            if (*bzf).writing {
                set_err(bzerror, bzf, BZ_SEQUENCE_ERROR);
                return 0;
            }
            if len == 0 {
                set_err(bzerror, bzf, BZ_OK);
                return 0;
            }

            (*bzf).strm.avail_out = len as c_uint;
            (*bzf).strm.next_out = buf.cast::<c_char>();

            loop {
                if libc::ferror((*bzf).handle) != 0 {
                    set_err(bzerror, bzf, BZ_IO_ERROR);
                    return 0;
                }
                if (*bzf).strm.avail_in == 0 && !my_feof((*bzf).handle) {
                    let n = libc::fread(
                        (*bzf).buf.as_mut_ptr().cast::<c_void>(),
                        1,
                        BZ_MAX_UNUSED as usize,
                        (*bzf).handle,
                    );
                    if libc::ferror((*bzf).handle) != 0 {
                        set_err(bzerror, bzf, BZ_IO_ERROR);
                        return 0;
                    }
                    (*bzf).buf_n = n;
                    (*bzf).strm.avail_in = n as c_uint;
                    (*bzf).strm.next_in = (*bzf).buf.as_mut_ptr().cast::<c_char>();
                }
                let ret = BZ2_bzDecompress(&mut (*bzf).strm);
                if ret != BZ_OK && ret != BZ_STREAM_END {
                    set_err(bzerror, bzf, ret);
                    return 0;
                }
                if ret == BZ_OK
                    && my_feof((*bzf).handle)
                    && (*bzf).strm.avail_in == 0
                    && (*bzf).strm.avail_out > 0
                {
                    set_err(bzerror, bzf, BZ_UNEXPECTED_EOF);
                    return 0;
                }
                if ret == BZ_STREAM_END {
                    set_err(bzerror, bzf, BZ_STREAM_END);
                    return len - ((*bzf).strm.avail_out as c_int);
                }
                if (*bzf).strm.avail_out == 0 {
                    set_err(bzerror, bzf, BZ_OK);
                    return len;
                }
            }
        }
    }))
    .unwrap_or_else(|_| {
        // SAFETY: `bzerror` is null or valid per FFI contract.
        unsafe { set_err(bzerror, ptr::null_mut(), BZ_CONFIG_ERROR) };
        0
    })
}

/// # Safety
/// `f` must be a valid open `FILE*` and `bzerror` must be null or writable.
// SAFETY: C FFI entry point; `f` must be a valid open `FILE*` and `bzerror` null or writable.
#[no_mangle]
pub unsafe extern "C" fn BZ2_bzWriteOpen(
    bzerror: *mut c_int,
    f: *mut libc::FILE,
    blockSize100k: c_int,
    verbosity: c_int,
    workFactor: c_int,
) -> *mut BZFILE {
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `bzerror` is null or valid per FFI contract.
        unsafe { set_err(bzerror, ptr::null_mut(), BZ_OK) };

        if f.is_null()
            || !(1..=9).contains(&blockSize100k)
            || !(0..=250).contains(&workFactor)
            || !(0..=4).contains(&verbosity)
        {
            // SAFETY: `bzerror` is null or valid per FFI contract.
            unsafe { set_err(bzerror, ptr::null_mut(), BZ_PARAM_ERROR) };
            return ptr::null_mut();
        }

        // SAFETY: `f` is non-null and valid per FFI contract.
        if unsafe { libc::ferror(f) } != 0 {
            // SAFETY: `bzerror` is null or valid per FFI contract.
            unsafe { set_err(bzerror, ptr::null_mut(), BZ_IO_ERROR) };
            return ptr::null_mut();
        }

        let mut bzf = Box::new(BzFileImpl {
            handle: f,
            buf: [0u8; BZ_MAX_UNUSED as usize],
            buf_n: 0,
            strm: zeroed_bz_stream(),
            last_err: BZ_OK,
            writing: true,
            initialised_ok: false,
        });

        let wf = if workFactor == 0 { 30 } else { workFactor };
        // SAFETY: `&mut bzf.strm` is a valid `bz_stream`.
        let ret = unsafe { BZ2_bzCompressInit(&mut bzf.strm, blockSize100k, verbosity, wf) };
        if ret != BZ_OK {
            // SAFETY: `bzerror` is null or valid per FFI contract.
            unsafe { set_err(bzerror, ptr::null_mut(), ret) };
            return ptr::null_mut();
        }

        let raw = Box::into_raw(bzf);
        // SAFETY: `raw` is a stable heap allocation created by `Box::into_raw`.
        unsafe {
            (*raw).strm.avail_in = 0;
            (*raw).initialised_ok = true;
            set_err(bzerror, raw, BZ_OK);
        }

        raw.cast::<BZFILE>()
    }))
    .unwrap_or_else(|_| {
        // SAFETY: `bzerror` is null or valid per FFI contract.
        unsafe { set_err(bzerror, ptr::null_mut(), BZ_CONFIG_ERROR) };
        ptr::null_mut()
    })
}

/// # Safety
/// `b` must be null or a valid write `BZFILE*`, `buf` readable for `len` bytes, and `bzerror` null or writable.
// SAFETY: C FFI entry point; `b` must be a valid write `BZFILE*`, `buf` readable for `len` bytes, `bzerror` null or writable.
#[no_mangle]
pub unsafe extern "C" fn BZ2_bzWrite(
    bzerror: *mut c_int,
    b: *mut BZFILE,
    buf: *mut c_void,
    len: c_int,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `bzerror` is null or valid per FFI contract.
        unsafe { set_err(bzerror, ptr::null_mut(), BZ_OK) };
        if b.is_null() || buf.is_null() || len < 0 {
            // SAFETY: `bzerror` and `b` are checked or handled by `set_err`.
            unsafe { set_err(bzerror, b.cast::<BzFileImpl>(), BZ_PARAM_ERROR) };
            return;
        }

        let bzf = b.cast::<BzFileImpl>();
        // SAFETY: `bzf` is a valid `BzFileImpl` pointer.
        unsafe {
            if !(*bzf).writing {
                set_err(bzerror, bzf, BZ_SEQUENCE_ERROR);
                return;
            }
            if libc::ferror((*bzf).handle) != 0 {
                set_err(bzerror, bzf, BZ_IO_ERROR);
                return;
            }
            if len == 0 {
                set_err(bzerror, bzf, BZ_OK);
                return;
            }

            (*bzf).strm.avail_in = len as c_uint;
            (*bzf).strm.next_in = buf.cast::<c_char>();

            loop {
                (*bzf).strm.avail_out = BZ_MAX_UNUSED as c_uint;
                (*bzf).strm.next_out = (*bzf).buf.as_mut_ptr().cast::<c_char>();
                let ret = BZ2_bzCompress(&mut (*bzf).strm, BZ_RUN);
                if ret != BZ_RUN_OK {
                    set_err(bzerror, bzf, ret);
                    return;
                }
                if (*bzf).strm.avail_out < BZ_MAX_UNUSED as c_uint {
                    let n = (BZ_MAX_UNUSED as usize) - ((*bzf).strm.avail_out as usize);
                    let n2 = libc::fwrite(
                        (*bzf).buf.as_ptr().cast::<c_void>(),
                        1,
                        n,
                        (*bzf).handle,
                    );
                    if n != n2 || libc::ferror((*bzf).handle) != 0 {
                        set_err(bzerror, bzf, BZ_IO_ERROR);
                        return;
                    }
                }
                if (*bzf).strm.avail_in == 0 {
                    set_err(bzerror, bzf, BZ_OK);
                    return;
                }
            }
        }
    }));
}

/// # Safety
/// `b` must be null or a valid write `BZFILE*`, and `bzerror`/`nbytes_in`/`nbytes_out` must be null or writable.
// SAFETY: C FFI entry point; `b` must be null or a valid write `BZFILE*`, and output pointers null or writable.
#[no_mangle]
pub unsafe extern "C" fn BZ2_bzWriteClose(
    bzerror: *mut c_int,
    b: *mut BZFILE,
    abandon: c_int,
    nbytes_in: *mut c_uint,
    nbytes_out: *mut c_uint,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Delegates directly to `BZ2_bzWriteClose64` with null high-32 pointers.
        unsafe {
            BZ2_bzWriteClose64(
                bzerror,
                b,
                abandon,
                nbytes_in,
                ptr::null_mut(),
                nbytes_out,
                ptr::null_mut(),
            );
        }
    }));
}

/// # Safety
/// `b` must be null or a valid write `BZFILE*`, and `bzerror` / `nbytes_*` pointers must be null or writable.
// SAFETY: C FFI entry point; `b` must be null or a valid write `BZFILE*`, and output pointers null or writable.
#[no_mangle]
pub unsafe extern "C" fn BZ2_bzWriteClose64(
    bzerror: *mut c_int,
    b: *mut BZFILE,
    abandon: c_int,
    nbytes_in_lo32: *mut c_uint,
    nbytes_in_hi32: *mut c_uint,
    nbytes_out_lo32: *mut c_uint,
    nbytes_out_hi32: *mut c_uint,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if b.is_null() {
            // SAFETY: `bzerror` is null or valid per FFI contract.
            unsafe { set_err(bzerror, ptr::null_mut(), BZ_OK) };
            return;
        }

        let bzf = b.cast::<BzFileImpl>();
        // SAFETY: `bzf` was created by `Box::into_raw` in `BZ2_bzWriteOpen`.
        unsafe {
            if !(*bzf).writing {
                set_err(bzerror, bzf, BZ_SEQUENCE_ERROR);
                return;
            }

            if !nbytes_in_lo32.is_null() {
                *nbytes_in_lo32 = 0;
            }
            if !nbytes_in_hi32.is_null() {
                *nbytes_in_hi32 = 0;
            }
            if !nbytes_out_lo32.is_null() {
                *nbytes_out_lo32 = 0;
            }
            if !nbytes_out_hi32.is_null() {
                *nbytes_out_hi32 = 0;
            }

            if abandon == 0 {
                if libc::ferror((*bzf).handle) != 0 {
                    set_err(bzerror, bzf, BZ_IO_ERROR);
                    return;
                }
                loop {
                    (*bzf).strm.avail_out = BZ_MAX_UNUSED as c_uint;
                    (*bzf).strm.next_out = (*bzf).buf.as_mut_ptr().cast::<c_char>();
                    let ret = BZ2_bzCompress(&mut (*bzf).strm, BZ_FINISH);
                    if ret != BZ_FINISH_OK && ret != BZ_STREAM_END {
                        set_err(bzerror, bzf, ret);
                        return;
                    }
                    if (*bzf).strm.avail_out < BZ_MAX_UNUSED as c_uint {
                        let n = (BZ_MAX_UNUSED as usize) - ((*bzf).strm.avail_out as usize);
                        let n2 = libc::fwrite(
                            (*bzf).buf.as_ptr().cast::<c_void>(),
                            1,
                            n,
                            (*bzf).handle,
                        );
                        if n != n2 || libc::ferror((*bzf).handle) != 0 {
                            set_err(bzerror, bzf, BZ_IO_ERROR);
                            return;
                        }
                    }
                    if ret == BZ_STREAM_END {
                        break;
                    }
                }

                if libc::fflush((*bzf).handle) == libc::EOF {
                    set_err(bzerror, bzf, BZ_IO_ERROR);
                    return;
                }
            }

            if !nbytes_in_lo32.is_null() {
                *nbytes_in_lo32 = (*bzf).strm.total_in_lo32;
            }
            if !nbytes_in_hi32.is_null() {
                *nbytes_in_hi32 = (*bzf).strm.total_in_hi32;
            }
            if !nbytes_out_lo32.is_null() {
                *nbytes_out_lo32 = (*bzf).strm.total_out_lo32;
            }
            if !nbytes_out_hi32.is_null() {
                *nbytes_out_hi32 = (*bzf).strm.total_out_hi32;
            }

            set_err(bzerror, bzf, BZ_OK);
            if (*bzf).initialised_ok {
                BZ2_bzCompressEnd(&mut (*bzf).strm);
            }
            drop(Box::from_raw(bzf));
        }
    }));
}

/// # Safety
/// `path` and `mode` must be null or valid NUL-terminated C strings.
// SAFETY: C FFI entry point; `path` and `mode` must be null or valid NUL-terminated C strings.
#[no_mangle]
pub unsafe extern "C" fn BZ2_bzopen(path: *const c_char, mode: *const c_char) -> *mut BZFILE {
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `path` and `mode` validity is guaranteed by the FFI caller.
        unsafe { bzopen_or_bzdopen(path, -1, mode, true) }
    }))
    .unwrap_or(ptr::null_mut())
}

/// # Safety
/// `mode` must be null or a valid NUL-terminated C string.
// SAFETY: C FFI entry point; `mode` must be null or a valid NUL-terminated C string.
#[no_mangle]
pub unsafe extern "C" fn BZ2_bzdopen(fd: c_int, mode: *const c_char) -> *mut BZFILE {
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `mode` validity is guaranteed by the FFI caller.
        unsafe { bzopen_or_bzdopen(ptr::null(), fd, mode, false) }
    }))
    .unwrap_or(ptr::null_mut())
}

/// # Safety
/// `b` must be null or a valid read `BZFILE*`, and `buf` must be writable for `len` bytes.
// SAFETY: C FFI entry point; `b` must be a valid read `BZFILE*` and `buf` writable for `len` bytes.
#[no_mangle]
pub unsafe extern "C" fn BZ2_bzread(b: *mut BZFILE, buf: *mut c_void, len: c_int) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        if b.is_null() {
            return -1;
        }
        let bzf = b.cast::<BzFileImpl>();
        // SAFETY: `bzf` is non-null and valid per FFI contract.
        if unsafe { (*bzf).last_err } == BZ_STREAM_END {
            return 0;
        }
        let mut bzerr: c_int = BZ_OK;
        // SAFETY: `b`, `buf`, and `len` are passed through from the FFI caller.
        let nread = unsafe { BZ2_bzRead(&mut bzerr, b, buf, len) };
        if bzerr == BZ_OK || bzerr == BZ_STREAM_END {
            nread
        } else {
            -1
        }
    }))
    .unwrap_or(-1)
}

/// # Safety
/// `b` must be null or a valid write `BZFILE*`, and `buf` must be readable for `len` bytes.
// SAFETY: C FFI entry point; `b` must be a valid write `BZFILE*` and `buf` readable for `len` bytes.
#[no_mangle]
pub unsafe extern "C" fn BZ2_bzwrite(b: *mut BZFILE, buf: *mut c_void, len: c_int) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        if b.is_null() {
            return -1;
        }
        let mut bzerr: c_int = BZ_OK;
        // SAFETY: `b`, `buf`, and `len` are passed through from the FFI caller.
        unsafe { BZ2_bzWrite(&mut bzerr, b, buf, len) };
        if bzerr == BZ_OK {
            len
        } else {
            -1
        }
    }))
    .unwrap_or(-1)
}

/// # Safety
/// Always safe to call; `b` is ignored per `libbz2`.
// SAFETY: C FFI entry point; `b` is ignored per `libbz2` (`BZ2_bzflush` is a no-op returning 0).
#[no_mangle]
pub unsafe extern "C" fn BZ2_bzflush(_b: *mut BZFILE) -> c_int {
    catch_unwind(AssertUnwindSafe(|| 0)).unwrap_or(-1)
}

/// # Safety
/// `b` must be null or a valid `BZFILE*` opened by `BZ2_bzopen`, `BZ2_bzdopen`, `BZ2_bzReadOpen`, or `BZ2_bzWriteOpen`.
// SAFETY: C FFI entry point; `b` must be null or a valid `BZFILE*` opened by `BZ2_bzopen`/`BZ2_bzdopen`/`BZ2_bzReadOpen`/`BZ2_bzWriteOpen`.
#[no_mangle]
pub unsafe extern "C" fn BZ2_bzclose(b: *mut BZFILE) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if b.is_null() {
            return;
        }
        let bzf = b.cast::<BzFileImpl>();
        // SAFETY: `bzf` is non-null and valid per FFI contract.
        let (fp, is_writing) = unsafe { ((*bzf).handle, (*bzf).writing) };

        if is_writing {
            let mut bzerr: c_int = BZ_OK;
            // SAFETY: `b` is a valid write `BZFILE*`.
            unsafe { BZ2_bzWriteClose(&mut bzerr, b, 0, ptr::null_mut(), ptr::null_mut()) };
            if bzerr != BZ_OK {
                // SAFETY: `BZ2_bzWriteClose` left `b` allocated on error, so abandon=1 frees it.
                unsafe {
                    BZ2_bzWriteClose(ptr::null_mut(), b, 1, ptr::null_mut(), ptr::null_mut());
                }
            }
        } else {
            let mut bzerr: c_int = BZ_OK;
            // SAFETY: `b` is a valid read `BZFILE*`.
            unsafe { BZ2_bzReadClose(&mut bzerr, b) };
        }

        if !fp.is_null() && fp != stdio_stdin() && fp != stdio_stdout() {
            // SAFETY: `fp` is not `stdin` or `stdout` and is closed once here.
            unsafe {
                libc::fclose(fp);
            }
        }
    }));
}

/// # Safety
/// `b` must be null or a valid `BZFILE*`, and `errnum` must be null or a valid writable pointer.
// SAFETY: C FFI entry point; `b` must be null or a valid `BZFILE*` and `errnum` null or writable.
#[no_mangle]
pub unsafe extern "C" fn BZ2_bzerror(b: *mut BZFILE, errnum: *mut c_int) -> *const c_char {
    catch_unwind(AssertUnwindSafe(|| {
        if b.is_null() {
            if !errnum.is_null() {
                // SAFETY: `errnum` is non-null and writable per FFI contract.
                unsafe { *errnum = BZ_PARAM_ERROR };
            }
            return c"PARAM_ERROR".as_ptr();
        }
        // SAFETY: `b` is non-null and valid per FFI contract.
        let bzf = unsafe { &*b.cast::<BzFileImpl>() };
        let mut err = bzf.last_err;
        if err > 0 {
            err = 0;
        }
        if !errnum.is_null() {
            // SAFETY: `errnum` is non-null and writable per FFI contract.
            unsafe { *errnum = err };
        }
        let idx = (-err) as usize;
        BZ_ERROR_STRINGS
            .get(idx)
            .copied()
            .unwrap_or(c"???")
            .as_ptr()
    }))
    .unwrap_or(c"CONFIG_ERROR".as_ptr())
}
