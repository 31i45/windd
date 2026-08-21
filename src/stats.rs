// stats.rs — statistics tracking and formatting for windd
//
// Stats accumulates records-in/out, bytes copied, and timing info.
// print_stats() emits the GNU dd compatible final summary.
// print_progress() emits the periodic \r progress line (status=progress).

use std::io::Write;
use std::time::Instant;

use crate::args::{Settings, StatusLevel};

// ===== Statistics tracking =====

pub struct Stats {
    pub records_in_full: u64,
    pub records_in_partial: u64,
    pub records_out_full: u64,
    pub records_out_partial: u64,
    pub bytes_copied: u64,
    pub blocks_copied: u64,
    pub start: Instant,
    pub last_progress: Instant,
    pub progress_printed: bool,
    pub last_progress_line_len: usize,
}

impl Stats {
    pub fn new() -> Self {
        Stats {
            records_in_full: 0,
            records_in_partial: 0,
            records_out_full: 0,
            records_out_partial: 0,
            bytes_copied: 0,
            blocks_copied: 0,
            start: Instant::now(),
            last_progress: Instant::now(),
            progress_printed: false,
            last_progress_line_len: 0,
        }
    }
}

// ===== Statistics printing (GNU dd compatible format) =====

pub fn print_stats(s: &Settings, stats: &mut Stats, prog: &str, is_progress: bool) {
    // status=none: suppress all output except errors
    if s.status == StatusLevel::None && !is_progress {
        return;
    }

    // If a progress line is currently displayed (\r without \n), we MUST
    // emit a newline first to move to a fresh line before printing stats.
    // Without this, records/bytes lines get appended to the progress line.
    if stats.progress_printed {
        eprint!("\n");
        stats.progress_printed = false; // prevent double \n
    }

    // For is_progress (Ctrl+Break signal): only print the transfer stats,
    // not records. GNU dd's SIGUSR1 handler prints a one-line summary.
    if is_progress {
        let elapsed = stats.start.elapsed().as_secs_f64();
        if elapsed > 0.0 {
            let speed_bps = stats.bytes_copied as f64 / elapsed;
            eprintln!("{} bytes ({}, {}) copied, {} s, {}",
                stats.bytes_copied,
                format_decimal(stats.bytes_copied),
                format_binary(stats.bytes_copied),
                format_elapsed(elapsed),
                format_speed(speed_bps),
            );
        }
        return;
    }

    // status=noxfer: print records but suppress bytes/speed
    // status=Default: print records + bytes/speed
    // status=Progress: print records + bytes/speed (final)
    let show_xfer = s.status != StatusLevel::Noxfer;

    eprintln!("{}+{} records in", stats.records_in_full, stats.records_in_partial);
    eprintln!("{}+{} records out", stats.records_out_full, stats.records_out_partial);

    if show_xfer {
        let elapsed = stats.start.elapsed().as_secs_f64();
        if elapsed > 0.0 {
            let speed_bps = stats.bytes_copied as f64 / elapsed;
            eprintln!("{} bytes ({}, {}) copied, {} s, {}",
                stats.bytes_copied,
                format_decimal(stats.bytes_copied),
                format_binary(stats.bytes_copied),
                format_elapsed(elapsed),
                format_speed(speed_bps),
            );
        } else {
            eprintln!("{} bytes copied", stats.bytes_copied);
        }
    }

    let _ = prog;
}

// ===== Progress printing (status=progress) =====

pub fn print_progress(stats: &mut Stats, max_bytes: Option<u64>, _prog: &str, _is_progress: bool) {
    let elapsed = stats.start.elapsed().as_secs_f64();
    let speed = if elapsed > 0.0 { stats.bytes_copied as f64 / elapsed } else { 0.0 };

    let line = if let Some(total) = max_bytes {
        let pct = if total > 0 { stats.bytes_copied as f64 / total as f64 * 100.0 } else { 0.0 };
        format!("{} bytes ({}, {}) copied, {} s, {}, {:.1}%",
            stats.bytes_copied,
            format_decimal(stats.bytes_copied),
            format_binary(stats.bytes_copied),
            format_elapsed(elapsed),
            format_speed(speed),
            pct,
        )
    } else {
        format!("{} bytes ({}, {}) copied, {} s, {}",
            stats.bytes_copied,
            format_decimal(stats.bytes_copied),
            format_binary(stats.bytes_copied),
            format_elapsed(elapsed),
            format_speed(speed),
        )
    };

    // Pad with spaces to clear any leftover from the previous (longer) progress line.
    // Without this, shorter output leaves stale characters on the line.
    // e.g. "1.7 MB/sB/s" instead of "1.7 MB/s".
    let prev_len = stats.last_progress_line_len;
    let cur_len = line.len();
    let padded = if cur_len < prev_len {
        let pad = " ".repeat(prev_len - cur_len);
        format!("\r{}{}", line, pad)
    } else {
        format!("\r{}", line)
    };
    eprint!("{}", padded);
    let _ = std::io::stderr().flush();
    stats.progress_printed = true;
    stats.last_progress_line_len = cur_len;
}

// ===== Formatting helpers =====

fn format_decimal(bytes: u64) -> String {
    let mut s = String::new();
    let digits = bytes.to_string();
    let chars: Vec<char> = digits.chars().collect();
    for (i, c) in chars.iter().enumerate() {
        if i > 0 && (chars.len() - i) % 3 == 0 {
            s.push(',');
        }
        s.push(*c);
    }
    s
}

fn format_binary(bytes: u64) -> String {
    const UNITS: &[&str] = &["B", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB", "ZiB"];
    let mut val = bytes as f64;
    let mut unit_idx = 0;
    while val >= 1024.0 && unit_idx < UNITS.len() - 1 {
        val /= 1024.0;
        unit_idx += 1;
    }
    if unit_idx == 0 {
        format!("{} B", bytes)
    } else if val >= 100.0 {
        format!("{:.0} {}", val, UNITS[unit_idx])
    } else {
        format!("{:.1} {}", val, UNITS[unit_idx])
    }
}

fn format_speed(bps: f64) -> String {
    const UNITS: &[(&str, f64)] = &[
        ("GB/s", 1e9),
        ("MB/s", 1e6),
        ("kB/s", 1e3),
        ("B/s", 1.0),
    ];
    for &(unit, divisor) in UNITS {
        if bps >= divisor {
            let val = bps / divisor;
            if val >= 100.0 {
                return format!("{:.0} {}", val, unit);
            } else {
                return format!("{:.1} {}", val, unit);
            }
        }
    }
    format!("{:.1} B/s", bps)
}

fn format_elapsed(elapsed: f64) -> String {
    // GNU dd uses %g for final stats, %.0f for progress
    if elapsed >= 100.0 {
        format!("{:.0}", elapsed)
    } else {
        format!("{}", elapsed)
    }
}
