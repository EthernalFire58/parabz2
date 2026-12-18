//! Parallel block decompression pipeline (`ParallelDecompressor` and `decompress_buffer`).

use std::cell::RefCell;
use std::collections::{BTreeMap, HashSet, VecDeque};

use crossbeam_channel::{bounded, unbounded, Receiver, Sender, TryRecvError};

use crate::codec::{
    build_single_block_stream, decompress_single_block_into, update_combined_crc, CodecError,
    MagicKind, MagicMatch, StreamScanner,
};
use crate::ffi::sys_codec::sys_decompress_buffer;
use crate::pipeline::pool::{configured_threads, spawn_task};
use crate::pipeline::StreamStatus;

const MAX_FALSE_POSITIVES_PER_BLOCK: usize = 16;
const MAX_BLOCK_COMPRESSED_BITS: usize = 2 * 1024 * 1024 * 8;
const STREAM_CHUNK_FEED_LIMIT: usize = 1024 * 1024;
const IN_BUF_TRIM_THRESHOLD: usize = 256 * 1024;

type DecompressJobResult = Result<(Vec<u8>, u32), CodecError>;

thread_local! {
    static MINI_STREAM_SCRATCH: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

fn read_u32_at_bit(src: &[u8], bit_offset: usize) -> Option<u32> {
    let end_bit = bit_offset.checked_add(32)?;
    if end_bit > src.len() * 8 {
        return None;
    }
    let byte_idx = bit_offset / 8;
    let bit_shift = bit_offset % 8;
    if bit_shift == 0 {
        Some(u32::from_be_bytes([
            src[byte_idx],
            src[byte_idx + 1],
            src[byte_idx + 2],
            src[byte_idx + 3],
        ]))
    } else {
        let val = ((src[byte_idx] as u64) << 32)
            | ((src[byte_idx + 1] as u64) << 24)
            | ((src[byte_idx + 2] as u64) << 16)
            | ((src[byte_idx + 3] as u64) << 8)
            | (src[byte_idx + 4] as u64);
        Some(((val >> (8 - bit_shift)) & 0xFFFF_FFFF) as u32)
    }
}

fn decode_block_inline(
    src: &[u8],
    start_bit_local: usize,
    end_bit_local: usize,
    block_size_100k: u8,
    small: bool,
    plain_rx: &Receiver<Vec<u8>>,
) -> DecompressJobResult {
    if end_bit_local < start_bit_local + 80 {
        return Err(CodecError::DataError);
    }
    let Some(stored_block_crc) = read_u32_at_bit(src, start_bit_local + 48) else {
        return Err(CodecError::DataError);
    };
    let start_byte = start_bit_local / 8;
    let end_byte = end_bit_local.div_ceil(8);
    if end_byte > src.len() {
        return Err(CodecError::DataError);
    }

    let mut plain = plain_rx.try_recv().unwrap_or_default();
    let res = MINI_STREAM_SCRATCH.with(|cell| {
        let mut mini_stream = cell.borrow_mut();
        build_single_block_stream(
            block_size_100k,
            &src[start_byte..end_byte],
            start_bit_local - start_byte * 8,
            end_bit_local - start_byte * 8,
            stored_block_crc,
            &mut mini_stream,
        );
        decompress_single_block_into(&mini_stream, small, &mut plain)
    });
    res.map(|()| (plain, stored_block_crc))
}

#[allow(clippy::too_many_arguments)]
fn spawn_block_decode<K: Send + 'static>(
    src: &[u8],
    start_bit_local: usize,
    end_bit_local: usize,
    block_size_100k: u8,
    small: bool,
    key: K,
    tx: &Sender<(K, DecompressJobResult)>,
    slice_rx: &Receiver<Vec<u8>>,
    slice_tx: &Sender<Vec<u8>>,
    plain_rx: &Receiver<Vec<u8>>,
    plain_tx: &Sender<Vec<u8>>,
) -> bool {
    if end_bit_local < start_bit_local + 80 {
        return false;
    }
    let Some(stored_block_crc) = read_u32_at_bit(src, start_bit_local + 48) else {
        return false;
    };
    let start_byte = start_bit_local / 8;
    let end_byte = end_bit_local.div_ceil(8);
    if end_byte > src.len() {
        return false;
    }

    let byte_len = end_byte - start_byte;
    let mut slice = match slice_rx.try_recv() {
        Ok(mut buf) => {
            buf.clear();
            buf
        }
        Err(_) => Vec::with_capacity(byte_len),
    };
    slice.extend_from_slice(&src[start_byte..end_byte]);

    let rel_start_bit = start_bit_local - start_byte * 8;
    let rel_end_bit = end_bit_local - start_byte * 8;
    let tx_job = tx.clone();
    let slice_tx_job = slice_tx.clone();
    let plain_rx_job = plain_rx.clone();
    let plain_tx_job = plain_tx.clone();

    spawn_task(move || {
        let mut plain = plain_rx_job.try_recv().unwrap_or_default();
        let decode_res = MINI_STREAM_SCRATCH.with(|cell| {
            let mut mini_stream = cell.borrow_mut();
            build_single_block_stream(
                block_size_100k,
                &slice,
                rel_start_bit,
                rel_end_bit,
                stored_block_crc,
                &mut mini_stream,
            );
            decompress_single_block_into(&mini_stream, small, &mut plain)
        });
        slice.clear();
        let _ = slice_tx_job.try_send(slice);

        let res = match decode_res {
            Ok(()) => Ok((plain, stored_block_crc)),
            Err(err) => {
                plain.clear();
                let _ = plain_tx_job.try_send(plain);
                Err(err)
            }
        };
        let _ = tx_job.send((key, res));
    });
    true
}

fn sys_decompress_into(
    input: &[u8],
    output: &mut [u8],
    small: bool,
) -> Result<usize, StreamStatus> {
    let initial_cap = output.len().clamp(4096, 1024 * 1024);
    let (decoded, _) =
        sys_decompress_buffer(input, initial_cap, small).map_err(StreamStatus::from_code)?;
    if decoded.len() > output.len() {
        return Err(StreamStatus::OutbuffFull);
    }
    output[..decoded.len()].copy_from_slice(&decoded);
    Ok(decoded.len())
}

/// Multi-threaded block-parallel streaming bzip2 decompressor with strictly bounded memory.
pub struct ParallelDecompressor {
    small: bool,
    threads: usize,
    scanner: StreamScanner,
    in_buf: Vec<u8>,
    base_byte_offset: usize,
    scanned_abs_byte: usize,
    last_scanned_bit: Option<usize>,
    header_validated: bool,
    block_size_100k: u8,
    matches: VecDeque<MagicMatch>,
    base_match_id: u64,
    head_id: u64,
    end_id: u64,
    spec_id: u64,
    in_flight: usize,
    max_in_flight: usize,
    max_in_buf_bytes: usize,
    submitted: HashSet<(u64, u64)>,
    results: BTreeMap<(u64, u64), DecompressJobResult>,
    tx: Sender<((u64, u64), DecompressJobResult)>,
    rx: Receiver<((u64, u64), DecompressJobResult)>,
    slice_tx: Sender<Vec<u8>>,
    slice_rx: Receiver<Vec<u8>>,
    plain_tx: Sender<Vec<u8>>,
    plain_rx: Receiver<Vec<u8>>,
    out_chunks: VecDeque<Vec<u8>>,
    out_chunk_offset: usize,
    out_buffered_bytes: usize,
    max_out_buffered_bytes: usize,
    combined_crc: u32,
    paused_at_eos: bool,
    eos_confirmed: bool,
    finished: bool,
    errored: Option<StreamStatus>,
}

impl ParallelDecompressor {
    /// Creates a new streaming decompressor matching `BZ2_bzDecompressInit` semantics.
    pub fn new(verbosity: i32, small: bool, threads: usize) -> Result<Self, StreamStatus> {
        if !(0..=4).contains(&verbosity) {
            return Err(StreamStatus::ParamError);
        }

        let threads = threads.max(1);
        let max_in_flight = threads * 2;
        let (tx, rx) = unbounded();
        let (slice_tx, slice_rx) = bounded(max_in_flight + 4);
        let (plain_tx, plain_rx) = bounded(max_in_flight + 4);

        Ok(Self {
            small,
            threads,
            scanner: StreamScanner::new(),
            in_buf: Vec::with_capacity(256 * 1024),
            base_byte_offset: 0,
            scanned_abs_byte: 0,
            last_scanned_bit: None,
            header_validated: false,
            block_size_100k: 0,
            matches: VecDeque::new(),
            base_match_id: 0,
            head_id: 0,
            end_id: 1,
            spec_id: 1,
            in_flight: 0,
            max_in_flight,
            max_in_buf_bytes: (max_in_flight + 2) * 1024 * 1024,
            submitted: HashSet::new(),
            results: BTreeMap::new(),
            tx,
            rx,
            slice_tx,
            slice_rx,
            plain_tx,
            plain_rx,
            out_chunks: VecDeque::new(),
            out_chunk_offset: 0,
            out_buffered_bytes: 0,
            max_out_buffered_bytes: threads * 2 * 900_000,
            combined_crc: 0,
            paused_at_eos: false,
            eos_confirmed: false,
            finished: false,
            errored: None,
        })
    }

    /// Returns the number of compressed input bytes currently buffered in the sliding window.
    pub fn buffered_input_bytes(&self) -> usize {
        self.in_buf.len()
    }

    /// Returns the number of decompressed output bytes currently queued to be drained.
    pub fn buffered_output_bytes(&self) -> usize {
        self.out_buffered_bytes
    }

    /// Returns the number of unretired candidate magic markers held in the window.
    pub fn pending_matches_len(&self) -> usize {
        self.matches.len()
    }

    /// Returns the number of blocks currently executing on worker threads.
    pub fn in_flight_blocks(&self) -> usize {
        self.in_flight
    }

    fn match_at(&self, id: u64) -> Option<MagicMatch> {
        let idx = id.checked_sub(self.base_match_id)? as usize;
        self.matches.get(idx).copied()
    }

    fn total_match_end_id(&self) -> u64 {
        self.base_match_id + self.matches.len() as u64
    }

    fn ready_to_consume_final_eos_byte(&self) -> bool {
        self.out_chunks.is_empty()
            && self.in_flight == 0
            && self
                .match_at(self.head_id)
                .is_some_and(|m| m.kind == MagicKind::Eos)
    }

    fn can_feed_more(&self) -> bool {
        if self.eos_confirmed {
            return false;
        }
        if self.paused_at_eos {
            if self.ready_to_consume_final_eos_byte() {
                if let Some(eos_end_abs) = self.next_unrejected_eos_end_abs_byte() {
                    return self.base_byte_offset + self.in_buf.len() < eos_end_abs;
                }
            }
            return false;
        }
        if self.out_buffered_bytes + self.in_flight * 900_000 >= self.max_out_buffered_bytes {
            return false;
        }
        if self.matches.len() >= self.max_in_flight + 4 {
            return false;
        }
        if self.in_buf.len() >= self.max_in_buf_bytes && self.matches.len() >= 2 {
            return false;
        }
        true
    }

    /// Processes compressed `input` and writes decompressed bytes into `output`.
    pub fn process(&mut self, input: &[u8], output: &mut [u8]) -> (usize, usize, StreamStatus) {
        if self.finished || self.errored.is_some() {
            return (0, 0, StreamStatus::SequenceError);
        }

        let mut in_consumed = 0usize;
        let mut out_written = self.drain_output(output);

        if self.eos_confirmed {
            if self.out_chunks.is_empty() {
                self.finished = true;
                return (0, out_written, StreamStatus::StreamEnd);
            }
            return (0, out_written, StreamStatus::Ok);
        }

        loop {
            if let Some(err) = self.errored {
                return (in_consumed, out_written, err);
            }

            if in_consumed < input.len() && self.can_feed_more() {
                if let Err(err) = self.feed_input_slice(input, &mut in_consumed) {
                    self.errored = Some(err);
                    return (in_consumed, out_written, err);
                }
            }

            if let Err(err) = self.advance_pipeline(output, &mut out_written) {
                self.errored = Some(err);
                return (in_consumed, out_written, err);
            }

            if self.eos_confirmed {
                out_written += self.drain_output(&mut output[out_written..]);
                if self.out_chunks.is_empty() {
                    self.finished = true;
                    return (in_consumed, out_written, StreamStatus::StreamEnd);
                }
                return (in_consumed, out_written, StreamStatus::Ok);
            }

            let output_full = out_written == output.len();
            if output_full && self.out_buffered_bytes >= self.max_out_buffered_bytes {
                return (in_consumed, out_written, StreamStatus::Ok);
            }

            if self.paused_at_eos {
                if self.in_flight > 0 {
                    if let Err(err) = self.wait_one_block() {
                        self.errored = Some(err);
                        return (in_consumed, out_written, err);
                    }
                    continue;
                }
                if in_consumed < input.len() && self.can_feed_more() {
                    continue;
                }
                return (in_consumed, out_written, StreamStatus::Ok);
            }

            // If input backpressure paused feeding, wait for an in-flight block when output has space.
            if in_consumed < input.len() && !self.can_feed_more() {
                if output_full && self.out_buffered_bytes > 0 {
                    return (in_consumed, out_written, StreamStatus::Ok);
                }
                if self.in_flight > 0 {
                    if let Err(err) = self.wait_one_block() {
                        self.errored = Some(err);
                        return (in_consumed, out_written, err);
                    }
                    continue;
                }
            }

            if in_consumed == input.len() {
                let head_ready_to_wait = self.head_id < self.total_match_end_id()
                    && self.end_id < self.total_match_end_id()
                    && self.submitted.contains(&(self.head_id, self.end_id))
                    && !self.results.contains_key(&(self.head_id, self.end_id))
                    && self.in_flight > 0
                    && !output_full;
                if head_ready_to_wait {
                    if let Err(err) = self.wait_one_block() {
                        self.errored = Some(err);
                        return (in_consumed, out_written, err);
                    }
                    continue;
                }
                return (in_consumed, out_written, StreamStatus::Ok);
            }

            if output_full && self.out_buffered_bytes >= self.max_out_buffered_bytes {
                return (in_consumed, out_written, StreamStatus::Ok);
            }
        }
    }

    fn drain_output(&mut self, dst: &mut [u8]) -> usize {
        let mut written = 0usize;
        while written < dst.len() {
            let Some(front) = self.out_chunks.front() else {
                break;
            };
            let avail = &front[self.out_chunk_offset..];
            let copy_len = avail.len().min(dst.len() - written);
            dst[written..written + copy_len].copy_from_slice(&avail[..copy_len]);
            written += copy_len;
            self.out_chunk_offset += copy_len;
            self.out_buffered_bytes -= copy_len;

            if self.out_chunk_offset == front.len() {
                if let Some(mut chunk) = self.out_chunks.pop_front() {
                    chunk.clear();
                    let _ = self.plain_tx.try_send(chunk);
                }
                self.out_chunk_offset = 0;
            }
        }
        written
    }

    fn feed_input_slice(
        &mut self,
        input: &[u8],
        in_consumed: &mut usize,
    ) -> Result<(), StreamStatus> {
        while !self.header_validated && *in_consumed < input.len() {
            let abs_pos = self.base_byte_offset + self.in_buf.len();
            let b = input[*in_consumed];
            let valid = match abs_pos {
                0 => b == b'B',
                1 => b == b'Z',
                2 => b == b'h',
                3 => (b'1'..=b'9').contains(&b),
                _ => true,
            };
            if !valid {
                return Err(StreamStatus::DataErrorMagic);
            }
            self.in_buf.push(b);
            *in_consumed += 1;
            if abs_pos == 3 {
                self.block_size_100k = b - b'0';
                self.header_validated = true;
                self.scanned_abs_byte = 4;
            }
        }

        if !self.header_validated || *in_consumed >= input.len() {
            return Ok(());
        }

        if self.check_existing_eos_ready() {
            return Ok(());
        }

        let prev_in_len = self.in_buf.len();
        let cur_abs_len_before = self.base_byte_offset + prev_in_len;
        let mut max_take = (input.len() - *in_consumed).min(STREAM_CHUNK_FEED_LIMIT);
        if let Some(eos_end_abs) = self.next_unrejected_eos_end_abs_byte() {
            let target_end_abs = if self.ready_to_consume_final_eos_byte() {
                eos_end_abs
            } else {
                eos_end_abs.saturating_sub(1)
            };
            max_take = max_take.min(target_end_abs.saturating_sub(cur_abs_len_before));
        }
        if max_take == 0 {
            self.check_existing_eos_ready();
            return Ok(());
        }
        self.in_buf
            .extend_from_slice(&input[*in_consumed..*in_consumed + max_take]);
        *in_consumed += max_take;

        let scan_start_abs = self
            .scanned_abs_byte
            .saturating_sub(7)
            .max(self.base_byte_offset)
            .max(4);
        let scan_start_local = scan_start_abs - self.base_byte_offset;
        let new_matches = self.scanner.scan_range(&self.in_buf, scan_start_local);
        self.scanned_abs_byte = self.base_byte_offset + self.in_buf.len();

        for mut m in new_matches {
            let abs_bit = self.base_byte_offset * 8 + m.bit_offset;
            if self.last_scanned_bit.is_some_and(|prev| abs_bit <= prev) {
                continue;
            }
            m.bit_offset = abs_bit;
            self.last_scanned_bit = Some(abs_bit);

            if self.base_match_id == 0 && self.matches.is_empty() && abs_bit != 32 {
                return Err(StreamStatus::DataError);
            }
            self.matches.push_back(m);

            if m.kind == MagicKind::Eos {
                let eos_end_abs_byte = (abs_bit + 80).div_ceil(8);
                let target_end_abs = if self.ready_to_consume_final_eos_byte() {
                    eos_end_abs_byte
                } else {
                    eos_end_abs_byte.saturating_sub(1)
                };
                let cur_abs_len = self.base_byte_offset + self.in_buf.len();
                if target_end_abs <= cur_abs_len {
                    let target_local = target_end_abs - self.base_byte_offset;
                    if target_local >= prev_in_len {
                        let excess = self.in_buf.len() - target_local;
                        self.in_buf.truncate(target_local);
                        *in_consumed -= excess;
                        self.scanned_abs_byte = target_end_abs;
                        self.paused_at_eos = true;
                        break;
                    }
                }
            }
        }

        if !self.paused_at_eos {
            self.check_existing_eos_ready();
        }

        if !self.paused_at_eos
            && self.base_match_id == 0
            && self.matches.is_empty()
            && self.base_byte_offset + self.in_buf.len() >= 10
        {
            return Err(StreamStatus::DataError);
        }

        if self.matches.len() < 2
            && self.in_buf.len() > MAX_BLOCK_COMPRESSED_BITS / 8 + 256 * 1024
        {
            return Err(StreamStatus::DataError);
        }

        Ok(())
    }

    fn next_unrejected_eos_end_abs_byte(&self) -> Option<usize> {
        let start_id = if self
            .match_at(self.head_id)
            .is_some_and(|m| m.kind == MagicKind::Eos)
        {
            self.head_id
        } else {
            self.end_id
        };
        let start_idx = start_id.saturating_sub(self.base_match_id) as usize;
        for &m in self.matches.iter().skip(start_idx) {
            if m.kind == MagicKind::Eos {
                return Some((m.bit_offset + 80).div_ceil(8));
            }
        }
        None
    }

    fn check_existing_eos_ready(&mut self) -> bool {
        if self.ready_to_consume_final_eos_byte() {
            return false;
        }
        let cur_abs_len = self.base_byte_offset + self.in_buf.len();
        if let Some(eos_end_abs_byte) = self.next_unrejected_eos_end_abs_byte() {
            if eos_end_abs_byte.saturating_sub(1) <= cur_abs_len {
                self.paused_at_eos = true;
                return true;
            }
        }
        false
    }

    fn advance_pipeline(
        &mut self,
        output: &mut [u8],
        out_written: &mut usize,
    ) -> Result<(), StreamStatus> {
        self.poll_results()?;

        loop {
            let total_end = self.total_match_end_id();
            if self.head_id >= total_end {
                break;
            }

            let Some(head_match) = self.match_at(self.head_id) else {
                break;
            };

            if head_match.kind == MagicKind::Eos {
                let eos_bit = head_match.bit_offset;
                let eos_end_abs_byte = (eos_bit + 80).div_ceil(8);
                if self.base_byte_offset + self.in_buf.len() < eos_end_abs_byte {
                    break;
                }
                let local_crc_bit = (eos_bit + 48) - self.base_byte_offset * 8;
                let Some(stored_crc) = read_u32_at_bit(&self.in_buf, local_crc_bit) else {
                    break;
                };
                if stored_crc != self.combined_crc {
                    return Err(StreamStatus::DataError);
                }
                self.eos_confirmed = true;
                self.paused_at_eos = true;
                break;
            }

            if self.end_id < total_end {
                let key = (self.head_id, self.end_id);
                if !self.submitted.contains(&key) && !self.results.contains_key(&key) {
                    if self.threads > 1 && self.in_flight >= self.max_in_flight {
                        self.wait_one_block()?;
                        continue;
                    }
                    self.submit_pair(self.head_id, self.end_id);
                }
            }

            if self.threads > 1 {
                if self.spec_id < self.head_id {
                    self.spec_id = self.head_id;
                }
                while self.in_flight < self.max_in_flight
                    && self.out_buffered_bytes + self.in_flight * 900_000
                        < self.max_out_buffered_bytes
                    && self.spec_id + 1 < total_end
                {
                    if self
                        .match_at(self.spec_id)
                        .is_some_and(|m| m.kind == MagicKind::Eos)
                    {
                        break;
                    }
                    let key = (self.spec_id, self.spec_id + 1);
                    if !self.submitted.contains(&key) && !self.results.contains_key(&key) {
                        self.submit_pair(self.spec_id, self.spec_id + 1);
                    }
                    self.spec_id += 1;
                }
            }

            self.poll_results()?;

            let head_key = (self.head_id, self.end_id);
            let Some(res) = self.results.remove(&head_key) else {
                break;
            };

            match res {
                Ok((mut plain, block_crc)) => {
                    self.combined_crc = update_combined_crc(self.combined_crc, block_crc);
                    if !plain.is_empty() {
                        self.out_buffered_bytes += plain.len();
                        self.out_chunks.push_back(plain);
                        *out_written += self.drain_output(&mut output[*out_written..]);
                    } else {
                        plain.clear();
                        let _ = self.plain_tx.try_send(plain);
                    }
                    self.head_id = self.end_id;
                    self.end_id = self.head_id + 1;
                    if self.spec_id < self.head_id {
                        self.spec_id = self.head_id;
                    }
                    while self.base_match_id < self.head_id {
                        self.matches.pop_front();
                        self.base_match_id += 1;
                    }
                    let keep_head = self.head_id;
                    self.results.retain(|k, _| k.0 >= keep_head);
                    self.submitted.retain(|k| k.0 >= keep_head);
                    self.trim_in_buf();
                }
                Err(_) => {
                    if self
                        .match_at(self.end_id)
                        .is_some_and(|m| m.kind == MagicKind::Eos)
                    {
                        self.paused_at_eos = false;
                    }
                    let Some(end_match) = self.match_at(self.end_id) else {
                        return Err(StreamStatus::DataError);
                    };
                    let span_bits = end_match.bit_offset - head_match.bit_offset;
                    if self.end_id - self.head_id >= MAX_FALSE_POSITIVES_PER_BLOCK as u64
                        || span_bits > MAX_BLOCK_COMPRESSED_BITS
                    {
                        return Err(StreamStatus::DataError);
                    }
                    self.end_id += 1;
                }
            }
        }

        Ok(())
    }

    fn submit_pair(&mut self, start_id: u64, end_id: u64) {
        let key = (start_id, end_id);
        let Some(start_m) = self.match_at(start_id) else {
            self.results.insert(key, Err(CodecError::DataError));
            return;
        };
        let Some(end_m) = self.match_at(end_id) else {
            self.results.insert(key, Err(CodecError::DataError));
            return;
        };
        let base_bit = self.base_byte_offset * 8;
        let start_local = start_m.bit_offset - base_bit;
        let end_local = end_m.bit_offset - base_bit;

        if self.threads == 1 {
            let res = decode_block_inline(
                &self.in_buf,
                start_local,
                end_local,
                self.block_size_100k,
                self.small,
                &self.plain_rx,
            );
            self.submitted.insert(key);
            self.results.insert(key, res);
            return;
        }

        if spawn_block_decode(
            &self.in_buf,
            start_local,
            end_local,
            self.block_size_100k,
            self.small,
            key,
            &self.tx,
            &self.slice_rx,
            &self.slice_tx,
            &self.plain_rx,
            &self.plain_tx,
        ) {
            self.submitted.insert(key);
            self.in_flight += 1;
        } else {
            self.results.insert(key, Err(CodecError::DataError));
        }
    }

    fn poll_results(&mut self) -> Result<(), StreamStatus> {
        if self.in_flight == 0 {
            return Ok(());
        }
        loop {
            match self.rx.try_recv() {
                Ok((key, res)) => {
                    self.in_flight -= 1;
                    self.results.insert(key, res);
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Err(StreamStatus::ConfigError),
            }
        }
        Ok(())
    }

    fn wait_one_block(&mut self) -> Result<(), StreamStatus> {
        match self.rx.recv() {
            Ok((key, res)) => {
                self.in_flight -= 1;
                self.results.insert(key, res);
                Ok(())
            }
            Err(_) => Err(StreamStatus::ConfigError),
        }
    }

    fn trim_in_buf(&mut self) {
        let Some(front) = self.matches.front() else {
            return;
        };
        let keep_from_abs_byte = front.bit_offset / 8;
        if keep_from_abs_byte > self.base_byte_offset + IN_BUF_TRIM_THRESHOLD {
            let drain_len = keep_from_abs_byte - self.base_byte_offset;
            self.in_buf.drain(..drain_len);
            self.base_byte_offset += drain_len;
        }
    }
}

/// Decompresses `input` directly into `output` in a single call (`BZ2_bzBuffToBuffDecompress`).
pub fn decompress_buffer(
    input: &[u8],
    output: &mut [u8],
    small: bool,
    verbosity: i32,
) -> Result<usize, StreamStatus> {
    if !(0..=4).contains(&verbosity) {
        return Err(StreamStatus::ParamError);
    }

    let threads = configured_threads();
    if threads == 1 || input.len() < 128 * 1024 {
        return sys_decompress_into(input, output, small);
    }

    if &input[0..3] != b"BZh" || !(b'1'..=b'9').contains(&input[3]) {
        return Err(StreamStatus::DataErrorMagic);
    }
    let block_size_100k = input[3] - b'0';

    let matches = StreamScanner::new().scan_all(input);
    if matches.is_empty() || matches[0].bit_offset != 32 {
        return sys_decompress_into(input, output, small);
    }

    if matches[0].kind == MagicKind::Eos {
        if input.len() < 14 {
            return Err(StreamStatus::UnexpectedEof);
        }
        if read_u32_at_bit(input, 80) != Some(0) {
            return Err(StreamStatus::DataError);
        }
        return Ok(0);
    }

    let max_in_flight = threads * 2;
    let (tx, rx) = unbounded::<((usize, usize), DecompressJobResult)>();
    let (slice_tx, slice_rx) = bounded::<Vec<u8>>(max_in_flight + 4);
    let (plain_tx, plain_rx) = bounded::<Vec<u8>>(max_in_flight + 4);
    let mut submitted: HashSet<(usize, usize)> = HashSet::new();
    let mut results: BTreeMap<(usize, usize), DecompressJobResult> = BTreeMap::new();
    let mut head_idx = 0usize;
    let mut end_idx = 1usize;
    let mut spec_idx = 1usize;
    let mut in_flight = 0usize;
    let mut combined_crc = 0u32;
    let mut out_pos = 0usize;

    loop {
        if end_idx >= matches.len()
            || end_idx - head_idx > MAX_FALSE_POSITIVES_PER_BLOCK
        {
            return sys_decompress_into(input, output, small);
        }

        let head_key = (head_idx, end_idx);
        if !submitted.contains(&head_key) && !results.contains_key(&head_key) {
            while in_flight >= max_in_flight {
                let Ok((k, r)) = rx.recv() else {
                    return Err(StreamStatus::ConfigError);
                };
                in_flight -= 1;
                results.insert(k, r);
            }
            if spawn_block_decode(
                input,
                matches[head_idx].bit_offset,
                matches[end_idx].bit_offset,
                block_size_100k,
                small,
                head_key,
                &tx,
                &slice_rx,
                &slice_tx,
                &plain_rx,
                &plain_tx,
            ) {
                submitted.insert(head_key);
                in_flight += 1;
            } else {
                results.insert(head_key, Err(CodecError::DataError));
            }
        }

        if spec_idx < head_idx {
            spec_idx = head_idx;
        }
        while in_flight < max_in_flight && spec_idx + 1 < matches.len() {
            if matches[spec_idx].kind == MagicKind::Eos {
                break;
            }
            let key = (spec_idx, spec_idx + 1);
            if !submitted.contains(&key) && !results.contains_key(&key) {
                if spawn_block_decode(
                    input,
                    matches[spec_idx].bit_offset,
                    matches[spec_idx + 1].bit_offset,
                    block_size_100k,
                    small,
                    key,
                    &tx,
                    &slice_rx,
                    &slice_tx,
                    &plain_rx,
                    &plain_tx,
                ) {
                    submitted.insert(key);
                    in_flight += 1;
                } else {
                    results.insert(key, Err(CodecError::DataError));
                }
            }
            spec_idx += 1;
        }

        while let Ok((k, r)) = rx.try_recv() {
            in_flight -= 1;
            results.insert(k, r);
        }

        if let Some(res) = results.remove(&head_key) {
            match res {
                Ok((mut plain, block_crc)) => {
                    combined_crc = update_combined_crc(combined_crc, block_crc);
                    if out_pos + plain.len() > output.len() {
                        return Err(StreamStatus::OutbuffFull);
                    }
                    output[out_pos..out_pos + plain.len()].copy_from_slice(&plain);
                    out_pos += plain.len();
                    plain.clear();
                    let _ = plain_tx.try_send(plain);

                    head_idx = end_idx;
                    end_idx = head_idx + 1;
                    if spec_idx < head_idx {
                        spec_idx = head_idx;
                    }
                    results.retain(|k, _| k.0 >= head_idx);
                    submitted.retain(|k| k.0 >= head_idx);

                    if matches[head_idx].kind == MagicKind::Eos {
                        let eos_bit = matches[head_idx].bit_offset;
                        if eos_bit + 80 > input.len() * 8 {
                            return Err(StreamStatus::UnexpectedEof);
                        }
                        match read_u32_at_bit(input, eos_bit + 48) {
                            Some(stored) if stored == combined_crc => return Ok(out_pos),
                            _ => return sys_decompress_into(input, output, small),
                        }
                    }
                }
                Err(_) => {
                    end_idx += 1;
                }
            }
        } else {
            if in_flight == 0 {
                return sys_decompress_into(input, output, small);
            }
            let Ok((k, r)) = rx.recv() else {
                return Err(StreamStatus::ConfigError);
            };
            in_flight -= 1;
            results.insert(k, r);
        }
    }
}
