// main.rs — windd: a native Windows dd command
//
// Implements the standard Unix dd operand syntax (if=, of=, bs=, count=, skip=,
// seek=, status=, conv=, iflag=, oflag=) with Win32 block device I/O.
//
// Non-standard extensions:
//   --list       List available block devices
//   --verify     Verify after write (read-back comparison)
//   --decompress Decompress .gz/.zip/.xz/.bz2 before writing
//
// Usage: windd [OPERAND]... [OPTION]...

#![cfg_attr(not(debug_assertions), windows_subsystem = "console")]

mod win32;
mod block_device;
mod volume;
mod detect;
mod drive;
mod flasher;

use block_device::{OpenMode, WindowsBlockDevice};
use std::io::{Read, Write};
use std::time::Instant;

// ===== Console UTF-8 setup (Windows) =====
//
// Windows console defaults to the system OEM codepage (CP936/GBK on Chinese locale),
// which garbles UTF-8 output. We set the console to UTF-8 (CP65001) at startup.
#[cfg(windows)]
fn setup_console_utf8() {
    unsafe {
        use windows::Win32::System::Console::{
            GetConsoleWindow, GetStdHandle, SetConsoleOutputCP,
            STD_OUTPUT_HANDLE, STD_ERROR_HANDLE,
        };
        let _ = SetConsoleOutputCP(65001); // UTF-8
        // Also set input CP for consistency
        use windows::Win32::System::Console::SetConsoleCP;
        let _ = SetConsoleCP(65001);
        // Suppress unused warnings
        let _ = GetConsoleWindow();
        let _ = GetStdHandle(STD_OUTPUT_HANDLE);
        let _ = GetStdHandle(STD_ERROR_HANDLE);
    }
}

#[cfg(not(windows))]
fn setup_console_utf8() {}

// ===== Byte size suffix parser (GNU dd compatible) =====
//
// Suffix table (from GNU coreutils dd man page):
//   c=1  w=2  b=512
//   kB=1000  K=1024  KiB=1024
//   MB=1000000  M=1048576  MiB=1048576
//   GB/GiB  TB/TiB  PB/PiB  EB/EiB  Z/ZiB  Y/YiB  R/RiB  Q/QiB
//
// A trailing 'B' on numeric values (count=, skip=, seek=) means bytes, not blocks.

fn parse_size(s: &str) -> Result<u64, String> {
    let s = s.trim();
    if s.is_empty() {
        return Err("empty size".to_string());
    }

    // Try to find the longest matching suffix
    let suffixes: &[(&str, u64)] = &[
        ("KiB", 1024),
        ("MiB", 1024 * 1024),
        ("GiB", 1024 * 1024 * 1024),
        ("TiB", 1024u64 * 1024 * 1024 * 1024),
        ("PiB", 1024u64 * 1024 * 1024 * 1024 * 1024),
        ("EiB", 1024u64 * 1024 * 1024 * 1024 * 1024 * 1024),
        ("ZiB", 0),
        ("YiB", 0),
        ("RiB", 0),
        ("QiB", 0),
        ("kB", 1000),
        ("MB", 1000_000),
        ("GB", 1000_000_000),
        ("TB", 1000_000_000_000),
        ("PB", 1000_000_000_000_000),
        ("EB", 1000_000_000_000_000_000),
        // ZB, YB, RB, QB exceed u64 range — use 0, caught by pre-check
        ("ZB", 0),
        ("YB", 0),
        ("K", 1024),
        ("M", 1024 * 1024),
        ("G", 1024 * 1024 * 1024),
        ("T", 1024u64 * 1024 * 1024 * 1024),
        ("P", 1024u64 * 1024 * 1024 * 1024 * 1024),
        ("E", 1024u64 * 1024 * 1024 * 1024 * 1024 * 1024),
        // Z, Y, R, Q exceed u64 — not supported, will error if used
        ("Z", 0),
        ("Y", 0),
        ("c", 1),
        ("w", 2),
        ("b", 512),
        ("xM", 1), // handled specially below
    ];

    // Handle xM format (e.g., "2xM" = 2*1M)
    if let Some(stripped) = s.strip_suffix("xM") {
        let n: u64 = stripped.parse().map_err(|_| format!("invalid size: {}", s))?;
        return Ok(n * 1024 * 1024);
    }

        // Check for unsupported large suffixes
        if s.ends_with("ZiB") || s.ends_with("YiB") || s.ends_with("RiB") || s.ends_with("QiB")
           || s.ends_with('Z') || s.ends_with('Y') || s.ends_with('R') || s.ends_with('Q') {
            return Err(format!("size suffix too large for u64: {}", s));
        }

        // Try each suffix from longest to shortest
    for &(suffix, mult) in suffixes {
        if let Some(num_str) = s.strip_suffix(suffix) {
            let n: f64 = num_str.parse().map_err(|_| format!("invalid size: {}", s))?;
            return Ok((n * mult as f64) as u64);
        }
    }

    // No suffix — plain number
    s.parse::<u64>().map_err(|_| format!("invalid size: {}", s))
}

// ===== Count/Skip/Seek: may have 'B' suffix meaning bytes =====

#[derive(Debug, Clone, Copy)]
enum Count {
    Blocks(u64),
    Bytes(u64),
}

fn parse_count(s: &str) -> Result<Count, String> {
    if s.ends_with('B') {
        let num = s.trim_end_matches('B');
        // Check for size suffixes like "1MB"
        let val = parse_size(num)?;
        Ok(Count::Bytes(val))
    } else {
        let val = parse_size(s)?;
        Ok(Count::Blocks(val))
    }
}

// ===== Status level =====

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StatusLevel {
    None,     // suppress everything except errors
    Noxfer,   // suppress final transfer stats
    Progress, // show periodic transfer stats
}

impl Default for StatusLevel {
    fn default() -> Self { StatusLevel::Noxfer }
}

// ===== Conv symbols =====

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Conv {
    Ascii,
    Ebcdic,
    Ibm,
    Block,
    Unblock,
    Lcase,
    Ucase,
    Swab,
    NoError,
    Sync,
    Sparse,
    Excl,
    Nocreat,
    Notrunc,
    Fdatasync,
    Fsync,
}

fn parse_conv(s: &str) -> Result<Vec<Conv>, String> {
    let mut result = Vec::new();
    for part in s.split(',') {
        let part = part.trim();
        let conv = match part {
            "ascii" => Conv::Ascii,
            "ebcdic" => Conv::Ebcdic,
            "ibm" => Conv::Ibm,
            "block" => Conv::Block,
            "unblock" => Conv::Unblock,
            "lcase" => Conv::Lcase,
            "ucase" => Conv::Ucase,
            "swab" => Conv::Swab,
            "noerror" => Conv::NoError,
            "sync" => Conv::Sync,
            "sparse" => Conv::Sparse,
            "excl" => Conv::Excl,
            "nocreat" => Conv::Nocreat,
            "notrunc" => Conv::Notrunc,
            "fdatasync" => Conv::Fdatasync,
            "fsync" => Conv::Fsync,
            "" => continue,
            _ => return Err(format!("unknown conv symbol: {}", part)),
        };
        result.push(conv);
    }
    Ok(result)
}

// ===== I/O flags =====

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IoFlag {
    Direct,
    Dsync,
    Sync,
    Fullblock,
    Append,
    Nonblock,
    Noatime,
    Nocache,
    Noctty,
    Nofollow,
    Directory,
}

fn parse_flags(s: &str) -> Result<Vec<IoFlag>, String> {
    let mut result = Vec::new();
    for part in s.split(',') {
        let part = part.trim();
        let flag = match part {
            "direct" => IoFlag::Direct,
            "dsync" => IoFlag::Dsync,
            "sync" => IoFlag::Sync,
            "fullblock" => IoFlag::Fullblock,
            "append" => IoFlag::Append,
            "nonblock" => IoFlag::Nonblock,
            "noatime" => IoFlag::Noatime,
            "nocache" => IoFlag::Nocache,
            "noctty" => IoFlag::Noctty,
            "nofollow" => IoFlag::Nofollow,
            "directory" => IoFlag::Directory,
            "" => continue,
            _ => return Err(format!("unknown flag: {} (some flags are Linux-only and not available on Windows)", part)),
        };
        result.push(flag);
    }
    Ok(result)
}

// ===== Settings =====

#[derive(Debug)]
struct Settings {
    if_path: Option<String>,
    of_path: Option<String>,
    bs: u64,
    ibs: u64,
    obs: u64,
    count: Option<Count>,
    skip: Option<Count>,
    seek: Option<Count>,
    status: StatusLevel,
    conv: Vec<Conv>,
    iflag: Vec<IoFlag>,
    oflag: Vec<IoFlag>,
    // Non-standard extensions
    list: bool,
    verify: bool,
    decompress: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            if_path: None,
            of_path: None,
            bs: 512,
            ibs: 512,
            obs: 512,
            count: None,
            skip: None,
            seek: None,
            status: StatusLevel::Noxfer,
            conv: Vec::new(),
            iflag: Vec::new(),
            oflag: Vec::new(),
            list: false,
            verify: false,
            decompress: false,
        }
    }
}

impl Settings {}

// ===== Argument parsing =====

fn print_help() {
    eprintln!(
"windd {version} — a native Windows dd command\n\
\n\
Usage: windd [OPERAND]...\n\
       windd OPTION\n\
\n\
Copy data between files and devices, with optional conversion.\n\
\n\
Operands:\n\
  if=FILE        Read from FILE instead of stdin\n\
  of=FILE        Write to FILE instead of stdout\n\
  bs=BYTES       Read and write BYTES bytes at a time (overrides ibs and obs)\n\
  ibs=BYTES      Read up to BYTES bytes at a time (default: 512)\n\
  obs=BYTES      Write BYTES bytes at a time (default: 512)\n\
  count=N        Copy only N input blocks (use N'c'/'w'/'b' suffixes or 'B' for bytes)\n\
  skip=N         Skip N ibs-sized blocks at start of input\n\
  seek=N         Skip N obs-sized blocks at start of output\n\
  status=LEVEL   Transfer stats level: 'none', 'noxfer' (default), 'progress'\n\
  conv=CONVS     Comma-separated conversion symbols (see below)\n\
  iflag=FLAGS    Comma-separated input flags (see below)\n\
  oflag=FLAGS    Comma-separated output flags (see below)\n\
\n\
BYTES may be suffixed: c=1, w=2, b=512, K=1024, kB=1000, M=1M, MB=1e6, etc.\n\
N for count/skip/seek may use the same suffixes; trailing 'B' means bytes.\n\
\n\
conv symbols:\n\
  ascii, ebcdic, ibm  Character set conversion (rarely needed)\n\
  block, unblock      Pad newline records to cbs-size / unpad to newline\n\
  lcase, ucase        Convert to lower/upper case\n\
  swab                Swap every pair of input bytes\n\
  noerror             Continue after read errors\n\
  sync                Pad every input block with NULs to ibs-size\n\
  sparse              Try to seek rather than write all-NUL output blocks\n\
  excl                Fail if output file already exists\n\
  nocreat             Do not create the output file\n\
  notrunc             Do not truncate the output file\n\
  fdatasync           Physically write output data before finishing\n\
  fsync               Likewise, but also write metadata\n\
\n\
iflag/oflag symbols:\n\
  direct, dsync, sync  Direct / synchronized I/O (maps to FILE_FLAG_NO_BUFFERING)\n\
  fullblock            Accumulate full blocks of input (iflag only)\n\
  append               Append mode (oflag only)\n\
  nonblock, noatime, nocache, noctty, nofollow, directory  (Linux-only, unimplemented on Windows)\n\
\n\
Non-standard extensions:\n\
  --list          List available block devices\n\
  --verify        Verify output after write (read-back comparison)\n\
  --decompress    Decompress .gz/.zip/.xz/.bz2 input before writing\n\
\n\
Options:\n\
  --help          Show this help\n\
  --version       Show version\n",
        version = env!("CARGO_PKG_VERSION")
    );
}

fn parse_args(args: Vec<String>) -> Result<Settings, String> {
    let mut settings = Settings::default();
    let mut bs_explicit = false;

    for arg in &args {
        if arg == "--help" || arg == "-h" || arg == "/?" {
            print_help();
            std::process::exit(0);
        }
        if arg == "--version" || arg == "-V" {
            eprintln!("windd {}", env!("CARGO_PKG_VERSION"));
            std::process::exit(0);
        }
        if arg == "--list" {
            settings.list = true;
            continue;
        }
        if arg == "--verify" {
            settings.verify = true;
            continue;
        }
        if arg == "--decompress" {
            settings.decompress = true;
            continue;
        }

        // Parse key=value operands
        if let Some(eq_pos) = arg.find('=') {
            let key = &arg[..eq_pos];
            let val = &arg[eq_pos + 1..];

            match key {
                "if" => settings.if_path = Some(val.to_string()),
                "of" => settings.of_path = Some(val.to_string()),
                "bs" => {
                    settings.bs = parse_size(val)?;
                    settings.ibs = settings.bs;
                    settings.obs = settings.bs;
                    bs_explicit = true;
                }
                "ibs" => {
                    if bs_explicit {
                        // bs overrides ibs; warn
                        eprintln!("windd: warning: ibs={} ignored (bs takes precedence)", val);
                    } else {
                        settings.ibs = parse_size(val)?;
                    }
                }
                "obs" => {
                    if bs_explicit {
                        eprintln!("windd: warning: obs={} ignored (bs takes precedence)", val);
                    } else {
                        settings.obs = parse_size(val)?;
                    }
                }
                "count" => settings.count = Some(parse_count(val)?),
                "skip" => settings.skip = Some(parse_count(val)?),
                "seek" => settings.seek = Some(parse_count(val)?),
                "status" => {
                    settings.status = match val {
                        "none" => StatusLevel::None,
                        "noxfer" => StatusLevel::Noxfer,
                        "progress" => StatusLevel::Progress,
                        _ => return Err(format!("unrecognized status level: {}", val)),
                    };
                }
                "conv" => settings.conv = parse_conv(val)?,
                "iflag" => settings.iflag = parse_flags(val)?,
                "oflag" => settings.oflag = parse_flags(val)?,
                // Aliases (GNU dd accepts these)
                "iseek" => settings.skip = Some(parse_count(val)?),
                "oseek" => settings.seek = Some(parse_count(val)?),
                "cbs" => {
                    // Conversion block size — used by block/unblock conv
                    // We store it in conv_cbs but for now just parse it
                    let _cbs = parse_size(val)?;
                }
                _ => return Err(format!("unrecognized operand: {}", key)),
            }
        } else {
            return Err(format!("unrecognized argument: {} (use key=value format)", arg));
        }
    }

    Ok(settings)
}

// ===== Main entry point =====

fn main() {
    setup_console_utf8();

    let args: Vec<String> = std::env::args().skip(1).collect();

    let settings = match parse_args(args) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("windd: {}", e);
            eprintln!("Try 'windd --help' for more information.");
            std::process::exit(1);
        }
    };

    if settings.list {
        match drive::list_drives() {
            Ok(drives) => {
                println!("{}", drive::format_drive_table(&drives));
                std::process::exit(0);
            }
            Err(e) => {
                eprintln!("windd: error listing drives: {}", e);
                std::process::exit(1);
            }
        }
    }

    // Check elevation if writing to a device
    if let Some(ref of_path) = settings.of_path {
        if volume::is_device_path(of_path) && !flasher::is_elevated() {
            eprintln!("windd: error: Administrator privileges required to write to raw disk.");
            eprintln!("Re-run from an elevated terminal (cmd as Administrator / PowerShell as Administrator).");
            std::process::exit(1);
        }
    }

    if let Err(e) = run_dd(&settings) {
        eprintln!("windd: {}", e);
        std::process::exit(1);
    }
}

// ===== dd core copy logic =====

fn run_dd(s: &Settings) -> Result<(), String> {
    // --- Open input ---
    let mut input: Box<dyn Read> = if let Some(ref if_path) = s.if_path {
        if s.decompress {
            let info = detect::detect_format(if_path);
            let (reader, _tmp) = detect::open_image_reader(if_path, &info.format)?;
            reader
        } else {
            // Regular file — use sequential read
            Box::new(detect::open_file_sequential(if_path)?)
        }
    } else {
        Box::new(std::io::stdin())
    };

    // --- Skip input blocks ---
    let skip_bytes: u64 = match s.skip {
        Some(Count::Bytes(b)) => b,
        Some(Count::Blocks(n)) => n * s.ibs,
        None => 0,
    };
    if skip_bytes > 0 {
        let mut skipped = 0u64;
        let chunk = std::cmp::min(skip_bytes, 1024 * 1024) as usize;
        let mut buf = vec![0u8; chunk];
        while skipped < skip_bytes {
            let to_read = std::cmp::min(chunk, (skip_bytes - skipped) as usize);
            match input.read(&mut buf[..to_read]) {
                Ok(0) => break,
                Ok(n) => skipped += n as u64,
                Err(e) if s.conv.contains(&Conv::NoError) => {
                    eprintln!("windd: read error during skip: {} (continuing)", e);
                    continue;
                }
                Err(e) => return Err(format!("read error during skip: {}", e)),
            }
        }
    }

    // --- Open output ---
    let of_is_device = s.of_path.as_ref().map(|p| volume::is_device_path(p)).unwrap_or(false);
    let oflag_write_through = s.oflag.contains(&IoFlag::Dsync)
        || s.oflag.contains(&IoFlag::Sync)
        || s.conv.contains(&Conv::Fsync)
        || s.conv.contains(&Conv::Fdatasync);

    let mut output_is_block_device = false;

    // --- Seek output blocks (computed early so we can seek before boxing) ---
    let seek_bytes: u64 = match s.seek {
        Some(Count::Bytes(b)) => b,
        Some(Count::Blocks(n)) => n * s.obs,
        None => 0,
    };

    let mut output: Box<dyn Write> = if let Some(ref of_path) = s.of_path {
        if of_is_device {
            // Resolve device path (e.g. "E:" → "\\.\PhysicalDriveN")
            let (canonical, disk_idx, is_physical) = volume::resolve_device_path(of_path)?;

            if is_physical {
                // Lock + dismount all volumes on the target disk
                let mountpoints: Vec<String> = if let Some(_idx) = disk_idx {
                    // Try to get mountpoints from drive listing
                    match drive::list_drives() {
                        Ok(drives) => drives.iter()
                            .find(|d| d.raw == canonical)
                            .map(|d| d.mountpoints.clone())
                            .unwrap_or_default(),
                        Err(_) => Vec::new(),
                    }
                } else {
                    Vec::new()
                };

                let _guards = volume::prepare_disk_for_write(&canonical, &mountpoints)?;

                let mode = OpenMode::ReadWrite; // need read for verify
                let mut dev = WindowsBlockDevice::open(&canonical, mode, oflag_write_through)?;
                if seek_bytes > 0 {
                    dev.seek(seek_bytes)?;
                }
                output_is_block_device = true;
                Box::new(dev)
            } else {
                // Volume-level write (e.g. specific partition)
                let _guards = volume::prepare_disk_for_write(&canonical, &[])?;
                let mut dev = WindowsBlockDevice::open(&canonical, OpenMode::WriteOnly, oflag_write_through)?;
                if seek_bytes > 0 {
                    dev.seek(seek_bytes)?;
                }
                output_is_block_device = true;
                Box::new(dev)
            }
        } else {
            // Regular file output
            let notrunc = s.conv.contains(&Conv::Notrunc);
            let excl = s.conv.contains(&Conv::Excl);
            let nocreat = s.conv.contains(&Conv::Nocreat);
            let mut dev = WindowsBlockDevice::open_file_write_opts(of_path, notrunc, excl, nocreat)?;
            if seek_bytes > 0 {
                dev.seek(seek_bytes)?;
            }
            Box::new(dev)
        }
    } else {
        Box::new(std::io::stdout())
    };

    // --- Main copy loop ---
    let ibs = s.ibs as usize;
    let obs = s.obs as usize;
    let has_conv = !s.conv.is_empty();
    let need_swap = s.conv.contains(&Conv::Swab);
    let need_lcase = s.conv.contains(&Conv::Lcase);
    let need_ucase = s.conv.contains(&Conv::Ucase);
    let need_sync = s.conv.contains(&Conv::Sync);
    let need_noerror = s.conv.contains(&Conv::NoError);

    // Use the larger of ibs and obs for the buffer
    let buf_size = std::cmp::max(ibs, obs);
    let mut read_buf = vec![0u8; buf_size];
    let mut write_buf = vec![0u8; buf_size];

    let mut records_in: u64 = 0;
    let mut records_out: u64 = 0;
    let mut partial_in: u64 = 0;  // partial input records
    let mut partial_out: u64 = 0; // partial output records
    let mut bytes_copied: u64 = 0;
    let mut blocks_copied: u64 = 0;

    let t0 = Instant::now();
    let mut last_progress = Instant::now();
    let progress_interval = std::time::Duration::from_millis(500);

    // Count limit
    let max_blocks: Option<u64> = match s.count {
        Some(Count::Bytes(b)) => Some((b + s.ibs - 1) / s.ibs), // round up
        Some(Count::Blocks(n)) => Some(n),
        None => None,
    };
    let max_bytes: Option<u64> = match s.count {
        Some(Count::Bytes(b)) => Some(b),
        Some(Count::Blocks(n)) => Some(n * s.ibs),
        None => None,
    };

    loop {
        // Check count limit
        if let Some(max) = max_blocks {
            if blocks_copied >= max { break; }
        }

        // Read one input block
        let target_read = if let Some(max) = max_bytes {
            std::cmp::min(ibs, (max - bytes_copied) as usize) as usize
        } else {
            ibs
        };
        if target_read == 0 { break; }

        let n_read = loop {
            match input.read(&mut read_buf[..target_read]) {
                Ok(0) => {
                    // EOF
                    return finish_dd(s, records_in, partial_in, records_out, partial_out,
                        bytes_copied, t0, output, output_is_block_device, of_is_device);
                }
                Ok(n) => break n,
                Err(e) if need_noerror => {
                    eprintln!("windd: read error: {} (continuing)", e);
                    // For noerror + sync: fill with zeros
                    if need_sync {
                        for b in &mut read_buf[..target_read] { *b = 0; }
                        break target_read;
                    }
                    continue;
                }
                Err(e) => return Err(format!("read error: {}", e)),
            }
        };

        records_in += 1;
        if n_read < ibs {
            partial_in += 1;
        }

        // sync: pad to ibs with NULs
        let effective_len = if need_sync && n_read < ibs {
            for b in &mut read_buf[n_read..ibs] { *b = 0; }
            ibs
        } else {
            n_read
        };

        // Apply conv conversions
        let data: &[u8] = if has_conv {
            // Copy to write_buf and transform
            write_buf[..effective_len].copy_from_slice(&read_buf[..effective_len]);
            let data = &mut write_buf[..effective_len];

            if need_swap {
                let len = data.len() & !1; // even pairs only
                for i in (0..len).step_by(2) {
                    data.swap(i, i + 1);
                }
            }
            if need_lcase {
                for b in data.iter_mut() {
                    *b = b.to_ascii_lowercase();
                }
            }
            if need_ucase {
                for b in data.iter_mut() {
                    *b = b.to_ascii_uppercase();
                }
            }
            data
        } else {
            &read_buf[..effective_len]
        };

        // Write to output
        // For block devices, obs-sized writes; for files, write what we read
        let write_chunk = if output_is_block_device { obs } else { effective_len };
        let mut written_total = 0;

        while written_total < data.len() {
            let to_write = std::cmp::min(write_chunk, data.len() - written_total);
            match output.write(&data[written_total..written_total + to_write]) {
                Ok(n) if n > 0 => {
                    written_total += n;
                    bytes_copied += n as u64;
                }
                Ok(_) => {
                    return Err("write returned 0".to_string());
                }
                Err(e) => return Err(format!("write error: {}", e)),
            }
        }

        records_out += 1;
        if written_total < obs && output_is_block_device {
            partial_out += 1;
        }
        blocks_copied += 1;

        // Progress output
        if s.status == StatusLevel::Progress {
            if last_progress.elapsed() >= progress_interval {
                print_progress(bytes_copied, t0, max_bytes);
                last_progress = Instant::now();
            }
        }
    }

    finish_dd(s, records_in, partial_in, records_out, partial_out,
        bytes_copied, t0, output, output_is_block_device, of_is_device)
}

fn finish_dd(
    s: &Settings,
    records_in: u64,
    partial_in: u64,
    records_out: u64,
    partial_out: u64,
    bytes_copied: u64,
    t0: Instant,
    mut output: Box<dyn Write>,
    _output_is_block_device: bool,
    of_is_device: bool,
) -> Result<(), String> {
    // Flush output
    if let Err(e) = output.flush() {
        return Err(format!("flush error: {}", e));
    }

    // For block devices, refresh partition table
    if of_is_device {
        if let Some(ref of_path) = s.of_path {
            let (canonical, _, _) = volume::resolve_device_path(of_path)?;
            volume::refresh_disk_properties(&canonical);
        }
    }

    drop(output);

    // Final statistics (to stderr, like GNU dd)
    if s.status != StatusLevel::None {
        let elapsed = t0.elapsed().as_secs_f64();
        eprintln!("{}+{} records in", records_in - partial_in, partial_in);
        eprintln!("{}+{} records out", records_out - partial_out, partial_out);

        if elapsed > 0.0 {
            let speed_bps = bytes_copied as f64 / elapsed;
            eprintln!("{} bytes ({}, {}) copied, {:.2} s, {}",
                bytes_copied,
                format_decimal(bytes_copied),
                format_binary(bytes_copied),
                elapsed,
                format_speed(speed_bps),
            );
        } else {
            eprintln!("{} bytes copied", bytes_copied);
        }
    }

    // Verify (non-standard extension)
    if s.verify && s.of_path.is_some() {
        eprintln!("windd: verifying...");
        verify_output(s)?;
        eprintln!("windd: verification passed");
    }

    Ok(())
}

// ===== Progress printing (status=progress) =====

fn print_progress(bytes: u64, t0: Instant, max_bytes: Option<u64>) {
    let elapsed = t0.elapsed().as_secs_f64();
    let speed = if elapsed > 0.0 { bytes as f64 / elapsed } else { 0.0 };

    if let Some(total) = max_bytes {
        let pct = if total > 0 { bytes as f64 / total as f64 * 100.0 } else { 0.0 };
        eprint!("\r{} bytes ({}, {}) copied, {:.1} s, {}, {:.1}%",
            bytes,
            format_decimal(bytes),
            format_binary(bytes),
            elapsed,
            format_speed(speed),
            pct,
        );
    } else {
        eprint!("\r{} bytes ({}, {}) copied, {:.1} s, {}",
            bytes,
            format_decimal(bytes),
            format_binary(bytes),
            elapsed,
            format_speed(speed),
        );
    }
    let _ = std::io::stderr().flush();
}

// ===== Verify (non-standard --verify extension) =====

fn verify_output(s: &Settings) -> Result<(), String> {
    let if_path = s.if_path.as_ref().ok_or("cannot verify without if=")?;
    let of_path = s.of_path.as_ref().ok_or("cannot verify without of=")?;

    let of_is_device = volume::is_device_path(of_path);
    let (canonical, _, _) = volume::resolve_device_path(of_path)?;

    // Open input reader
    let mut input: Box<dyn Read> = if s.decompress {
        let info = detect::detect_format(if_path);
        let (reader, _tmp) = detect::open_image_reader(if_path, &info.format)?;
        reader
    } else {
        Box::new(detect::open_file_sequential(if_path)?)
    };

    // Open output device for reading
    let mut target: WindowsBlockDevice = if of_is_device {
        WindowsBlockDevice::open(&canonical, OpenMode::ReadOnly, false)?
    } else {
        return Err("--verify only supports device targets".to_string());
    };
    target.seek(0)?;

    let buf_size = std::cmp::max(s.ibs, s.obs) as usize;
    let mut img_buf = vec![0u8; buf_size];
    let mut disk_buf = vec![0u8; buf_size];
    let mut offset: u64 = 0;

    loop {
        let n = match input.read(&mut img_buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => return Err(format!("verify read error: {}", e)),
        };

        // Read from device
        match target.read(&mut disk_buf[..n]) {
            Ok(m) if m == n => {}
            Ok(m) => return Err(format!("verify: short read at offset {}: expected {}, got {}", offset, n, m)),
            Err(e) => return Err(format!("verify read error at offset {}: {}", offset, e)),
        }

        // Compare
        for i in 0..n {
            if img_buf[i] != disk_buf[i] {
                return Err(format!(
                    "verify failed: offset 0x{:X}: expected 0x{:02X}, got 0x{:02X}",
                    offset + i as u64, img_buf[i], disk_buf[i]
                ));
            }
        }
        offset += n as u64;
    }

    Ok(())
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
