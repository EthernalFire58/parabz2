#![forbid(unsafe_code)]

pub mod bitstream;
pub mod block;
pub mod scanner;

use std::fmt;

pub use bitstream::{build_single_block_stream, extract_bit_slice, BitStitcher};
pub use block::{compress_single_block, decompress_single_block, decompress_single_block_into};
pub use scanner::StreamScanner;

pub const BLOCK_MAGIC: u64 = 0x3141_5926_5359;
pub const EOS_MAGIC: u64 = 0x1772_4538_5090;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompressedBlock {
    pub bit_bytes: Vec<u8>,
    pub bit_len: usize,
    pub block_crc: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MagicKind {
    Block,
    Eos,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MagicMatch {
    pub bit_offset: usize,
    pub kind: MagicKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodecError {
    InvalidBlockSize(u8),
    InvalidHeader,
    UnexpectedEof,
    DataError,
    MemoryError,
    InternalError(i32),
}

impl fmt::Display for CodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for CodecError {}

pub fn max_raw_block_size(block_size_100k: u8) -> usize {
    let cap = 100_000usize * (block_size_100k.clamp(1, 9) as usize);
    ((cap.saturating_sub(20)) * 4) / 5
}

pub fn update_combined_crc(combined_crc: u32, block_crc: u32) -> u32 {
    combined_crc.rotate_left(1) ^ block_crc
}

pub fn empty_stream_bytes(block_size_100k: u8) -> [u8; 14] {
    [
        b'B',
        b'Z',
        b'h',
        b'0' + block_size_100k.clamp(1, 9),
        0x17,
        0x72,
        0x45,
        0x38,
        0x50,
        0x90,
        0x00,
        0x00,
        0x00,
        0x00,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ffi::sys_codec::{sys_compress_buffer, sys_decompress_buffer};

    fn ref_extract_bits(src: &[u8], start_bit: usize, bit_len: usize) -> Vec<u8> {
        let mut out = vec![0u8; bit_len.div_ceil(8)];
        for j in 0..bit_len {
            let s_idx = start_bit + j;
            let bit = (src[s_idx / 8] >> (7 - (s_idx % 8))) & 1;
            out[j / 8] |= bit << (7 - (j % 8));
        }
        out
    }

    fn write_bits_at(buf: &mut [u8], bit_offset: usize, val: u64, num_bits: usize) {
        for j in 0..num_bits {
            let bit = ((val >> (num_bits - 1 - j)) & 1) as u8;
            let pos = bit_offset + j;
            let byte_idx = pos / 8;
            let shift = 7 - (pos % 8);
            buf[byte_idx] &= !(1u8 << shift);
            buf[byte_idx] |= bit << shift;
        }
    }

    #[test]
    fn test_update_combined_crc_rotation() {
        let mut crc = 0u32;
        crc = update_combined_crc(crc, 0x8000_0001);
        assert_eq!(crc, 0x8000_0001);
        crc = update_combined_crc(crc, 0x0000_0004);
        // 0x8000_0001 rotated left by 1 = 0x0000_0003; ^ 0x0000_0004 = 0x0000_0007
        assert_eq!(crc, 0x0000_0007);
        crc = update_combined_crc(crc, 0x1234_5678);
        assert_eq!(crc, 0x0000_000Eu32 ^ 0x1234_5678);
    }

    #[test]
    fn test_extract_bit_slice_all_alignments_and_lengths() {
        let mut src = Vec::with_capacity(128);
        for i in 0..128u8 {
            src.push(i.wrapping_mul(37).wrapping_add(13));
        }
        let mut out = Vec::new();
        for start_bit in 0..24 {
            for &bit_len in &[0usize, 1, 3, 7, 8, 9, 15, 16, 31, 63, 64, 65, 127, 128, 135] {
                extract_bit_slice(&src, start_bit, bit_len, &mut out);
                let expected = ref_extract_bits(&src, start_bit, bit_len);
                assert_eq!(
                    out, expected,
                    "mismatch at start_bit={start_bit}, bit_len={bit_len}"
                );
            }
        }
    }

    #[test]
    fn test_bit_stitcher_all_8_alignments_and_streaming_drain() {
        // Compress blocks until we collect at least one block for every `bit_len % 8` in 0..=7.
        let mut blocks_by_rem: [Option<(Vec<u8>, CompressedBlock)>; 8] = Default::default();
        let mut seed = 1usize;
        while blocks_by_rem.iter().any(|b| b.is_none()) {
            let len = 50 + (seed * 73) % 4000;
            let raw: Vec<u8> = (0..len)
                .map(|i| {
                    ((i.wrapping_mul(seed + 17)) ^ (i >> 3) ^ (seed.wrapping_mul(29))) as u8
                })
                .collect();
            let blk = compress_single_block(&raw, 1, 30).expect("compress_single_block");
            let rem = blk.bit_len % 8;
            if blocks_by_rem[rem].is_none() {
                blocks_by_rem[rem] = Some((raw, blk));
            }
            seed += 1;
            assert!(seed < 2000, "failed to cover all 8 bit alignments");
        }

        // Stitch blocks in an order that exercises both aligned and unaligned transitions,
        // and duplicate blocks with long payloads to exercise u64-word-at-a-time loops.
        let mut sequence = Vec::new();
        for (raw, blk) in blocks_by_rem.into_iter().flatten() {
            sequence.push((raw, blk));
        }
        // Add a larger block (> 20KB raw) so compressed payload spans many u64 words.
        let big_raw: Vec<u8> = (0..25_000)
            .map(|i| ((i * 131 + (i >> 5) * 17) & 0xFF) as u8)
            .collect();
        let big_blk = compress_single_block(&big_raw, 1, 30).unwrap();
        sequence.push((big_raw, big_blk));

        let mut stitcher_full = BitStitcher::new(1);
        let mut stitcher_stream = BitStitcher::new(1);
        let mut streamed_out = Vec::new();
        let mut expected_raw = Vec::new();
        let mut expected_crc = 0u32;

        for (idx, (raw, blk)) in sequence.iter().enumerate() {
            expected_raw.extend_from_slice(raw);
            expected_crc = update_combined_crc(expected_crc, blk.block_crc);

            stitcher_full.push_block(blk);
            stitcher_stream.push_block(blk);

            assert!(!stitcher_stream.is_finished());
            // Drain with small prime-sized output buffers to test head-cursor and partial-byte safety.
            let mut tmp = [0u8; 7];
            loop {
                let n = stitcher_stream.take_available(&mut tmp);
                if n == 0 {
                    break;
                }
                streamed_out.extend_from_slice(&tmp[..n]);
            }
            assert_eq!(stitcher_stream.pending_len(), 0);

            // Verify every block boundary is not prematurely flushed when bit-unaligned.
            if idx == 0 && (blk.bit_len % 8) != 0 {
                // Header (4 bytes) + floor(bit_len / 8) completed bytes drained; partial byte stays held.
                assert_eq!(streamed_out.len(), 4 + blk.bit_len / 8);
            }
        }

        assert_eq!(stitcher_full.combined_crc(), expected_crc);
        assert_eq!(stitcher_stream.combined_crc(), expected_crc);

        stitcher_full.finish();
        stitcher_stream.finish();
        assert!(stitcher_full.is_finished());
        assert!(stitcher_stream.is_finished());

        let mut tmp = [0u8; 11];
        loop {
            let n = stitcher_stream.take_available(&mut tmp);
            if n == 0 {
                break;
            }
            streamed_out.extend_from_slice(&tmp[..n]);
        }
        assert_eq!(stitcher_stream.pending_len(), 0);

        let full_vec = stitcher_full.into_vec();
        assert_eq!(streamed_out, full_vec);

        let (decompressed, consumed) =
            sys_decompress_buffer(&full_vec, expected_raw.len(), false).expect("decompress");
        assert_eq!(consumed, full_vec.len());
        assert_eq!(decompressed, expected_raw);
    }

    #[test]
    fn test_scanner_all_bit_offsets_and_scan_range() {
        let scanner = StreamScanner::new();

        // Short slices < 6 bytes must yield no matches.
        for len in 0..6 {
            assert!(scanner.scan_all(&vec![0x31; len]).is_empty());
        }

        // Exact 6-byte slice at s=0 must match, while shifted by s=1..=7 at len-6 must NOT.
        let exact_block = BLOCK_MAGIC.to_be_bytes()[2..8].to_vec();
        assert_eq!(
            scanner.scan_all(&exact_block),
            vec![MagicMatch {
                bit_offset: 0,
                kind: MagicKind::Block
            }]
        );
        let exact_eos = EOS_MAGIC.to_be_bytes()[2..8].to_vec();
        assert_eq!(
            scanner.scan_all(&exact_eos),
            vec![MagicMatch {
                bit_offset: 0,
                kind: MagicKind::Eos
            }]
        );

        // 6-byte slice where shifted magic has trailing zero bits: must NOT match because 7th byte is OOB.
        let mut oob_buf = vec![0u8; 7];
        write_bits_at(&mut oob_buf, 1, BLOCK_MAGIC, 48);
        // Truncate to 6 bytes -> the 7th byte is missing, so match at bit_offset=1 is incomplete.
        assert!(scanner.scan_all(&oob_buf[..6]).is_empty());

        // Test every byte index 0..=15 and every bit alignment 0..=7 for both BLOCK_MAGIC and EOS_MAGIC.
        for base_byte in 0..=15usize {
            for s in 0..8usize {
                for &(magic, kind) in &[(BLOCK_MAGIC, MagicKind::Block), (EOS_MAGIC, MagicKind::Eos)]
                {
                    let mut buf = vec![0xAAu8; 32];
                    let bit_off = base_byte * 8 + s;
                    write_bits_at(&mut buf, bit_off, magic, 48);

                    let all = scanner.scan_all(&buf);
                    assert!(
                        all.contains(&MagicMatch {
                            bit_offset: bit_off,
                            kind
                        }),
                        "missed {kind:?} at base_byte={base_byte}, s={s}"
                    );

                    // Verify scan_range consistency across every start_byte.
                    for start_byte in 0..=buf.len() {
                        let ranged = scanner.scan_range(&buf, start_byte);
                        let expected: Vec<MagicMatch> = all
                            .iter()
                            .copied()
                            .filter(|m| m.bit_offset >= start_byte * 8)
                            .collect();
                        assert_eq!(
                            ranged, expected,
                            "scan_range mismatch at start_byte={start_byte}, bit_off={bit_off}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn test_scanner_and_single_block_stream_on_multiblock_bzip2() {
        // Generate > 250KB data so block_size_100k=1 produces multiple blocks inside one stream.
        let raw: Vec<u8> = (0..260_000)
            .map(|i| ((i * 31 + (i >> 7) * 13 + (i >> 12)) & 0xFF) as u8)
            .collect();
        let stream = sys_compress_buffer(&raw, 1, 30).expect("sys_compress_buffer");
        assert!(stream.len() > 24);

        let scanner = StreamScanner::new();
        let matches = scanner.scan_all(&stream);
        let block_matches: Vec<MagicMatch> = matches
            .iter()
            .copied()
            .filter(|m| m.kind == MagicKind::Block)
            .collect();
        let eos_matches: Vec<MagicMatch> = matches
            .iter()
            .copied()
            .filter(|m| m.kind == MagicKind::Eos)
            .collect();

        assert!(
            block_matches.len() >= 2,
            "expected multi-block stream, got {} blocks",
            block_matches.len()
        );
        assert_eq!(eos_matches.len(), 1);
        assert_eq!(block_matches[0].bit_offset, 32);

        // Extract and independently decompress every block via build_single_block_stream + decompress_single_block.
        let mut reconstructed = Vec::new();
        let mut mini = Vec::new();
        let mut crc_bits = Vec::new();

        for i in 0..block_matches.len() {
            let start_bit = block_matches[i].bit_offset;
            let end_bit = if i + 1 < block_matches.len() {
                block_matches[i + 1].bit_offset
            } else {
                eos_matches[0].bit_offset
            };
            // Stored block CRC is the 32 bits immediately following the 48-bit BLOCK_MAGIC.
            extract_bit_slice(&stream, start_bit + 48, 32, &mut crc_bits);
            let stored_crc = u32::from_be_bytes(crc_bits[0..4].try_into().unwrap());

            build_single_block_stream(1, &stream, start_bit, end_bit, stored_crc, &mut mini);
            let part = decompress_single_block(&mini, false)
                .expect("decompress_single_block should succeed");
            reconstructed.extend_from_slice(&part);
        }

        assert_eq!(reconstructed, raw);
    }

    #[test]
    fn test_false_positive_magic_resilience() {
        // 1. Craft input containing literal BLOCK_MAGIC and EOS_MAGIC byte patterns.
        let mut payload = Vec::new();
        for i in 0..200 {
            payload.extend_from_slice(&BLOCK_MAGIC.to_be_bytes()[2..8]);
            payload.extend_from_slice(&EOS_MAGIC.to_be_bytes()[2..8]);
            payload.push((i * 19) as u8);
        }
        let blk = compress_single_block(&payload, 1, 30).unwrap();
        let mut stitcher = BitStitcher::new(1);
        stitcher.push_block(&blk);
        stitcher.finish();
        let stream = stitcher.into_vec();
        let (decoded, consumed) = sys_decompress_buffer(&stream, payload.len(), false).unwrap();
        assert_eq!(consumed, stream.len());
        assert_eq!(decoded, payload);

        // 2. Test decompress_single_block rejecting false split points and trailing data.
        // Inject a synthetic false EOS_MAGIC into the middle of the compressed block's bits
        // and verify build_single_block_stream + decompress_single_block rejects the false split.
        let mut corrupted = stream.clone();
        let mid_byte = corrupted.len() / 2;
        if mid_byte > 16 && mid_byte + 10 < corrupted.len() {
            corrupted[mid_byte..mid_byte + 6].copy_from_slice(&EOS_MAGIC.to_be_bytes()[2..8]);
            let mut bad_mini = Vec::new();
            build_single_block_stream(1, &corrupted, 32, mid_byte * 8, blk.block_crc, &mut bad_mini);
            assert!(
                decompress_single_block(&bad_mini, false).is_err(),
                "false split point must fail decompression"
            );
        }

        // 3. Concatenated two-stream input must be rejected by decompress_single_block
        // because consumed < mini_stream.len().
        let mut two_streams = stream.clone();
        two_streams.extend_from_slice(&stream);
        assert_eq!(
            decompress_single_block(&two_streams, false),
            Err(CodecError::DataError)
        );
    }

    #[test]
    fn test_compress_single_block_validation_and_errors() {
        assert_eq!(
            compress_single_block(b"abc", 0, 30),
            Err(CodecError::InvalidBlockSize(0))
        );
        assert_eq!(
            compress_single_block(b"abc", 10, 30),
            Err(CodecError::InvalidBlockSize(10))
        );
        assert_eq!(
            compress_single_block(b"", 1, 30),
            Err(CodecError::DataError)
        );
        assert!(decompress_single_block(b"BZh9corrupt", false).is_err());
    }

    #[test]
    fn test_bit_stitcher_large_drain_compaction_and_partial_into_vec() {
        // High-entropy data (> 80KB compressed) to trigger head-cursor compaction (>= 65_536 bytes).
        let mut raw = vec![0u8; 90_000];
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        for b in &mut raw {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            *b = (state >> 56) as u8;
        }
        let blk = compress_single_block(&raw, 9, 30).unwrap();
        assert!(blk.bit_bytes.len() > 70_000);

        let mut stitcher = BitStitcher::new(9);
        stitcher.push_block(&blk);
        stitcher.push_block(&blk);
        stitcher.finish();

        // Drain 70,000 bytes in 1KB chunks (triggers compaction), then take the rest via into_vec().
        let mut drained = Vec::new();
        let mut chunk = [0u8; 1024];
        while drained.len() < 70_000 {
            let n = stitcher.take_available(&mut chunk);
            assert!(n > 0);
            drained.extend_from_slice(&chunk[..n]);
        }
        let tail = stitcher.into_vec();
        drained.extend_from_slice(&tail);

        let mut expected_raw = Vec::with_capacity(raw.len() * 2);
        expected_raw.extend_from_slice(&raw);
        expected_raw.extend_from_slice(&raw);
        let (decompressed, consumed) =
            sys_decompress_buffer(&drained, expected_raw.len(), false).unwrap();
        assert_eq!(consumed, drained.len());
        assert_eq!(decompressed, expected_raw);
    }
}
