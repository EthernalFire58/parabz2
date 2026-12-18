use core::ffi::{c_char, c_int, c_uint};
use std::ptr;
use std::thread;

use bz2::codec::{empty_stream_bytes, max_raw_block_size, MagicKind, StreamScanner, BLOCK_MAGIC, EOS_MAGIC};
use bz2::ffi::low_level::{
    BZ2_bzBuffToBuffCompress, BZ2_bzBuffToBuffDecompress, BZ2_bzCompress, BZ2_bzCompressEnd,
    BZ2_bzCompressInit, BZ2_bzDecompress, BZ2_bzDecompressEnd, BZ2_bzDecompressInit,
};
use bz2::ffi::types::{
    bz_stream, BZ_DATA_ERROR, BZ_DATA_ERROR_MAGIC, BZ_FINISH, BZ_FINISH_OK, BZ_FLUSH, BZ_FLUSH_OK,
    BZ_OK, BZ_RUN, BZ_RUN_OK, BZ_STREAM_END, BZ_UNEXPECTED_EOF,
};
use bz2::pipeline::{
    compress_buffer, configured_threads, decompress_buffer, CompressAction, ParallelCompressor,
    ParallelDecompressor, StreamStatus,
};

fn zeroed_stream() -> bz_stream {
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

fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn gen_random_bytes(len: usize, seed: u64) -> Vec<u8> {
    let mut out = vec![0u8; len];
    let mut s = seed;
    let mut i = 0;
    while i < len {
        let word = splitmix64(&mut s).to_le_bytes();
        let take = (len - i).min(8);
        out[i..i + take].copy_from_slice(&word[..take]);
        i += take;
    }
    out
}

fn gen_mixed_bytes(len: usize, seed: u64) -> Vec<u8> {
    let phrases: [&[u8]; 3] = [
        b"{\"service\":\"parabz2\",\"block\":true,\"level\":9,\"status\":\"ok\"}\n",
        b"The quick brown fox jumps over the lazy dog 0123456789 repeated text.\n",
        b"fn compress_block(input: &[u8]) -> Result<Vec<u8>, Error> { Ok(vec![]) }\n",
    ];
    let mut out = Vec::with_capacity(len);
    let mut s = seed;
    let mut idx = 0usize;
    while out.len() < len {
        if idx % 3 != 2 {
            let p = phrases[idx % phrases.len()];
            let take = (len - out.len()).min(p.len());
            out.extend_from_slice(&p[..take]);
        } else {
            let take = (len - out.len()).min(256);
            let rnd = gen_random_bytes(take, splitmix64(&mut s));
            out.extend_from_slice(&rnd);
        }
        idx += 1;
    }
    out
}

fn ffi_compress(input: &[u8], level: c_int) -> Vec<u8> {
    let cap = input.len() + input.len() / 50 + 4096;
    let mut out = vec![0u8; cap];
    let mut out_len = cap as c_uint;
    let rc = unsafe {
        BZ2_bzBuffToBuffCompress(
            out.as_mut_ptr() as *mut c_char,
            &mut out_len,
            input.as_ptr() as *mut c_char,
            input.len() as c_uint,
            level,
            0,
            0,
        )
    };
    assert_eq!(rc, BZ_OK, "BZ2_bzBuffToBuffCompress failed with {rc}");
    out.truncate(out_len as usize);
    out
}

fn ffi_decompress(compressed: &[u8], expected_cap: usize) -> Result<Vec<u8>, c_int> {
    let mut out = vec![0u8; expected_cap.max(1)];
    let mut out_len = expected_cap as c_uint;
    let rc = unsafe {
        BZ2_bzBuffToBuffDecompress(
            out.as_mut_ptr() as *mut c_char,
            &mut out_len,
            compressed.as_ptr() as *mut c_char,
            compressed.len() as c_uint,
            0,
            0,
        )
    };
    if rc == BZ_OK {
        out.truncate(out_len as usize);
        Ok(out)
    } else {
        Err(rc)
    }
}

fn run_pipeline_compress(input: &[u8], level: u8, threads: usize) -> Vec<u8> {
    let mut comp = ParallelCompressor::new(level, 0, 0, threads).expect("ParallelCompressor::new");
    let mut out = Vec::new();
    let mut in_off = 0usize;
    let mut scratch = vec![0u8; 65_536];

    while in_off < input.len() {
        let (consumed, written, status) =
            comp.process(&input[in_off..], &mut scratch, CompressAction::Run);
        assert_eq!(status, StreamStatus::RunOk);
        in_off += consumed;
        out.extend_from_slice(&scratch[..written]);
        assert!(
            consumed > 0 || written > 0,
            "compressor stalled during CompressAction::Run"
        );
    }

    loop {
        let (_, written, status) = comp.process(&[], &mut scratch, CompressAction::Finish);
        out.extend_from_slice(&scratch[..written]);
        match status {
            StreamStatus::StreamEnd => break,
            StreamStatus::FinishOk => {}
            other => panic!("unexpected status during Finish: {other:?}"),
        }
    }
    out
}

fn run_pipeline_decompress(compressed: &[u8], threads: usize) -> Vec<u8> {
    let mut decomp = ParallelDecompressor::new(0, false, threads).expect("ParallelDecompressor::new");
    let mut out = Vec::new();
    let mut in_off = 0usize;
    let mut scratch = vec![0u8; 65_536];

    loop {
        let (consumed, written, status) = decomp.process(&compressed[in_off..], &mut scratch);
        in_off += consumed;
        out.extend_from_slice(&scratch[..written]);
        match status {
            StreamStatus::StreamEnd => break,
            StreamStatus::Ok => {
                assert!(
                    consumed > 0 || written > 0,
                    "decompressor stalled at offset {in_off}"
                );
            }
            other => panic!("unexpected status during decompress: {other:?}"),
        }
    }
    out
}

#[test]
fn test_empty_stream_roundtrip_and_bzh9_14_bytes() {
    let comp = ffi_compress(&[], 9);
    assert_eq!(comp.len(), 14);
    assert_eq!(comp.as_slice(), &empty_stream_bytes(9));
    assert_eq!(&comp[..4], b"BZh9");

    let decomp = ffi_decompress(&comp, 64).expect("decompress empty stream");
    assert!(decomp.is_empty());

    // Also verify via low-level streaming API
    let mut strm = zeroed_stream();
    assert_eq!(unsafe { BZ2_bzCompressInit(&mut strm, 9, 0, 0) }, BZ_OK);
    let mut out = [0u8; 64];
    strm.next_out = out.as_mut_ptr() as *mut c_char;
    strm.avail_out = out.len() as c_uint;
    let rc = unsafe { BZ2_bzCompress(&mut strm, BZ_FINISH) };
    assert_eq!(rc, BZ_STREAM_END);
    assert_eq!(strm.total_out_lo32, 14);
    assert_eq!(&out[..14], &empty_stream_bytes(9));
    assert_eq!(unsafe { BZ2_bzCompressEnd(&mut strm) }, BZ_OK);
}

#[test]
fn test_single_byte_roundtrip() {
    for &byte in &[0x00u8, b'A', 0xFFu8] {
        let input = [byte];
        let comp = ffi_compress(&input, 9);
        let decomp = ffi_decompress(&comp, 16).expect("decompress 1 byte");
        assert_eq!(decomp, input);
    }
}

#[test]
fn test_one_byte_at_a_time_streaming() {
    let input = gen_mixed_bytes(32 * 1024, 0x1234_5678_9ABC_DEF0);

    let mut cst = zeroed_stream();
    assert_eq!(unsafe { BZ2_bzCompressInit(&mut cst, 1, 0, 0) }, BZ_OK);

    let mut comp = Vec::new();
    let mut in_idx = 0usize;
    let mut out_byte = 0u8;

    while in_idx < input.len() {
        cst.next_in = unsafe { input.as_ptr().add(in_idx) } as *mut c_char;
        cst.avail_in = 1;
        cst.next_out = &mut out_byte as *mut u8 as *mut c_char;
        cst.avail_out = 1;
        let rc = unsafe { BZ2_bzCompress(&mut cst, BZ_RUN) };
        assert_eq!(rc, BZ_RUN_OK);
        if cst.avail_in == 0 {
            in_idx += 1;
        }
        if cst.avail_out == 0 {
            comp.push(out_byte);
        }
    }

    loop {
        cst.next_in = ptr::null_mut();
        cst.avail_in = 0;
        cst.next_out = &mut out_byte as *mut u8 as *mut c_char;
        cst.avail_out = 1;
        let rc = unsafe { BZ2_bzCompress(&mut cst, BZ_FINISH) };
        if cst.avail_out == 0 {
            comp.push(out_byte);
        }
        if rc == BZ_STREAM_END {
            break;
        }
        assert_eq!(rc, BZ_FINISH_OK);
    }
    assert_eq!(cst.total_in_lo32 as usize, input.len());
    assert_eq!(cst.total_out_lo32 as usize, comp.len());
    assert_eq!(unsafe { BZ2_bzCompressEnd(&mut cst) }, BZ_OK);

    let mut dst = zeroed_stream();
    assert_eq!(unsafe { BZ2_bzDecompressInit(&mut dst, 0, 0) }, BZ_OK);

    let mut decomp = Vec::with_capacity(input.len());
    let mut comp_idx = 0usize;
    loop {
        if comp_idx < comp.len() {
            dst.next_in = unsafe { comp.as_ptr().add(comp_idx) } as *mut c_char;
            dst.avail_in = 1;
        } else {
            dst.next_in = ptr::null_mut();
            dst.avail_in = 0;
        }
        dst.next_out = &mut out_byte as *mut u8 as *mut c_char;
        dst.avail_out = 1;

        let had_in = dst.avail_in;
        let rc = unsafe { BZ2_bzDecompress(&mut dst) };
        if had_in == 1 && dst.avail_in == 0 {
            comp_idx += 1;
        }
        if dst.avail_out == 0 {
            decomp.push(out_byte);
        }
        if rc == BZ_STREAM_END {
            break;
        }
        assert_eq!(rc, BZ_OK);
    }
    assert_eq!(dst.total_in_lo32 as usize, comp.len());
    assert_eq!(dst.total_out_lo32 as usize, decomp.len());
    assert_eq!(unsafe { BZ2_bzDecompressEnd(&mut dst) }, BZ_OK);
    assert_eq!(decomp, input);
}

#[test]
fn test_incompressible_random_binary_2mb() {
    let input = gen_random_bytes(2 * 1024 * 1024, 0xCAFE_BABE_DEAD_BEEF);
    let comp = ffi_compress(&input, 9);
    let decomp = ffi_decompress(&comp, input.len()).expect("decompress 2MB random");
    assert_eq!(decomp, input);
}

#[test]
fn test_all_compression_levels_1_to_9() {
    let input = gen_mixed_bytes(1_100_000, 0x0DDC_0FFE_E123_4567);
    assert!(input.len() > max_raw_block_size(9));

    for level in 1..=9 {
        let comp = ffi_compress(&input, level);
        assert_eq!(&comp[..3], b"BZh");
        assert_eq!(comp[3], b'0' + (level as u8));
        let decomp = ffi_decompress(&comp, input.len()).expect("level roundtrip");
        assert_eq!(decomp, input, "mismatch at compression level {level}");
    }
}

fn decompress_concatenated(concat: &[u8], expected_parts: &[&[u8]], trailing: &[u8]) {
    let mut offset = 0usize;
    for (idx, expected) in expected_parts.iter().enumerate() {
        let mut dst = zeroed_stream();
        assert_eq!(unsafe { BZ2_bzDecompressInit(&mut dst, 0, 0) }, BZ_OK);

        dst.next_in = unsafe { concat.as_ptr().add(offset) } as *mut c_char;
        dst.avail_in = (concat.len() - offset) as c_uint;

        let mut out = vec![0u8; expected.len().max(64) + 1024];
        let mut total_out = 0usize;
        loop {
            if total_out == out.len() {
                out.resize(out.len() * 2, 0);
            }
            dst.next_out = unsafe { out.as_mut_ptr().add(total_out) } as *mut c_char;
            dst.avail_out = (out.len() - total_out) as c_uint;
            let before_out = dst.avail_out;
            let rc = unsafe { BZ2_bzDecompress(&mut dst) };
            total_out += (before_out - dst.avail_out) as usize;
            if rc == BZ_STREAM_END {
                break;
            }
            assert_eq!(rc, BZ_OK, "stream {idx} failed with {rc}");
        }
        out.truncate(total_out);
        assert_eq!(&out[..], *expected, "payload mismatch on stream {idx}");
        let consumed = (concat.len() - offset) - dst.avail_in as usize;
        offset += consumed;
        assert_eq!(unsafe { BZ2_bzDecompressEnd(&mut dst) }, BZ_OK);
    }
    assert_eq!(&concat[offset..], trailing, "trailing unconsumed bytes mismatch");
}

#[test]
fn test_concatenated_multi_stream_decompression() {
    let p1 = gen_mixed_bytes(45_000, 101);
    let p2 = gen_mixed_bytes(180_000, 202);
    let p3 = gen_mixed_bytes(1_050_000, 303);
    let trailer = b"TRAILING_UNCONSUMED_BYTES_1234";

    let c1 = ffi_compress(&p1, 1);
    let c2 = ffi_compress(&p2, 5);
    let c3 = ffi_compress(&p3, 9);

    // 2 concatenated streams
    let mut concat2 = Vec::with_capacity(c1.len() + c2.len());
    concat2.extend_from_slice(&c1);
    concat2.extend_from_slice(&c2);
    decompress_concatenated(&concat2, &[&p1, &p2], &[]);

    // 3 concatenated streams + trailing bytes
    let mut concat3 = Vec::with_capacity(c1.len() + c2.len() + c3.len() + trailer.len());
    concat3.extend_from_slice(&c1);
    concat3.extend_from_slice(&c2);
    concat3.extend_from_slice(&c3);
    concat3.extend_from_slice(trailer);
    decompress_concatenated(&concat3, &[&p1, &p2, &p3], trailer);

    // 3 concatenated streams with an empty stream in the middle
    let c_empty = ffi_compress(&[], 9);
    let mut concat_empty = Vec::new();
    concat_empty.extend_from_slice(&c1);
    concat_empty.extend_from_slice(&c_empty);
    concat_empty.extend_from_slice(&c2);
    decompress_concatenated(&concat_empty, &[&p1, &[], &p2], &[]);
}

#[test]
fn test_bz_flush_mid_stream_roundtrip() {
    let chunk1 = gen_mixed_bytes(120_000, 0xAAAA_BBBB_CCCC_DDDD);
    let chunk2 = gen_mixed_bytes(120_000, 0x1111_2222_3333_4444);

    let mut cst = zeroed_stream();
    assert_eq!(unsafe { BZ2_bzCompressInit(&mut cst, 1, 0, 0) }, BZ_OK);

    let mut out = vec![0u8; chunk1.len() + chunk2.len() + 65_536];
    let mut out_pos = 0usize;

    cst.next_in = chunk1.as_ptr() as *mut c_char;
    cst.avail_in = chunk1.len() as c_uint;
    while cst.avail_in > 0 {
        cst.next_out = unsafe { out.as_mut_ptr().add(out_pos) } as *mut c_char;
        cst.avail_out = (out.len() - out_pos) as c_uint;
        let before = cst.avail_out;
        assert_eq!(unsafe { BZ2_bzCompress(&mut cst, BZ_RUN) }, BZ_RUN_OK);
        out_pos += (before - cst.avail_out) as usize;
    }

    loop {
        cst.next_out = unsafe { out.as_mut_ptr().add(out_pos) } as *mut c_char;
        cst.avail_out = (out.len() - out_pos) as c_uint;
        let before = cst.avail_out;
        let rc = unsafe { BZ2_bzCompress(&mut cst, BZ_FLUSH) };
        out_pos += (before - cst.avail_out) as usize;
        if rc == BZ_RUN_OK {
            break;
        }
        assert_eq!(rc, BZ_FLUSH_OK);
    }
    assert!(out_pos > 4, "BZ_FLUSH should emit flushed block bytes");

    cst.next_in = chunk2.as_ptr() as *mut c_char;
    cst.avail_in = chunk2.len() as c_uint;
    while cst.avail_in > 0 {
        cst.next_out = unsafe { out.as_mut_ptr().add(out_pos) } as *mut c_char;
        cst.avail_out = (out.len() - out_pos) as c_uint;
        let before = cst.avail_out;
        assert_eq!(unsafe { BZ2_bzCompress(&mut cst, BZ_RUN) }, BZ_RUN_OK);
        out_pos += (before - cst.avail_out) as usize;
    }

    loop {
        cst.next_out = unsafe { out.as_mut_ptr().add(out_pos) } as *mut c_char;
        cst.avail_out = (out.len() - out_pos) as c_uint;
        let before = cst.avail_out;
        let rc = unsafe { BZ2_bzCompress(&mut cst, BZ_FINISH) };
        out_pos += (before - cst.avail_out) as usize;
        if rc == BZ_STREAM_END {
            break;
        }
        assert_eq!(rc, BZ_FINISH_OK);
    }
    assert_eq!(unsafe { BZ2_bzCompressEnd(&mut cst) }, BZ_OK);
    out.truncate(out_pos);

    let mut expected = Vec::with_capacity(chunk1.len() + chunk2.len());
    expected.extend_from_slice(&chunk1);
    expected.extend_from_slice(&chunk2);
    let decomp = ffi_decompress(&out, expected.len()).expect("decompress flushed stream");
    assert_eq!(decomp, expected);
}

#[test]
fn test_error_codes_crc_magic_truncated() {
    let input = gen_mixed_bytes(16_384, 777);
    let valid = ffi_compress(&input, 1);

    // Corrupted CRC
    let mut bad_crc = valid.clone();
    let last = bad_crc.len() - 1;
    bad_crc[last] ^= 0xFF;
    assert_eq!(ffi_decompress(&bad_crc, input.len()), Err(BZ_DATA_ERROR));

    // Bad header magic
    assert_eq!(
        ffi_decompress(b"NOT_BZIP2_MAGIC_123456", 256),
        Err(BZ_DATA_ERROR_MAGIC)
    );
    assert_eq!(
        ffi_decompress(b"BZh0\x17\x72\x45\x38\x50\x90\x00\x00\x00\x00", 256),
        Err(BZ_DATA_ERROR_MAGIC)
    );

    // Truncated stream in BuffToBuffDecompress
    let truncated = &valid[..valid.len() - 5];
    assert_eq!(
        ffi_decompress(truncated, input.len()),
        Err(BZ_UNEXPECTED_EOF)
    );
    assert_eq!(ffi_decompress(b"BZh9", 256), Err(BZ_UNEXPECTED_EOF));
}

#[test]
fn test_crafted_false_positive_magic_payloads() {
    let block_magic_bytes = BLOCK_MAGIC.to_be_bytes(); // [0x00, 0x00, 0x31, 0x41, 0x59, 0x26, 0x53, 0x59]
    let eos_magic_bytes = EOS_MAGIC.to_be_bytes(); // [0x00, 0x00, 0x17, 0x72, 0x45, 0x38, 0x50, 0x90]
    let bmagic6 = &block_magic_bytes[2..];
    let emagic6 = &eos_magic_bytes[2..];

    let mut payload = Vec::with_capacity(1_300_000);
    let mut seed = 0x5555_6666_7777_8888u64;
    while payload.len() < 1_250_000 {
        for _ in 0..8 {
            payload.extend_from_slice(bmagic6);
            payload.extend_from_slice(emagic6);
        }
        payload.extend_from_slice(&gen_random_bytes(512, splitmix64(&mut seed)));
        payload.extend_from_slice(b"false_positive_magic_marker_section\n");
    }

    // Round-trip via FFI
    let comp = ffi_compress(&payload, 1);
    let decomp = ffi_decompress(&comp, payload.len()).expect("FFI roundtrip with magic bytes");
    assert_eq!(decomp, payload);

    // Round-trip via multi-threaded pipeline
    let pcomp = run_pipeline_compress(&payload, 1, 4);
    let pdecomp = run_pipeline_decompress(&pcomp, 4);
    assert_eq!(pdecomp, payload);

    // Verify trailing false-positive magic bytes after EOS do not corrupt stream boundary
    let mut with_trailer = comp.clone();
    with_trailer.extend_from_slice(bmagic6);
    with_trailer.extend_from_slice(emagic6);
    decompress_concatenated(&with_trailer, &[&payload], &[bmagic6, emagic6].concat());

    // Verify StreamScanner detects bit-unaligned 48-bit magic patterns
    let scanner = StreamScanner::new();
    for shift in 0..8usize {
        let mut buf = vec![0u8; 32];
        let val = BLOCK_MAGIC << (16 - shift);
        let bytes = val.to_be_bytes();
        for (i, &b) in bytes.iter().enumerate() {
            buf[4 + i] |= b;
        }
        let matches = scanner.scan_all(&buf);
        assert!(
            matches
                .iter()
                .any(|m| m.kind == MagicKind::Block && m.bit_offset == 32 + shift),
            "StreamScanner missed Block magic at bit shift {shift}: {matches:?}"
        );
    }
}

#[test]
fn test_reentrancy_8_concurrent_threads() {
    let mut handles = Vec::new();
    for tid in 0..8u64 {
        handles.push(thread::spawn(move || {
            let payload = gen_mixed_bytes(450_000 + (tid as usize) * 13_337, 0x9000 + tid);
            let comp = ffi_compress(&payload, ((tid % 9) + 1) as c_int);
            let decomp = ffi_decompress(&comp, payload.len()).expect("thread ffi decompress");
            assert_eq!(decomp, payload, "thread {tid} BuffToBuff mismatch");

            // Also run streaming compress + decompress concurrently
            let mut cst = zeroed_stream();
            assert_eq!(unsafe { BZ2_bzCompressInit(&mut cst, 2, 0, 0) }, BZ_OK);
            let mut stream_comp = vec![0u8; payload.len() + payload.len() / 50 + 4096];
            cst.next_in = payload.as_ptr() as *mut c_char;
            cst.avail_in = payload.len() as c_uint;
            cst.next_out = stream_comp.as_mut_ptr() as *mut c_char;
            cst.avail_out = stream_comp.len() as c_uint;
            assert_eq!(unsafe { BZ2_bzCompress(&mut cst, BZ_RUN) }, BZ_RUN_OK);
            loop {
                let rc = unsafe { BZ2_bzCompress(&mut cst, BZ_FINISH) };
                if rc == BZ_STREAM_END {
                    break;
                }
                assert_eq!(rc, BZ_FINISH_OK);
            }
            let comp_len = cst.total_out_lo32 as usize;
            assert_eq!(unsafe { BZ2_bzCompressEnd(&mut cst) }, BZ_OK);
            stream_comp.truncate(comp_len);

            let stream_decomp =
                ffi_decompress(&stream_comp, payload.len()).expect("thread stream decompress");
            assert_eq!(stream_decomp, payload, "thread {tid} streaming mismatch");
        }));
    }

    for h in handles {
        h.join().expect("worker thread panicked");
    }
}

fn current_os_thread_count() -> Option<usize> {
    #[cfg(target_os = "linux")]
    {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("Threads:") {
                return rest.trim().parse::<usize>().ok();
            }
        }
        None
    }

    #[cfg(target_os = "windows")]
    {
        #[repr(C)]
        struct ThreadEntry32 {
            dw_size: u32,
            cnt_usage: u32,
            th32_thread_id: u32,
            th32_owner_process_id: u32,
            tp_base_pri: i32,
            tp_delta_pri: i32,
            dw_flags: u32,
        }
        const TH32CS_SNAPTHREAD: u32 = 0x0000_0004;
        extern "system" {
            fn GetCurrentProcessId() -> u32;
            fn CreateToolhelp32Snapshot(dw_flags: u32, th32_process_id: u32) -> isize;
            fn Thread32First(h_snapshot: isize, lpte: *mut ThreadEntry32) -> i32;
            fn Thread32Next(h_snapshot: isize, lpte: *mut ThreadEntry32) -> i32;
            fn CloseHandle(h_object: isize) -> i32;
        }
        unsafe {
            let pid = GetCurrentProcessId();
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
            if snap == -1 {
                return None;
            }
            let mut entry = ThreadEntry32 {
                dw_size: core::mem::size_of::<ThreadEntry32>() as u32,
                cnt_usage: 0,
                th32_thread_id: 0,
                th32_owner_process_id: 0,
                tp_base_pri: 0,
                tp_delta_pri: 0,
                dw_flags: 0,
            };
            let mut count = 0usize;
            if Thread32First(snap, &mut entry) != 0 {
                loop {
                    if entry.th32_owner_process_id == pid {
                        count += 1;
                    }
                    entry.dw_size = core::mem::size_of::<ThreadEntry32>() as u32;
                    if Thread32Next(snap, &mut entry) == 0 {
                        break;
                    }
                }
            }
            CloseHandle(snap);
            Some(count)
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        None
    }
}

#[test]
fn test_leak_and_lifecycle_stress_500_cycles() {
    let payload = gen_mixed_bytes(32_768, 0xFACE_B00C);
    let mut comp_buf = vec![0u8; payload.len() + 4096];
    let mut decomp_buf = vec![0u8; payload.len() + 1024];

    let run_one_cycle = |comp_out: &mut [u8], decomp_out: &mut [u8]| {
        let mut cst = zeroed_stream();
        assert_eq!(unsafe { BZ2_bzCompressInit(&mut cst, 1, 0, 0) }, BZ_OK);
        cst.next_in = payload.as_ptr() as *mut c_char;
        cst.avail_in = payload.len() as c_uint;
        cst.next_out = comp_out.as_mut_ptr() as *mut c_char;
        cst.avail_out = comp_out.len() as c_uint;
        assert_eq!(unsafe { BZ2_bzCompress(&mut cst, BZ_RUN) }, BZ_RUN_OK);
        loop {
            let rc = unsafe { BZ2_bzCompress(&mut cst, BZ_FINISH) };
            if rc == BZ_STREAM_END {
                break;
            }
            assert_eq!(rc, BZ_FINISH_OK);
        }
        let comp_len = cst.total_out_lo32 as usize;
        assert_eq!(unsafe { BZ2_bzCompressEnd(&mut cst) }, BZ_OK);

        let mut dst = zeroed_stream();
        assert_eq!(unsafe { BZ2_bzDecompressInit(&mut dst, 0, 0) }, BZ_OK);
        dst.next_in = comp_out.as_ptr() as *mut c_char;
        dst.avail_in = comp_len as c_uint;
        dst.next_out = decomp_out.as_mut_ptr() as *mut c_char;
        dst.avail_out = decomp_out.len() as c_uint;
        assert_eq!(unsafe { BZ2_bzDecompress(&mut dst) }, BZ_STREAM_END);
        assert_eq!(dst.total_out_lo32 as usize, payload.len());
        assert_eq!(unsafe { BZ2_bzDecompressEnd(&mut dst) }, BZ_OK);
    };

    // Warm up any lazy pools before recording baseline thread count.
    for _ in 0..5 {
        run_one_cycle(&mut comp_buf, &mut decomp_buf);
    }
    let baseline_threads = current_os_thread_count();

    for _ in 0..500 {
        run_one_cycle(&mut comp_buf, &mut decomp_buf);
    }

    let after_threads = current_os_thread_count();
    if let (Some(before), Some(after)) = (baseline_threads, after_threads) {
        // Allow small variance from concurrent cargo test runner threads, but never O(500) leaks.
        assert!(
            after <= before + 16,
            "OS thread count grew excessively across 500 cycles: before={before}, after={after}"
        );
    }
}

#[test]
fn test_single_thread_vs_multithread_equivalence() {
    let input = gen_mixed_bytes(2_200_000, 0x7777_8888_9999_AAAA);

    let c1 = run_pipeline_compress(&input, 9, 1);
    let c4 = run_pipeline_compress(&input, 9, 4);

    // Cross-decompress between 1 thread and 4 threads
    assert_eq!(run_pipeline_decompress(&c1, 1), input);
    assert_eq!(run_pipeline_decompress(&c1, 4), input);
    assert_eq!(run_pipeline_decompress(&c4, 1), input);
    assert_eq!(run_pipeline_decompress(&c4, 4), input);

    // Verify buffer APIs as well
    let mut bcomp = vec![0u8; input.len() + input.len() / 50 + 4096];
    let clen = compress_buffer(&input, &mut bcomp, 9, 0, 0).expect("compress_buffer");
    bcomp.truncate(clen);
    let mut bdecomp = vec![0u8; input.len()];
    let dlen = decompress_buffer(&bcomp, &mut bdecomp, false, 0).expect("decompress_buffer");
    assert_eq!(dlen, input.len());
    assert_eq!(bdecomp, input);

    // Verify PARABZ2_THREADS=1 in an isolated child process without mutating parent env
    let exe = std::env::current_exe().expect("current_exe");
    let output = std::process::Command::new(exe)
        .arg("--exact")
        .arg("parabz2_threads_env_1_subprocess")
        .arg("--ignored")
        .env("PARABZ2_THREADS", "1")
        .output()
        .expect("spawn subprocess for PARABZ2_THREADS=1");
    assert!(
        output.status.success(),
        "PARABZ2_THREADS=1 subprocess failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
#[ignore]
fn parabz2_threads_env_1_subprocess() {
    assert_eq!(configured_threads(), 1);
    let input = gen_mixed_bytes(1_500_000, 0x3141_5926_5359);
    let comp = ffi_compress(&input, 9);
    let decomp = ffi_decompress(&comp, input.len()).expect("PARABZ2_THREADS=1 roundtrip");
    assert_eq!(decomp, input);
}

#[test]
fn test_streaming_memory_bounded_50mb() {
    // Stream >= 50 MiB (52 MiB mixed compressible + random binary) in 64 KiB chunks
    // through both ParallelCompressor and ParallelDecompressor, asserting bounded
    // in-flight and sliding-window memory on every single chunk iteration.
    let total_raw: usize = 52 * 1024 * 1024;
    let chunk_size: usize = 64 * 1024;
    let threads = configured_threads().clamp(2, 8);

    // Deterministic 1 MiB mixed template chunk (~65% compressible + ~35% incompressible)
    let text_part =
        b"parabz2 bounded streaming memory verification line with structured fields and CRC checks.\n";
    let mut template = Vec::with_capacity(1024 * 1024);
    while template.len() < 650 * 1024 {
        template.extend_from_slice(text_part);
    }
    template.truncate(650 * 1024);
    let rand_tail = gen_random_bytes(1024 * 1024 - 650 * 1024, 0xFEED_FACE_1234_5678);
    template.extend_from_slice(&rand_tail);

    let max_comp_staged = bz2::codec::max_raw_block_size(9);
    let mut comp = ParallelCompressor::new(9, 0, 0, threads).expect("comp init");
    let mut decomp = ParallelDecompressor::new(0, false, threads).expect("decomp init");

    let mut comp_out_scratch = vec![0u8; chunk_size];
    let mut decomp_out_scratch = vec![0u8; chunk_size];
    let mut in_chunk = vec![0u8; chunk_size];

    let mut expected_hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut observed_hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut total_fed = 0usize;
    let mut total_decomp_out = 0usize;

    let mut peak_comp_in = 0usize;
    let mut peak_decomp_in = 0usize;
    let mut peak_decomp_out = 0usize;
    let mut peak_decomp_matches = 0usize;
    let mut decomp_done = false;

    let fnv_mix = |h: &mut u64, bytes: &[u8]| {
        for &b in bytes {
            *h ^= b as u64;
            *h = h.wrapping_mul(0x0100_0000_01b3);
        }
    };

    let mut feed_to_decomp = |comp_bytes: &[u8], decomp: &mut ParallelDecompressor| {
        let mut slice = comp_bytes;
        while !slice.is_empty() {
            let (c, w, status) = decomp.process(slice, &mut decomp_out_scratch);
            assert!(
                matches!(status, StreamStatus::Ok | StreamStatus::StreamEnd),
                "unexpected decomp status: {status:?}"
            );
            fnv_mix(&mut observed_hash, &decomp_out_scratch[..w]);
            total_decomp_out += w;

            assert!(decomp.in_flight_blocks() <= 2 * threads);
            assert!(decomp.buffered_input_bytes() <= (2 * threads + 4) * 1024 * 1024);
            assert!(decomp.buffered_output_bytes() <= (2 * threads + 2) * 900_000);
            assert!(decomp.pending_matches_len() <= 2 * threads + 32);

            peak_decomp_in = peak_decomp_in.max(decomp.buffered_input_bytes());
            peak_decomp_out = peak_decomp_out.max(decomp.buffered_output_bytes());
            peak_decomp_matches = peak_decomp_matches.max(decomp.pending_matches_len());

            slice = &slice[c..];
            if c == 0 && w == 0 {
                panic!("stalled feeding decompressor");
            }
            if status == StreamStatus::StreamEnd {
                decomp_done = true;
                break;
            }
        }
    };

    let mut chunk_idx = 0u64;
    while total_fed < total_raw {
        let len = (total_raw - total_fed).min(chunk_size);
        let tpl_off = total_fed % template.len();
        let first = (template.len() - tpl_off).min(len);
        in_chunk[..first].copy_from_slice(&template[tpl_off..tpl_off + first]);
        if first < len {
            in_chunk[first..len].copy_from_slice(&template[..len - first]);
        }
        // Perturb first 8 bytes per chunk so blocks aren't identical
        in_chunk[..8].copy_from_slice(&chunk_idx.to_le_bytes());
        chunk_idx += 1;

        fnv_mix(&mut expected_hash, &in_chunk[..len]);
        total_fed += len;

        let mut slice = &in_chunk[..len];
        while !slice.is_empty() {
            let (c, w, status) = comp.process(slice, &mut comp_out_scratch, CompressAction::Run);
            assert_eq!(status, StreamStatus::RunOk);
            assert!(comp.in_flight_blocks() <= 2 * threads);
            assert!(comp.buffered_input_bytes() <= max_comp_staged);
            peak_comp_in = peak_comp_in.max(comp.buffered_input_bytes());

            if w > 0 {
                feed_to_decomp(&comp_out_scratch[..w], &mut decomp);
            }
            slice = &slice[c..];
            if c == 0 && w == 0 {
                panic!("stalled during bounded streaming compress");
            }
        }
    }

    loop {
        let (_, w, status) = comp.process(&[], &mut comp_out_scratch, CompressAction::Finish);
        if w > 0 {
            feed_to_decomp(&comp_out_scratch[..w], &mut decomp);
        }
        match status {
            StreamStatus::FinishOk => continue,
            StreamStatus::StreamEnd => break,
            other => panic!("unexpected finish status: {other:?}"),
        }
    }

    if !decomp_done {
        loop {
            let (_, w, status) = decomp.process(&[], &mut decomp_out_scratch);
            fnv_mix(&mut observed_hash, &decomp_out_scratch[..w]);
            total_decomp_out += w;
            if status == StreamStatus::StreamEnd {
                break;
            }
            assert_eq!(status, StreamStatus::Ok);
            assert!(w > 0, "stalled draining final decompressed output");
        }
    }

    assert_eq!(total_decomp_out, total_raw);
    assert_eq!(observed_hash, expected_hash);
    assert!(peak_comp_in <= max_comp_staged);
    assert!(peak_decomp_in <= (2 * threads + 4) * 1024 * 1024);
    assert!(peak_decomp_out <= (2 * threads + 2) * 900_000);
    assert!(peak_decomp_matches <= 2 * threads + 32);
}

#[test]
fn test_cpython_bz2_decompressor_avail_in_invariant() {
    // Reproduces CPython Modules/_bz2module.c BZ2Decompressor.decompress() behavior:
    // if BZ2_bzDecompress returns BZ_OK with avail_in == 0, CPython stops and sets eof=False.
    let mut raw = Vec::with_capacity(3_300_000);
    for _ in 0..100_000 {
        raw.extend_from_slice(b"parabz2 python3 LD_PRELOAD check\n");
    }
    let comp = ffi_compress(&raw, 9);

    let mut strm = zeroed_stream();
    assert_eq!(
        unsafe { bz2::BZ2_bzDecompressInit(&mut strm, 0, 0) },
        bz2::BZ_OK
    );

    let mut out_chunk = vec![0u8; 32 * 1024];
    let mut out_all = Vec::with_capacity(raw.len());
    strm.next_in = comp.as_ptr() as *mut c_char;
    strm.avail_in = comp.len() as c_uint;

    loop {
        strm.next_out = out_chunk.as_mut_ptr() as *mut c_char;
        strm.avail_out = out_chunk.len() as c_uint;
        let rc = unsafe { bz2::BZ2_bzDecompress(&mut strm) };
        let wrote = out_chunk.len() - strm.avail_out as usize;
        out_all.extend_from_slice(&out_chunk[..wrote]);
        if rc == bz2::BZ_STREAM_END {
            assert_eq!(strm.avail_in, 0);
            break;
        }
        assert_eq!(rc, bz2::BZ_OK);
        assert!(
            strm.avail_in > 0,
            "BZ2_bzDecompress consumed all input before BZ_STREAM_END (breaks CPython _bz2)"
        );
    }

    assert_eq!(
        unsafe { bz2::BZ2_bzDecompressEnd(&mut strm) },
        bz2::BZ_OK
    );
    assert_eq!(out_all, raw);
}
