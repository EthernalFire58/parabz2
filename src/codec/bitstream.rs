use crate::codec::{update_combined_crc, CompressedBlock, EOS_MAGIC};

/// Extracts `bit_len` bits starting at `start_bit` from `src` (MSB-first bit order),
/// left-aligned into `out`, with unused trailing bits in the final byte zeroed.
pub fn extract_bit_slice(src: &[u8], start_bit: usize, bit_len: usize, out: &mut Vec<u8>) {
    out.clear();
    append_bit_slice(src, start_bit, bit_len, out);
}

fn append_bit_slice(src: &[u8], start_bit: usize, bit_len: usize, out: &mut Vec<u8>) {
    if bit_len == 0 {
        return;
    }
    let end_bit = start_bit
        .checked_add(bit_len)
        .expect("bit slice end overflow");
    assert!(
        end_bit <= src.len().saturating_mul(8),
        "bit slice out of bounds: end_bit={end_bit}, src_bits={}",
        src.len() * 8
    );

    let out_bytes = bit_len.div_ceil(8);
    out.reserve(out_bytes);

    let mut byte_idx = start_bit / 8;
    let bit_off = start_bit % 8;

    if bit_off == 0 {
        let full_bytes = bit_len / 8;
        let rem_bits = bit_len % 8;
        out.extend_from_slice(&src[byte_idx..byte_idx + full_bytes]);
        if rem_bits > 0 {
            let mask = 0xFFu8 << (8 - rem_bits);
            out.push(src[byte_idx + full_bytes] & mask);
        }
        return;
    }

    let mut rem = bit_len;
    while rem >= 64 {
        let w0 = u64::from_be_bytes(src[byte_idx..byte_idx + 8].try_into().unwrap());
        let next_byte = src[byte_idx + 8] as u64;
        let out_word = (w0 << bit_off) | (next_byte >> (8 - bit_off));
        out.extend_from_slice(&out_word.to_be_bytes());
        byte_idx += 8;
        rem -= 64;
    }

    while rem >= 8 {
        let b0 = src[byte_idx] as u16;
        let b1 = src[byte_idx + 1] as u16;
        let byte = ((b0 << bit_off) | (b1 >> (8 - bit_off))) as u8;
        out.push(byte);
        byte_idx += 1;
        rem -= 8;
    }

    if rem > 0 {
        let mask = 0xFFu8 << (8 - rem);
        if bit_off + rem <= 8 {
            let byte = (src[byte_idx] << bit_off) & mask;
            out.push(byte);
        } else {
            let b0 = src[byte_idx] as u16;
            let b1 = src[byte_idx + 1] as u16;
            let byte = (((b0 << bit_off) | (b1 >> (8 - bit_off))) as u8) & mask;
            out.push(byte);
        }
    }
}

/// Builds a standalone valid bzip2 stream in `out` containing:
/// `[BZh<level>][bits start_bit..end_bit][EOS_MAGIC (48 bits)][stored_block_crc (32 bits)][0..7 zero pad bits]`.
pub fn build_single_block_stream(
    block_size_100k: u8,
    src: &[u8],
    start_bit: usize,
    end_bit: usize,
    stored_block_crc: u32,
    out: &mut Vec<u8>,
) {
    assert!(end_bit >= start_bit, "end_bit must be >= start_bit");
    let bit_len = end_bit - start_bit;

    out.clear();
    out.reserve(4 + (bit_len + 80).div_ceil(8));
    out.extend_from_slice(&[b'B', b'Z', b'h', b'0' + block_size_100k.clamp(1, 9)]);

    append_bit_slice(src, start_bit, bit_len, out);

    let mut trailer = [0u8; 10];
    trailer[0..6].copy_from_slice(&EOS_MAGIC.to_be_bytes()[2..8]);
    trailer[6..10].copy_from_slice(&stored_block_crc.to_be_bytes());

    let rem = bit_len % 8;
    if rem == 0 {
        out.extend_from_slice(&trailer);
    } else {
        let mut carry = out.pop().unwrap_or(0);
        for &b in &trailer {
            let combined = ((carry as u16) << 8) | ((b as u16) << (8 - rem));
            out.push((combined >> 8) as u8);
            carry = combined as u8;
        }
        out.push(carry);
    }
}

/// Bit-level stream stitcher that concatenates compressed bzip2 blocks at arbitrary
/// bit boundaries and emits byte-aligned completed bytes incrementally.
pub struct BitStitcher {
    buf: Vec<u8>,
    head: usize,
    partial_byte: u8,
    partial_bits: u8,
    bit_pos: usize,
    combined_crc: u32,
    finished: bool,
}

impl BitStitcher {
    pub fn new(block_size_100k: u8) -> Self {
        let mut buf = Vec::with_capacity(64 * 1024);
        buf.extend_from_slice(&[b'B', b'Z', b'h', b'0' + block_size_100k.clamp(1, 9)]);
        Self {
            buf,
            head: 0,
            partial_byte: 0,
            partial_bits: 0,
            bit_pos: 32,
            combined_crc: 0,
            finished: false,
        }
    }

    pub fn push_block(&mut self, block: &CompressedBlock) {
        if self.finished {
            return;
        }
        self.combined_crc = update_combined_crc(self.combined_crc, block.block_crc);
        self.append_bits(&block.bit_bytes, block.bit_len);
    }

    fn append_bits(&mut self, src: &[u8], bit_len: usize) {
        if bit_len == 0 {
            return;
        }
        assert!(
            src.len() >= bit_len.div_ceil(8),
            "bit_bytes length {} smaller than required {} bytes for {bit_len} bits",
            src.len(),
            bit_len.div_ceil(8)
        );

        let full_bytes = bit_len / 8;
        let rem_bits = bit_len % 8;
        self.buf.reserve(full_bytes + 1);

        if self.partial_bits == 0 {
            self.buf.extend_from_slice(&src[..full_bytes]);
            if rem_bits > 0 {
                let mask = 0xFFu8 << (8 - rem_bits);
                self.partial_byte = src[full_bytes] & mask;
                self.partial_bits = rem_bits as u8;
            }
        } else {
            let p = self.partial_bits;
            let mut acc = (self.partial_byte as u64) << 56;
            let mut offset = 0usize;

            while offset + 8 <= full_bytes {
                let w = u64::from_be_bytes(src[offset..offset + 8].try_into().unwrap());
                let out_word = acc | (w >> p);
                self.buf.extend_from_slice(&out_word.to_be_bytes());
                acc = w << (64 - p);
                offset += 8;
            }

            let mut partial = (acc >> 56) as u8;
            for &b in &src[offset..full_bytes] {
                let combined = ((partial as u16) << 8) | ((b as u16) << (8 - p));
                self.buf.push((combined >> 8) as u8);
                partial = combined as u8;
            }

            if rem_bits > 0 {
                let last = src[full_bytes] & (0xFFu8 << (8 - rem_bits));
                let combined = ((partial as u16) << 8) | ((last as u16) << (8 - p));
                let total = p as usize + rem_bits;
                if total >= 8 {
                    self.buf.push((combined >> 8) as u8);
                    self.partial_byte = combined as u8;
                    self.partial_bits = (total - 8) as u8;
                } else {
                    self.partial_byte = (combined >> 8) as u8;
                    self.partial_bits = total as u8;
                }
            } else {
                self.partial_byte = partial;
            }
        }

        self.bit_pos += bit_len;
    }

    pub fn finish(&mut self) {
        if self.finished {
            return;
        }
        let mut trailer = [0u8; 10];
        trailer[0..6].copy_from_slice(&EOS_MAGIC.to_be_bytes()[2..8]);
        trailer[6..10].copy_from_slice(&self.combined_crc.to_be_bytes());
        self.append_bits(&trailer, 80);

        if self.partial_bits > 0 {
            let pad = 8 - self.partial_bits as usize;
            self.buf.push(self.partial_byte);
            self.partial_byte = 0;
            self.partial_bits = 0;
            self.bit_pos += pad;
        }
        self.finished = true;
    }

    pub fn take_available(&mut self, dst: &mut [u8]) -> usize {
        let avail = self.buf.len() - self.head;
        let n = avail.min(dst.len());
        if n == 0 {
            return 0;
        }
        dst[..n].copy_from_slice(&self.buf[self.head..self.head + n]);
        self.head += n;

        if self.head == self.buf.len() {
            self.buf.clear();
            self.head = 0;
        } else if self.head >= 65_536 && self.head * 2 >= self.buf.len() {
            let remaining = self.buf.len() - self.head;
            self.buf.copy_within(self.head.., 0);
            self.buf.truncate(remaining);
            self.head = 0;
        }

        n
    }

    pub fn pending_len(&self) -> usize {
        self.buf.len() - self.head
    }

    pub fn is_finished(&self) -> bool {
        self.finished
    }

    pub fn combined_crc(&self) -> u32 {
        self.combined_crc
    }

    pub fn into_vec(mut self) -> Vec<u8> {
        if self.head > 0 {
            let remaining = self.buf.len() - self.head;
            self.buf.copy_within(self.head.., 0);
            self.buf.truncate(remaining);
        }
        self.buf
    }
}
