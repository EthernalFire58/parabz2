//! Parallel block compression pipeline (`ParallelCompressor` and `compress_buffer`).

use std::collections::BTreeMap;
use std::mem;

use crossbeam_channel::{bounded, unbounded, Receiver, Sender, TryRecvError};

use crate::codec::{
    compress_single_block, empty_stream_bytes, max_raw_block_size, BitStitcher, CodecError,
    CompressedBlock,
};
use crate::ffi::sys_codec::sys_compress_buffer;
use crate::pipeline::pool::{configured_threads, spawn_task};
use crate::pipeline::{codec_error_to_status, CompressAction, StreamStatus};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Running,
    Flushing,
    Finishing,
    Finished,
}

/// Multi-threaded block-parallel streaming bzip2 compressor.
pub struct ParallelCompressor {
    block_size_100k: u8,
    work_factor: i32,
    threads: usize,
    raw_chunk_limit: usize,
    staging: Vec<u8>,
    stitcher: BitStitcher,
    next_seq: u64,
    next_emit_seq: u64,
    in_flight: usize,
    max_in_flight: usize,
    pending: BTreeMap<u64, Result<CompressedBlock, CodecError>>,
    tx: Sender<(u64, Result<CompressedBlock, CodecError>)>,
    rx: Receiver<(u64, Result<CompressedBlock, CodecError>)>,
    chunk_tx: Sender<Vec<u8>>,
    chunk_rx: Receiver<Vec<u8>>,
    mode: Mode,
    flushing_blocks_submitted: bool,
    eos_emitted: bool,
    errored: Option<StreamStatus>,
}

impl ParallelCompressor {
    /// Creates a new streaming compressor matching `BZ2_bzCompressInit` semantics.
    pub fn new(
        block_size_100k: u8,
        verbosity: i32,
        work_factor: i32,
        threads: usize,
    ) -> Result<Self, StreamStatus> {
        if !(1..=9).contains(&block_size_100k)
            || !(0..=4).contains(&verbosity)
            || !(0..=250).contains(&work_factor)
        {
            return Err(StreamStatus::ParamError);
        }

        let threads = threads.max(1);
        let max_in_flight = threads * 2;
        let raw_chunk_limit = max_raw_block_size(block_size_100k);
        let (tx, rx) = unbounded();
        let (chunk_tx, chunk_rx) = bounded(max_in_flight + 2);

        Ok(Self {
            block_size_100k,
            work_factor,
            threads,
            raw_chunk_limit,
            staging: Vec::with_capacity(raw_chunk_limit),
            stitcher: BitStitcher::new(block_size_100k),
            next_seq: 0,
            next_emit_seq: 0,
            in_flight: 0,
            max_in_flight,
            pending: BTreeMap::new(),
            tx,
            rx,
            chunk_tx,
            chunk_rx,
            mode: Mode::Running,
            flushing_blocks_submitted: false,
            eos_emitted: false,
            errored: None,
        })
    }

    /// Returns the number of staged raw input bytes currently held before block dispatch.
    pub fn buffered_input_bytes(&self) -> usize {
        self.staging.len()
    }

    /// Returns the number of completed compressed output bytes waiting to be drained.
    pub fn buffered_output_bytes(&self) -> usize {
        self.stitcher.pending_len()
    }

    /// Returns the number of compressed blocks currently in flight on worker threads.
    pub fn in_flight_blocks(&self) -> usize {
        self.in_flight
    }

    /// Processes input bytes and produces compressed output according to `action`.
    pub fn process(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        action: CompressAction,
    ) -> (usize, usize, StreamStatus) {
        if self.mode == Mode::Finished || self.errored.is_some() {
            return (0, 0, StreamStatus::SequenceError);
        }

        match (self.mode, action) {
            (Mode::Flushing, CompressAction::Run)
            | (Mode::Flushing, CompressAction::Finish)
            | (Mode::Finishing, CompressAction::Run)
            | (Mode::Finishing, CompressAction::Flush) => {
                return (0, 0, StreamStatus::SequenceError);
            }
            _ => {}
        }

        let mut consumed = 0usize;
        let mut written = self.stitcher.take_available(output);

        match action {
            CompressAction::Run => {
                if let Err(status) = self.feed_input(input, &mut consumed, output, &mut written) {
                    return (consumed, written, status);
                }
                if let Err(status) = self.poll_completed() {
                    return (consumed, written, status);
                }
                written += self.stitcher.take_available(&mut output[written..]);
                (consumed, written, StreamStatus::RunOk)
            }
            CompressAction::Flush => {
                self.mode = Mode::Flushing;
                if !self.flushing_blocks_submitted {
                    if let Err(status) = self.feed_input(input, &mut consumed, output, &mut written)
                    {
                        return (consumed, written, status);
                    }
                    if consumed == input.len() {
                        if !self.staging.is_empty() {
                            if let Err(status) = self.ensure_flight_capacity() {
                                return (consumed, written, status);
                            }
                            if let Err(status) = self.submit_staging() {
                                return (consumed, written, status);
                            }
                        }
                        if let Err(status) = self.drain_all_in_flight() {
                            return (consumed, written, status);
                        }
                        self.flushing_blocks_submitted = true;
                    }
                }
                written += self.stitcher.take_available(&mut output[written..]);
                if self.flushing_blocks_submitted && self.stitcher.pending_len() == 0 {
                    self.mode = Mode::Running;
                    self.flushing_blocks_submitted = false;
                    (consumed, written, StreamStatus::RunOk)
                } else {
                    (consumed, written, StreamStatus::FlushOk)
                }
            }
            CompressAction::Finish => {
                self.mode = Mode::Finishing;
                if !self.eos_emitted {
                    if let Err(status) = self.feed_input(input, &mut consumed, output, &mut written)
                    {
                        return (consumed, written, status);
                    }
                    if consumed == input.len() {
                        if !self.staging.is_empty() {
                            if let Err(status) = self.ensure_flight_capacity() {
                                return (consumed, written, status);
                            }
                            if let Err(status) = self.submit_staging() {
                                return (consumed, written, status);
                            }
                        }
                        if let Err(status) = self.drain_all_in_flight() {
                            return (consumed, written, status);
                        }
                        self.stitcher.finish();
                        self.eos_emitted = true;
                    }
                }
                written += self.stitcher.take_available(&mut output[written..]);
                if self.eos_emitted && self.stitcher.pending_len() == 0 {
                    self.mode = Mode::Finished;
                    (consumed, written, StreamStatus::StreamEnd)
                } else {
                    (consumed, written, StreamStatus::FinishOk)
                }
            }
        }
    }

    fn feed_input(
        &mut self,
        input: &[u8],
        consumed: &mut usize,
        output: &mut [u8],
        written: &mut usize,
    ) -> Result<(), StreamStatus> {
        while *consumed < input.len() {
            if self.stitcher.pending_len() > 0 && *written == output.len() {
                break;
            }
            let space = self.raw_chunk_limit - self.staging.len();
            let take = (input.len() - *consumed).min(space);
            self.staging
                .extend_from_slice(&input[*consumed..*consumed + take]);
            *consumed += take;

            if self.staging.len() == self.raw_chunk_limit {
                self.ensure_flight_capacity()?;
                self.submit_staging()?;
                self.poll_completed()?;
                *written += self.stitcher.take_available(&mut output[*written..]);
            }
        }
        Ok(())
    }

    fn ensure_flight_capacity(&mut self) -> Result<(), StreamStatus> {
        while self.in_flight >= self.max_in_flight {
            self.wait_one_block()?;
        }
        Ok(())
    }

    fn take_recycled_chunk(&self) -> Vec<u8> {
        match self.chunk_rx.try_recv() {
            Ok(mut buf) => {
                buf.clear();
                buf
            }
            Err(_) => Vec::with_capacity(self.raw_chunk_limit),
        }
    }

    fn submit_staging(&mut self) -> Result<(), StreamStatus> {
        let seq = self.next_seq;
        self.next_seq += 1;

        if self.threads == 1 {
            let res = compress_single_block(&self.staging, self.block_size_100k, self.work_factor);
            self.staging.clear();
            match res {
                Ok(block) => {
                    self.stitcher.push_block(&block);
                    self.next_emit_seq += 1;
                    return Ok(());
                }
                Err(err) => {
                    let status = codec_error_to_status(err);
                    self.errored = Some(status);
                    return Err(status);
                }
            }
        }

        let next_buf = self.take_recycled_chunk();
        let mut chunk = mem::replace(&mut self.staging, next_buf);

        self.in_flight += 1;
        let block_size_100k = self.block_size_100k;
        let work_factor = self.work_factor;
        let tx = self.tx.clone();
        let chunk_tx = self.chunk_tx.clone();
        spawn_task(move || {
            let res = compress_single_block(&chunk, block_size_100k, work_factor);
            chunk.clear();
            let _ = chunk_tx.try_send(chunk);
            let _ = tx.send((seq, res));
        });
        Ok(())
    }

    fn poll_completed(&mut self) -> Result<(), StreamStatus> {
        if self.in_flight == 0 && self.pending.is_empty() {
            return Ok(());
        }
        loop {
            match self.rx.try_recv() {
                Ok((seq, res)) => {
                    self.in_flight -= 1;
                    self.pending.insert(seq, res);
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    let status = StreamStatus::ConfigError;
                    self.errored = Some(status);
                    return Err(status);
                }
            }
        }
        self.flush_ordered_pending()
    }

    fn wait_one_block(&mut self) -> Result<(), StreamStatus> {
        match self.rx.recv() {
            Ok((seq, res)) => {
                self.in_flight -= 1;
                self.pending.insert(seq, res);
                self.flush_ordered_pending()
            }
            Err(_) => {
                let status = StreamStatus::ConfigError;
                self.errored = Some(status);
                Err(status)
            }
        }
    }

    fn drain_all_in_flight(&mut self) -> Result<(), StreamStatus> {
        while self.in_flight > 0 {
            self.wait_one_block()?;
        }
        self.flush_ordered_pending()
    }

    fn flush_ordered_pending(&mut self) -> Result<(), StreamStatus> {
        while let Some(res) = self.pending.remove(&self.next_emit_seq) {
            match res {
                Ok(block) => {
                    self.stitcher.push_block(&block);
                    self.next_emit_seq += 1;
                }
                Err(err) => {
                    let status = codec_error_to_status(err);
                    self.errored = Some(status);
                    return Err(status);
                }
            }
        }
        Ok(())
    }
}

/// Compresses `input` directly into `output` in a single call (`BZ2_bzBuffToBuffCompress`).
pub fn compress_buffer(
    input: &[u8],
    output: &mut [u8],
    block_size_100k: u8,
    verbosity: i32,
    work_factor: i32,
) -> Result<usize, StreamStatus> {
    if !(1..=9).contains(&block_size_100k)
        || !(0..=4).contains(&verbosity)
        || !(0..=250).contains(&work_factor)
    {
        return Err(StreamStatus::ParamError);
    }

    if input.is_empty() {
        let empty = empty_stream_bytes(block_size_100k);
        if output.len() < empty.len() {
            return Err(StreamStatus::OutbuffFull);
        }
        output[..empty.len()].copy_from_slice(&empty);
        return Ok(empty.len());
    }

    let threads = configured_threads();
    let raw_chunk_limit = max_raw_block_size(block_size_100k);

    if threads == 1 || input.len() <= raw_chunk_limit {
        let compressed = sys_compress_buffer(input, block_size_100k, work_factor)
            .map_err(StreamStatus::from_code)?;
        if compressed.len() > output.len() {
            return Err(StreamStatus::OutbuffFull);
        }
        output[..compressed.len()].copy_from_slice(&compressed);
        return Ok(compressed.len());
    }

    let max_in_flight = threads * 2;
    let (tx, rx) = unbounded::<(usize, Result<CompressedBlock, CodecError>)>();
    let (chunk_tx, chunk_rx) = bounded::<Vec<u8>>(max_in_flight + 2);
    let mut stitcher = BitStitcher::new(block_size_100k);
    let mut pending: BTreeMap<usize, Result<CompressedBlock, CodecError>> = BTreeMap::new();
    let mut next_emit_seq = 0usize;
    let mut in_flight = 0usize;
    let mut out_pos = 0usize;

    for (seq, slice) in input.chunks(raw_chunk_limit).enumerate() {
        while in_flight >= max_in_flight {
            let (done_seq, res) = rx.recv().map_err(|_| StreamStatus::ConfigError)?;
            in_flight -= 1;
            pending.insert(done_seq, res);
            drain_buffer_stitcher(
                &mut pending,
                &mut next_emit_seq,
                &mut stitcher,
                output,
                &mut out_pos,
            )?;
        }

        let mut chunk = match chunk_rx.try_recv() {
            Ok(mut buf) => {
                buf.clear();
                buf
            }
            Err(_) => Vec::with_capacity(raw_chunk_limit),
        };
        chunk.extend_from_slice(slice);

        let tx_job = tx.clone();
        let chunk_tx_job = chunk_tx.clone();
        in_flight += 1;
        spawn_task(move || {
            let res = compress_single_block(&chunk, block_size_100k, work_factor);
            chunk.clear();
            let _ = chunk_tx_job.try_send(chunk);
            let _ = tx_job.send((seq, res));
        });

        while let Ok((done_seq, res)) = rx.try_recv() {
            in_flight -= 1;
            pending.insert(done_seq, res);
        }
        drain_buffer_stitcher(
            &mut pending,
            &mut next_emit_seq,
            &mut stitcher,
            output,
            &mut out_pos,
        )?;
    }

    while in_flight > 0 {
        let (done_seq, res) = rx.recv().map_err(|_| StreamStatus::ConfigError)?;
        in_flight -= 1;
        pending.insert(done_seq, res);
        drain_buffer_stitcher(
            &mut pending,
            &mut next_emit_seq,
            &mut stitcher,
            output,
            &mut out_pos,
        )?;
    }

    stitcher.finish();
    if stitcher.pending_len() > output.len() - out_pos {
        return Err(StreamStatus::OutbuffFull);
    }
    out_pos += stitcher.take_available(&mut output[out_pos..]);
    debug_assert_eq!(stitcher.pending_len(), 0);
    Ok(out_pos)
}

fn drain_buffer_stitcher(
    pending: &mut BTreeMap<usize, Result<CompressedBlock, CodecError>>,
    next_emit_seq: &mut usize,
    stitcher: &mut BitStitcher,
    output: &mut [u8],
    out_pos: &mut usize,
) -> Result<(), StreamStatus> {
    while let Some(res) = pending.remove(next_emit_seq) {
        match res {
            Ok(block) => {
                stitcher.push_block(&block);
                *next_emit_seq += 1;
                *out_pos += stitcher.take_available(&mut output[*out_pos..]);
                if stitcher.pending_len() > output.len() - *out_pos {
                    return Err(StreamStatus::OutbuffFull);
                }
            }
            Err(err) => return Err(codec_error_to_status(err)),
        }
    }
    Ok(())
}
