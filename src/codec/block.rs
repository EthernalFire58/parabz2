use std::cell::RefCell;

use crate::codec::{CodecError, CompressedBlock, BLOCK_MAGIC, EOS_MAGIC};
use crate::ffi::types::{
    BZ_DATA_ERROR, BZ_DATA_ERROR_MAGIC, BZ_MEM_ERROR, BZ_PARAM_ERROR, BZ_UNEXPECTED_EOF,
};

thread_local! {
    static COMP_SCRATCH: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

fn map_sys_error(code: i32) -> CodecError {
    match code {
        BZ_DATA_ERROR => CodecError::DataError,
        BZ_DATA_ERROR_MAGIC => CodecError::InvalidHeader,
        BZ_UNEXPECTED_EOF => CodecError::UnexpectedEof,
        BZ_MEM_ERROR => CodecError::MemoryError,
        _ => CodecError::InternalError(code),
    }
}

/// Compresses a single raw block using `libbz2-rs-sys` and strips the stream header
/// and EOS trailer, returning the bit-exact block payload, bit length, and block CRC.
pub fn compress_single_block(
    input: &[u8],
    block_size_100k: u8,
    work_factor: i32,
) -> Result<CompressedBlock, CodecError> {
    if !(1..=9).contains(&block_size_100k) {
        return Err(CodecError::InvalidBlockSize(block_size_100k));
    }
    if input.is_empty() || input.len() > u32::MAX as usize {
        return Err(CodecError::DataError);
    }

    COMP_SCRATCH.with(|cell| {
        let mut stream = cell.borrow_mut();
        crate::ffi::sys_codec::sys_compress_buffer_into_vec(
            input,
            block_size_100k,
            work_factor,
            &mut stream,
        )
        .map_err(|code| {
            if code == BZ_PARAM_ERROR {
                CodecError::InvalidBlockSize(block_size_100k)
            } else {
                map_sys_error(code)
            }
        })?;

        if stream.len() < 24 {
            return Err(CodecError::DataError);
        }
        if &stream[0..3] != b"BZh" || stream[3] != b'0' + block_size_100k {
            return Err(CodecError::InvalidHeader);
        }
        let block_magic_bytes = BLOCK_MAGIC.to_be_bytes();
        if stream[4..10] != block_magic_bytes[2..8] {
            return Err(CodecError::DataError);
        }

        let block_crc = u32::from_be_bytes(stream[10..14].try_into().unwrap());

        let n = stream.len();
        let mut tail_buf = [0u8; 16];
        tail_buf[5..16].copy_from_slice(&stream[n - 11..n]);
        let tail_val = u128::from_be_bytes(tail_buf);

        let expected_80 = ((EOS_MAGIC as u128) << 32) | (block_crc as u128);
        let mask_80 = (1u128 << 80) - 1;
        let last_byte = stream[n - 1];

        let mut found_pad = None;
        for pad in 0..=7usize {
            let pad_mask = (1u8 << pad) - 1;
            if (last_byte & pad_mask) != 0 {
                continue;
            }
            if ((tail_val >> pad) & mask_80) == expected_80 {
                found_pad = Some(pad);
                break;
            }
        }

        let pad = found_pad.ok_or(CodecError::DataError)?;
        let total_bits = stream.len() * 8;
        if total_bits < pad + 80 + 32 {
            return Err(CodecError::DataError);
        }

        let block_bit_len = total_bits - pad - 80 - 32;
        let byte_len = block_bit_len.div_ceil(8);
        let mut bit_bytes = stream[4..4 + byte_len].to_vec();
        let rem = block_bit_len % 8;
        if rem > 0 {
            if let Some(last) = bit_bytes.last_mut() {
                *last &= 0xFFu8 << (8 - rem);
            }
        }

        Ok(CompressedBlock {
            bit_bytes,
            bit_len: block_bit_len,
            block_crc,
        })
    })
}

/// Decompresses a standalone single-block bzip2 mini-stream into `out` and verifies that all
/// bytes of `mini_stream` were consumed (rejecting false embedded EOS splits).
pub fn decompress_single_block_into(
    mini_stream: &[u8],
    small: bool,
    out: &mut Vec<u8>,
) -> Result<(), CodecError> {
    let consumed = crate::ffi::sys_codec::sys_decompress_buffer_into_vec(
        mini_stream,
        out,
        900_000,
        small,
    )
    .map_err(map_sys_error)?;

    if consumed != mini_stream.len() {
        return Err(CodecError::DataError);
    }

    Ok(())
}

/// Decompresses a standalone single-block bzip2 mini-stream and verifies that all
/// bytes of `mini_stream` were consumed (rejecting false embedded EOS splits).
pub fn decompress_single_block(mini_stream: &[u8], small: bool) -> Result<Vec<u8>, CodecError> {
    let mut out = Vec::new();
    decompress_single_block_into(mini_stream, small, &mut out)?;
    Ok(out)
}
