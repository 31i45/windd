// copy.rs — core copy loop logic for windd
//
// Contains the main read-convert-write loop and its sub-functions:
//   CopyParams       — precomputed loop parameters (from Settings, computed once)
//   copy_loop()      — main read-convert-write loop
//   flush_remaining() — flush accumulated/pending data at EOF
//   read_one_block() — read one input block (handles fullblock/noerror)
//   write_output()  — write to output (handles TWOBUFS accumulation)
//   process_block_unblock() — conv=block/unblock conversion
//   WriteContext     — bundles error-formatting params for write operations

use std::borrow::Cow;
use std::io::{Read, Write};
use std::time::Instant;

use crate::args::{Conv, Count, IoFlag, Settings, StatusLevel};
use crate::conv_tables;
use crate::io::OutputTarget;
use crate::stats::{print_progress, Stats};
use crate::volume;

// ===== Copy parameters (computed once from Settings) =====

pub struct CopyParams {
    pub ibs: usize,
    pub obs: usize,
    pub cbs: usize,
    pub twobufs: bool,
    pub has_conv: bool,
    pub need_swap: bool,
    pub need_lcase: bool,
    pub need_ucase: bool,
    pub need_sync: bool,
    pub need_noerror: bool,
    pub need_char_conv: bool,
    pub need_block: bool,
    pub need_unblock: bool,
    pub need_sparse: bool,
    pub fullblock: bool,
    pub max_blocks: Option<u64>,
    pub max_bytes: Option<u64>,
    pub buf_size: usize,
    pub progress_interval: std::time::Duration,
}

impl CopyParams {
    pub fn from_settings(s: &Settings) -> Self {
        let ibs = s.ibs as usize;
        let obs = s.obs as usize;
        let cbs = s.cbs as usize;

        // Determine if we need TWOBUFS (separate input/output buffers).
        //
        // GNU dd uses TWOBUFS when:
        //   1. bs= was NOT explicitly set (ibs and obs may differ, need accumulation)
        //   2. ANY conv= conversion is active (conversions transform data between
        //      input and output, requiring separate buffers)
        //
        // When bs= IS set and no conv= is active, ibs==obs==bs and a single
        // buffer suffices (read directly into the write buffer).
        let bs_unifies_buffers = s.bs_explicit;
        let conv_active = s.conv.iter().any(|c| matches!(c,
            Conv::Ascii | Conv::Ebcdic | Conv::Ibm
            | Conv::Block | Conv::Unblock
            | Conv::Lcase | Conv::Ucase | Conv::Swab
        ));
        let twobufs = !bs_unifies_buffers || conv_active;

        // Use the larger of ibs and obs for the buffer when twobufs
        let buf_size = if twobufs { std::cmp::max(ibs, obs) } else { ibs };

        // Count limit
        let count_is_bytes = s.iflag.contains(&IoFlag::CountBytes);
        let max_blocks: Option<u64> = match s.count {
            Some(Count::Bytes(b)) => Some((b + s.ibs - 1) / s.ibs), // round up
            Some(Count::Blocks(n)) if count_is_bytes => Some((n + s.ibs - 1) / s.ibs),
            Some(Count::Blocks(n)) => Some(n),
            None => None,
        };
        let max_bytes: Option<u64> = match s.count {
            Some(Count::Bytes(b)) => Some(b),
            Some(Count::Blocks(n)) if count_is_bytes => Some(n),
            Some(Count::Blocks(n)) => Some(n * s.ibs),
            None => None,
        };

        CopyParams {
            ibs,
            obs,
            cbs,
            twobufs,
            has_conv: !s.conv.is_empty(),
            need_swap: s.conv.contains(&Conv::Swab),
            need_lcase: s.conv.contains(&Conv::Lcase),
            need_ucase: s.conv.contains(&Conv::Ucase),
            need_sync: s.conv.contains(&Conv::Sync),
            need_noerror: s.conv.contains(&Conv::NoError),
            need_char_conv: s.conv.contains(&Conv::Ascii)
                || s.conv.contains(&Conv::Ebcdic)
                || s.conv.contains(&Conv::Ibm),
            need_block: s.conv.contains(&Conv::Block),
            need_unblock: s.conv.contains(&Conv::Unblock),
            need_sparse: s.conv.contains(&Conv::Sparse),
            fullblock: s.iflag.contains(&IoFlag::Fullblock),
            max_blocks,
            max_bytes,
            buf_size,
            progress_interval: std::time::Duration::from_millis(1000), // GNU dd: 1 second
        }
    }
}

// ===== Write context — bundles error-formatting params for write operations =====
//
// `bytes_copied` is passed to `write_chunk` separately to avoid holding
// a long-lived mutable borrow that would conflict with other `stats` uses.

#[cfg(windows)]
pub struct WriteContext<'a> {
    pub output: &'a mut OutputTarget,
    pub sparse: bool,
    pub prog: &'a str,
    pub of_path: &'a str,
}

#[cfg(windows)]
impl<'a> WriteContext<'a> {
    /// Write a chunk to output, handling conv=sparse by seeking past all-NUL blocks.
    pub fn write_chunk(&mut self, chunk: &[u8], bytes_copied: &mut u64) -> Result<(), String> {
        if self.sparse && is_nul(chunk) {
            // Skip all-NUL block: advance output position by seeking.
            // OutputTarget::Device supports seek; Stdout does not (falls back to write).
            if self.output.try_sparse_seek(chunk.len() as u64) {
                *bytes_copied += chunk.len() as u64;
                return Ok(());
            }
            // Stdout or seek failed — write zeros
            self.output.write_all(chunk)
                .map_err(|e| format!("{}: writing to '{}': {}", self.prog, self.of_path, e))?;
            *bytes_copied += chunk.len() as u64;
        } else {
            self.output.write_all(chunk)
                .map_err(|e| format!("{}: writing to '{}': {}", self.prog, self.of_path, e))?;
            *bytes_copied += chunk.len() as u64;
        }
        Ok(())
    }
}

// ===== Statistics helper (unified — was duplicated 4× in original) =====

/// Record output statistics: full vs partial block.
fn record_output_stats(stats: &mut Stats, written: usize, obs: usize) {
    if written == obs {
        stats.records_out_full += 1;
    } else {
        stats.records_out_partial += 1;
    }
}

// ===== Read one input block =====

/// Read one input block, handling fullblock and noerror flags.
/// Returns Ok(n_read) where 0 means EOF. Also updates read stats.
#[cfg(windows)]
pub fn read_one_block(
    input: &mut Box<dyn Read>,
    read_buf: &mut [u8],
    target_read: usize,
    p: &CopyParams,
    prog: &str,
    if_name: &str,
    stats: &mut Stats,
) -> Result<usize, String> {
    let ibs = p.ibs;
    let n_read = if p.fullblock {
        // iflag=fullblock: accumulate full blocks
        let mut total = 0;
        loop {
            match input.read(&mut read_buf[total..target_read]) {
                Ok(0) => break,
                Ok(n) => {
                    total += n;
                    if total >= target_read { break; }
                }
                Err(e) if p.need_noerror => {
                    eprintln!("{}: error reading '{}': {}", prog, if_name, e);
                    if p.need_sync {
                        for b in &mut read_buf[total..target_read] { *b = 0; }
                        total = target_read;
                    }
                    break;
                }
                Err(e) => return Err(format!("{}: failed to read '{}': {}", prog, if_name, e)),
            }
        }
        total
    } else {
        loop {
            match input.read(&mut read_buf[..target_read]) {
                Ok(0) => break 0usize,
                Ok(n) => break n,
                Err(e) if p.need_noerror => {
                    eprintln!("{}: error reading '{}': {}", prog, if_name, e);
                    if p.need_sync {
                        for b in &mut read_buf[..target_read] { *b = 0; }
                        break target_read;
                    }
                    continue;
                }
                Err(e) => return Err(format!("{}: failed to read '{}': {}", prog, if_name, e)),
            }
        }
    };

    // Record stats: full vs partial read
    if n_read == ibs {
        stats.records_in_full += 1;
    } else {
        stats.records_in_partial += 1;
    }

    Ok(n_read)
}

// ===== Process conv=block / conv=unblock =====

/// Handle conv=block / conv=unblock conversion.
/// Records can span multiple ibs reads, so `conv_pending` persists
/// across calls. When neither block nor unblock is active, returns
/// the input data unchanged (Cow::Borrowed).
pub fn process_block_unblock<'a>(
    conv_pending: &mut Vec<u8>,
    data: &'a [u8],
    cbs: usize,
    need_block: bool,
    need_unblock: bool,
) -> Cow<'a, [u8]> {
    if need_block {
        conv_pending.extend_from_slice(data);
        let mut out = Vec::with_capacity(conv_pending.len());
        let mut last_emit = 0;
        for i in 0..conv_pending.len() {
            if conv_pending[i] == b'\n' {
                let record = &conv_pending[last_emit..i];
                if record.len() >= cbs {
                    out.extend_from_slice(&record[..cbs]);
                } else {
                    out.extend_from_slice(record);
                    out.resize(out.len() + (cbs - record.len()), b' ');
                }
                last_emit = i + 1;
            }
        }
        conv_pending.drain(0..last_emit);
        Cow::Owned(out)
    } else if need_unblock {
        conv_pending.extend_from_slice(data);
        let mut out = Vec::with_capacity(conv_pending.len());
        let mut pos = 0;
        while pos + cbs <= conv_pending.len() {
            let chunk = &conv_pending[pos..pos + cbs];
            let mut last_non_space = 0;
            for (j, &b) in chunk.iter().enumerate() {
                if b != b' ' { last_non_space = j + 1; }
            }
            out.extend_from_slice(&chunk[..last_non_space]);
            out.push(b'\n');
            pos += cbs;
        }
        conv_pending.drain(0..pos);
        Cow::Owned(out)
    } else {
        Cow::Borrowed(data)
    }
}

// ===== Write output data =====

/// Write `final_data` to output, handling TWOBUFS accumulation paths
/// and recording output statistics.
#[cfg(windows)]
pub fn write_output(
    wctx: &mut WriteContext,
    final_data: &[u8],
    p: &CopyParams,
    accum_buf: &mut Vec<u8>,
    accum_len: &mut usize,
    stats: &mut Stats,
) -> Result<(), String> {
    let ibs = p.ibs;
    let obs = p.obs;

    if p.twobufs && ibs != obs && !p.need_block && !p.need_unblock {
        // TWOBUFS path: accumulate to obs-sized output blocks
        let mut src_pos = 0;
        while src_pos < final_data.len() {
            let space = obs - *accum_len;
            let take = std::cmp::min(space, final_data.len() - src_pos);
            accum_buf[*accum_len..*accum_len + take]
                .copy_from_slice(&final_data[src_pos..src_pos + take]);
            *accum_len += take;
            src_pos += take;

            while *accum_len >= obs {
                let chunk = &accum_buf[..obs];
                wctx.write_chunk(chunk, &mut stats.bytes_copied)?;
                stats.records_out_full += 1;
                if *accum_len > obs {
                    let leftover = *accum_len - obs;
                    accum_buf.copy_within(obs..obs + leftover, 0);
                    *accum_len = leftover;
                } else {
                    *accum_len = 0;
                }
            }
        }
    } else if p.twobufs && (p.need_block || p.need_unblock) {
        // TWOBUFS + block/unblock: write in obs-sized chunks
        let mut src_pos = 0;
        while src_pos < final_data.len() {
            let to_write = std::cmp::min(obs, final_data.len() - src_pos);
            let chunk = &final_data[src_pos..src_pos + to_write];
            wctx.write_chunk(chunk, &mut stats.bytes_copied)?;
            record_output_stats(stats, to_write, obs);
            src_pos += to_write;
        }
    } else {
        // Non-twobufs path or bs=ibs=obs: write what we read
        let write_chunk = if p.twobufs { obs } else { final_data.len() };
        let mut written_total = 0;
        while written_total < final_data.len() {
            let to_write = std::cmp::min(write_chunk, final_data.len() - written_total);
            let chunk = &final_data[written_total..written_total + to_write];
            wctx.write_chunk(chunk, &mut stats.bytes_copied)?;
            written_total += to_write;
        }
        record_output_stats(stats, written_total, obs);
    }

    Ok(())
}

// ===== Main copy loop =====

#[cfg(windows)]
pub fn copy_loop(
    s: &Settings,
    p: &CopyParams,
    stats: &mut Stats,
    prog: &str,
    input: &mut Box<dyn Read>,
    output: &mut OutputTarget,
    if_name: &str,
    of_path_str: &str,
    process_signals_fn: impl Fn(&Settings, &mut Stats, &str) -> bool,
) -> Result<CopyLoopState, String> {
    let ibs = p.ibs;

    let mut read_buf = vec![0u8; p.buf_size];
    let mut conv_buf = vec![0u8; p.buf_size];

    // TWOBUFS: accumulation buffer for ibs<obs case
    let mut accum_buf: Vec<u8> = if p.twobufs && ibs != p.obs {
        vec![0u8; p.obs]
    } else {
        Vec::new()
    };
    let mut accum_len: usize = 0;

    // Persistent conversion buffer for block/unblock: records can span
    // multiple ibs reads. We keep unprocessed data here between iterations.
    let mut conv_pending: Vec<u8> = Vec::new();

    let mut wctx = WriteContext {
        output,
        sparse: p.need_sparse,
        prog,
        of_path: of_path_str,
    };

    loop {
        // Check count limit
        if let Some(max) = p.max_blocks {
            if stats.blocks_copied >= max { break; }
        }

        // Calculate read size
        let target_read = if let Some(max) = p.max_bytes {
            std::cmp::min(ibs, (max - stats.bytes_copied) as usize) as usize
        } else {
            ibs
        };
        if target_read == 0 { break; }

        // Check for pending signals
        if process_signals_fn(s, stats, prog) {
            // Interrupt received — flush pending writes before exiting.
            let _ = wctx.output.flush();
            if s.of_path.is_some() && volume::is_device_path(s.of_path.as_ref().unwrap()) {
                if let Ok((canonical, _, _)) = volume::resolve_device_path(s.of_path.as_ref().unwrap()) {
                    volume::refresh_disk_properties(&canonical);
                }
            }
            std::process::exit(1);
        }

        // Read one input block
        let n_read = read_one_block(input, &mut read_buf, target_read, p, prog, if_name, stats)?;
        if n_read == 0 { break; }

        // sync: pad to ibs with NULs (or spaces if block/unblock)
        let effective_len = if p.need_sync && n_read < ibs {
            let pad_byte = if p.need_block || p.need_unblock { b' ' } else { 0u8 };
            for b in &mut read_buf[n_read..ibs] { *b = pad_byte; }
            ibs
        } else {
            n_read
        };

        // Apply conv conversions (except block/unblock which is handled separately)
        let data: &[u8] = if p.has_conv {
            conv_buf[..effective_len].copy_from_slice(&read_buf[..effective_len]);
            let data = &mut conv_buf[..effective_len];

            if p.need_swap {
                let len = data.len() & !1; // even pairs only
                for i in (0..len).step_by(2) {
                    data.swap(i, i + 1);
                }
            }
            if p.need_char_conv {
                let table = if s.conv.contains(&Conv::Ascii) {
                    &conv_tables::EBCDIC_TO_ASCII
                } else if s.conv.contains(&Conv::Ebcdic) {
                    &conv_tables::ASCII_TO_EBCDIC
                } else {
                    &conv_tables::ASCII_TO_IBM
                };
                for b in data.iter_mut() {
                    *b = table[*b as usize];
                }
            }
            if p.need_lcase {
                for b in data.iter_mut() {
                    *b = b.to_ascii_lowercase();
                }
            }
            if p.need_ucase {
                for b in data.iter_mut() {
                    *b = b.to_ascii_uppercase();
                }
            }
            &conv_buf[..effective_len]
        } else {
            &read_buf[..effective_len]
        };

        // Handle conv=block / conv=unblock
        let final_data = process_block_unblock(
            &mut conv_pending, data, p.cbs, p.need_block, p.need_unblock,
        );

        // Write to output
        write_output(&mut wctx, &final_data, p, &mut accum_buf, &mut accum_len, stats)?;

        stats.blocks_copied += 1;

        // Progress output
        if s.status == StatusLevel::Progress {
            if stats.last_progress.elapsed() >= p.progress_interval {
                print_progress(stats, p.max_bytes, prog, true);
                stats.last_progress = Instant::now();
            }
        }
    }

    Ok(CopyLoopState { accum_buf, accum_len, conv_pending })
}

// ===== State passed from copy_loop to flush_remaining =====

pub struct CopyLoopState {
    pub accum_buf: Vec<u8>,
    pub accum_len: usize,
    pub conv_pending: Vec<u8>,
}

// ===== Flush remaining data at EOF =====

#[cfg(windows)]
pub fn flush_remaining(
    p: &CopyParams,
    stats: &mut Stats,
    prog: &str,
    output: &mut OutputTarget,
    of_path_str: &str,
    state: CopyLoopState,
) -> Result<(), String> {
    let obs = p.obs;

    let mut wctx = WriteContext {
        output,
        sparse: p.need_sparse,
        prog,
        of_path: of_path_str,
    };

    // Handle remaining accumulated data (TWOBUFS partial block at EOF)
    if state.accum_len > 0 {
        let chunk = &state.accum_buf[..state.accum_len];
        wctx.write_chunk(chunk, &mut stats.bytes_copied)?;
        record_output_stats(stats, state.accum_len, obs);
    }

    // Handle remaining block/unblock data at EOF
    if !state.conv_pending.is_empty() {
        let final_data: Vec<u8> = if p.need_block {
            let mut out = Vec::with_capacity(p.cbs);
            let record = &state.conv_pending[..];
            if record.len() >= p.cbs {
                out.extend_from_slice(&record[..p.cbs]);
            } else {
                out.extend_from_slice(record);
                out.resize(out.len() + (p.cbs - record.len()), b' ');
            }
            out
        } else if p.need_unblock {
            let mut out = Vec::with_capacity(p.cbs);
            let chunk = &state.conv_pending[..];
            let mut last_non_space = 0;
            for (j, &b) in chunk.iter().enumerate() {
                if b != b' ' { last_non_space = j + 1; }
            }
            out.extend_from_slice(&chunk[..last_non_space]);
            out.push(b'\n');
            out
        } else {
            state.conv_pending.clone()
        };

        let write_chunk = if p.twobufs { obs } else { final_data.len() };
        let mut written_total = 0;
        while written_total < final_data.len() {
            let to_write = std::cmp::min(write_chunk, final_data.len() - written_total);
            let chunk = &final_data[written_total..written_total + to_write];
            wctx.write_chunk(chunk, &mut stats.bytes_copied)?;
            written_total += to_write;
        }
        if !p.twobufs {
            record_output_stats(stats, written_total, obs);
        }
    }

    Ok(())
}

// ===== Utility: check if buffer is all NULs =====

/// Check if a buffer is all zeros, using word-at-a-time comparison
/// for speed (8× fewer iterations than byte-at-a-time).
fn is_nul(buf: &[u8]) -> bool {
    // Fast path: check aligned u64 chunks (8 bytes at a time)
    let mut offset = 0;
    let word_len = buf.len() / 8;
    let words = unsafe {
        std::slice::from_raw_parts(buf.as_ptr() as *const u64, word_len)
    };
    for &w in words {
        if w != 0 { return false; }
        offset += 8;
    }
    // Tail: check remaining bytes (0-7)
    for &b in &buf[offset..] {
        if b != 0 { return false; }
    }
    true
}
