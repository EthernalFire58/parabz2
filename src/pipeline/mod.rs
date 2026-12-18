#![forbid(unsafe_code)]

pub mod compress;
pub mod decompress;
pub mod pool;

pub use compress::{compress_buffer, ParallelCompressor};
pub use decompress::{decompress_buffer, ParallelDecompressor};
pub use pool::configured_threads;

use crate::codec::CodecError;
use crate::ffi::types::{
    BZ_CONFIG_ERROR, BZ_DATA_ERROR, BZ_DATA_ERROR_MAGIC, BZ_FINISH_OK, BZ_FLUSH_OK, BZ_MEM_ERROR,
    BZ_OK, BZ_OUTBUFF_FULL, BZ_PARAM_ERROR, BZ_RUN_OK, BZ_SEQUENCE_ERROR, BZ_STREAM_END,
    BZ_UNEXPECTED_EOF,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompressAction {
    Run = 0,
    Flush = 1,
    Finish = 2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamStatus {
    Ok,
    RunOk,
    FlushOk,
    FinishOk,
    StreamEnd,
    SequenceError,
    ParamError,
    MemError,
    DataError,
    DataErrorMagic,
    UnexpectedEof,
    OutbuffFull,
    ConfigError,
}

impl StreamStatus {
    pub fn code(self) -> i32 {
        match self {
            StreamStatus::Ok => BZ_OK,
            StreamStatus::RunOk => BZ_RUN_OK,
            StreamStatus::FlushOk => BZ_FLUSH_OK,
            StreamStatus::FinishOk => BZ_FINISH_OK,
            StreamStatus::StreamEnd => BZ_STREAM_END,
            StreamStatus::SequenceError => BZ_SEQUENCE_ERROR,
            StreamStatus::ParamError => BZ_PARAM_ERROR,
            StreamStatus::MemError => BZ_MEM_ERROR,
            StreamStatus::DataError => BZ_DATA_ERROR,
            StreamStatus::DataErrorMagic => BZ_DATA_ERROR_MAGIC,
            StreamStatus::UnexpectedEof => BZ_UNEXPECTED_EOF,
            StreamStatus::OutbuffFull => BZ_OUTBUFF_FULL,
            StreamStatus::ConfigError => BZ_CONFIG_ERROR,
        }
    }

    pub fn from_code(code: i32) -> Self {
        match code {
            BZ_OK => StreamStatus::Ok,
            BZ_RUN_OK => StreamStatus::RunOk,
            BZ_FLUSH_OK => StreamStatus::FlushOk,
            BZ_FINISH_OK => StreamStatus::FinishOk,
            BZ_STREAM_END => StreamStatus::StreamEnd,
            BZ_SEQUENCE_ERROR => StreamStatus::SequenceError,
            BZ_PARAM_ERROR => StreamStatus::ParamError,
            BZ_MEM_ERROR => StreamStatus::MemError,
            BZ_DATA_ERROR => StreamStatus::DataError,
            BZ_DATA_ERROR_MAGIC => StreamStatus::DataErrorMagic,
            BZ_UNEXPECTED_EOF => StreamStatus::UnexpectedEof,
            BZ_OUTBUFF_FULL => StreamStatus::OutbuffFull,
            _ => StreamStatus::ConfigError,
        }
    }
}

pub(crate) fn codec_error_to_status(err: CodecError) -> StreamStatus {
    match err {
        CodecError::InvalidBlockSize(_) => StreamStatus::ParamError,
        CodecError::InvalidHeader => StreamStatus::DataErrorMagic,
        CodecError::UnexpectedEof => StreamStatus::UnexpectedEof,
        CodecError::DataError => StreamStatus::DataError,
        CodecError::MemoryError => StreamStatus::MemError,
        CodecError::InternalError(code) => StreamStatus::from_code(code),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::thread;

    use crate::codec::{empty_stream_bytes, BLOCK_MAGIC, EOS_MAGIC};
    use crate::ffi::sys_codec::{sys_compress_buffer, sys_decompress_buffer};

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn make_pseudo_random(len: usize, seed: u64) -> Vec<u8> {
        let mut x = seed | 1;
        let mut out = Vec::with_capacity(len);
        for i in 0..len {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            // Mix compressible runs with entropy so block sizes are nontrivial.
            if (i % 17) < 4 {
                out.push(b'A' + ((i / 17) % 26) as u8);
            } else {
                out.push((x >> 24) as u8);
            }
        }
        out
    }

    fn stream_compress_with(
        data: &[u8],
        block_size_100k: u8,
        threads: usize,
        in_chunk: usize,
        out_chunk: usize,
        use_flush: bool,
    ) -> Vec<u8> {
        let mut comp = ParallelCompressor::new(block_size_100k, 0, 30, threads).unwrap();
        let mut out = Vec::new();
        let mut scratch = vec![0u8; out_chunk.max(1)];
        let mut pos = 0usize;

        while pos < data.len() {
            let end = (pos + in_chunk.max(1)).min(data.len());
            let mut slice = &data[pos..end];
            while !slice.is_empty() {
                let (consumed, written, status) =
                    comp.process(slice, &mut scratch, CompressAction::Run);
                assert_eq!(status, StreamStatus::RunOk);
                out.extend_from_slice(&scratch[..written]);
                slice = &slice[consumed..];
                if consumed == 0 && written == 0 {
                    panic!("stalled during BZ_RUN");
                }
            }
            pos = end;

            if use_flush && pos < data.len() && pos.is_multiple_of(in_chunk.max(1) * 4) {
                loop {
                    let (_, written, status) =
                        comp.process(&[], &mut scratch, CompressAction::Flush);
                    out.extend_from_slice(&scratch[..written]);
                    match status {
                        StreamStatus::FlushOk => continue,
                        StreamStatus::RunOk => break,
                        other => panic!("unexpected status during BZ_FLUSH: {other:?}"),
                    }
                }
            }
        }

        loop {
            let (_, written, status) = comp.process(&[], &mut scratch, CompressAction::Finish);
            out.extend_from_slice(&scratch[..written]);
            match status {
                StreamStatus::FinishOk => continue,
                StreamStatus::StreamEnd => break,
                other => panic!("unexpected status during BZ_FINISH: {other:?}"),
            }
        }

        out
    }

    fn stream_decompress_with(
        compressed: &[u8],
        threads: usize,
        in_chunk: usize,
        out_chunk: usize,
    ) -> (Vec<u8>, usize) {
        let mut decomp = ParallelDecompressor::new(0, false, threads).unwrap();
        let mut out = Vec::new();
        let mut scratch = vec![0u8; out_chunk.max(1)];
        let mut pos = 0usize;

        loop {
            let end = (pos + in_chunk.max(1)).min(compressed.len());
            let (consumed, written, status) =
                decomp.process(&compressed[pos..end], &mut scratch);
            pos += consumed;
            out.extend_from_slice(&scratch[..written]);

            match status {
                StreamStatus::Ok => {
                    if pos == compressed.len() && consumed == 0 && written == 0 {
                        panic!("unexpected EOF while streaming decompress");
                    }
                }
                StreamStatus::StreamEnd => return (out, pos),
                other => panic!("unexpected decompress status: {other:?}"),
            }
        }
    }

    #[test]
    fn configured_threads_honors_env_var() {
        let _guard = ENV_LOCK.lock().unwrap();
        let prev = std::env::var_os("PARABZ2_THREADS");

        std::env::set_var("PARABZ2_THREADS", "1");
        assert_eq!(configured_threads(), 1);

        std::env::set_var("PARABZ2_THREADS", " 6 ");
        assert_eq!(configured_threads(), 6);

        std::env::set_var("PARABZ2_THREADS", "0");
        assert_eq!(configured_threads(), num_cpus::get_physical().max(1));

        std::env::set_var("PARABZ2_THREADS", "invalid");
        assert_eq!(configured_threads(), num_cpus::get_physical().max(1));

        std::env::remove_var("PARABZ2_THREADS");
        assert_eq!(configured_threads(), num_cpus::get_physical().max(1));

        match prev {
            Some(v) => std::env::set_var("PARABZ2_THREADS", v),
            None => std::env::remove_var("PARABZ2_THREADS"),
        }
    }

    #[test]
    fn pool_handles_many_tasks_without_leaks() {
        let (tx, rx) = crossbeam_channel::unbounded();
        for i in 0..500usize {
            let tx = tx.clone();
            pool::spawn_task(move || {
                let _ = tx.send(i * 2);
            });
        }
        drop(tx);
        let sum: usize = rx.iter().sum();
        assert_eq!(sum, (0..500).map(|i| i * 2).sum::<usize>());
    }

    #[test]
    fn single_thread_streaming_zero_and_one_byte() {
        for payload in [Vec::new(), vec![42u8]] {
            let comp = stream_compress_with(&payload, 1, 1, 1, 1, false);
            let (ref_dec, consumed) = sys_decompress_buffer(&comp, 64, false).unwrap();
            assert_eq!(consumed, comp.len());
            assert_eq!(ref_dec, payload);

            let (dec, dec_consumed) = stream_decompress_with(&comp, 1, 1, 1);
            assert_eq!(dec_consumed, comp.len());
            assert_eq!(dec, payload);
        }
    }

    #[test]
    fn single_thread_buffer_roundtrip_and_errors() {
        let _guard = ENV_LOCK.lock().unwrap();
        let prev = std::env::var_os("PARABZ2_THREADS");
        std::env::set_var("PARABZ2_THREADS", "1");

        let data = make_pseudo_random(180_000, 0xDEAD_BEEF);
        let mut comp_out = vec![0u8; data.len() + 4096];
        let comp_len = compress_buffer(&data, &mut comp_out, 1, 0, 30).unwrap();

        let mut tiny = [0u8; 8];
        assert_eq!(
            compress_buffer(&data, &mut tiny, 1, 0, 30),
            Err(StreamStatus::OutbuffFull)
        );
        assert_eq!(
            compress_buffer(&[], &mut tiny, 1, 0, 30),
            Err(StreamStatus::OutbuffFull)
        );

        let mut dec_out = vec![0u8; data.len()];
        let dec_len = decompress_buffer(&comp_out[..comp_len], &mut dec_out, false, 0).unwrap();
        assert_eq!(dec_len, data.len());
        assert_eq!(dec_out, data);

        let mut too_small_dec = vec![0u8; data.len() - 1];
        assert_eq!(
            decompress_buffer(&comp_out[..comp_len], &mut too_small_dec, false, 0),
            Err(StreamStatus::OutbuffFull)
        );

        assert_eq!(
            decompress_buffer(b"NOPE0123456789", &mut dec_out, false, 0),
            Err(StreamStatus::DataErrorMagic)
        );

        match prev {
            Some(v) => std::env::set_var("PARABZ2_THREADS", v),
            None => std::env::remove_var("PARABZ2_THREADS"),
        }
    }

    #[test]
    fn single_thread_concatenated_streams_preserve_trailing_bytes() {
        let p1 = make_pseudo_random(50_000, 11);
        let p2 = make_pseudo_random(40_000, 22);
        let c1 = sys_compress_buffer(&p1, 1, 30).unwrap();
        let c2 = sys_compress_buffer(&p2, 1, 30).unwrap();

        let mut combined = Vec::with_capacity(c1.len() + c2.len());
        combined.extend_from_slice(&c1);
        combined.extend_from_slice(&c2);

        let (dec1, used1) = stream_decompress_with(&combined, 1, 1024, 512);
        assert_eq!(dec1, p1);
        assert_eq!(used1, c1.len());

        let (dec2, used2) = stream_decompress_with(&combined[used1..], 1, 1024, 512);
        assert_eq!(dec2, p2);
        assert_eq!(used2, c2.len());
    }

    #[test]
    fn multi_thread_zero_and_one_byte_and_flush() {
        let empty = stream_compress_with(&[], 5, 4, 1, 3, false);
        assert_eq!(empty, empty_stream_bytes(5));
        let (dec_empty, used_empty) = stream_decompress_with(&empty, 4, 1, 1);
        assert_eq!(used_empty, 14);
        assert!(dec_empty.is_empty());

        let one = vec![0x7Au8];
        let comp_one = stream_compress_with(&one, 1, 4, 1, 7, false);
        let (ref_dec, _) = sys_decompress_buffer(&comp_one, 16, false).unwrap();
        assert_eq!(ref_dec, one);
        let (dec_one, used_one) = stream_decompress_with(&comp_one, 4, 2, 3);
        assert_eq!(used_one, comp_one.len());
        assert_eq!(dec_one, one);
    }

    #[test]
    fn multi_thread_streaming_multi_block_and_small_buffers() {
        // With blockSize100k=1, max_raw_block_size is ~79,984 bytes -> 400KB produces >= 5 blocks.
        let data = make_pseudo_random(400_000, 0xCAFE_BABE);
        let comp = stream_compress_with(&data, 1, 4, 31_337, 4_096, true);
        let (ref_dec, ref_used) = sys_decompress_buffer(&comp, data.len(), false).unwrap();
        assert_eq!(ref_used, comp.len());
        assert_eq!(ref_dec, data);

        let (par_dec, par_used) = stream_decompress_with(&comp, 4, 7_777, 5_555);
        assert_eq!(par_used, comp.len());
        assert_eq!(par_dec, data);
    }

    #[test]
    fn multi_thread_buffer_roundtrip_and_concatenated_streams() {
        let _guard = ENV_LOCK.lock().unwrap();
        let prev = std::env::var_os("PARABZ2_THREADS");
        std::env::set_var("PARABZ2_THREADS", "4");

        let p1 = make_pseudo_random(350_000, 101);
        let p2 = make_pseudo_random(280_000, 202);

        let mut c1 = vec![0u8; p1.len() + 16_384];
        let c1_len = compress_buffer(&p1, &mut c1, 1, 0, 30).unwrap();
        c1.truncate(c1_len);

        let mut c2 = vec![0u8; p2.len() + 16_384];
        let c2_len = compress_buffer(&p2, &mut c2, 1, 0, 30).unwrap();
        c2.truncate(c2_len);

        let mut dec1 = vec![0u8; p1.len()];
        let dec1_len = decompress_buffer(&c1, &mut dec1, false, 0).unwrap();
        assert_eq!(dec1_len, p1.len());
        assert_eq!(dec1, p1);

        let mut combined = Vec::with_capacity(c1.len() + c2.len());
        combined.extend_from_slice(&c1);
        combined.extend_from_slice(&c2);

        let (s1, used1) = stream_decompress_with(&combined, 4, 65_536, 16_384);
        assert_eq!(used1, c1.len());
        assert_eq!(s1, p1);

        let (s2, used2) = stream_decompress_with(&combined[used1..], 4, 65_536, 16_384);
        assert_eq!(used2, c2.len());
        assert_eq!(s2, p2);

        match prev {
            Some(v) => std::env::set_var("PARABZ2_THREADS", v),
            None => std::env::remove_var("PARABZ2_THREADS"),
        }
    }

    #[test]
    fn multi_thread_false_positive_magic_payload() {
        // Construct an uncompressed payload containing exact 48-bit magic byte patterns
        // and verify compression + parallel decompression succeed identically to reference.
        let mut payload = make_pseudo_random(260_000, 0x9999);
        let block_magic_bytes = BLOCK_MAGIC.to_be_bytes();
        let eos_magic_bytes = EOS_MAGIC.to_be_bytes();
        payload[1000..1006].copy_from_slice(&block_magic_bytes[2..8]);
        payload[120_000..120_006].copy_from_slice(&eos_magic_bytes[2..8]);

        let comp = stream_compress_with(&payload, 1, 4, 65_536, 65_536, false);
        let (ref_dec, _) = sys_decompress_buffer(&comp, payload.len(), false).unwrap();
        assert_eq!(ref_dec, payload);

        let (par_dec, used) = stream_decompress_with(&comp, 4, 32_768, 32_768);
        assert_eq!(used, comp.len());
        assert_eq!(par_dec, payload);
    }

    #[test]
    fn concurrent_independent_streams_across_threads() {
        let handles: Vec<_> = (0..8)
            .map(|tid| {
                thread::spawn(move || {
                    let data = make_pseudo_random(180_000, 1000 + tid as u64);
                    let comp = stream_compress_with(&data, 1, 2, 16_384, 8_192, false);
                    let (dec, used) = stream_decompress_with(&comp, 2, 12_345, 7_777);
                    assert_eq!(used, comp.len());
                    assert_eq!(dec, data);
                })
            })
            .collect();

        for h in handles {
            h.join().unwrap();
        }
    }

    #[test]
    fn sequence_error_and_param_error_checks() {
        assert_eq!(
            ParallelCompressor::new(0, 0, 30, 2).err(),
            Some(StreamStatus::ParamError)
        );
        assert_eq!(
            ParallelCompressor::new(10, 0, 30, 2).err(),
            Some(StreamStatus::ParamError)
        );
        assert_eq!(
            ParallelCompressor::new(1, 0, 251, 2).err(),
            Some(StreamStatus::ParamError)
        );
        assert_eq!(
            ParallelDecompressor::new(-1, false, 2).err(),
            Some(StreamStatus::ParamError)
        );

        let mut comp = ParallelCompressor::new(1, 0, 30, 2).unwrap();
        let mut out = [0u8; 64];
        assert_eq!(
            comp.process(&[], &mut out, CompressAction::Finish).2,
            StreamStatus::StreamEnd
        );
        assert_eq!(
            comp.process(b"more", &mut out, CompressAction::Run).2,
            StreamStatus::SequenceError
        );

        let mut decomp = ParallelDecompressor::new(0, false, 2).unwrap();
        let empty = empty_stream_bytes(1);
        assert_eq!(
            decomp.process(&empty, &mut out).2,
            StreamStatus::StreamEnd
        );
        assert_eq!(
            decomp.process(&empty, &mut out).2,
            StreamStatus::SequenceError
        );
    }

    #[test]
    fn five_hundred_init_process_end_cycles_no_leaks() {
        let sample = make_pseudo_random(2048, 777);
        let mut comp_buf = [0u8; 4096];
        let mut dec_buf = [0u8; 4096];

        for _ in 0..500 {
            let mut comp = ParallelCompressor::new(1, 0, 30, 4).unwrap();
            let (c_in, c_out, st) = comp.process(&sample, &mut comp_buf, CompressAction::Finish);
            assert_eq!(c_in, sample.len());
            assert_eq!(st, StreamStatus::StreamEnd);

            let mut decomp = ParallelDecompressor::new(0, false, 4).unwrap();
            let (d_in, d_out, st2) = decomp.process(&comp_buf[..c_out], &mut dec_buf);
            assert_eq!(d_in, c_out);
            assert_eq!(st2, StreamStatus::StreamEnd);
            assert_eq!(&dec_buf[..d_out], &sample[..]);
        }
    }

    #[test]
    fn zero_output_buffer_does_not_hang() {
        let data = make_pseudo_random(200_000, 31337);
        let comp = stream_compress_with(&data, 1, 2, 65_536, 65_536, false);

        let mut pcomp = ParallelCompressor::new(1, 0, 30, 2).unwrap();
        let (c_in, c_out, c_st) = pcomp.process(&data, &mut [], CompressAction::Run);
        assert_eq!(c_in, 0);
        assert_eq!(c_out, 0);
        assert_eq!(c_st, StreamStatus::RunOk);

        let mut decomp = ParallelDecompressor::new(0, false, 2).unwrap();
        let (d_in, d_out, d_st) = decomp.process(&comp, &mut []);
        assert_eq!(d_out, 0);
        assert_eq!(d_st, StreamStatus::Ok);
        let mut pos = d_in;
        let mut out = Vec::new();
        let mut scratch = vec![0u8; 16_384];
        loop {
            let (c, w, st) = decomp.process(&comp[pos..], &mut scratch);
            pos += c;
            out.extend_from_slice(&scratch[..w]);
            if st == StreamStatus::StreamEnd {
                break;
            }
            assert_eq!(st, StreamStatus::Ok);
        }
        assert_eq!(pos, comp.len());
        assert_eq!(out, data);
    }

    #[test]
    fn corrupted_stream_and_crc_return_data_error() {
        let _guard = ENV_LOCK.lock().unwrap();
        let prev = std::env::var_os("PARABZ2_THREADS");
        std::env::set_var("PARABZ2_THREADS", "4");

        let data = make_pseudo_random(220_000, 5555);
        let mut comp = stream_compress_with(&data, 1, 4, 65_536, 65_536, false);
        // Flip the last byte (inside stored combined CRC at EOS).
        let last = comp.len() - 1;
        comp[last] ^= 0xFF;

        let mut out_buf = vec![0u8; data.len() + 1024];
        assert_eq!(
            decompress_buffer(&comp, &mut out_buf, false, 0),
            Err(StreamStatus::DataError)
        );

        let mut decomp = ParallelDecompressor::new(0, false, 4).unwrap();
        let mut scratch = vec![0u8; 65_536];
        let mut pos = 0usize;
        let mut got_err = None;
        while pos <= comp.len() {
            let (c, _, st) = decomp.process(&comp[pos..], &mut scratch);
            pos += c;
            if st != StreamStatus::Ok {
                got_err = Some(st);
                break;
            }
            if c == 0 && pos == comp.len() {
                break;
            }
        }
        assert_eq!(got_err, Some(StreamStatus::DataError));

        match prev {
            Some(v) => std::env::set_var("PARABZ2_THREADS", v),
            None => std::env::remove_var("PARABZ2_THREADS"),
        }
    }
}
