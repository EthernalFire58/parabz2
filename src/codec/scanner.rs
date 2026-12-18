use crate::codec::{MagicKind, MagicMatch, BLOCK_MAGIC, EOS_MAGIC};

const fn build_targets(magic: u64) -> [u64; 8] {
    let mut out = [0u64; 8];
    let mut s = 0usize;
    while s < 8 {
        out[s] = magic << (16 - s);
        s += 1;
    }
    out
}

const fn build_masks() -> [u64; 8] {
    let mut out = [0u64; 8];
    let mut s = 0usize;
    while s < 8 {
        out[s] = 0x0000_FFFF_FFFF_FFFFu64 << (16 - s);
        s += 1;
    }
    out
}

/// 8 KiB L1-resident bitset of all 16-bit big-endian words appearing in bytes
/// `i+1..=i+5` of `BLOCK_MAGIC` or `EOS_MAGIC` across all 8 bit alignments `0..=7`.
const fn build_word_bitset() -> [u64; 1024] {
    let block_targets = build_targets(BLOCK_MAGIC);
    let eos_targets = build_targets(EOS_MAGIC);
    let mut bits = [0u64; 1024];
    let mut s = 0usize;
    while s < 8 {
        let mut k = 1usize;
        while k <= 4 {
            let shift = 8 * (6 - k);
            let w_block = ((block_targets[s] >> shift) & 0xFFFF) as usize;
            bits[w_block >> 6] |= 1u64 << (w_block & 63);
            let w_eos = ((eos_targets[s] >> shift) & 0xFFFF) as usize;
            bits[w_eos >> 6] |= 1u64 << (w_eos & 63);
            k += 1;
        }
        s += 1;
    }
    bits
}

const fn build_byte_lut() -> [u16; 256] {
    let block_targets = build_targets(BLOCK_MAGIC);
    let eos_targets = build_targets(EOS_MAGIC);
    let mut lut = [0u16; 256];
    let mut s = 0usize;
    while s < 8 {
        let mut k = 1usize;
        while k <= 4 {
            let shift = 8 * (7 - k);
            let b_block = ((block_targets[s] >> shift) & 0xFF) as usize;
            lut[b_block] |= 1u16 << (k - 1);
            let b_eos = ((eos_targets[s] >> shift) & 0xFF) as usize;
            lut[b_eos] |= 1u16 << (4 + k - 1);
            k += 1;
        }
        s += 1;
    }
    lut
}

static BLOCK_TARGETS: [u64; 8] = build_targets(BLOCK_MAGIC);
static EOS_TARGETS: [u64; 8] = build_targets(EOS_MAGIC);
static MASKS: [u64; 8] = build_masks();
static WORD_BITSET: [u64; 1024] = build_word_bitset();
static BYTE_LUT: [u16; 256] = build_byte_lut();

/// Fast 4-byte-stride 16-bit L1-bitset scanner for 48-bit bzip2 `BLOCK_MAGIC`
/// and `EOS_MAGIC` markers across all 8 bit alignments (`0..=7`).
pub struct StreamScanner;

impl StreamScanner {
    pub fn new() -> Self {
        Self
    }

    pub fn scan_all(&self, data: &[u8]) -> Vec<MagicMatch> {
        self.scan_range(data, 0)
    }

    pub fn scan_range(&self, data: &[u8], start_byte: usize) -> Vec<MagicMatch> {
        let mut matches = Vec::new();
        if data.len() < 6 || start_byte.saturating_add(6) > data.len() {
            return matches;
        }

        let mut idx = (start_byte / 4 + 1) * 4;
        while idx + 1 < data.len() {
            let word = u16::from_be_bytes([data[idx], data[idx + 1]]) as usize;
            if ((WORD_BITSET[word >> 6] >> (word & 63)) & 1) != 0 {
                let mask = BYTE_LUT[data[idx] as usize];
                let block_k = mask & 0x0F;
                let eos_k = (mask >> 4) & 0x0F;
                let any_k = block_k | eos_k;

                for k in (1..=4).rev() {
                    let k_bit = 1u16 << (k - 1);
                    if (any_k & k_bit) == 0 {
                        continue;
                    }
                    let i = idx - k;
                    if i < start_byte || i + 6 > data.len() {
                        continue;
                    }

                    let (w, max_s) = if i + 8 <= data.len() {
                        (
                            u64::from_be_bytes(data[i..i + 8].try_into().unwrap()),
                            7usize,
                        )
                    } else if i + 7 == data.len() {
                        let mut tmp = [0u8; 8];
                        tmp[..7].copy_from_slice(&data[i..i + 7]);
                        (u64::from_be_bytes(tmp), 7usize)
                    } else {
                        let mut tmp = [0u8; 8];
                        tmp[..6].copy_from_slice(&data[i..i + 6]);
                        (u64::from_be_bytes(tmp), 0usize)
                    };

                    let check_block = (block_k & k_bit) != 0;
                    let check_eos = (eos_k & k_bit) != 0;

                    for s in 0..=max_s {
                        if check_block && (w & MASKS[s]) == BLOCK_TARGETS[s] {
                            matches.push(MagicMatch {
                                bit_offset: i * 8 + s,
                                kind: MagicKind::Block,
                            });
                        }
                        if check_eos && (w & MASKS[s]) == EOS_TARGETS[s] {
                            matches.push(MagicMatch {
                                bit_offset: i * 8 + s,
                                kind: MagicKind::Eos,
                            });
                        }
                    }
                }
            }
            idx += 4;
        }

        matches
    }
}

impl Default for StreamScanner {
    fn default() -> Self {
        Self::new()
    }
}
